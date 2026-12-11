//! Video stream recorder: RTSP/HTTP(S) camera streams to segmented MP4,
//! as a native payload of a middleware POSIX node (`mw-posix-node`).
//!
//! * [`ffmpeg`] — the video path: one `ffmpeg` process per stream, copying
//!   packets into MP4 segments. No video byte passes through this
//!   process, the node or a WASM sandbox.
//! * [`recorder`] — the streams and their supervision (start, stop, retry
//!   with backoff).
//! * [`disk`] — storage usage and the cleanup of the oldest recordings.
//! * [`config`] — settings from a JSON file and the environment.
//! * [`app`] — the control surface: `app/recorder/...` requests in JSON
//!   and status publications.
//! * [`payload`] — the loop on the node's link, and the standalone loop.
//! * [`cli`] — the command line and the start of either.

pub mod app;
pub mod cli;
pub mod config;
pub mod disk;
pub mod error;
pub mod ffmpeg;
pub mod payload;
pub mod recorder;
pub mod time;
