//! The recorder: one supervised ffmpeg per stream.
//!
//! [`Recorder`] is a synchronous state machine. Requests change what each
//! stream should do ([`Recorder::start_stream`], [`Recorder::stop_stream`]);
//! [`Recorder::tick`], called a few times a second, makes it so: it starts
//! the ffmpeg of a stream that should record, notices one that ended and
//! tries again after a wait that doubles (FR-5), and kills one that did
//! not end in time after it was asked to. Statistics come from the
//! directory: the files there are the recordings, whoever wrote them
//! (this run, or one before it).

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::config::{Config, StreamConfig};
use crate::disk::recordings_in;
use crate::error::RecorderError;
use crate::ffmpeg::record_args;
use crate::time::{rfc3339, unix_now, unix_of};

/// How long an ffmpeg asked to finish has before it is killed.
pub const STOP_GRACE: Duration = Duration::from_secs(4);
/// A run this long was a working stream: the next failure starts the
/// retry count over.
pub const HEALTHY_RUN: Duration = Duration::from_secs(60);

/// A stream's recording figures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecordingStats {
    /// When this recording began (RFC 3339), while it records.
    pub started_at: Option<String>,
    /// Segment files on disk.
    pub files_recorded: u64,
    /// Their bytes.
    pub bytes_recorded: u64,
    /// `files_recorded` times the segment duration, in seconds.
    pub total_duration: u64,
    /// The newest segment file.
    pub last_file: Option<PathBuf>,
}

/// What a stream is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamState {
    /// Not asked to record.
    Stopped,
    /// ffmpeg runs.
    Recording,
    /// ffmpeg ended; waiting to try again.
    Retrying,
    /// It failed more often than `max_retries` allows.
    Failed,
}

/// One stream's status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StreamStats {
    pub stream_id: String,
    pub stream_url: String,
    /// Whether it is asked to record (recording, or trying to).
    pub is_recording: bool,
    pub state: StreamState,
    /// Failed attempts since it last recorded for a while.
    pub retries: u32,
    /// ffmpeg's last line, when it ended by itself.
    pub last_error: Option<String>,
    pub stats: RecordingStats,
}

/// Every stream's status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MultiStreamStats {
    pub streams: Vec<StreamStats>,
    pub total_files_recorded: u64,
    pub active_streams: u64,
}

/// A running ffmpeg.
struct Run {
    child: Child,
    spawned: Instant,
    started_at: u64,
    /// The last line it wrote to stderr.
    last_line: Arc<Mutex<Option<String>>>,
    /// Asked to finish: killed at this time.
    kill_at: Option<Instant>,
}

struct Stream {
    config: StreamConfig,
    dir: PathBuf,
    /// Asked to record.
    want: bool,
    run: Option<Run>,
    retries: u32,
    next_try: Option<Instant>,
    failed: bool,
    last_error: Option<String>,
}

/// The wait before try number `retry` (1 is the first retry): none, then
/// 1, 2, 4, ... seconds, never more than `cap` seconds.
pub fn retry_delay(retry: u32, cap: u64) -> Duration {
    if retry <= 1 {
        return Duration::ZERO;
    }
    let exponential = 1u64 << (retry - 2).min(6);
    Duration::from_secs(exponential.min(cap))
}

/// The recorder (module docs).
pub struct Recorder {
    config: Config,
    ffmpeg: PathBuf,
    streams: BTreeMap<String, Stream>,
}

impl Recorder {
    /// A recorder for `config`'s enabled streams, running `ffmpeg`.
    /// Creates their directories.
    pub fn new(config: Config, ffmpeg: PathBuf) -> Result<Self, RecorderError> {
        let mut r = Recorder {
            config: config.clone(),
            ffmpeg,
            streams: BTreeMap::new(),
        };
        std::fs::create_dir_all(&config.output_dir)?;
        for s in config.enabled_streams() {
            r.add(s.clone())?;
        }
        Ok(r)
    }

    fn add(&mut self, s: StreamConfig) -> Result<(), RecorderError> {
        let dir = self.config.stream_dir(&s);
        std::fs::create_dir_all(&dir)?;
        self.streams.insert(
            s.id.clone(),
            Stream {
                config: s,
                dir,
                want: false,
                run: None,
                retries: 0,
                next_try: None,
                failed: false,
                last_error: None,
            },
        );
        Ok(())
    }

    /// The configuration in effect.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The streams' ids.
    pub fn list(&self) -> Vec<String> {
        self.streams.keys().cloned().collect()
    }

    /// Whether any stream is asked to record.
    pub fn is_recording(&self) -> bool {
        self.streams.values().any(|s| s.want)
    }

    fn stream(&mut self, id: &str) -> Result<&mut Stream, RecorderError> {
        self.streams
            .get_mut(id)
            .ok_or_else(|| RecorderError::UnknownStream(id.to_owned()))
    }

    /// Asks stream `id` to record; [`Recorder::tick`] starts its ffmpeg.
    pub fn start_stream(&mut self, id: &str) -> Result<(), RecorderError> {
        let s = self.stream(id)?;
        if s.want {
            return Err(RecorderError::AlreadyRecording);
        }
        s.want = true;
        s.failed = false;
        s.retries = 0;
        s.last_error = None;
        s.next_try = Some(Instant::now());
        Ok(())
    }

    /// Asks stream `id` to stop: its ffmpeg is told to finish the segment
    /// and is killed by [`Recorder::tick`] if it has not after
    /// [`STOP_GRACE`].
    pub fn stop_stream(&mut self, id: &str) -> Result<(), RecorderError> {
        let s = self.stream(id)?;
        if !s.want {
            return Err(RecorderError::NotRecording);
        }
        s.want = false;
        s.next_try = None;
        if let Some(run) = s.run.as_mut() {
            ask_to_finish(run);
        }
        Ok(())
    }

    /// Starts every stream that is not recording; how many.
    /// `AlreadyRecording` when none was left to start.
    pub fn start_all(&mut self) -> Result<usize, RecorderError> {
        let idle: Vec<String> = self
            .streams
            .iter()
            .filter(|(_, s)| !s.want)
            .map(|(id, _)| id.clone())
            .collect();
        if idle.is_empty() {
            return Err(RecorderError::AlreadyRecording);
        }
        for id in &idle {
            self.start_stream(id)?;
        }
        Ok(idle.len())
    }

    /// Stops every stream that records; `NotRecording` when none did.
    pub fn stop_all(&mut self) -> Result<usize, RecorderError> {
        let busy: Vec<String> = self
            .streams
            .iter()
            .filter(|(_, s)| s.want)
            .map(|(id, _)| id.clone())
            .collect();
        if busy.is_empty() {
            return Err(RecorderError::NotRecording);
        }
        for id in &busy {
            self.stop_stream(id)?;
        }
        Ok(busy.len())
    }

    /// Adds a stream, or replaces the one with its id (which stops
    /// recording first). Disabled: it is only removed.
    pub fn set_stream(&mut self, s: StreamConfig) -> Result<(), RecorderError> {
        crate::config::check_stream(&s)?;
        self.remove_stream(&s.id);
        self.config.streams.push(s.clone());
        if s.enabled {
            self.add(s)?;
        }
        Ok(())
    }

    /// Removes a stream from the configuration, ending its recording.
    /// Whether there was one. Its files stay.
    pub fn remove_stream(&mut self, id: &str) -> bool {
        let before = self.config.streams.len();
        self.config.streams.retain(|s| s.id != id);
        if let Some(mut s) = self.streams.remove(id) {
            if let Some(mut run) = s.run.take() {
                ask_to_finish(&mut run);
                finish(run, STOP_GRACE);
            }
        }
        self.config.streams.len() != before
    }

    /// Makes the streams do what they were asked (module docs).
    /// `disk_has_space` is whether a recording may start (FR-6).
    pub fn tick(&mut self, disk_has_space: bool) {
        let now = Instant::now();
        let (max_retries, cap) = (self.config.max_retries, self.config.retry_delay);
        for (id, s) in &mut self.streams {
            // An ffmpeg that ended, or one that outlived its grace.
            if let Some(run) = s.run.as_mut() {
                if run.kill_at.is_some_and(|at| now >= at) {
                    eprintln!("stream {id}: ffmpeg did not finish in time, killing it");
                    let _ = run.child.kill();
                }
                match run.child.try_wait() {
                    Ok(None) => {}
                    ended => {
                        let run = s.run.take().expect("checked above");
                        let ran = run.spawned.elapsed();
                        let line = run.last_line.lock().ok().and_then(|l| l.clone());
                        if s.want {
                            // It ended by itself: the stream failed, or ended.
                            let what = match ended {
                                Ok(Some(status)) => status.to_string(),
                                _ => "unknown status".to_owned(),
                            };
                            if ran >= HEALTHY_RUN {
                                s.retries = 0;
                            }
                            s.retries += 1;
                            s.last_error =
                                Some(line.unwrap_or_else(|| format!("ffmpeg ended ({what})")));
                            if max_retries > 0 && s.retries >= max_retries {
                                eprintln!(
                                    "stream {id}: ffmpeg ended ({what}); {max_retries} tries used up, giving up"
                                );
                                s.failed = true;
                                s.want = false;
                                s.next_try = None;
                            } else {
                                let wait = retry_delay(s.retries, cap);
                                eprintln!(
                                    "stream {id}: ffmpeg ended ({what}) after {:.0} s; try {} in {wait:?}",
                                    ran.as_secs_f64(),
                                    s.retries + 1
                                );
                                s.next_try = Some(now + wait);
                            }
                        }
                    }
                }
            }
            // A stream that should record and does not.
            if s.want && s.run.is_none() && s.next_try.is_some_and(|at| now >= at) {
                if !disk_has_space {
                    s.last_error = Some(RecorderError::DiskFull.to_string());
                    s.next_try = Some(now + Duration::from_secs(cap.max(1)));
                    continue;
                }
                match start_ffmpeg(&self.ffmpeg, &self.config, &s.config, &s.dir) {
                    Ok(run) => {
                        eprintln!(
                            "stream {id}: recording {} into {}",
                            s.config.url,
                            s.dir.display()
                        );
                        s.run = Some(run);
                        s.next_try = None;
                    }
                    Err(e) => {
                        s.retries += 1;
                        s.last_error = Some(format!("{}: {e}", self.ffmpeg.display()));
                        eprintln!("stream {id}: cannot run {}: {e}", self.ffmpeg.display());
                        if max_retries > 0 && s.retries >= max_retries {
                            s.failed = true;
                            s.want = false;
                            s.next_try = None;
                        } else {
                            s.next_try =
                                Some(now + retry_delay(s.retries, cap).max(Duration::from_secs(1)));
                        }
                    }
                }
            }
        }
    }

    /// The segment files being written now: the newest file of every
    /// stream whose ffmpeg runs. The cleanup leaves them alone.
    pub fn open_segments(&self) -> Vec<PathBuf> {
        self.streams
            .values()
            .filter(|s| s.run.is_some())
            .filter_map(|s| newest(&s.dir))
            .collect()
    }

    /// Stream `id`'s status.
    pub fn stats(&self, id: &str) -> Option<StreamStats> {
        let s = self.streams.get(id)?;
        let files = recordings_in(&s.dir).unwrap_or_default();
        let state = match (&s.run, s.want, s.failed) {
            (Some(run), true, _) if run.kill_at.is_none() => StreamState::Recording,
            (_, true, _) => StreamState::Retrying,
            (_, false, true) => StreamState::Failed,
            (_, false, false) => StreamState::Stopped,
        };
        Some(StreamStats {
            stream_id: id.to_owned(),
            stream_url: s.config.url.clone(),
            is_recording: s.want,
            state,
            retries: s.retries,
            last_error: s.last_error.clone(),
            stats: RecordingStats {
                started_at: s
                    .run
                    .as_ref()
                    .filter(|_| s.want)
                    .map(|r| rfc3339(r.started_at)),
                files_recorded: files.len() as u64,
                bytes_recorded: files.iter().map(|f| f.len).sum(),
                total_duration: files.len() as u64 * u64::from(self.config.segment_duration),
                last_file: files
                    .iter()
                    .max_by_key(|f| (unix_of(f.modified), f.path.clone()))
                    .map(|f| f.path.clone()),
            },
        })
    }

    /// Every stream's status.
    pub fn multi_stats(&self) -> MultiStreamStats {
        let streams: Vec<StreamStats> = self
            .streams
            .keys()
            .filter_map(|id| self.stats(id))
            .collect();
        MultiStreamStats {
            total_files_recorded: streams.iter().map(|s| s.stats.files_recorded).sum(),
            active_streams: streams.iter().filter(|s| s.is_recording).count() as u64,
            streams,
        }
    }

    /// Ends every recording: each ffmpeg is asked to finish its segment
    /// and given `grace` in all before it is killed (NFR-1).
    pub fn shutdown(&mut self, grace: Duration) {
        let deadline = Instant::now() + grace;
        let mut runs = Vec::new();
        for s in self.streams.values_mut() {
            s.want = false;
            s.next_try = None;
            if let Some(mut run) = s.run.take() {
                ask_to_finish(&mut run);
                runs.push(run);
            }
        }
        for run in runs {
            finish(run, deadline.saturating_duration_since(Instant::now()));
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // No ffmpeg outlives its recorder.
        self.shutdown(Duration::ZERO);
    }
}

/// The newest recording in `dir`.
fn newest(dir: &Path) -> Option<PathBuf> {
    recordings_in(dir)
        .unwrap_or_default()
        .into_iter()
        .max_by_key(|f| (unix_of(f.modified), f.path.clone()))
        .map(|f| f.path)
}

fn start_ffmpeg(
    ffmpeg: &Path,
    config: &Config,
    stream: &StreamConfig,
    dir: &Path,
) -> std::io::Result<Run> {
    let mut command = Command::new(ffmpeg);
    command
        .args(record_args(config, stream, dir))
        // Segment names are UTC, whatever the host's zone.
        .env("TZ", "UTC")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = crate::ffmpeg::spawn(&mut command)?;
    let last_line = Arc::new(Mutex::new(None));
    if let Some(stderr) = child.stderr.take() {
        let (id, last) = (stream.id.clone(), Arc::clone(&last_line));
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stderr).lines() {
                let Ok(line) = line else { return };
                let line = line.trim().to_owned();
                if line.is_empty() {
                    continue;
                }
                eprintln!("ffmpeg[{id}]: {line}");
                if let Ok(mut l) = last.lock() {
                    *l = Some(line);
                }
            }
        });
    }
    Ok(Run {
        child,
        spawned: Instant::now(),
        started_at: unix_now(),
        last_line,
        kill_at: None,
    })
}

/// Asks ffmpeg to finish: `q` on its stdin, which it then closes the
/// segment on. It is killed at `kill_at` if it has not ended.
fn ask_to_finish(run: &mut Run) {
    if let Some(mut stdin) = run.child.stdin.take() {
        let _ = stdin.write_all(b"q");
        let _ = stdin.flush();
    }
    run.kill_at = Some(Instant::now() + STOP_GRACE);
}

/// Waits `grace` for a run asked to finish, then kills it.
fn finish(mut run: Run, grace: Duration) {
    let deadline = Instant::now() + grace;
    loop {
        match run.child.try_wait() {
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = run.child.kill();
                let _ = run.child.wait();
                return;
            }
            _ => return,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A stand-in for ffmpeg: a shell script that gets ffmpeg's arguments.
    pub(crate) fn fake_ffmpeg(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join(format!("fake-ffmpeg-{}", body.len()));
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Writes a segment into the output directory (the last argument's),
    /// then waits for `q` like ffmpeg and ends.
    pub(crate) const RECORDS: &str = r#"for last; do :; done
dir=$(dirname "$last")
echo data > "$dir/segment_$$_1.mp4"
read -r _ 2>/dev/null
echo data > "$dir/segment_$$_2.mp4"
exit 0"#;

    pub(crate) fn config(dir: &Path, ids: &[&str]) -> Config {
        Config {
            output_dir: dir.join("rec"),
            streams: ids
                .iter()
                .map(|id| StreamConfig {
                    id: (*id).to_owned(),
                    url: format!("rtsp://example.com/{id}"),
                    enabled: true,
                    output_subdir: None,
                })
                .collect(),
            retry_delay: 1,
            ..Config::default()
        }
    }

    /// Ticks until `done` or five seconds have passed.
    pub(crate) fn until(r: &mut Recorder, mut done: impl FnMut(&Recorder) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            r.tick(true);
            if done(r) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out: {:?}",
                r.multi_stats()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn fr5_the_wait_between_tries_doubles_up_to_the_cap() {
        let waits: Vec<u64> = (1..=10).map(|n| retry_delay(n, 100).as_secs()).collect();
        assert_eq!(waits, [0, 1, 2, 4, 8, 16, 32, 64, 64, 64]);
        let capped: Vec<u64> = (1..=6).map(|n| retry_delay(n, 5).as_secs()).collect();
        assert_eq!(capped, [0, 1, 2, 4, 5, 5]);
        assert_eq!(retry_delay(0, 5), Duration::ZERO);
        assert_eq!(retry_delay(u32::MAX, 5), Duration::from_secs(5));
    }

    #[test]
    fn fr3_fr12_streams_start_and_stop_one_by_one_and_all_together() {
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = fake_ffmpeg(dir.path(), RECORDS);
        let c = config(dir.path(), &["a", "b"]);
        let mut r = Recorder::new(c.clone(), ffmpeg).unwrap();
        assert_eq!(r.config(), &c);
        assert_eq!(r.list(), ["a", "b"]);
        assert!(dir.path().join("rec/a").is_dir() && dir.path().join("rec/b").is_dir());
        assert!(!r.is_recording());
        assert!(matches!(
            r.stop_stream("a"),
            Err(RecorderError::NotRecording)
        ));
        assert!(matches!(r.stop_all(), Err(RecorderError::NotRecording)));
        assert!(matches!(
            r.start_stream("zz"),
            Err(RecorderError::UnknownStream(_))
        ));
        assert!(matches!(
            r.stop_stream("zz"),
            Err(RecorderError::UnknownStream(_))
        ));
        assert!(r.stats("zz").is_none());
        let idle = r.stats("a").unwrap();
        assert_eq!(idle.state, StreamState::Stopped);
        assert!(!idle.is_recording && idle.stats.started_at.is_none());
        assert_eq!(
            (idle.stats.files_recorded, idle.stats.last_file.clone()),
            (0, None)
        );

        r.start_stream("a").unwrap();
        assert!(matches!(
            r.start_stream("a"),
            Err(RecorderError::AlreadyRecording)
        ));
        assert!(r.is_recording());
        until(&mut r, |r| r.stats("a").unwrap().stats.files_recorded == 1);
        let a = r.stats("a").unwrap();
        assert_eq!(a.state, StreamState::Recording);
        assert!(a.is_recording);
        assert_eq!(a.stream_url, "rtsp://example.com/a");
        assert!(a
            .stats
            .started_at
            .as_deref()
            .is_some_and(|t| t.ends_with('Z')));
        assert_eq!(a.stats.bytes_recorded, 5);
        assert_eq!(a.stats.total_duration, 10);
        let open = r.open_segments();
        assert_eq!(open.len(), 1);
        assert_eq!(a.stats.last_file.as_ref(), Some(&open[0]));
        assert_eq!(r.stats("b").unwrap().state, StreamState::Stopped);
        let all = r.multi_stats();
        assert_eq!((all.active_streams, all.total_files_recorded), (1, 1));

        // The rest, then everything stops: each ffmpeg closes its segment.
        assert_eq!(r.start_all().unwrap(), 1);
        assert!(matches!(
            r.start_all(),
            Err(RecorderError::AlreadyRecording)
        ));
        until(&mut r, |r| r.multi_stats().total_files_recorded == 2);
        assert_eq!(r.stop_all().unwrap(), 2);
        assert!(!r.is_recording());
        until(&mut r, |r| r.multi_stats().total_files_recorded == 4);
        until(&mut r, |r| r.open_segments().is_empty());
        let a = r.stats("a").unwrap();
        assert_eq!((a.state, a.is_recording), (StreamState::Stopped, false));
        assert!(a.stats.started_at.is_none());
        assert_eq!(a.last_error, None, "a stop is not a failure");
        let json = serde_json::to_string(&a).unwrap();
        assert!(json.contains("\"state\":\"stopped\""), "{json}");
        assert!(json.contains("\"files_recorded\":2"), "{json}");
    }

    #[test]
    fn fr5_a_stream_that_fails_is_tried_again_and_given_up_after_max_retries() {
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = fake_ffmpeg(dir.path(), "echo 'Connection refused' >&2; exit 1");
        let c = Config {
            max_retries: 3,
            ..config(dir.path(), &["a"])
        };
        let mut r = Recorder::new(c, ffmpeg).unwrap();
        r.start_stream("a").unwrap();
        // The first retry is immediate, the second after a second.
        until(&mut r, |r| r.stats("a").unwrap().retries == 2);
        let a = r.stats("a").unwrap();
        assert_eq!(a.state, StreamState::Retrying);
        assert!(a.is_recording, "it is still asked to record");
        assert_eq!(a.last_error.as_deref(), Some("Connection refused"));
        until(&mut r, |r| {
            r.stats("a").unwrap().state == StreamState::Failed
        });
        let a = r.stats("a").unwrap();
        assert_eq!((a.retries, a.is_recording), (3, false));
        assert!(!r.is_recording());
        // A start begins again from nothing.
        r.start_stream("a").unwrap();
        let a = r.stats("a").unwrap();
        assert_eq!((a.retries, a.last_error.clone()), (0, None));
        r.stop_stream("a").unwrap();
    }

    #[test]
    fn nfr3_with_no_retry_limit_a_stream_is_tried_without_end() {
        let dir = tempfile::tempdir().unwrap();
        // It says nothing and fails.
        let ffmpeg = fake_ffmpeg(dir.path(), "exit 7");
        let mut r = Recorder::new(config(dir.path(), &["a"]), ffmpeg).unwrap();
        r.start_stream("a").unwrap();
        until(&mut r, |r| r.stats("a").unwrap().retries >= 3);
        let a = r.stats("a").unwrap();
        assert_eq!(a.state, StreamState::Retrying);
        assert!(
            a.last_error
                .as_deref()
                .is_some_and(|e| e.contains("exit status: 7")),
            "{a:?}"
        );
    }

    #[test]
    fn an_ffmpeg_that_cannot_be_run_is_an_error_of_the_stream() {
        let dir = tempfile::tempdir().unwrap();
        let c = Config {
            max_retries: 2,
            ..config(dir.path(), &["a"])
        };
        let mut r = Recorder::new(c, dir.path().join("no-such-ffmpeg")).unwrap();
        r.start_stream("a").unwrap();
        r.tick(true);
        let a = r.stats("a").unwrap();
        assert_eq!((a.state, a.retries), (StreamState::Retrying, 1));
        assert!(a
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("no-such-ffmpeg")));
        until(&mut r, |r| {
            r.stats("a").unwrap().state == StreamState::Failed
        });
        // Without a limit it keeps trying, a second apart at least.
        let mut r = Recorder::new(config(dir.path(), &["a"]), dir.path().join("none")).unwrap();
        r.start_stream("a").unwrap();
        r.tick(true);
        r.tick(true);
        assert_eq!(r.stats("a").unwrap().retries, 1, "not a busy loop");
    }

    #[test]
    fn fr6_no_recording_starts_on_a_full_disk() {
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = fake_ffmpeg(dir.path(), RECORDS);
        let mut r = Recorder::new(config(dir.path(), &["a"]), ffmpeg).unwrap();
        r.start_stream("a").unwrap();
        r.tick(false);
        let a = r.stats("a").unwrap();
        assert_eq!(a.state, StreamState::Retrying);
        assert_eq!(
            a.last_error.as_deref(),
            Some("Disk full - cannot continue recording")
        );
        assert!(r.open_segments().is_empty());
        // Room again: it starts at the next try.
        until(&mut r, |r| {
            r.stats("a").unwrap().state == StreamState::Recording
        });
    }

    #[test]
    fn nfr1_an_ffmpeg_that_ignores_the_stop_is_killed_after_the_grace() {
        let dir = tempfile::tempdir().unwrap();
        // It never reads its stdin.
        let ffmpeg = fake_ffmpeg(dir.path(), "exec sleep 600");
        let mut r = Recorder::new(config(dir.path(), &["a", "b"]), ffmpeg).unwrap();
        r.start_all().unwrap();
        until(&mut r, |r| {
            r.multi_stats()
                .streams
                .iter()
                .all(|s| s.state == StreamState::Recording)
        });
        r.stop_stream("a").unwrap();
        // Asked to finish, still there: the tick kills it once the grace is over.
        r.tick(true);
        r.streams
            .get_mut("a")
            .unwrap()
            .run
            .as_mut()
            .unwrap()
            .kill_at = Some(Instant::now());
        until(&mut r, |r| r.streams["a"].run.is_none());
        assert_eq!(r.stats("a").unwrap().state, StreamState::Stopped);
        // A shutdown gives the rest its grace, then kills.
        let began = Instant::now();
        r.shutdown(Duration::from_millis(200));
        assert!(began.elapsed() >= Duration::from_millis(200));
        assert!(r.streams.values().all(|s| s.run.is_none() && !s.want));
        assert!(!r.is_recording());
    }

    #[test]
    fn streams_are_added_replaced_and_removed_while_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = fake_ffmpeg(dir.path(), RECORDS);
        let mut r = Recorder::new(config(dir.path(), &["a"]), ffmpeg).unwrap();
        let new = |id: &str, url: &str, enabled: bool| StreamConfig {
            id: id.to_owned(),
            url: url.to_owned(),
            enabled,
            output_subdir: Some(format!("dir-{id}")),
        };
        r.set_stream(new("b", "rtsp://example.com/b", true))
            .unwrap();
        assert_eq!(r.list(), ["a", "b"]);
        assert!(dir.path().join("rec/dir-b").is_dir());
        assert_eq!(r.config().streams.len(), 2);
        // Replacing a stream that records ends that recording.
        r.start_stream("b").unwrap();
        until(&mut r, |r| {
            r.stats("b").unwrap().state == StreamState::Recording
        });
        r.set_stream(new("b", "rtsp://example.com/b2", true))
            .unwrap();
        let b = r.stats("b").unwrap();
        assert_eq!(
            (b.stream_url.as_str(), b.state),
            ("rtsp://example.com/b2", StreamState::Stopped)
        );
        assert_eq!(
            b.stats.files_recorded, 2,
            "the files stay, and the segment was closed"
        );
        assert_eq!(r.config().streams.len(), 2);
        // Disabled: configured, not a stream of the recorder.
        r.set_stream(new("c", "rtsp://example.com/c", false))
            .unwrap();
        assert_eq!(r.list(), ["a", "b"]);
        assert_eq!(r.config().streams.len(), 3);
        assert!(r
            .set_stream(new("bad id", "rtsp://example.com/x", true))
            .is_err());
        assert!(r.remove_stream("b"));
        assert!(r.remove_stream("c"));
        assert!(!r.remove_stream("b"));
        assert_eq!(r.list(), ["a"]);
        assert_eq!(r.config().streams.len(), 1);
    }

    #[test]
    fn existing_recordings_count_from_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path(), &["a"]);
        std::fs::create_dir_all(dir.path().join("rec/a")).unwrap();
        for name in ["segment_a_1.mp4", "segment_a_2.mp4", "notes.txt"] {
            std::fs::write(dir.path().join("rec/a").join(name), b"12345678").unwrap();
        }
        let r = Recorder::new(c, PathBuf::from("ffmpeg")).unwrap();
        let a = r.stats("a").unwrap();
        assert_eq!((a.stats.files_recorded, a.stats.bytes_recorded), (2, 16));
        assert_eq!(a.stats.total_duration, 20);
        assert!(r.open_segments().is_empty(), "nothing is being written");
        // An output directory that cannot be made is an error.
        let blocked = Config {
            output_dir: dir.path().join("rec/a/notes.txt/sub"),
            ..config(dir.path(), &["a"])
        };
        assert!(Recorder::new(blocked, PathBuf::from("ffmpeg")).is_err());
    }
}
