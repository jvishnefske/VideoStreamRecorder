//! `video-stream-recorder`: see the library's docs and `--help`.

use std::process::ExitCode;

use video_stream_recorder::cli::{self, Invocation};
use video_stream_recorder::{ffmpeg, payload};

fn main() -> ExitCode {
    let (standalone, config) = match cli::parse(std::env::args().skip(1)) {
        Ok(Invocation::Help) => {
            print!("{}", cli::USAGE);
            return ExitCode::SUCCESS;
        }
        Ok(Invocation::Version) => {
            println!("video-stream-recorder {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(Invocation::Run { standalone, config }) => (standalone, config),
        Err(e) => {
            eprintln!("{e}\n\n{}", cli::USAGE);
            return ExitCode::from(2);
        }
    };
    let node = mw_native_payload::node_id();
    let data = mw_native_payload::data_dir();
    if !standalone && !cli::is_payload(node.as_deref(), data.as_deref()) {
        eprintln!("{}", cli::no_node());
        return ExitCode::from(2);
    }
    let place = cli::place(standalone, config, data);
    let var = |k: &str| std::env::var(k).ok();
    let mut app = match cli::build(&place, &var, std::env::var_os("FFMPEG"), ffmpeg::EMBEDDED) {
        Ok(app) => app,
        Err(e) => {
            eprintln!("video-stream-recorder: {e}");
            return ExitCode::FAILURE;
        }
    };
    if standalone {
        // Until the process is signalled: ffmpeg, in the same process
        // group, closes its segments on SIGINT and SIGTERM by itself.
        payload::standalone(&mut app, || true);
    } else {
        let (outbound, inbound) = mw_native_payload::stdio();
        payload::run(inbound, &outbound, &mut app);
    }
    ExitCode::SUCCESS
}
