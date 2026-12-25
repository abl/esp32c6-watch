#!/usr/bin/env bash
# Fast inner-loop development wrapper for esp32c6-watch.
#
# Automatically configures:
#   - Homebrew llvm@22/bin on PATH (macOS)
#   - Shared CARGO_TARGET_DIR (default: ~/.cache/esp32c6-watch-target)
#   - sccache (RUSTC_WRAPPER + CMAKE_C_COMPILER_LAUNCHER) if installed and unset
#   - .cargo/config.toml auto-bootstrap via tools/worktree-setup.sh if missing
#
# Usage:
#   tools/dev.sh [subcommand] [flags] [-- <extra cargo args>]
#
# Subcommands:
#   check             cargo check --bin esp32c6-watch (default)
#   build             cargo build --profile dev-flash --bin esp32c6-watch
#   release           cargo build --release --bin esp32c6-watch
#   flash | run       cargo run --profile dev-flash --bin esp32c6-watch
#
# Flags:
#   --no-https        Use --no-default-features --features board-waveshare-c6,tts
#                     (skips mbedTLS C build when iterating on UI/games/mesh/BLE)
#   --debug-console   Enable the `debug-console` feature
#   --features <list> Comma-separated extra Cargo features to enable
#   --target-dir <d>  Override CARGO_TARGET_DIR
#   --dry-run         Print the resolved environment and cargo command without running
#   -h | --help       Show this help
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

SUBCMD=""
NO_HTTPS=0
DEBUG_CONSOLE=0
EXTRA_FEATURES=()
TARGET_DIR_OVERRIDE=""
DRY_RUN=0
EXTRA_CARGO_ARGS=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    check|build|release|flash|run)
      if [[ -n "$SUBCMD" ]]; then
        echo "dev.sh: multiple subcommands specified ('$SUBCMD' and '$1')" >&2
        exit 2
      fi
      SUBCMD="$1"
      shift
      ;;
    --no-https)
      NO_HTTPS=1
      shift
      ;;
    --debug-console)
      DEBUG_CONSOLE=1
      shift
      ;;
    --features)
      if [[ $# -lt 2 ]]; then
        echo "dev.sh: --features requires an argument" >&2
        exit 2
      fi
      EXTRA_FEATURES+=("$2")
      shift 2
      ;;
    --features=*)
      EXTRA_FEATURES+=("${1#--features=}")
      shift
      ;;
    --target-dir)
      if [[ $# -lt 2 ]]; then
        echo "dev.sh: --target-dir requires an argument" >&2
        exit 2
      fi
      TARGET_DIR_OVERRIDE="$2"
      shift 2
      ;;
    --target-dir=*)
      TARGET_DIR_OVERRIDE="${1#--target-dir=}"
      shift
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    -h|--help)
      sed -n '2,26p' "$0"
      exit 0
      ;;
    --)
      shift
      EXTRA_CARGO_ARGS=("$@")
      break
      ;;
    *)
      echo "dev.sh: unknown arg '$1' (see --help; use '--' to pass extra cargo args)" >&2
      exit 2
      ;;
  esac
done

SUBCMD="${SUBCMD:-check}"

# 1. Prepend Homebrew llvm@22/bin on macOS if present.
LLVM_BIN=""
if [[ "$(uname -s)" == "Darwin" ]]; then
  if [[ -d "/opt/homebrew/opt/llvm@22/bin" ]]; then
    LLVM_BIN="/opt/homebrew/opt/llvm@22/bin"
  elif [[ -d "/usr/local/opt/llvm@22/bin" ]]; then
    LLVM_BIN="/usr/local/opt/llvm@22/bin"
  elif command -v brew >/dev/null 2>&1; then
    _p="$(brew --prefix llvm@22 2>/dev/null || true)"
    [[ -n "$_p" && -d "$_p/bin" ]] && LLVM_BIN="$_p/bin"
  fi
  if [[ -n "$LLVM_BIN" ]]; then
    case "$PATH:" in
      "$LLVM_BIN:"*) ;;
      *) export PATH="$LLVM_BIN:$PATH" ;;
    esac
  fi
fi

# 2. Shared CARGO_TARGET_DIR across worktrees.
if [[ -n "$TARGET_DIR_OVERRIDE" ]]; then
  export CARGO_TARGET_DIR="$TARGET_DIR_OVERRIDE"
else
  export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/esp32c6-watch-target}"
fi

# 3. Auto-enable sccache when installed and not already configured.
if command -v sccache >/dev/null 2>&1; then
  if [[ -z "${RUSTC_WRAPPER+x}" ]]; then
    export RUSTC_WRAPPER="sccache"
  fi
  if [[ -z "${CMAKE_C_COMPILER_LAUNCHER+x}" ]]; then
    export CMAKE_C_COMPILER_LAUNCHER="sccache"
  fi
fi

# 4. Auto-bootstrap .cargo/config.toml if missing.
BOOTSTRAP_NOTE=""
if [[ ! -f "$ROOT/.cargo/config.toml" ]]; then
  if [[ $DRY_RUN -eq 1 ]]; then
    BOOTSTRAP_NOTE="would run tools/worktree-setup.sh (.cargo/config.toml missing)"
  else
    echo "dev.sh: .cargo/config.toml missing — bootstrapping via tools/worktree-setup.sh ..."
    "$ROOT/tools/worktree-setup.sh"
    if [[ ! -f "$ROOT/.cargo/config.toml" ]]; then
      echo "dev.sh: failed to bootstrap .cargo/config.toml" >&2
      exit 2
    fi
  fi
fi

# 5. Assemble cargo command.
CMD=(cargo)
case "$SUBCMD" in
  check)
    CMD+=(check --bin esp32c6-watch)
    ;;
  build)
    CMD+=(build --profile dev-flash --bin esp32c6-watch)
    ;;
  release)
    CMD+=(build --release --bin esp32c6-watch)
    ;;
  flash|run)
    CMD+=(run --profile dev-flash --bin esp32c6-watch)
    ;;
esac

FEAT_LIST=()
if [[ $NO_HTTPS -eq 1 ]]; then
  FEAT_LIST+=(board-waveshare-c6 tts)
fi
if [[ $DEBUG_CONSOLE -eq 1 ]]; then
  FEAT_LIST+=(debug-console)
fi
for f in ${EXTRA_FEATURES[@]+"${EXTRA_FEATURES[@]}"}; do
  IFS=',' read -r -a _parts <<<"$f"
  for _part in ${_parts[@]+"${_parts[@]}"}; do
    [[ -n "$_part" ]] && FEAT_LIST+=("$_part")
  done
done

DEDUP_FEATS=()
for f in ${FEAT_LIST[@]+"${FEAT_LIST[@]}"}; do
  seen=0
  for existing in ${DEDUP_FEATS[@]+"${DEDUP_FEATS[@]}"}; do
    if [[ "$existing" == "$f" ]]; then
      seen=1
      break
    fi
  done
  [[ $seen -eq 0 ]] && DEDUP_FEATS+=("$f")
done

if [[ $NO_HTTPS -eq 1 ]]; then
  CMD+=(--no-default-features)
fi
if [[ ${#DEDUP_FEATS[@]} -gt 0 ]]; then
  _joined=""
  for f in "${DEDUP_FEATS[@]}"; do
    _joined="${_joined:+${_joined},}${f}"
  done
  CMD+=(--features "$_joined")
fi

if [[ ${#EXTRA_CARGO_ARGS[@]} -gt 0 ]]; then
  CMD+=("${EXTRA_CARGO_ARGS[@]}")
fi

if [[ $DRY_RUN -eq 1 ]]; then
  [[ -n "$BOOTSTRAP_NOTE" ]] && echo "# $BOOTSTRAP_NOTE"
  [[ -n "$LLVM_BIN" ]] && echo "PATH=$LLVM_BIN:\$PATH"
  echo "CARGO_TARGET_DIR=$CARGO_TARGET_DIR"
  [[ -n "${RUSTC_WRAPPER:-}" ]] && echo "RUSTC_WRAPPER=$RUSTC_WRAPPER"
  [[ -n "${CMAKE_C_COMPILER_LAUNCHER:-}" ]] && echo "CMAKE_C_COMPILER_LAUNCHER=$CMAKE_C_COMPILER_LAUNCHER"
  printf '%s' "${CMD[0]}"
  for arg in "${CMD[@]:1}"; do
    if [[ "$arg" =~ ^[A-Za-z0-9_./,=:+@-]+$ ]]; then
      printf ' %s' "$arg"
    else
      printf ' %q' "$arg"
    fi
  done
  printf '\n'
  exit 0
fi

exec "${CMD[@]}"
