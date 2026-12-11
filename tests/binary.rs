//! The executable itself: its command line, and a run as a payload on a
//! link the test holds (stdin and stdout, as the node sets them up).

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

use middleware::serial::frame::{
    decode_wire, encode, Frame, Split, Splitter, MAX_RAW_FRAME, MAX_WIRE_FRAME,
};
use middleware::Key;

const EXE: &str = env!("CARGO_BIN_EXE_video-stream-recorder");

/// The recorder with none of the caller's settings.
fn recorder() -> Command {
    let mut c = Command::new(EXE);
    c.env_clear();
    // A coverage run collects the child's counts too.
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        c.env("LLVM_PROFILE_FILE", profile);
    }
    c
}

#[test]
fn the_command_line_explains_itself() {
    let out = recorder().arg("--version").output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!("video-stream-recorder {}\n", env!("CARGO_PKG_VERSION"))
    );
    let out = recorder().arg("--help").output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .contains("just deploy"));
    // Without a node, and not asked to run without one: usage, exit 2.
    let out = recorder().output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        out.stdout.is_empty(),
        "stdout is the link: nothing else goes there"
    );
    assert!(String::from_utf8(out.stderr)
        .unwrap()
        .contains("MW_NODE_ID"));
    let out = recorder().arg("--serve").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8(out.stderr)
        .unwrap()
        .contains("unknown argument"));
}

#[test]
fn a_configuration_that_is_wrong_ends_the_run_with_the_reason() {
    let dir = tempfile::tempdir().unwrap();
    let out = recorder()
        .arg("--standalone")
        .current_dir(dir.path())
        .env("FFMPEG", "ffmpeg")
        .env("SEGMENT_DURATION", "0")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(said.contains("segment_duration"), "{said}");
}

#[test]
fn run_by_a_node_it_serves_the_link_and_ends_when_the_link_closes() {
    let dir = tempfile::tempdir().unwrap();
    // An ffmpeg that writes one segment and waits to be told to finish.
    let ffmpeg = dir.path().join("ffmpeg");
    std::fs::write(
        &ffmpeg,
        "#!/bin/sh\nfor last; do :; done\necho data > \"$(dirname \"$last\")/segment_cam_1.mp4\"\nread -r _\n",
    )
    .unwrap();
    std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let mut child = recorder()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("MW_NODE_ID", "00000000000000a1")
        .env("MW_PAYLOAD_DATA", &data)
        .env("FFMPEG", &ffmpeg)
        .env("STREAM_IDS", "cam")
        .env("STREAM_URL_CAM", "rtsp://example.com/cam")
        .env("STATUS_INTERVAL", "1")
        // The test machine's disk may be fuller than the default allows.
        .env("MAX_DISK_USAGE_PERCENT", "100")
        .current_dir(&data)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut link = child.stdin.take().unwrap();
    let (mut scratch, mut wire) = ([0u8; MAX_RAW_FRAME], [0u8; MAX_WIRE_FRAME]);
    let request = Frame::Request {
        id: 7,
        key: Key::from_static("app/recorder/streams/cam/status"),
        payload: b"",
    };
    let n = encode(&request, &mut scratch, &mut wire).unwrap();
    // Asked once it records (auto_start): give it a moment to start.
    std::thread::sleep(std::time::Duration::from_millis(700));
    link.write_all(&wire[..n]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(700));
    // The node closes the link: the payload ends its recordings and exits.
    drop(link);
    let mut sent = Vec::new();
    child.stdout.take().unwrap().read_to_end(&mut sent).unwrap();
    assert!(child.wait().unwrap().success());
    let mut splitter: Box<Splitter<MAX_WIRE_FRAME>> = Box::new(Splitter::new());
    let (mut answer, mut published) = (None, Vec::new());
    for &b in &sent {
        if matches!(splitter.push(b), Split::Frame(_)) {
            match decode_wire(splitter.frame()).unwrap() {
                Frame::Response { id: 7, result } => {
                    answer = Some(String::from_utf8(result.unwrap().to_vec()).unwrap());
                }
                Frame::Publish { key, .. } => published.push(key.as_str().to_owned()),
                _ => panic!("an unexpected frame"),
            }
        }
    }
    assert_eq!(
        answer.as_deref(),
        Some(r#"{"is_recording":true,"state":"recording","stream_id":"cam"}"#)
    );
    assert!(published.contains(&"app/recorder/status".to_owned()));
    assert!(published.contains(&"app/recorder/streams/cam/status".to_owned()));
    assert!(data.join("recordings/cam/segment_cam_1.mp4").is_file());
}
