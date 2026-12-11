//! FR-1, FR-2, NFR-4 with the real ffmpeg (on `PATH`, or `$FFMPEG`): a
//! live HTTP stream, made by a second ffmpeg from a test pattern, is
//! recorded into MP4 segments by stream copy.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use video_stream_recorder::config::{Config, StreamConfig};
use video_stream_recorder::recorder::{Recorder, StreamState};

fn ffmpeg() -> PathBuf {
    std::env::var_os("FFMPEG").map_or_else(|| PathBuf::from("ffmpeg"), PathBuf::from)
}

/// A port nothing listens on (for a moment, at least).
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
fn a_live_http_stream_is_copied_into_mp4_segments() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("http://127.0.0.1:{}/live.ts", free_port());
    // The camera: eight seconds of a test pattern as H.264 in MPEG-TS, in
    // real time, one key frame a second, served to the one client that
    // connects.
    let mut camera = Command::new(ffmpeg())
        .args(["-hide_banner", "-loglevel", "error", "-re"])
        .args(["-f", "lavfi", "-i", "testsrc=size=320x240:rate=10"])
        .args(["-t", "8", "-c:v", "libx264", "-preset", "ultrafast"])
        .args(["-g", "10", "-pix_fmt", "yuv420p"])
        .args(["-f", "mpegts", "-listen", "1", &url])
        .stdin(Stdio::null())
        .spawn()
        .expect("ffmpeg must be on PATH (nix develop, or apt install ffmpeg)");
    let config = Config {
        output_dir: dir.path().join("rec"),
        streams: vec![StreamConfig {
            id: "cam".into(),
            url,
            enabled: true,
            output_subdir: None,
        }],
        segment_duration: 2,
        // The stream ends when the camera does: a few tries, then no more.
        max_retries: 4,
        retry_delay: 1,
        ffmpeg_analyzeduration: 1_000_000,
        ffmpeg_probesize: 1_000_000,
        ..Config::default()
    };
    let mut recorder = Recorder::new(config, ffmpeg()).unwrap();
    recorder.start_stream("cam").unwrap();
    // It records while the camera sends, then the stream ends and the
    // retries run out (nothing listens any more).
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut was_recording = false;
    loop {
        recorder.tick(true);
        let s = recorder.stats("cam").unwrap();
        was_recording |= s.state == StreamState::Recording && s.stats.files_recorded > 0;
        if s.state == StreamState::Failed {
            break;
        }
        assert!(Instant::now() < deadline, "timed out: {s:?}");
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = camera.wait();
    assert!(was_recording);
    let s = recorder.stats("cam").unwrap();
    assert!(
        s.stats.files_recorded >= 3,
        "eight seconds in two-second segments: {s:?}"
    );
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir.path().join("rec/cam")).unwrap() {
        let path = entry.unwrap().path();
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes.len() > 1000,
            "{}: {} bytes",
            path.display(),
            bytes.len()
        );
        assert_eq!(&bytes[4..8], b"ftyp", "{} is an MP4 file", path.display());
        // Stream copy: the camera's H.264, not a re-encoding.
        assert!(
            bytes.windows(4).any(|w| w == b"avc1"),
            "{} holds H.264 video",
            path.display()
        );
        names.push(path.file_name().unwrap().to_str().unwrap().to_owned());
    }
    names.sort();
    for name in &names {
        // segment_<id>_YYYYMMDD_HHMMSS.mp4
        assert_eq!(
            name.len(),
            "segment_cam_20260101_000000.mp4".len(),
            "{name}"
        );
        assert!(
            name.starts_with("segment_cam_20") && name.ends_with(".mp4"),
            "{name}"
        );
    }
    assert_eq!(
        s.stats.last_file.unwrap().file_name().unwrap().to_str(),
        names.last().map(String::as_str)
    );
}
