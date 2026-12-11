# The middleware's tool that signs and sends a payload. MWCTL names another
# binary (`mw` once the middleware's tools are one program).
mwctl := env("MWCTL", "mwctl")
# The flake package to build and deploy: `default` (this machine's
# architecture) or `aarch64` (a Raspberry Pi or KD240, from an x86_64 machine).
package := "default"

# List the recipes.
default:
    @just --list

# Build the payload: one static executable with ffmpeg inside (result/bin/).
build:
    nix build .#{{package}}

# Format, lint and test, as CI does.
check:
    nix develop -c sh -c 'cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test'

# Sign the payload with MW_SIGNER, send it to a node and start it. TARGET is the node's serial port (/dev/ttyUSB0, a PTY) or its node id (16 hex digits, reached through MW_ZENOH_ROUTER).
deploy target: build
    #!/bin/sh
    set -eu
    exe=result/bin/video-stream-recorder
    if printf '%s' '{{target}}' | grep -Eq '^[0-9a-f]{16}$'; then
        : "${MW_ZENOH_ROUTER:?set MW_ZENOH_ROUTER (tcp/host:7447) to reach node {{target}}}"
        set -- --zenoh "$MW_ZENOH_ROUTER" --node '{{target}}'
    else
        set -- --port '{{target}}'
    fi
    exec {{mwctl}} "$@" native install "$exe" --start
