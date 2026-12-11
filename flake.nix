{
  description = "Video stream recorder: a native payload for a middleware POSIX node";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: nixpkgs.lib.genAttrs systems f;
      pkgsFor = system: import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
      };
      rustVersion = "1.95.0";

      # ffmpeg for exactly what the recorder asks of it: read a camera
      # stream (RTSP, HTTP(S), HLS, MPEG-TS, a file) and copy its video
      # into MP4 segments. No encoder, no filter, no device; the few
      # decoders are there so that a stream's parameters can be probed.
      # Static (musl), so the payload that embeds it runs on any Linux of
      # its architecture. `static` is the package set it is built in:
      # pkgsStatic, or a cross set's pkgsStatic.
      ffmpegFor = pkgs: static: static.stdenv.mkDerivation {
        pname = "ffmpeg-recorder";
        inherit (pkgs.ffmpeg-headless) version src;
        depsBuildBuild = [ static.buildPackages.stdenv.cc ];
        nativeBuildInputs = [
          static.buildPackages.pkg-config
          static.buildPackages.perl
          pkgs.nukeReferences
        ];
        buildInputs = [ static.openssl ];
        # ffmpeg's configure is its own, not autoconf's.
        configurePlatforms = [ ];
        enableParallelBuilding = true;
        configureFlags = [
          "--enable-cross-compile"
          "--cross-prefix=${static.stdenv.cc.targetPrefix}"
          "--host-cc=${static.buildPackages.stdenv.cc}/bin/cc"
          "--pkg-config=${static.stdenv.cc.targetPrefix}pkg-config"
          "--pkg-config-flags=--static"
          "--arch=${static.stdenv.hostPlatform.parsed.cpu.name}"
          "--target-os=linux"
          "--disable-everything"
          "--disable-autodetect"
          "--disable-doc"
          "--disable-debug"
          "--disable-ffplay"
          "--disable-ffprobe"
          "--disable-shared"
          "--enable-static"
          "--extra-ldflags=-static"
          # Stream copy runs no codec loop: portable C is enough, and one
          # recipe serves both architectures.
          "--disable-asm"
          "--enable-network"
          # OpenSSL 3 is Apache-2.0: compatible with the LGPL from version 3.
          "--enable-version3"
          "--enable-openssl"
          "--enable-protocol=file,pipe,tcp,udp,rtp,http,https,tls,hls,crypto"
          "--enable-demuxer=rtsp,rtp,sdp,mpegts,mov,hls,matroska,flv,h264,hevc,mjpeg,mpjpeg,aac"
          "--enable-muxer=segment,mp4,mov"
          "--enable-parser=h264,hevc,aac,mjpeg,mpeg4video,vp8,vp9,av1"
          "--enable-bsf=h264_mp4toannexb,hevc_mp4toannexb,aac_adtstoasc,extract_extradata,h264_metadata,hevc_metadata"
          "--enable-decoder=h264,hevc,mjpeg,aac"
        ];
        # Only the program: no headers, no libraries.
        installPhase = ''
          runHook preInstall
          install -Dm755 ffmpeg $out/bin/ffmpeg
          runHook postInstall
        '';
        # The configure line and OpenSSL's configuration directory are
        # compiled in as strings: store paths that will not exist on a
        # node. (ffmpeg does not verify TLS certificates unless asked to,
        # so it reads no CA bundle from there.)
        postFixup = ''
          nuke-refs $out/bin/ffmpeg
          rm -rf $out/nix-support
        '';
        # A static program refers to nothing in the store.
        allowedReferences = [ ];
      };

      # The recorder, static, with that ffmpeg inside: one file to sign and
      # deploy.
      recorderFor = pkgs: static:
        let
          target = static.stdenv.hostPlatform.rust.rustcTarget;
          envTarget = pkgs.lib.toUpper (builtins.replaceStrings [ "-" ] [ "_" ] target);
          toolchain = pkgs.rust-bin.stable.${rustVersion}.minimal.override {
            targets = [ target ];
          };
          src = pkgs.lib.cleanSourceWith {
            src = ./.;
            filter = path: type:
              let rel = pkgs.lib.removePrefix (toString ./. + "/") (toString path);
              in builtins.any (p: rel == p || pkgs.lib.hasPrefix (p + "/") rel)
                [ "Cargo.toml" "Cargo.lock" "build.rs" "src" "tests" ];
          };
        in
        # cargo is run directly: the build scripts link for the build
        # machine with its own compiler, the recorder for the target with
        # the static (musl) one.
        pkgs.stdenv.mkDerivation {
          pname = "video-stream-recorder";
          version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
          inherit src;
          cargoDeps = pkgs.rustPlatform.importCargoLock {
            lockFile = ./Cargo.lock;
            # The middleware crates, at the revision Cargo.lock pins.
            allowBuiltinFetchGit = true;
          };
          nativeBuildInputs = [ toolchain pkgs.rustPlatform.cargoSetupHook pkgs.nukeReferences ];
          VSR_FFMPEG_EMBED = "${ffmpegFor pkgs static}/bin/ffmpeg";
          "CARGO_TARGET_${envTarget}_LINKER" =
            "${static.stdenv.cc}/bin/${static.stdenv.cc.targetPrefix}cc";
          "CARGO_TARGET_${envTarget}_RUSTFLAGS" = "-C target-feature=+crt-static";
          buildPhase = ''
            runHook preBuild
            cargo build --release --offline --target ${target}
            runHook postBuild
          '';
          # The tests run in CI and `just check`, with an ffmpeg that can
          # make a test stream; the embedded one cannot encode.
          dontCheck = true;
          installPhase = ''
            runHook preInstall
            install -Dm755 target/${target}/release/video-stream-recorder \
              $out/bin/video-stream-recorder
            runHook postInstall
          '';
          # One static file that refers to nothing in the store: the path
          # of the ffmpeg it embeds is a compile-time string, not a need.
          dontPatchELF = true;
          postFixup = ''
            nuke-refs $out/bin/video-stream-recorder
          '';
          allowedReferences = [ ];
          meta.mainProgram = "video-stream-recorder";
        };
    in
    {
      packages = forAll (system:
        let pkgs = pkgsFor system; in
        {
          default = recorderFor pkgs pkgs.pkgsStatic;
          ffmpeg = ffmpegFor pkgs pkgs.pkgsStatic;
        } // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          # For a Raspberry Pi or a KD240, built on an x86_64 machine.
          aarch64 = recorderFor pkgs pkgs.pkgsCross.aarch64-multiplatform.pkgsStatic;
        });

      devShells = forAll (system:
        let
          pkgs = pkgsFor system;
          toolchain = pkgs.rust-bin.stable.${rustVersion}.default;
        in
        {
          default = pkgs.mkShell {
            # A C compiler links the build scripts; ffmpeg (the full one,
            # with an encoder) makes the tests' camera.
            packages = [ toolchain pkgs.just pkgs.ffmpeg pkgs.socat ];
          };
        });

      checks = forAll (system:
        let pkgs = pkgsFor system; in
        {
          # The deployable payload: static, and it starts.
          payload = pkgs.runCommand "payload-starts" { } ''
            exe=${self.packages.${system}.default}/bin/video-stream-recorder
            $exe --version | tee $out
            ${pkgs.file}/bin/file -L $exe | tee -a $out | grep -Eq 'statically linked|static-pie linked'
            # Without a node it says how to run it, and exits 2.
            status=0; $exe 2>> $out || status=$?
            test $status -eq 2
            grep -q 'just deploy' $out
          '';
        });
    };
}
