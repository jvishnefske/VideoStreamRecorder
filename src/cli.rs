//! The command line, and how a run is put together from it and the
//! environment.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::app::App;
use crate::config::Config;
use crate::disk::Statvfs;
use crate::error::RecorderError;

/// What `--help` prints.
pub const USAGE: &str = "\
video-stream-recorder: record camera streams to segmented MP4

As a payload of a middleware POSIX node (the usual way; the node starts it):
    just deploy <port or node id>

Standalone, without a node:
    video-stream-recorder --standalone [--config <file.json>]

Options:
    --standalone       Run without a node: no control keys, status on stderr
    --config <FILE>    A JSON configuration file (standalone)
    --version          Print the version
    --help             Print this

Settings come from the JSON file, then from the environment (STREAM_URL,
STREAM_IDS, STREAM_URL_<ID>, OUTPUT_DIR, SEGMENT_DURATION,
MAX_DISK_USAGE_PERCENT, MAX_RECORDINGS_BYTES, AUTO_START, ...): see README.
";

/// What the arguments ask for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invocation {
    /// Run: as a payload unless `standalone`.
    Run {
        standalone: bool,
        config: Option<PathBuf>,
    },
    Help,
    Version,
}

/// Parses the arguments after the program's name.
pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Invocation, String> {
    let mut standalone = false;
    let mut config = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => return Ok(Invocation::Help),
            "--version" | "-V" => return Ok(Invocation::Version),
            "--standalone" => standalone = true,
            "--config" | "-c" => {
                config = Some(PathBuf::from(args.next().ok_or("--config needs a file")?));
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    Ok(Invocation::Run { standalone, config })
}

/// Where a run keeps its things, from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// The configuration file read (and, as a payload, rewritten).
    pub config: Option<PathBuf>,
    /// The output directory when nothing configures one.
    pub output: PathBuf,
    /// Where an embedded ffmpeg is unpacked.
    pub bin: PathBuf,
    /// Whether configuration changes are saved to `config`.
    pub save: bool,
}

/// A payload keeps everything in the directory the node gave it
/// (`data`); a standalone run reads the file it was pointed at and works
/// in the current directory.
pub fn place(standalone: bool, config: Option<PathBuf>, data: Option<PathBuf>) -> Place {
    match (standalone, data) {
        (false, Some(data)) => Place {
            config: Some(data.join("config.json")),
            output: data.join("recordings"),
            bin: data.join("bin"),
            save: true,
        },
        (_, data) => Place {
            config,
            output: PathBuf::from("./recordings"),
            bin: data
                .unwrap_or_else(std::env::temp_dir)
                .join("video-stream-recorder-bin"),
            save: false,
        },
    }
}

/// The recorder for a run at `place`, configured from its file and `var`,
/// with the ffmpeg `explicit` names, the embedded one or the one on `PATH`.
pub fn build(
    place: &Place,
    var: &dyn Fn(&str) -> Option<String>,
    explicit_ffmpeg: Option<OsString>,
    embedded: Option<&[u8]>,
) -> Result<App<Statvfs>, RecorderError> {
    let config = Config::load(place.config.as_deref(), &place.output, var)?;
    let ffmpeg = crate::ffmpeg::locate(explicit_ffmpeg, embedded, &place.bin)?;
    eprintln!(
        "video-stream-recorder {}: {} stream(s), output {}, ffmpeg {}",
        env!("CARGO_PKG_VERSION"),
        config.enabled_streams().count(),
        config.output_dir.display(),
        ffmpeg.display()
    );
    let save = place.config.clone().filter(|_| place.save);
    App::new(config, ffmpeg, Statvfs, save)
}

/// The explanation for a run that is neither: no node, and not asked to
/// run without one.
pub fn no_node() -> String {
    format!(
        "not started by a middleware node (MW_NODE_ID is not set).\n\
         Deploy it with `just deploy <port or node id>`, or run it by itself with --standalone.\n\n{USAGE}"
    )
}

/// Whether `dir` is the data directory of a payload run by a node.
pub fn is_payload(node_id: Option<&str>, data: Option<&Path>) -> bool {
    node_id.is_some() && data.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Invocation, String> {
        parse(s.split_whitespace().map(String::from))
    }

    #[test]
    fn the_arguments_choose_the_run() {
        let run = |standalone, config: Option<&str>| Invocation::Run {
            standalone,
            config: config.map(PathBuf::from),
        };
        assert_eq!(p(""), Ok(run(false, None)));
        assert_eq!(p("--standalone"), Ok(run(true, None)));
        assert_eq!(
            p("--standalone --config c.json"),
            Ok(run(true, Some("c.json")))
        );
        assert_eq!(p("-c c.json"), Ok(run(false, Some("c.json"))));
        assert_eq!(p("--help"), Ok(Invocation::Help));
        assert_eq!(p("--standalone -h"), Ok(Invocation::Help));
        assert_eq!(p("--version"), Ok(Invocation::Version));
        assert_eq!(p("-V"), Ok(Invocation::Version));
        assert!(p("--config").unwrap_err().contains("needs a file"));
        assert!(p("serve").unwrap_err().contains("unknown argument 'serve'"));
        assert!(USAGE.contains("--standalone") && USAGE.contains("just deploy"));
        assert!(no_node().contains("MW_NODE_ID") && no_node().contains("--standalone"));
    }

    #[test]
    fn a_payload_lives_in_its_data_directory_and_a_standalone_run_in_the_current_one() {
        let data = PathBuf::from("/var/lib/node/native/data");
        let payload = place(false, None, Some(data.clone()));
        assert_eq!(payload.config, Some(data.join("config.json")));
        assert_eq!(payload.output, data.join("recordings"));
        assert_eq!(payload.bin, data.join("bin"));
        assert!(payload.save);
        let alone = place(true, Some("c.json".into()), None);
        assert_eq!(alone.config, Some(PathBuf::from("c.json")));
        assert_eq!(alone.output, PathBuf::from("./recordings"));
        assert!(alone.bin.ends_with("video-stream-recorder-bin"));
        assert!(!alone.save);
        // --standalone under a node's environment is still standalone.
        let forced = place(true, None, Some(data.clone()));
        assert_eq!(forced.config, None);
        assert_eq!(forced.bin, data.join("video-stream-recorder-bin"));
        assert!(is_payload(Some("0011223344556677"), Some(&data)));
        assert!(!is_payload(None, Some(&data)));
        assert!(!is_payload(Some("0011223344556677"), None));
    }

    #[test]
    fn a_run_is_built_from_its_file_the_environment_and_an_ffmpeg() {
        let dir = tempfile::tempdir().unwrap();
        let here = place(false, None, Some(dir.path().to_path_buf()));
        let var = |k: &str| (k == "STREAM_URL").then(|| "rtsp://example.com/stream".to_owned());
        let mut app = build(&here, &var, Some("/opt/ffmpeg".into()), None).unwrap();
        assert_eq!(app.recorder().list(), ["default"]);
        assert!(dir.path().join("recordings/default").is_dir());
        // As a payload, a change is saved where the next start reads it.
        app.handle(
            "app/recorder/config/stream",
            br#"{"id":"cam2","url":"rtsp://example.com/2","enabled":false}"#,
        )
        .unwrap();
        assert!(dir.path().join("config.json").is_file());
        let again = build(&here, &|_| None, Some("/opt/ffmpeg".into()), None).unwrap();
        assert_eq!(again.recorder().config().streams.len(), 2);
        // Standalone: the file is read and never written.
        let file = dir.path().join("mine.json");
        let out = dir.path().join("alone");
        let json = serde_json::json!({
            "streams": [{ "id": "a", "url": "rtsp://example.com/a" }],
            "output_dir": out,
        });
        std::fs::write(&file, json.to_string()).unwrap();
        let before = std::fs::read(&file).unwrap();
        let alone = Place {
            bin: dir.path().join("bin"),
            ..place(true, Some(file.clone()), None)
        };
        let mut app = build(&alone, &|_| None, None, Some(b"#!/bin/sh\n")).unwrap();
        assert_eq!(app.recorder().list(), ["a"]);
        assert!(out.join("a").is_dir());
        app.handle("app/recorder/config/remove", b"a").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), before);
        // A configuration that is not one is the error.
        std::fs::write(&file, "{").unwrap();
        assert!(build(&alone, &|_| None, None, None).is_err());
    }
}
