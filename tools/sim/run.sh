#!/usr/bin/env bash
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
HOST_TARGET="$(rustc -vV | sed -n 's/^host: //p')"

CARGO_FLAGS=()
SIM_ARGS=()
PASS_THROUGH=0

while (($# > 0)); do
    if ((PASS_THROUGH)); then
        SIM_ARGS+=("$1")
        shift
        continue
    fi
    case "$1" in
        --cyd)
            CARGO_FLAGS+=(--features cyd)
            shift
            ;;
        --release)
            CARGO_FLAGS+=(--release)
            shift
            ;;
        --)
            PASS_THROUGH=1
            shift
            ;;
        *)
            SIM_ARGS+=("$1")
            shift
            ;;
    esac
done

# Override the repo root's .cargo/config.toml (which pins riscv32imac +
# force-frame-pointers) and isolate target artifacts in a shared host cache.
export CARGO_TARGET_DIR="${SIM_TARGET_DIR:-$HOME/.cache/esp32c6-watch-sim-target}"
export CARGO_BUILD_RUSTFLAGS=""
export RUSTFLAGS=""

exec cargo run \
    --quiet \
    --manifest-path "$DIR/Cargo.toml" \
    --target "$HOST_TARGET" \
    "${CARGO_FLAGS[@]}" \
    -- "${SIM_ARGS[@]}"
