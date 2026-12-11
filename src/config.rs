//! Configuration: defaults, then a JSON file, then environment variables
//! (the 12-factor order the standalone recorder always had). As a payload
//! the file is `config.json` in the payload's data directory, which the
//! `app/recorder/config/...` requests rewrite; the environment is what the
//! node's operator passes through (`MW_POSIX_NODE_NATIVE_ENV`).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::RecorderError;

/// One stream to record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamConfig {
    /// Its id: 1 to 32 of `A-Z a-z 0-9 _ -` (it is part of a key and of a
    /// file name).
    pub id: String,
    /// Where ffmpeg reads it from (`rtsp://`, `http://`, `https://`, a file).
    pub url: String,
    /// Whether it is recorded at all.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Its directory under the output directory; the id by default.
    #[serde(default)]
    pub output_subdir: Option<String>,
}

fn yes() -> bool {
    true
}

/// The recorder's settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// The single stream of the first version (`STREAM_URL`): it becomes
    /// the stream `default` when no other stream is configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_url: Option<String>,
    /// The streams.
    pub streams: Vec<StreamConfig>,
    /// Where recordings go.
    pub output_dir: PathBuf,
    /// Seconds per segment file.
    pub segment_duration: u32,
    /// Oldest recordings are deleted while the file system is this full.
    pub max_disk_usage_percent: f64,
    /// Oldest recordings are deleted while the recordings take more than
    /// this many bytes (0: no such limit).
    pub max_recordings_bytes: u64,
    /// Seconds between two looks at the disk.
    pub cleanup_check_interval: u64,
    /// Record every enabled stream from the start.
    pub auto_start: bool,
    /// How often a failing stream is tried again (0: without end).
    pub max_retries: u32,
    /// The longest wait between two tries, in seconds.
    pub retry_delay: u64,
    /// Seconds between two status publications.
    pub status_interval: u64,
    /// ffmpeg `-analyzeduration`, in microseconds.
    pub ffmpeg_analyzeduration: u64,
    /// ffmpeg `-probesize`, in bytes.
    pub ffmpeg_probesize: u64,
    /// `tcp` or `udp`, for `rtsp://` streams.
    pub rtsp_transport: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            stream_url: None,
            streams: Vec::new(),
            output_dir: PathBuf::from("./recordings"),
            segment_duration: 10,
            max_disk_usage_percent: 90.0,
            max_recordings_bytes: 0,
            cleanup_check_interval: 60,
            auto_start: true,
            max_retries: 0,
            retry_delay: 5,
            status_interval: 5,
            // Long enough for HEVC over RTSP to show its parameters.
            ffmpeg_analyzeduration: 10_000_000,
            ffmpeg_probesize: 10_000_000,
            rtsp_transport: "tcp".to_owned(),
        }
    }
}

/// Whether `id` can name a stream: part of a key and of a file name.
pub fn valid_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Whether `subdir` stays inside the output directory: one plain name.
fn valid_subdir(subdir: &str) -> bool {
    !subdir.is_empty() && subdir != "." && subdir != ".." && !subdir.contains(['/', '\\', '\0'])
}

impl Config {
    /// Defaults (with `default_output` as the output directory), then the
    /// JSON file at `file` if there is one, then the environment `var`.
    pub fn load(
        file: Option<&Path>,
        default_output: &Path,
        var: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Config, RecorderError> {
        let mut config = Config {
            output_dir: default_output.to_path_buf(),
            ..Config::default()
        };
        if let Some(path) = file {
            match std::fs::read_to_string(path) {
                Ok(text) => {
                    config = serde_json::from_str(&text)
                        .map_err(|e| RecorderError::Config(format!("{}: {e}", path.display())))?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        config.apply_env(var);
        config.migrate_legacy();
        config.check()?;
        Ok(config)
    }

    /// Overrides from the environment. A value that does not parse leaves
    /// the setting as it was.
    pub fn apply_env(&mut self, var: &dyn Fn(&str) -> Option<String>) {
        fn parsed<T: std::str::FromStr>(v: Option<String>, into: &mut T) {
            if let Some(n) = v.and_then(|v| v.trim().parse().ok()) {
                *into = n;
            }
        }
        if let Some(url) = var("STREAM_URL") {
            self.stream_url = Some(url);
        }
        // STREAM_IDS="cam1,cam2" with STREAM_URL_CAM1, STREAM_ENABLED_CAM1
        // and STREAM_SUBDIR_CAM1.
        if let Some(ids) = var("STREAM_IDS") {
            let streams: Vec<StreamConfig> = ids
                .split(',')
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .filter_map(|id| {
                    let upper = id.to_uppercase();
                    Some(StreamConfig {
                        id: id.to_owned(),
                        url: var(&format!("STREAM_URL_{upper}"))?,
                        enabled: var(&format!("STREAM_ENABLED_{upper}"))
                            .is_none_or(|v| v.eq_ignore_ascii_case("true")),
                        output_subdir: var(&format!("STREAM_SUBDIR_{upper}")),
                    })
                })
                .collect();
            if !streams.is_empty() {
                self.streams = streams;
            }
        }
        if let Some(dir) = var("OUTPUT_DIR") {
            self.output_dir = PathBuf::from(dir);
        }
        parsed(var("SEGMENT_DURATION"), &mut self.segment_duration);
        parsed(
            var("MAX_DISK_USAGE_PERCENT"),
            &mut self.max_disk_usage_percent,
        );
        parsed(var("MAX_RECORDINGS_BYTES"), &mut self.max_recordings_bytes);
        parsed(
            var("CLEANUP_CHECK_INTERVAL"),
            &mut self.cleanup_check_interval,
        );
        parsed(var("MAX_RETRIES"), &mut self.max_retries);
        parsed(var("RETRY_DELAY"), &mut self.retry_delay);
        parsed(var("STATUS_INTERVAL"), &mut self.status_interval);
        parsed(
            var("FFMPEG_ANALYZEDURATION"),
            &mut self.ffmpeg_analyzeduration,
        );
        parsed(var("FFMPEG_PROBESIZE"), &mut self.ffmpeg_probesize);
        if let Some(v) = var("AUTO_START") {
            self.auto_start = v.eq_ignore_ascii_case("true");
        }
        if let Some(t) = var("RTSP_TRANSPORT").filter(|t| t == "tcp" || t == "udp") {
            self.rtsp_transport = t;
        }
    }

    /// The single stream of the first version becomes the stream `default`
    /// when no stream is configured.
    pub fn migrate_legacy(&mut self) {
        if let (Some(url), true) = (&self.stream_url, self.streams.is_empty()) {
            self.streams.push(StreamConfig {
                id: "default".to_owned(),
                url: url.clone(),
                enabled: true,
                output_subdir: None,
            });
        }
    }

    /// Refuses what the recorder cannot work with.
    pub fn check(&self) -> Result<(), RecorderError> {
        let bad = |why: String| Err(RecorderError::Config(why));
        let mut seen = std::collections::BTreeSet::new();
        for s in &self.streams {
            check_stream(s)?;
            if !seen.insert(&s.id) {
                return bad(format!("stream id {:?} is used twice", s.id));
            }
        }
        if self.segment_duration == 0 {
            return bad("segment_duration must be at least 1 second".into());
        }
        if !(self.max_disk_usage_percent > 0.0 && self.max_disk_usage_percent <= 100.0) {
            return bad("max_disk_usage_percent must be above 0 and at most 100".into());
        }
        if self.cleanup_check_interval == 0 || self.status_interval == 0 {
            return bad(
                "cleanup_check_interval and status_interval must be at least 1 second".into(),
            );
        }
        if self.rtsp_transport != "tcp" && self.rtsp_transport != "udp" {
            return bad("rtsp_transport must be tcp or udp".into());
        }
        Ok(())
    }

    /// Where a stream's recordings go.
    pub fn stream_dir(&self, stream: &StreamConfig) -> PathBuf {
        self.output_dir
            .join(stream.output_subdir.as_deref().unwrap_or(&stream.id))
    }

    /// The enabled streams.
    pub fn enabled_streams(&self) -> impl Iterator<Item = &StreamConfig> {
        self.streams.iter().filter(|s| s.enabled)
    }

    /// Writes the configuration to `path` as JSON, replacing the file whole.
    pub fn save(&self, path: &Path) -> Result<(), RecorderError> {
        let text =
            serde_json::to_string_pretty(self).map_err(|e| RecorderError::Config(e.to_string()))?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// Refuses a stream whose id, URL or directory cannot be used.
pub fn check_stream(s: &StreamConfig) -> Result<(), RecorderError> {
    if !valid_id(&s.id) {
        return Err(RecorderError::Config(format!(
            "stream id {:?} must be 1 to 32 of A-Z a-z 0-9 _ -",
            s.id
        )));
    }
    // A URL that begins with `-` would be read by ffmpeg as an option.
    if s.url.is_empty() || s.url.starts_with('-') || s.url.contains('\0') {
        return Err(RecorderError::Config(format!(
            "stream {}: {:?} is not a URL",
            s.id, s.url
        )));
    }
    if s.output_subdir.as_deref().is_some_and(|d| !valid_subdir(d)) {
        return Err(RecorderError::Config(format!(
            "stream {}: output_subdir must be one directory name",
            s.id
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(name, _)| *name == k)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    fn stream(id: &str, url: &str) -> StreamConfig {
        StreamConfig {
            id: id.to_owned(),
            url: url.to_owned(),
            enabled: true,
            output_subdir: None,
        }
    }

    #[test]
    fn defaults_are_the_documented_ones() {
        let c = Config::load(None, Path::new("/data/recordings"), &env(&[])).unwrap();
        assert_eq!(c.output_dir, PathBuf::from("/data/recordings"));
        assert_eq!(c.segment_duration, 10);
        assert_eq!(c.max_disk_usage_percent, 90.0);
        assert_eq!(c.max_recordings_bytes, 0);
        assert_eq!(c.cleanup_check_interval, 60);
        assert!(c.auto_start);
        assert_eq!((c.max_retries, c.retry_delay, c.status_interval), (0, 5, 5));
        assert_eq!(c.ffmpeg_analyzeduration, 10_000_000);
        assert_eq!(c.ffmpeg_probesize, 10_000_000);
        assert_eq!(c.rtsp_transport, "tcp");
        assert!(c.streams.is_empty() && c.stream_url.is_none());
        assert_eq!(Config::default().output_dir, PathBuf::from("./recordings"));
    }

    #[test]
    fn fr15_environment_variables_override_every_setting() {
        let vars = [
            ("OUTPUT_DIR", "/rec"),
            ("SEGMENT_DURATION", "30"),
            ("MAX_DISK_USAGE_PERCENT", "75.5"),
            ("MAX_RECORDINGS_BYTES", "1000000"),
            ("CLEANUP_CHECK_INTERVAL", "7"),
            ("AUTO_START", "False"),
            ("MAX_RETRIES", "3"),
            ("RETRY_DELAY", "9"),
            ("STATUS_INTERVAL", "2"),
            ("FFMPEG_ANALYZEDURATION", "20000000"),
            ("FFMPEG_PROBESIZE", "30000000"),
            ("RTSP_TRANSPORT", "udp"),
        ];
        let c = Config::load(None, Path::new("x"), &env(&vars)).unwrap();
        assert_eq!(c.output_dir, PathBuf::from("/rec"));
        assert_eq!(c.segment_duration, 30);
        assert_eq!(c.max_disk_usage_percent, 75.5);
        assert_eq!(c.max_recordings_bytes, 1_000_000);
        assert_eq!(c.cleanup_check_interval, 7);
        assert!(!c.auto_start);
        assert_eq!((c.max_retries, c.retry_delay, c.status_interval), (3, 9, 2));
        assert_eq!(c.ffmpeg_analyzeduration, 20_000_000);
        assert_eq!(c.ffmpeg_probesize, 30_000_000);
        assert_eq!(c.rtsp_transport, "udp");
        // What does not parse leaves the default.
        let odd = [
            ("SEGMENT_DURATION", "soon"),
            ("RTSP_TRANSPORT", "sctp"),
            ("AUTO_START", "yes"),
        ];
        let c = Config::load(None, Path::new("x"), &env(&odd)).unwrap();
        assert_eq!(c.segment_duration, 10);
        assert_eq!(c.rtsp_transport, "tcp");
        assert!(!c.auto_start, "only `true` is true, as before");
    }

    #[test]
    fn fr3_stream_ids_name_the_streams_and_their_variables() {
        let vars = [
            ("STREAM_IDS", "cam1, cam2,,cam3,cam4"),
            ("STREAM_URL_CAM1", "rtsp://example.com/1"),
            ("STREAM_URL_CAM2", "rtsp://example.com/2"),
            ("STREAM_ENABLED_CAM2", "false"),
            ("STREAM_SUBDIR_CAM2", "yard"),
            ("STREAM_URL_CAM4", "https://example.com/4.m3u8"),
            ("STREAM_ENABLED_CAM4", "TRUE"),
        ];
        let c = Config::load(None, Path::new("/rec"), &env(&vars)).unwrap();
        let ids: Vec<&str> = c.streams.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["cam1", "cam2", "cam4"], "cam3 has no URL");
        assert!(c.streams[0].enabled && !c.streams[1].enabled && c.streams[2].enabled);
        assert_eq!(c.stream_dir(&c.streams[0]), PathBuf::from("/rec/cam1"));
        assert_eq!(c.stream_dir(&c.streams[1]), PathBuf::from("/rec/yard"));
        let enabled: Vec<&str> = c.enabled_streams().map(|s| s.id.as_str()).collect();
        assert_eq!(enabled, ["cam1", "cam4"]);
        // Ids with no URL at all leave the file's streams alone.
        let mut kept = Config {
            streams: vec![stream("file", "rtsp://example.com/f")],
            ..Config::default()
        };
        kept.apply_env(&env(&[("STREAM_IDS", "ghost")]));
        assert_eq!(kept.streams[0].id, "file");
    }

    #[test]
    fn fr17_a_single_stream_url_becomes_the_stream_default() {
        let c = Config::load(
            None,
            Path::new("x"),
            &env(&[("STREAM_URL", "rtsp://example.com/stream")]),
        )
        .unwrap();
        assert_eq!(c.streams, [stream("default", "rtsp://example.com/stream")]);
        // Not when streams are configured.
        let vars = [
            ("STREAM_URL", "rtsp://example.com/stream"),
            ("STREAM_IDS", "a"),
            ("STREAM_URL_A", "rtsp://example.com/a"),
        ];
        let c = Config::load(None, Path::new("x"), &env(&vars)).unwrap();
        assert_eq!(c.streams, [stream("a", "rtsp://example.com/a")]);
    }

    #[test]
    fn fr16_a_json_file_is_read_then_overridden_by_the_environment_and_saved_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        // No file: the defaults.
        let none = Config::load(Some(&path), Path::new("x"), &env(&[])).unwrap();
        assert!(none.streams.is_empty());
        std::fs::write(
            &path,
            r#"{"streams":[{"id":"a","url":"rtsp://example.com/a"},
                           {"id":"b","url":"rtsp://example.com/b","enabled":false,"output_subdir":"bee"}],
                "output_dir":"/from/file","segment_duration":20,"auto_start":false}"#,
        )
        .unwrap();
        let c = Config::load(
            Some(&path),
            Path::new("x"),
            &env(&[("SEGMENT_DURATION", "5")]),
        )
        .unwrap();
        assert_eq!(c.output_dir, PathBuf::from("/from/file"));
        assert_eq!(c.segment_duration, 5, "the environment wins");
        assert!(!c.auto_start);
        assert!(c.streams[0].enabled, "enabled by default");
        assert_eq!(c.streams[1].output_subdir.as_deref(), Some("bee"));
        assert_eq!(
            c.max_disk_usage_percent, 90.0,
            "absent fields are the defaults"
        );
        c.save(&path).unwrap();
        assert!(!path.with_extension("tmp").exists());
        assert_eq!(
            Config::load(Some(&path), Path::new("x"), &env(&[])).unwrap(),
            c
        );
        // A file that is not the configuration names itself.
        std::fs::write(&path, "{ not json").unwrap();
        let e = Config::load(Some(&path), Path::new("x"), &env(&[])).unwrap_err();
        assert!(e.to_string().contains("config.json"), "{e}");
        // A directory in its place is an I/O error.
        let e = Config::load(Some(dir.path()), Path::new("x"), &env(&[])).unwrap_err();
        assert!(matches!(e, RecorderError::Io(_)), "{e}");
        assert!(c.save(&dir.path().join("no/such/dir/config.json")).is_err());
    }

    #[test]
    fn unusable_settings_are_refused_with_the_reason() {
        let refused = |c: Config| c.check().unwrap_err().to_string();
        let with = |s: StreamConfig| Config {
            streams: vec![s],
            ..Config::default()
        };
        for id in ["", "a/b", "a b", "ä", &"x".repeat(33)] {
            assert!(
                refused(with(stream(id, "rtsp://example.com/"))).contains("stream id"),
                "{id}"
            );
        }
        assert!(valid_id("Cam_1-b") && valid_id(&"x".repeat(32)));
        for url in ["", "-i", "a\0b"] {
            assert!(
                refused(with(stream("a", url))).contains("is not a URL"),
                "{url:?}"
            );
        }
        for subdir in ["", ".", "..", "a/b", "a\\b"] {
            let s = StreamConfig {
                output_subdir: Some(subdir.to_owned()),
                ..stream("a", "rtsp://example.com/")
            };
            assert!(refused(with(s)).contains("output_subdir"), "{subdir:?}");
        }
        let twice = Config {
            streams: vec![stream("a", "x://1"), stream("a", "x://2")],
            ..Config::default()
        };
        assert!(refused(twice).contains("used twice"));
        let d = Config::default;
        assert!(refused(Config {
            segment_duration: 0,
            ..d()
        })
        .contains("segment_duration"));
        for p in [0.0, -1.0, 100.5, f64::NAN] {
            let c = Config {
                max_disk_usage_percent: p,
                ..d()
            };
            assert!(refused(c).contains("max_disk_usage_percent"), "{p}");
        }
        assert!(refused(Config {
            cleanup_check_interval: 0,
            ..d()
        })
        .contains("at least 1 second"));
        assert!(refused(Config {
            status_interval: 0,
            ..d()
        })
        .contains("at least 1 second"));
        assert!(refused(Config {
            rtsp_transport: "sctp".into(),
            ..d()
        })
        .contains("rtsp_transport"));
        assert!(Config {
            max_disk_usage_percent: 100.0,
            ..d()
        }
        .check()
        .is_ok());
    }
}
