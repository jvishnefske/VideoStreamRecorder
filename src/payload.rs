//! The two ways the recorder runs: as a native payload of a middleware
//! POSIX node (requests and publications over the node's link, until the
//! node closes it), or standalone (no control surface; status on stderr).

use std::io::{Read, Write};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::Duration;

use mw_native_payload::{Event, Inbound, Outbound};

use crate::app::App;
use crate::disk::Probe;

/// How often the recorder looks after its streams.
pub const TICK: Duration = Duration::from_millis(200);

/// Runs `app` as a payload on the link `inbound`/`outbound` until the
/// node closes it, then ends every recording with its segment closed.
pub fn run<R, W, P>(mut inbound: Inbound<R>, outbound: &Outbound<W>, app: &mut App<P>)
where
    R: Read + Send + 'static,
    W: Write,
    P: Probe,
{
    // The link is read on a thread of its own, so the streams are looked
    // after while no request arrives.
    let (events, queue) = channel();
    std::thread::spawn(move || loop {
        let event = inbound.next_event();
        let closed = event == Event::Closed;
        if events.send(event).is_err() || closed {
            return;
        }
    });
    app.auto_start();
    loop {
        match queue.recv_timeout(TICK) {
            Ok(Event::Request { id, key, body }) => {
                let reply = app.handle(&key, &body);
                if outbound
                    .respond(id, reply.as_deref().map_err(|e| *e))
                    .is_err()
                {
                    break;
                }
            }
            // The recorder subscribes to nothing.
            Ok(Event::Publication { .. }) => {}
            Ok(Event::Closed) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        for (key, body) in app.tick() {
            if let Err(e) = outbound.publish(&key, &body) {
                eprintln!("{key} not published: {e}");
            }
        }
    }
    eprintln!("link closed: ending the recordings");
    app.shutdown();
}

/// Runs `app` without a node while `keep_going` says so: the streams of
/// the configuration are recorded and the status summary goes to stderr.
pub fn standalone<P: Probe>(app: &mut App<P>, keep_going: impl Fn() -> bool) {
    app.auto_start();
    while keep_going() {
        if let Some((_, summary)) = app.tick().first() {
            eprintln!("status: {}", String::from_utf8_lossy(summary));
        }
        std::thread::sleep(TICK);
    }
    app.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::tests::Fake;
    use crate::recorder::tests::{config, fake_ffmpeg, RECORDS};
    use middleware::serial::frame::{
        decode_wire, encode, Frame, Split, Splitter, MAX_RAW_FRAME, MAX_WIRE_FRAME,
    };
    use middleware::Key;
    use std::sync::{Arc, Mutex};

    /// The node's end of the link: a pipe the test writes requests into,
    /// and a buffer it reads the payload's frames from.
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn request(id: u8, key: &'static str, body: &[u8]) -> Vec<u8> {
        let (mut scratch, mut out) = ([0u8; MAX_RAW_FRAME], [0u8; MAX_WIRE_FRAME]);
        let frame = Frame::Request {
            id,
            key: Key::from_static(key),
            payload: body,
        };
        let n = encode(&frame, &mut scratch, &mut out).unwrap();
        out[..n].to_vec()
    }

    /// What the payload sent: `(id or key, body)` per frame.
    fn frames(bytes: &[u8]) -> Vec<(String, String)> {
        let mut s: Box<Splitter<MAX_WIRE_FRAME>> = Box::new(Splitter::new());
        let mut seen = Vec::new();
        for &b in bytes {
            if matches!(s.push(b), Split::Frame(_)) {
                match decode_wire(s.frame()).unwrap() {
                    Frame::Publish { key, payload } => seen.push((
                        key.as_str().to_owned(),
                        String::from_utf8_lossy(payload).into_owned(),
                    )),
                    Frame::Response { id, result } => seen.push((
                        format!("#{id}"),
                        match result {
                            Ok(b) => String::from_utf8_lossy(b).into_owned(),
                            Err(e) => format!("{e:?}"),
                        },
                    )),
                    Frame::Request { .. } => panic!("a payload asks nothing"),
                }
            }
        }
        seen
    }

    #[test]
    fn as_a_payload_it_answers_publishes_and_ends_with_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = fake_ffmpeg(dir.path(), RECORDS);
        let mut app =
            App::new(config(dir.path(), &["cam1"]), ffmpeg, Fake::at(30.0), None).unwrap();
        // The node asks three things, publishes something, and closes.
        let (from_node, mut to_payload) = std::io::pipe().unwrap();
        let sink = Sink::default();
        let writer = std::thread::spawn(move || {
            // Let it record its first segment before the questions.
            std::thread::sleep(Duration::from_millis(600));
            to_payload
                .write_all(&request(1, "app/recorder/streams", b""))
                .unwrap();
            to_payload
                .write_all(&request(2, "app/recorder/streams/cam1/stop", b""))
                .unwrap();
            to_payload
                .write_all(&request(3, "app/recorder/streams/cam9/start", b""))
                .unwrap();
            let (mut scratch, mut out) = ([0u8; MAX_RAW_FRAME], [0u8; MAX_WIRE_FRAME]);
            let n = encode(
                &Frame::Publish {
                    key: Key::from_static("app/other/thing"),
                    payload: b"x",
                },
                &mut scratch,
                &mut out,
            )
            .unwrap();
            to_payload.write_all(&out[..n]).unwrap();
            std::thread::sleep(Duration::from_millis(600));
            // Dropping the pipe closes the link.
        });
        run(
            Inbound::new(from_node),
            &Outbound::new(sink.clone()),
            &mut app,
        );
        writer.join().unwrap();
        let sent = frames(&sink.0.lock().unwrap());
        let find = |k: &str| {
            sent.iter()
                .find(|(key, _)| key == k)
                .map(|(_, body)| body.as_str())
                .unwrap_or_else(|| panic!("{k} not in {sent:?}"))
        };
        assert_eq!(find("#1"), r#"{"streams":["cam1"]}"#);
        assert_eq!(find("#2"), "Recording stopped for stream: cam1");
        assert_eq!(find("#3"), "NotFound");
        // It recorded from the start (auto_start) and said so.
        let first: serde_json::Value = serde_json::from_str(find("app/recorder/status")).unwrap();
        assert_eq!(first["recording"], true);
        assert!(find("app/recorder/streams/cam1/status").contains("\"stream_id\":\"cam1\""));
        // The link closed: nothing records, and the segment was closed.
        assert!(!app.recorder().is_recording());
        assert_eq!(
            app.recorder().stats("cam1").unwrap().stats.files_recorded,
            2
        );
    }

    #[test]
    fn a_link_that_cannot_be_written_ends_the_payload() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("closed"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = fake_ffmpeg(dir.path(), RECORDS);
        let mut app =
            App::new(config(dir.path(), &["cam1"]), ffmpeg, Fake::at(30.0), None).unwrap();
        let (from_node, mut to_payload) = std::io::pipe().unwrap();
        to_payload
            .write_all(&request(1, "app/recorder/health", b""))
            .unwrap();
        // The pipe stays open: only the failed response ends the run.
        run(Inbound::new(from_node), &Outbound::new(Broken), &mut app);
        assert!(!app.recorder().is_recording());
        drop(to_payload);
    }

    #[test]
    fn standalone_it_records_the_configured_streams_until_told_to_stop() {
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = fake_ffmpeg(dir.path(), RECORDS);
        let mut app =
            App::new(config(dir.path(), &["cam1"]), ffmpeg, Fake::at(30.0), None).unwrap();
        let turns = std::cell::Cell::new(0);
        standalone(&mut app, || {
            turns.set(turns.get() + 1);
            turns.get() <= 4
        });
        assert!(!app.recorder().is_recording());
        assert_eq!(
            app.recorder().stats("cam1").unwrap().stats.files_recorded,
            2,
            "recorded, and the segment closed at the end"
        );
    }
}
