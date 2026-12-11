# Video Stream Recorder: design

Version 2 is a native payload of a middleware POSIX node. This file says
how each requirement of the first design is met in that form, or why it is
not. Test names are in parentheses; `cargo test` runs them all
(`tests/real_ffmpeg.rs` needs an `ffmpeg` with libx264 on `PATH`).

## Shape

```
camera --RTSP/HTTP--> ffmpeg (one per stream, -c copy) --> segment_*.mp4
                         ^ start, stop, restart
                      recorder (this program, a child of the node)
                         ^ frames on stdin/stdout
                      mw-posix-node  <-- mwctl (install, start, stop, request)
                         |
                      Zenoh: app/recorder/status, app/recorder/streams/<id>/status
```

- The video path is native and outside the middleware: ffmpeg reads the
  camera and writes the files. Nothing is decoded, and no video byte
  enters the recorder, the node or a WASM sandbox.
- The recorder is a synchronous state machine ticked five times a second,
  with one thread reading the node's link and one per ffmpeg reading its
  stderr. No async runtime, no `unsafe`.
- The node verifies the executable against its pinned key before every
  start, restarts it when it ends, and stops it by closing the link; the
  recorder then asks every ffmpeg to finish its segment.

Modules: `ffmpeg` (the command line, the embedded executable), `recorder`
(streams and their supervision), `disk` (usage, cleanup), `config`, `app`
(keys and publications), `payload` (the loops), `cli`, `time`, `error`.

## Functional requirements

### Stream recording

- [x] FR-1 Connect to RTSP/HTTPS video streams. ffmpeg does, with the
  protocols the flake's build enables (file, tcp, udp, rtp, rtsp, http,
  https, hls). Verified with HTTP and UDP MPEG-TS test streams; RTSP and
  HTTPS against a real camera were not exercised.
  *(`a_live_http_stream_is_copied_into_mp4_segments`,
  `fr2_nfr4_a_stream_is_copied_into_named_mp4_segments`,
  `fr1_rtsp_streams_get_the_configured_transport`)*
- [x] FR-2 Segmented MP4 files, named `segment_<id>_YYYYMMDD_HHMMSS.mp4`
  (UTC), fragmented so a cut-off segment plays. *(same tests)*
- [x] FR-3 Several streams at once, one ffmpeg each.
  *(`fr3_fr12_streams_start_and_stop_one_by_one_and_all_together`)*
- [x] FR-4 Configurable segment duration (`SEGMENT_DURATION`).
- [x] FR-5 Retry with exponential backoff: the first retry at once, then
  1, 2, 4... seconds up to `RETRY_DELAY`; `MAX_RETRIES` gives up, a run of
  a minute resets the count.
  *(`fr5_the_wait_between_tries_doubles_up_to_the_cap`,
  `fr5_a_stream_that_fails_is_tried_again_and_given_up_after_max_retries`)*

### Storage management

- [x] FR-6 Disk usage is measured (statvfs) and no recording starts on a
  full disk. *(`fr6_no_recording_starts_on_a_full_disk`, disk tests)*
- [x] FR-7 The oldest recordings are deleted while a limit is exceeded,
  never the segment being written. New: `MAX_RECORDINGS_BYTES`, a budget
  for the recordings themselves, for a disk the recorder shares.
  *(`fr7_the_disk_watch_deletes_the_oldest_recordings_and_keeps_the_open_segment`)*
- [x] FR-8 Configurable threshold (`MAX_DISK_USAGE_PERCENT`).
- [x] FR-9 A directory per stream (`output_subdir`, default the id).

### Control surface (was "Web interface")

- [x] FR-10 Health: `app/recorder/health`.
  *(`fr10_fr11_health_and_streams_answer_in_json`)*
- [x] FR-11 List streams: `app/recorder/streams`.
- [x] FR-12 Start and stop per stream: `app/recorder/streams/<id>/start`
  and `stop`, and `app/recorder/start`, `stop` for all.
  *(`fr12_fr13_start_stop_and_stats_per_stream_and_for_all`)*
- [x] FR-13 Statistics: `app/recorder/streams/<id>/stats`,
  `app/recorder/metrics`, and the periodic publications
  `app/recorder/status` and `app/recorder/streams/<id>/status`.
  *(`status_is_published_at_its_interval_for_the_recorder_and_each_stream`)*
- [ ] FR-14 Web dashboard: **dropped from this repo.** A payload has no
  HTTP port to serve a page from, and the middleware has a web console
  that sees the node's publications; a recorder page there is future work
  in that repo. Until then: `mwctl request app/recorder/metrics`, or any
  Zenoh subscriber on `app/recorder/**`.

The replies are JSON because the REST API's were and the bodies are small
and read by people through `mwctl request`; the middleware's payloads use
no single codec for `app/...` keys.

### Configuration

- [x] FR-15 Environment variables, as before; under a node they are the
  ones the operator names in `MW_POSIX_NODE_NATIVE_ENV`. `PORT` is gone.
  *(`fr15_environment_variables_override_every_setting`,
  `fr3_stream_ids_name_the_streams_and_their_variables`)*
- [x] FR-16 A JSON file: `config.json` in the payload's data directory,
  which requests on `app/recorder/config/...` rewrite; `--config` for a
  standalone run.
  *(`fr16_a_json_file_is_read_then_overridden_by_the_environment_and_saved_back`,
  `configuration_is_read_and_changed_through_keys_and_saved`)*
- [x] FR-17 Legacy single stream: `STREAM_URL` alone is the stream
  `default`. *(`fr17_a_single_stream_url_becomes_the_stream_default`)*

## Non-functional requirements

- [x] NFR-1 Graceful shutdown: when the node closes the link every ffmpeg
  gets `q`, closes its segment, and is killed only after the grace (2 s,
  inside the node's own 3 s).
  *(`nfr1_an_ffmpeg_that_ignores_the_stop_is_killed_after_the_grace`,
  `as_a_payload_it_answers_publishes_and_ends_with_the_link`)*
- [x] NFR-2 No data loss on a controlled restart: segments are closed as
  above; recordings and configuration live in the data directory, which
  installs and restarts keep. *(`existing_recordings_count_from_the_start`)*
- [x] NFR-3 Infinite retry: `MAX_RETRIES=0`, the default.
  *(`nfr3_with_no_retry_limit_a_stream_is_tried_without_end`)*
- [x] NFR-4 Stream copy, no re-encoding (`-c copy`; the embedded ffmpeg
  has no encoder at all).
- [x] NFR-5 Minimal CPU: no decode, and the recorder itself wakes five
  times a second. Not measured.
- [x] NFR-6 No unsafe Rust: `unsafe_code = "forbid"`.
- [x] NFR-7 Result-based errors throughout.

## Trust and limits

- The node runs the recorder only if its pinned key signed this exact
  executable for this architecture; the recorder runs only the ffmpeg
  whose hash it was built with (or the operator's `FFMPEG`).
- The recorder runs with the node's rights and is not sandboxed. A request
  on `app/recorder/config/stream` makes it read any URL or file ffmpeg can
  open, and requests are not authenticated beyond reaching the node's
  local port: treat that port as the node's console.
- A camera's TLS certificate is not verified (ffmpeg's default).
- A reply or publication is one frame (about 900 bytes of JSON).

## Not exercised

Real cameras, RTSP, HTTPS, audio (only the first video stream is
recorded, as in version 1), a Raspberry Pi or KD240 (the aarch64 payload
was built, not run), a file system filling to its percentage threshold by
recordings (the threshold was tested with a fake probe, and met for real
only as "disk already too full to start").
