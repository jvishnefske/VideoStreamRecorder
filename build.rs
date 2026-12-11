//! Embeds an ffmpeg executable when `VSR_FFMPEG_EMBED` names one (the nix
//! build's static ffmpeg), so the payload is one signed file that needs no
//! ffmpeg on the node. Without it the recorder runs `$FFMPEG` or `ffmpeg`
//! from `PATH`.

fn main() {
    println!("cargo:rerun-if-env-changed=VSR_FFMPEG_EMBED");
    if let Some(path) = std::env::var_os("VSR_FFMPEG_EMBED").filter(|p| !p.is_empty()) {
        let path = std::path::PathBuf::from(path);
        assert!(
            path.is_file(),
            "VSR_FFMPEG_EMBED={} is not a file",
            path.display()
        );
        println!("cargo:rerun-if-changed={}", path.display());
        println!("cargo:rustc-env=VSR_FFMPEG_EMBED_PATH={}", path.display());
        println!("cargo:rustc-cfg=embed_ffmpeg");
    }
}
