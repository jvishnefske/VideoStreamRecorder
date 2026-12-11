//! The video path: one `ffmpeg` process per stream, copying the stream's
//! packets into segmented MP4 files without decoding them.
//!
//! The recorder never touches a video byte: ffmpeg reads the camera and
//! writes the files, natively. This module builds its command line, finds
//! the executable (an embedded one, unpacked on first use; `$FFMPEG`; or
//! `ffmpeg` on `PATH`) and nothing else.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use crate::config::{Config, StreamConfig};

/// The ffmpeg built into this executable, when it was built with one
/// (`VSR_FFMPEG_EMBED`, the nix package).
#[cfg(embed_ffmpeg)]
pub const EMBEDDED: Option<&[u8]> = Some(include_bytes!(env!("VSR_FFMPEG_EMBED_PATH")));
/// The ffmpeg built into this executable: none in this build.
#[cfg(not(embed_ffmpeg))]
pub const EMBEDDED: Option<&[u8]> = None;

/// The segment files of stream `id` are `segment_<id>_<UTC time>.mp4`.
pub fn segment_pattern(id: &str) -> String {
    format!("segment_{id}_%Y%m%d_%H%M%S.mp4")
}

/// The arguments that record `stream` into `dir`: stream copy of the first
/// video stream into fragmented MP4 segments of `segment_duration`
/// seconds, cut at key frames and named by their start time.
pub fn record_args(config: &Config, stream: &StreamConfig, dir: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    let mut put = |items: &[&str]| args.extend(items.iter().map(OsString::from));
    put(&["-hide_banner", "-loglevel", "warning", "-nostats"]);
    put(&[
        "-analyzeduration",
        &config.ffmpeg_analyzeduration.to_string(),
    ]);
    put(&["-probesize", &config.ffmpeg_probesize.to_string()]);
    if stream.url.starts_with("rtsp://") || stream.url.starts_with("rtsps://") {
        put(&["-rtsp_transport", &config.rtsp_transport]);
    }
    put(&["-i", &stream.url]);
    // The first video stream, as it is: no decoder, no encoder.
    put(&["-map", "0:v:0", "-c", "copy"]);
    put(&["-f", "segment"]);
    put(&["-segment_time", &config.segment_duration.to_string()]);
    put(&["-segment_format", "mp4"]);
    // Fragmented: a segment cut short by a power loss still plays.
    put(&[
        "-segment_format_options",
        "movflags=+frag_keyframe+empty_moov+default_base_moof",
    ]);
    put(&["-reset_timestamps", "1", "-strftime", "1"]);
    args.push(dir.join(segment_pattern(&stream.id)).into_os_string());
    args
}

/// Where the ffmpeg to run is: `explicit` (`$FFMPEG`) when given; else the
/// embedded one, unpacked into `unpack_dir` under a name that carries its
/// hash (written once, verified on every start); else `ffmpeg` on `PATH`.
pub fn locate(
    explicit: Option<OsString>,
    embedded: Option<&[u8]>,
    unpack_dir: &Path,
) -> io::Result<PathBuf> {
    if let Some(path) = explicit.filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    match embedded {
        Some(bytes) => unpack(bytes, unpack_dir),
        None => Ok(PathBuf::from("ffmpeg")),
    }
}

/// Spawns `command`, trying again for a moment while the executable is
/// "busy": a file just written may still be open for writing in a child
/// another thread forked an instant ago (ETXTBSY).
pub fn spawn(command: &mut std::process::Command) -> io::Result<std::process::Child> {
    let mut tries = 0;
    loop {
        match command.spawn() {
            Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy && tries < 50 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

/// Writes `bytes` as an executable in `dir`, unless the file there already
/// holds exactly them.
fn unpack(bytes: &[u8], dir: &Path) -> io::Result<PathBuf> {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let digest = Sha256::digest(bytes);
    let name: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let path = dir.join(format!("ffmpeg-{name}"));
    if std::fs::read(&path).is_ok_and(|have| have == bytes) {
        return Ok(path);
    }
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("ffmpeg-{name}.tmp"));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o700)
        .open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(url: &str) -> StreamConfig {
        StreamConfig {
            id: "cam1".into(),
            url: url.into(),
            enabled: true,
            output_subdir: None,
        }
    }

    fn args(config: &Config, url: &str) -> Vec<String> {
        record_args(config, &stream(url), Path::new("/rec/cam1"))
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect()
    }

    /// The value after `flag`.
    fn after<'a>(args: &'a [String], flag: &str) -> &'a str {
        let i = args.iter().position(|a| a == flag).expect(flag);
        &args[i + 1]
    }

    #[test]
    fn fr2_nfr4_a_stream_is_copied_into_named_mp4_segments() {
        let config = Config {
            segment_duration: 30,
            ffmpeg_analyzeduration: 111,
            ffmpeg_probesize: 222,
            ..Config::default()
        };
        let a = args(&config, "https://example.com/live.m3u8");
        assert_eq!(after(&a, "-i"), "https://example.com/live.m3u8");
        assert_eq!(after(&a, "-c"), "copy", "no re-encoding");
        assert_eq!(after(&a, "-map"), "0:v:0");
        assert_eq!(after(&a, "-f"), "segment");
        assert_eq!(after(&a, "-segment_time"), "30");
        assert_eq!(after(&a, "-segment_format"), "mp4");
        assert!(after(&a, "-segment_format_options").contains("frag_keyframe"));
        assert_eq!(after(&a, "-analyzeduration"), "111");
        assert_eq!(after(&a, "-probesize"), "222");
        assert_eq!(after(&a, "-strftime"), "1");
        assert_eq!(
            a.last().unwrap(),
            "/rec/cam1/segment_cam1_%Y%m%d_%H%M%S.mp4"
        );
        // Input options come before the input they describe.
        let input = a.iter().position(|x| x == "-i").unwrap();
        assert!(a.iter().position(|x| x == "-probesize").unwrap() < input);
        assert!(
            !a.contains(&"-rtsp_transport".to_owned()),
            "not an RTSP URL"
        );
    }

    #[test]
    fn fr1_rtsp_streams_get_the_configured_transport() {
        let config = Config {
            rtsp_transport: "udp".into(),
            ..Config::default()
        };
        for url in ["rtsp://example.com/stream", "rtsps://example.com/stream"] {
            let a = args(&config, url);
            assert_eq!(after(&a, "-rtsp_transport"), "udp", "{url}");
            let input = a.iter().position(|x| x == "-i").unwrap();
            assert!(a.iter().position(|x| x == "-rtsp_transport").unwrap() < input);
        }
    }

    #[test]
    fn the_ffmpeg_to_run_is_the_explicit_the_embedded_or_the_one_on_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        assert_eq!(
            locate(Some("/opt/ffmpeg".into()), Some(b"x"), &bin).unwrap(),
            PathBuf::from("/opt/ffmpeg")
        );
        assert_eq!(locate(None, None, &bin).unwrap(), PathBuf::from("ffmpeg"));
        assert_eq!(
            locate(Some(OsString::new()), None, &bin).unwrap(),
            PathBuf::from("ffmpeg"),
            "an empty FFMPEG is unset"
        );
        assert!(!bin.exists(), "nothing was unpacked");
        // The embedded one is written once, executable, under its hash.
        let embedded = b"#!/bin/sh\necho embedded\n";
        let path = locate(None, Some(embedded), &bin).unwrap();
        assert!(path.starts_with(&bin));
        assert!(path
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("ffmpeg-"));
        assert_eq!(std::fs::read(&path).unwrap(), embedded);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let child = spawn(std::process::Command::new(&path).stdout(std::process::Stdio::piped()));
        assert_eq!(
            child.unwrap().wait_with_output().unwrap().stdout,
            b"embedded\n"
        );
        assert!(spawn(&mut std::process::Command::new(bin.join("missing"))).is_err());
        // Again: the same file, untouched. Changed on disk: written again.
        let written = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(locate(None, Some(embedded), &bin).unwrap(), path);
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            written
        );
        std::fs::write(&path, b"tampered").unwrap();
        assert_eq!(locate(None, Some(embedded), &bin).unwrap(), path);
        assert_eq!(std::fs::read(&path).unwrap(), embedded);
        // Another ffmpeg gets another name.
        assert_ne!(locate(None, Some(b"other"), &bin).unwrap(), path);
        // A directory that cannot be made is an error.
        let blocked = dir.path().join("file");
        std::fs::write(&blocked, b"").unwrap();
        assert!(locate(None, Some(embedded), &blocked.join("bin")).is_err());
        // This build's own constant is consistent with how it was built.
        assert_eq!(EMBEDDED.is_some(), cfg!(embed_ffmpeg));
    }
}
