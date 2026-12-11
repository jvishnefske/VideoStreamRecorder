# Video Stream Recorder

Records camera streams (RTSP, HTTP(S), HLS, MPEG-TS) to segmented MP4 files
and keeps the disk from filling up. It runs as a **native payload** of a
[middleware](https://github.com/jvishnefske/middleware) POSIX node
(`mw-posix-node`): one signed, static executable that `mwctl` uploads and
the node verifies, runs and restarts.

The video never passes through WASM, the node or this program's own memory:
one `ffmpeg` process per stream copies packets from the camera into the
segment files, without decoding. The middleware carries only the control
surface: requests on `app/recorder/...` and status publications.

## Quick start

```sh
just build                      # result/bin/video-stream-recorder: static, ffmpeg inside
just deploy /dev/ttyACM0        # sign, upload, start: over the node's local serial port
just deploy 0123456789abcdef    # or by node id, through MW_ZENOH_ROUTER
```

`just` alone lists the recipes; `just check` formats, lints and tests as CI
does. Building needs [nix](https://nixos.org/download) with flakes.

### What a deploy needs

1. **`mwctl`**, the middleware's tool, built with Zenoh support, from the
   middleware revision this repo pins (see [The middleware
   revision](#the-middleware-revision)):

   ```sh
   cargo install --locked --git https://github.com/jvishnefske/middleware \
       --rev <the rev in Cargo.toml> mwctl --features zenoh
   ```

   `MWCTL=/path/to/mwctl just deploy ...` uses another binary (`MWCTL=mw`
   once the middleware's tools are one program).
2. **A signer**: `MW_SIGNER` names the key that signs the release
   (`pkcs11:<LABEL>` or a key file; `mwctl key new <file>` makes one,
   `mwctl signer` prints the one in effect).
3. **A node that takes native payloads and is claimed with that key.**
   Native code is not sandboxed, so an unclaimed node refuses it:

   ```sh
   # on the node (its service environment)
   MW_POSIX_NODE_NATIVE=1
   MW_POSIX_NODE_NATIVE_ENV=STREAM_URL,SEGMENT_DURATION,MAX_DISK_USAGE_PERCENT
   STREAM_URL=rtsp://camera.example.com/stream1

   # once, from the bench, over the node's local port
   mwctl --port /dev/ttyACM0 trust claim
   ```

4. For a node id instead of a port: `MW_ZENOH_ROUTER=tcp/router.example.com:7447`
   (and mwctl's TLS settings, if the router wants them).

For a Raspberry Pi or a KD240 from an x86_64 machine: `just package=aarch64 deploy <target>`.
`mwctl` refuses to send an executable built for another architecture.

### Trying it without a node or a camera

The middleware README, "Linux payload host", describes a node on any Linux
machine: a PTY pair from `socat` as its local port, a `zenohd`, a writable
`MW_POSIX_NODE_STATE`. Add `MW_POSIX_NODE_NATIVE=1`, claim it, and
`just deploy <the other PTY>`. A test camera:

```sh
ffmpeg -re -f lavfi -i testsrc=size=320x240:rate=10 -c:v libx264 -g 10 \
    -f mpegts 'udp://127.0.0.1:15004?pkt_size=1316'      # STREAM_URL=udp://127.0.0.1:15004
```

## Keys

Requests, answered in JSON (the start/stop/config ones in a line of text).
They replace the REST API of version 1. A payload's served keys are reached
over the node's local port (`mwctl --port <port> request <key> [body]`);
its publications reach the cluster.

| Key | Was | Answer |
|-----|-----|--------|
| `app/recorder/health` | `GET /health` | status, uptime, whether it records, storage |
| `app/recorder/streams` | `GET /streams` | the stream ids |
| `app/recorder/streams/<id>/start`, `.../stop` | `POST /streams/{id}/start`, `stop` | starts, stops one stream |
| `app/recorder/start`, `app/recorder/stop` | `POST /start`, `/stop` | every stream |
| `app/recorder/streams/<id>/stats` | `GET /streams/{id}/stats` | state, retries, last error, files, bytes, last file |
| `app/recorder/streams/<id>/status` | `GET /streams/{id}/status` | state only |
| `app/recorder/metrics` (also `streams/metrics`) | `GET /metrics` | per-stream counts, storage, files deleted |
| `app/recorder/config` | | the configuration in effect |
| `app/recorder/config/stream` | | body: a stream as JSON (`{"id","url","enabled","output_subdir"}`); adds or replaces it |
| `app/recorder/config/remove` | | body: a stream id; removes it (its files stay) |

Errors are the middleware's: `NotFound` (no such stream or key),
`Unavailable` (already recording, not recording), `InvalidRequest` (a bad
body); the reason is on the node's `sys/log`. A reply is one frame, about
900 bytes: on a recorder with many streams ask the per-stream keys.

Published every `STATUS_INTERVAL` seconds: `app/recorder/status` (a
summary) and `app/recorder/streams/<id>/status` (the stream's stats).

## Configuration

As a payload the recorder keeps everything in the directory the node gives
it (`<MW_POSIX_NODE_STATE>/native/data/`): `config.json`, `recordings/` and
the unpacked `bin/ffmpeg-<hash>`. Settings are read in this order, later
ones winning:

1. the defaults;
2. `config.json` (as in [examples/config.json](examples/config.json));
   requests on `app/recorder/config/...` rewrite it;
3. the environment: the node's variables named in
   `MW_POSIX_NODE_NATIVE_ENV`.

| Variable | Default | |
|----------|---------|---|
| `STREAM_URL` | | one stream, with the id `default` |
| `STREAM_IDS` | | comma-separated ids, each with `STREAM_URL_<ID>` (and `STREAM_ENABLED_<ID>`, `STREAM_SUBDIR_<ID>`) |
| `OUTPUT_DIR` | `recordings` in the data directory | where the stream directories go |
| `SEGMENT_DURATION` | `10` | seconds per file |
| `MAX_DISK_USAGE_PERCENT` | `90` | above it the oldest recordings are deleted and no recording starts |
| `MAX_RECORDINGS_BYTES` | `0` (no limit) | a budget for the recordings themselves |
| `CLEANUP_CHECK_INTERVAL` | `60` | seconds between disk checks |
| `AUTO_START` | `true` | record when the payload starts |
| `MAX_RETRIES` | `0` (without end) | give a stream up after this many failures |
| `RETRY_DELAY` | `5` | the longest wait between tries, seconds (the wait doubles up to it) |
| `STATUS_INTERVAL` | `5` | seconds between status publications |
| `RTSP_TRANSPORT` | `tcp` | or `udp` |
| `FFMPEG_ANALYZEDURATION`, `FFMPEG_PROBESIZE` | `10000000` | ffmpeg's probing limits |
| `FFMPEG` | | run this ffmpeg instead of the embedded one |

Files are `<output>/<stream>/segment_<stream>_YYYYMMDD_HHMMSS.mp4` (UTC),
fragmented MP4, so a segment cut short by a power loss still plays.

### Standalone

`video-stream-recorder --standalone [--config file.json]` records the
configured streams without a node: no keys, the status summary on stderr,
the same environment variables. Outside nix it needs `ffmpeg` on `PATH`
(`cargo build` embeds none).

## ffmpeg

The payload must run on a node that has no ffmpeg and no libraries for it.
Two ways were considered:

- **Linking libav into the recorder** (version 1 did, through
  `ffmpeg-next`): one process, but the build needs the ffmpeg development
  libraries and a C toolchain for every target, the Rust bindings break
  with ffmpeg releases, and a crash or hang in a demuxer takes the
  recorder with it.
- **Running the `ffmpeg` program**, one per stream (chosen): a stream that
  hangs or crashes is one child to kill and start again, the command line
  is stable across ffmpeg versions, and the Rust build needs no C at all.
  The cost is a process per stream and statistics taken from the files
  instead of from packet counts.

The flake builds a static (musl) ffmpeg with only what stream copy needs
(the network and file protocols, the RTSP/MPEG-TS/HLS/MP4 demuxers, the
MP4 and segment muxers, no encoder, no filter, no device) and the recorder
embeds it: 13 MB in all. At start the recorder unpacks it into its data
directory under a name that carries its hash, and checks that hash on
every start. TLS is OpenSSL 3, static; as ffmpeg does by default, it does
not verify a camera's certificate.

Built here: `x86_64-linux` (`just build`) and `aarch64-linux` cross
compiled from x86_64 (`just package=aarch64 build`). The aarch64 payload
was built and its ELF header checked, not run.

## The middleware revision

`Cargo.toml` pins two crates of
[jvishnefske/middleware](https://github.com/jvishnefske/middleware) by git
revision: `mw-native-payload` (the payload's end of the node's link) and
`middleware` (the request types and the frame codec). The node and `mwctl`
must be from a revision that has native payloads (middleware design.md,
"Native payloads (Linux)").

## Removed in version 2

- The HTTP server and REST API (axum): the keys above replace them.
- The web dashboard (`frontend/`, tailwind, npm): a status page belongs to
  the middleware's web console, which sees the publications. See design.md,
  FR-14.
- `Dockerfile`, `docker-compose.yml`: the node is the deployment.
- `Makefile`, `shell.nix`, `INSTALL.md`: the justfile, the flake and this
  README.
- `PORT`: there is no port.

## License

MIT
