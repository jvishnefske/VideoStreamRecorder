//! The recorder as the middleware sees it: requests on `app/recorder/...`
//! answered in JSON, periodic status publications, and the disk watch.
//!
//! This replaces the REST API of the standalone recorder, one key per
//! route (README, "Keys"). A reply is one serial frame, about 1000 bytes:
//! what does not fit is `BufferTooSmall`, so the per-stream keys are the
//! ones to ask on a recorder with many streams.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use middleware::transport::HandlerError;
use serde::Serialize;
use serde_json::json;

use crate::config::{Config, StreamConfig};
use crate::disk::{DiskManager, Probe, StorageInfo};
use crate::error::RecorderError;
use crate::recorder::{Recorder, StreamState};
use crate::time::{rfc3339, unix_now};

/// Every key begins with this.
pub const PREFIX: &str = "app/recorder";
/// How long ffmpeg has to close its segments when the payload ends: less
/// than the node gives the payload (three seconds).
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// One publication: a key and its JSON.
pub type Publication = (String, Vec<u8>);

/// The recorder, its disk manager and what the keys need beside them.
pub struct App<P> {
    recorder: Recorder,
    disk: DiskManager<P>,
    started: Instant,
    /// Where configuration changes are saved (`config.json` in the
    /// payload's data directory); `None`: they last until the restart.
    config_path: Option<PathBuf>,
    next_status: Instant,
    next_cleanup: Instant,
}

fn to_json<T: Serialize>(value: &T) -> Result<Vec<u8>, HandlerError> {
    serde_json::to_vec(value).map_err(|_| HandlerError::Internal)
}

/// The middleware's error for a recorder error, with the reason on stderr
/// (the node's `sys/log`): a reply carries a status, not a message.
fn refuse(key: &str, e: RecorderError) -> HandlerError {
    eprintln!("{key}: {e}");
    match e {
        RecorderError::UnknownStream(_) => HandlerError::NotFound,
        RecorderError::AlreadyRecording | RecorderError::NotRecording | RecorderError::DiskFull => {
            HandlerError::Unavailable
        }
        RecorderError::Config(_) => HandlerError::InvalidRequest,
        RecorderError::Io(_) => HandlerError::Internal,
    }
}

impl<P: Probe> App<P> {
    /// The recorder for `config`, running `ffmpeg`, measuring the disk
    /// with `probe`.
    pub fn new(
        config: Config,
        ffmpeg: PathBuf,
        probe: P,
        config_path: Option<PathBuf>,
    ) -> Result<Self, RecorderError> {
        let now = Instant::now();
        Ok(App {
            recorder: Recorder::new(config, ffmpeg)?,
            disk: DiskManager::new(probe),
            started: now,
            config_path,
            next_status: now,
            next_cleanup: now,
        })
    }

    /// The recorder.
    pub fn recorder(&self) -> &Recorder {
        &self.recorder
    }

    /// Starts every stream when the configuration says so (`auto_start`).
    pub fn auto_start(&mut self) {
        if self.recorder.config().auto_start && !self.recorder.list().is_empty() {
            let _ = self.recorder.start_all();
        }
    }

    fn storage(&self) -> Result<StorageInfo, HandlerError> {
        self.disk.storage(self.recorder.config()).map_err(|e| {
            eprintln!("storage: {e}");
            HandlerError::Internal
        })
    }

    fn save_config(&self) -> Result<(), HandlerError> {
        match &self.config_path {
            Some(path) => self.recorder.config().save(path).map_err(|e| {
                eprintln!("config not saved: {e}");
                HandlerError::Internal
            }),
            None => Ok(()),
        }
    }

    fn metrics(&self) -> Result<Vec<u8>, HandlerError> {
        let all = self.recorder.multi_stats();
        let streams: Vec<_> = all
            .streams
            .iter()
            .map(|s| {
                json!({
                    "stream_id": s.stream_id,
                    "state": s.state,
                    "files_recorded": s.stats.files_recorded,
                    "bytes_recorded": s.stats.bytes_recorded,
                })
            })
            .collect();
        to_json(&json!({
            "streams": streams,
            "total_files_recorded": all.total_files_recorded,
            "active_streams": all.active_streams,
            "storage_info": self.storage()?,
            "files_deleted": self.disk.files_deleted(),
            "last_cleanup": self.disk.last_cleanup().map(rfc3339),
        }))
    }

    /// Answers one request: the reply's JSON, or the error.
    pub fn handle(&mut self, key: &str, body: &[u8]) -> Result<Vec<u8>, HandlerError> {
        let route = key
            .strip_prefix(PREFIX)
            .and_then(|r| r.strip_prefix('/'))
            .ok_or(HandlerError::NotFound)?;
        let parts: Vec<&str> = route.split('/').collect();
        let text = || {
            std::str::from_utf8(body)
                .map(str::trim)
                .map_err(|_| HandlerError::InvalidRequest)
        };
        match parts[..] {
            ["health"] => to_json(&json!({
                "status": "healthy",
                "uptime": self.started.elapsed().as_secs(),
                "timestamp": rfc3339(unix_now()),
                "recording": self.recorder.is_recording(),
                "storage": self.storage()?,
            })),
            ["streams"] => to_json(&json!({ "streams": self.recorder.list() })),
            ["metrics"] | ["streams", "metrics"] => self.metrics(),
            ["start"] => {
                let n = self.recorder.start_all().map_err(|e| refuse(key, e))?;
                Ok(format!("Recording started ({n} streams)").into_bytes())
            }
            ["stop"] => {
                let n = self.recorder.stop_all().map_err(|e| refuse(key, e))?;
                Ok(format!("Recording stopped ({n} streams)").into_bytes())
            }
            ["streams", id, "start"] => {
                self.recorder.start_stream(id).map_err(|e| refuse(key, e))?;
                Ok(format!("Recording started for stream: {id}").into_bytes())
            }
            ["streams", id, "stop"] => {
                self.recorder.stop_stream(id).map_err(|e| refuse(key, e))?;
                Ok(format!("Recording stopped for stream: {id}").into_bytes())
            }
            ["streams", id, "stats"] => {
                to_json(&self.recorder.stats(id).ok_or(HandlerError::NotFound)?)
            }
            ["streams", id, "status"] => {
                let s = self.recorder.stats(id).ok_or(HandlerError::NotFound)?;
                to_json(
                    &json!({ "stream_id": id, "is_recording": s.is_recording, "state": s.state }),
                )
            }
            ["config"] => to_json(self.recorder.config()),
            ["config", "stream"] => {
                let stream: StreamConfig =
                    serde_json::from_slice(body).map_err(|_| HandlerError::InvalidRequest)?;
                let (id, start) = (stream.id.clone(), stream.enabled);
                self.recorder
                    .set_stream(stream)
                    .map_err(|e| refuse(key, e))?;
                self.save_config()?;
                if start && self.recorder.config().auto_start {
                    let _ = self.recorder.start_stream(&id);
                }
                Ok(format!("Stream configured: {id}").into_bytes())
            }
            ["config", "remove"] => {
                let id = text()?;
                if !self.recorder.remove_stream(id) {
                    return Err(HandlerError::NotFound);
                }
                self.save_config()?;
                Ok(format!("Stream removed: {id}").into_bytes())
            }
            _ => Err(HandlerError::NotFound),
        }
    }

    /// What is published every `status_interval`: the summary on
    /// `app/recorder/status` and each stream on
    /// `app/recorder/streams/<id>/status`.
    pub fn status(&self) -> Vec<Publication> {
        let all = self.recorder.multi_stats();
        let storage = self.disk.storage(self.recorder.config()).ok();
        let summary = json!({
            "timestamp": rfc3339(unix_now()),
            "uptime": self.started.elapsed().as_secs(),
            "recording": self.recorder.is_recording(),
            "streams": all.streams.len(),
            "active_streams": all.active_streams,
            "failed_streams": all.streams.iter().filter(|s| s.state == StreamState::Failed).count(),
            "total_files_recorded": all.total_files_recorded,
            "files_deleted": self.disk.files_deleted(),
            "usage_percent": storage.map(|s| s.usage_percent),
        });
        let mut out = vec![(format!("{PREFIX}/status"), summary.to_string().into_bytes())];
        for s in &all.streams {
            if let Ok(body) = serde_json::to_vec(s) {
                out.push((format!("{PREFIX}/streams/{}/status", s.stream_id), body));
            }
        }
        out
    }

    /// One turn: the recorder's own (starting, retrying, reaping), the
    /// disk watch when it is due, and the status publications when they
    /// are. Call it a few times a second.
    pub fn tick(&mut self) -> Vec<Publication> {
        let now = Instant::now();
        let config = self.recorder.config().clone();
        if now >= self.next_cleanup {
            self.next_cleanup = now + Duration::from_secs(config.cleanup_check_interval);
            let keep = self.recorder.open_segments();
            match self.disk.cleanup(&config, &keep, unix_now()) {
                Ok(0) => {}
                Ok(freed) => eprintln!(
                    "cleanup: {freed} bytes freed ({} files deleted so far)",
                    self.disk.files_deleted()
                ),
                Err(e) => eprintln!("cleanup: {e}"),
            }
        }
        // A disk that cannot be measured does not stop a recording.
        let has_space = self.disk.has_space(&config).unwrap_or(true);
        self.recorder.tick(has_space);
        if now >= self.next_status {
            self.next_status = now + Duration::from_secs(config.status_interval);
            return self.status();
        }
        Vec::new()
    }

    /// Ends every recording, each segment closed (NFR-1).
    pub fn shutdown(&mut self) {
        self.recorder.shutdown(SHUTDOWN_GRACE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::tests::Fake;
    use crate::recorder::tests::{config, fake_ffmpeg, RECORDS};
    use serde_json::Value;

    fn app(dir: &std::path::Path, ids: &[&str], percent: f64) -> App<Fake> {
        let ffmpeg = fake_ffmpeg(dir, RECORDS);
        App::new(
            config(dir, ids),
            ffmpeg,
            Fake::at(percent),
            Some(dir.join("config.json")),
        )
        .unwrap()
    }

    fn ask(a: &mut App<Fake>, route: &str, body: &[u8]) -> Result<Value, HandlerError> {
        let reply = a.handle(&format!("{PREFIX}/{route}"), body)?;
        Ok(serde_json::from_slice(&reply)
            .unwrap_or_else(|_| Value::String(String::from_utf8(reply).unwrap())))
    }

    /// Ticks until `done`, collecting what is published.
    fn until(a: &mut App<Fake>, mut done: impl FnMut(&App<Fake>) -> bool) -> Vec<Publication> {
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut published = Vec::new();
        loop {
            published.extend(a.tick());
            if done(a) {
                return published;
            }
            assert!(Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn fr10_fr11_health_and_streams_answer_in_json() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path(), &["cam1", "cam2"], 40.0);
        let h = ask(&mut a, "health", b"").unwrap();
        assert_eq!(h["status"], "healthy");
        assert_eq!(h["recording"], false);
        assert_eq!(h["storage"]["usage_percent"], 40.0);
        assert_eq!(h["storage"]["total_space"], 1000);
        assert!(h["timestamp"].as_str().unwrap().ends_with('Z'));
        assert!(h["uptime"].is_u64());
        assert_eq!(
            ask(&mut a, "streams", b"").unwrap(),
            json!({ "streams": ["cam1", "cam2"] })
        );
        for key in [
            "app/recorder",
            "app/recorder/",
            "app/recorder/nope",
            "app/other/health",
            "app/recorder/streams/cam1",
            "app/recorder/streams/cam1/delete",
            "sys/info",
        ] {
            assert_eq!(a.handle(key, b""), Err(HandlerError::NotFound), "{key}");
        }
        // A disk that cannot be read is the request's failure.
        let fake = Fake::at(1.0);
        fake.fail.set(true);
        let mut blind = App::new(config(dir.path(), &["a"]), "ffmpeg".into(), fake, None).unwrap();
        assert_eq!(
            blind.handle("app/recorder/health", b""),
            Err(HandlerError::Internal)
        );
        assert_eq!(
            blind.handle("app/recorder/metrics", b""),
            Err(HandlerError::Internal)
        );
        // And does not keep it from recording or reporting.
        assert_eq!(blind.status()[0].0, "app/recorder/status");
        blind.tick();
    }

    #[test]
    fn fr12_fr13_start_stop_and_stats_per_stream_and_for_all() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path(), &["cam1", "cam2"], 40.0);
        assert_eq!(
            ask(&mut a, "streams/cam1/start", b"").unwrap(),
            "Recording started for stream: cam1"
        );
        assert_eq!(
            ask(&mut a, "streams/cam1/start", b""),
            Err(HandlerError::Unavailable)
        );
        assert_eq!(
            ask(&mut a, "streams/nope/start", b""),
            Err(HandlerError::NotFound)
        );
        assert_eq!(
            ask(&mut a, "streams/nope/stop", b""),
            Err(HandlerError::NotFound)
        );
        assert_eq!(
            ask(&mut a, "streams/nope/stats", b""),
            Err(HandlerError::NotFound)
        );
        assert_eq!(
            ask(&mut a, "streams/nope/status", b""),
            Err(HandlerError::NotFound)
        );
        assert_eq!(
            ask(&mut a, "streams/cam2/stop", b""),
            Err(HandlerError::Unavailable)
        );
        until(&mut a, |a| {
            a.recorder().stats("cam1").unwrap().stats.files_recorded == 1
        });
        let s = ask(&mut a, "streams/cam1/stats", b"").unwrap();
        assert_eq!(s["stream_id"], "cam1");
        assert_eq!(s["is_recording"], true);
        assert_eq!(s["state"], "recording");
        assert_eq!(s["stats"]["files_recorded"], 1);
        assert!(s["stats"]["last_file"].as_str().unwrap().ends_with(".mp4"));
        assert_eq!(
            ask(&mut a, "streams/cam1/status", b"").unwrap(),
            json!({ "stream_id": "cam1", "is_recording": true, "state": "recording" })
        );
        assert_eq!(ask(&mut a, "health", b"").unwrap()["recording"], true);
        assert_eq!(
            ask(&mut a, "start", b"").unwrap(),
            "Recording started (1 streams)"
        );
        assert_eq!(ask(&mut a, "start", b""), Err(HandlerError::Unavailable));
        until(&mut a, |a| {
            a.recorder().multi_stats().total_files_recorded == 2
        });
        for route in ["metrics", "streams/metrics"] {
            let m = ask(&mut a, route, b"").unwrap();
            assert_eq!(m["active_streams"], 2, "{route}");
            assert_eq!(m["total_files_recorded"], 2);
            assert_eq!(m["streams"][1]["stream_id"], "cam2");
            assert_eq!(m["streams"][1]["state"], "recording");
            assert_eq!(m["files_deleted"], 0);
            assert_eq!(m["last_cleanup"], Value::Null);
            assert_eq!(m["storage_info"]["usage_percent"], 40.0);
        }
        assert_eq!(
            ask(&mut a, "streams/cam2/stop", b"").unwrap(),
            "Recording stopped for stream: cam2"
        );
        assert_eq!(
            ask(&mut a, "stop", b"").unwrap(),
            "Recording stopped (1 streams)"
        );
        assert_eq!(ask(&mut a, "stop", b""), Err(HandlerError::Unavailable));
        until(&mut a, |a| a.recorder().open_segments().is_empty());
    }

    #[test]
    fn status_is_published_at_its_interval_for_the_recorder_and_each_stream() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path(), &["cam1"], 40.0);
        a.auto_start();
        let first = a.tick();
        let keys: Vec<&str> = first.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            ["app/recorder/status", "app/recorder/streams/cam1/status"]
        );
        let summary: Value = serde_json::from_slice(&first[0].1).unwrap();
        assert_eq!(summary["recording"], true, "auto_start");
        assert_eq!(summary["streams"], 1);
        assert_eq!(summary["active_streams"], 1);
        assert_eq!(summary["failed_streams"], 0);
        assert_eq!(summary["usage_percent"], 40.0);
        let stream: Value = serde_json::from_slice(&first[1].1).unwrap();
        assert_eq!(stream["stream_id"], "cam1");
        // Not again before the interval (five seconds).
        assert!(a.tick().is_empty());
        for (key, body) in &first {
            assert!(key.len() + body.len() < 900, "{key} fits a frame");
        }
        a.shutdown();
        assert!(!a.recorder().is_recording());
        // Nothing to start: auto_start is not an error.
        let mut none = app(dir.path(), &[], 40.0);
        none.auto_start();
        assert!(!none.recorder().is_recording());
    }

    #[test]
    fn fr7_the_disk_watch_deletes_the_oldest_recordings_and_keeps_the_open_segment() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::at(40.0);
        let ffmpeg = fake_ffmpeg(dir.path(), RECORDS);
        let c = Config {
            cleanup_check_interval: 1,
            ..config(dir.path(), &["cam1"])
        };
        let mut a = App::new(c, ffmpeg, fake.clone(), None).unwrap();
        let old = dir.path().join("rec/cam1/segment_old.mp4");
        std::fs::write(&old, b"old").unwrap();
        let f = std::fs::File::options().write(true).open(&old).unwrap();
        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        a.handle("app/recorder/streams/cam1/start", b"").unwrap();
        until(&mut a, |a| {
            a.recorder().stats("cam1").unwrap().stats.files_recorded == 2
        });
        assert!(old.exists(), "under the threshold nothing is deleted");
        // The disk fills: the old recording goes, the one being written stays,
        // and nothing new could start.
        fake.percent.set(95.0);
        until(&mut a, |_| !old.exists());
        let open = a.recorder().open_segments();
        assert_eq!(open.len(), 1);
        assert!(open[0].exists());
        let m = ask(&mut a, "metrics", b"").unwrap();
        assert_eq!(m["files_deleted"], 1);
        assert!(m["last_cleanup"].as_str().unwrap().ends_with('Z'));
        a.shutdown();
    }

    #[test]
    fn configuration_is_read_and_changed_through_keys_and_saved() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path(), &["cam1"], 40.0);
        let c = ask(&mut a, "config", b"").unwrap();
        assert_eq!(c["segment_duration"], 10);
        assert_eq!(c["streams"][0]["id"], "cam1");
        // A new stream: configured, saved, and recording (auto_start).
        let body = br#"{"id":"cam2","url":"rtsp://example.com/2","output_subdir":"yard"}"#;
        assert_eq!(
            ask(&mut a, "config/stream", body).unwrap(),
            "Stream configured: cam2"
        );
        assert_eq!(
            ask(&mut a, "streams", b"").unwrap(),
            json!({ "streams": ["cam1", "cam2"] })
        );
        assert_eq!(
            ask(&mut a, "streams/cam2/status", b"").unwrap()["is_recording"],
            true
        );
        let saved =
            Config::load(Some(&dir.path().join("config.json")), dir.path(), &|_| None).unwrap();
        assert_eq!(saved.streams.len(), 2);
        assert_eq!(saved.streams[1].output_subdir.as_deref(), Some("yard"));
        // Disabled: configured, not started.
        let off = br#"{"id":"cam3","url":"rtsp://example.com/3","enabled":false}"#;
        ask(&mut a, "config/stream", off).unwrap();
        assert_eq!(
            ask(&mut a, "streams/cam3/status", b""),
            Err(HandlerError::NotFound)
        );
        for bad in [
            &b"not json"[..],
            br#"{"id":"a b","url":"x"}"#,
            br#"{"id":"a","url":"-f"}"#,
        ] {
            assert_eq!(
                ask(&mut a, "config/stream", bad),
                Err(HandlerError::InvalidRequest)
            );
        }
        assert_eq!(
            ask(&mut a, "config/remove", b" cam2\n").unwrap(),
            "Stream removed: cam2"
        );
        assert_eq!(
            ask(&mut a, "config/remove", b"cam2"),
            Err(HandlerError::NotFound)
        );
        assert_eq!(
            ask(&mut a, "config/remove", &[0xff]),
            Err(HandlerError::InvalidRequest)
        );
        let saved =
            Config::load(Some(&dir.path().join("config.json")), dir.path(), &|_| None).unwrap();
        let ids: Vec<&str> = saved.streams.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["cam1", "cam3"]);
        // A configuration that cannot be saved is the request's failure; one
        // with nowhere to be saved lasts until the restart.
        let ffmpeg = fake_ffmpeg(dir.path(), RECORDS);
        let nowhere = Some(dir.path().join("missing/dir/config.json"));
        let mut a = App::new(
            config(dir.path(), &[]),
            ffmpeg.clone(),
            Fake::at(1.0),
            nowhere,
        )
        .unwrap();
        assert_eq!(
            ask(&mut a, "config/stream", body),
            Err(HandlerError::Internal)
        );
        let mut a = App::new(config(dir.path(), &[]), ffmpeg, Fake::at(1.0), None).unwrap();
        ask(&mut a, "config/stream", body).unwrap();
        ask(&mut a, "config/remove", b"cam2").unwrap();
        // An output directory that cannot be made is an I/O failure.
        let blocked = StreamConfig {
            id: "x".into(),
            url: "rtsp://example.com/x".into(),
            enabled: true,
            output_subdir: Some("config.json".into()),
        };
        let mut a = app(dir.path(), &[], 1.0);
        std::fs::create_dir_all(dir.path().join("rec")).unwrap();
        std::fs::write(dir.path().join("rec/config.json"), b"").unwrap();
        assert_eq!(
            a.handle(
                "app/recorder/config/stream",
                &serde_json::to_vec(&blocked).unwrap()
            ),
            Err(HandlerError::Internal)
        );
    }
}
