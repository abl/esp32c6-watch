#!/usr/bin/env bash
# Bootstrap and audit a git worktree for esp32c6-watch development.
#
# Solves two worktree friction points:
#   1. `.cargo/config.toml` is gitignored (holds credentials and target config),
#      so fresh worktrees otherwise target the host and fail with esp-sync errors.
#   2. Cold `target/` directories recompile esp-hal, esp-radio, slint, and mbedTLS
#      unless CARGO_TARGET_DIR (and optionally sccache) are shared across worktrees.
#
# Usage:
#   tools/worktree-setup.sh             # bootstrap .cargo/config.toml + check tools
#   tools/worktree-setup.sh --symlink   # symlink .cargo/config.toml from main checkout
#   tools/worktree-setup.sh --check     # non-mutating audit (exit 0 ready, 1 missing config)
#   tools/worktree-setup.sh -h|--help   # show this help
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

CHECK_ONLY=0
USE_SYMLINK=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --check) CHECK_ONLY=1; shift ;;
    --symlink) USE_SYMLINK=1; shift ;;
    -h|--help) sed -n '2,14p' "$0"; exit 0 ;;
    *) echo "worktree-setup: unknown arg '$1' (see --help)" >&2; exit 2 ;;
  esac
done

ok()   { printf '  [OK]      %s\n' "$*"; }
warn() { printf '  [MISSING] %s\n' "$*"; }
opt()  { printf '  [OPT]     %s\n' "$*"; }
info() { printf '            %s\n' "$*"; }

OS="$(uname -s)"
MAIN_WORKTREE="$(git worktree list --porcelain 2>/dev/null \
  | awk '/^worktree / { sub(/^worktree /, ""); print; exit }')"

echo "== .cargo/config.toml"
CONFIG="$ROOT/.cargo/config.toml"
EXAMPLE="$ROOT/.cargo/config.example.toml"
CONFIG_MISSING=0

if [[ -L "$CONFIG" && ! -e "$CONFIG" ]]; then
  warn ".cargo/config.toml is a broken symlink"
  CONFIG_MISSING=1
elif [[ -f "$CONFIG" ]]; then
  if [[ -L "$CONFIG" ]]; then
    ok ".cargo/config.toml present (symlink -> $(readlink "$CONFIG"))"
  else
    ok ".cargo/config.toml present"
  fi
else
  MAIN_CONFIG=""
  if [[ -n "$MAIN_WORKTREE" && "$MAIN_WORKTREE" != "$ROOT" && -f "$MAIN_WORKTREE/.cargo/config.toml" ]]; then
    MAIN_CONFIG="$MAIN_WORKTREE/.cargo/config.toml"
  fi

  if [[ $CHECK_ONLY -eq 1 ]]; then
    CONFIG_MISSING=1
    warn ".cargo/config.toml missing"
    if [[ -n "$MAIN_CONFIG" ]]; then
      info "Run 'tools/worktree-setup.sh' to copy from $MAIN_CONFIG"
      info "(or pass --symlink to link it instead)."
    elif [[ -f "$EXAMPLE" ]]; then
      info "Run 'tools/worktree-setup.sh' to copy from .cargo/config.example.toml, then fill in credentials."
    else
      info "Create .cargo/config.toml manually (neither main checkout config nor example found)."
    fi
  else
    mkdir -p "$ROOT/.cargo"
    if [[ -n "$MAIN_CONFIG" ]]; then
      if [[ $USE_SYMLINK -eq 1 ]]; then
        ln -s "$MAIN_CONFIG" "$CONFIG"
        ok "symlinked .cargo/config.toml -> $MAIN_CONFIG"
      else
        cp "$MAIN_CONFIG" "$CONFIG"
        chmod 600 "$CONFIG" 2>/dev/null || true
        ok "copied .cargo/config.toml from $MAIN_CONFIG"
      fi
    elif [[ -f "$EXAMPLE" ]]; then
      cp "$EXAMPLE" "$CONFIG"
      ok "copied .cargo/config.example.toml -> .cargo/config.toml"
      info "NOTE: edit .cargo/config.toml to fill in WIFI_SSID, WIFI_PASS, and any other [env] credentials."
      info "      (Never commit .cargo/config.toml — it is gitignored.)"
    else
      echo "worktree-setup: neither main worktree .cargo/config.toml nor .cargo/config.example.toml exists" >&2
      exit 1
    fi
  fi
fi

echo ""
echo "== Build & flash tools"
MISSING_BREW=()
MISSING_APT=()
MISSING_CARGO=()
LLVM_BIN=""

if [[ "$OS" == "Darwin" ]]; then
  if [[ -x "/opt/homebrew/opt/llvm@22/bin/clang" ]]; then
    LLVM_BIN="/opt/homebrew/opt/llvm@22/bin"
  elif [[ -x "/usr/local/opt/llvm@22/bin/clang" ]]; then
    LLVM_BIN="/usr/local/opt/llvm@22/bin"
  elif command -v brew >/dev/null 2>&1; then
    _p="$(brew --prefix llvm@22 2>/dev/null || true)"
    [[ -n "$_p" && -x "$_p/bin/clang" ]] && LLVM_BIN="$_p/bin"
  fi
  if [[ -n "$LLVM_BIN" ]]; then
    ok "llvm@22 ($LLVM_BIN)"
  else
    warn "llvm@22 (needed on macOS to compile mbedTLS for RISC-V under default 'https' feature)"
    MISSING_BREW+=(llvm@22)
  fi
else
  if command -v clang >/dev/null 2>&1; then
    ok "clang ($(command -v clang))"
  else
    warn "clang (needed for default 'https' feature / mbedTLS)"
    MISSING_APT+=(clang libclang-dev)
  fi
fi

if command -v cmake >/dev/null 2>&1; then
  ok "cmake ($(command -v cmake))"
else
  warn "cmake (needed for default 'https' feature / mbedTLS)"
  MISSING_BREW+=(cmake)
  MISSING_APT+=(cmake)
fi

if command -v ninja >/dev/null 2>&1; then
  ok "ninja ($(command -v ninja))"
else
  warn "ninja (needed for default 'https' feature / mbedTLS)"
  MISSING_BREW+=(ninja)
  MISSING_APT+=(ninja-build)
fi

if command -v espflash >/dev/null 2>&1; then
  ok "espflash ($(command -v espflash))"
else
  warn "espflash (needed for flashing and OTA image packaging)"
  MISSING_CARGO+=(espflash)
fi

if command -v gawk >/dev/null 2>&1; then
  ok "gawk ($(command -v gawk))"
elif command -v awk >/dev/null 2>&1 && awk 'BEGIN { exit !(strtonum("0x10") == 16) }' 2>/dev/null; then
  ok "awk with strtonum ($(command -v awk))"
else
  warn "gawk (needed for tools/preflight.sh ELF budget checks)"
  MISSING_BREW+=(gawk)
  MISSING_APT+=(gawk)
fi

HAS_SCCACHE=0
if command -v sccache >/dev/null 2>&1; then
  HAS_SCCACHE=1
  ok "sccache ($(command -v sccache))"
else
  opt "sccache not installed (recommended: caches Rust + mbedTLS C objects across rebuilds)"
  MISSING_BREW+=(sccache)
  MISSING_CARGO+=(sccache)
fi

if [[ "$OS" == "Darwin" && ${#MISSING_BREW[@]} -gt 0 ]]; then
  echo ""
  if [[ ${#MISSING_BREW[@]} -eq 1 && "${MISSING_BREW[0]}" == "sccache" ]]; then
    echo "  Install optional Homebrew tool:"
  else
    echo "  Install missing Homebrew tools:"
  fi
  printf '    brew install %s\n' "${MISSING_BREW[*]}"
elif [[ "$OS" != "Darwin" && ${#MISSING_APT[@]} -gt 0 ]]; then
  echo ""
  echo "  Install missing system tools (Debian/Ubuntu):"
  printf '    sudo apt-get install %s\n' "${MISSING_APT[*]}"
fi

if [[ ${#MISSING_CARGO[@]} -gt 0 ]]; then
  # On macOS, sccache is already suggested via Homebrew above; avoid duplicate install hint.
  CARGO_INSTALL=()
  for t in "${MISSING_CARGO[@]}"; do
    if [[ "$OS" == "Darwin" && "$t" == "sccache" ]]; then
      continue
    fi
    CARGO_INSTALL+=("$t")
  done
  if [[ ${#CARGO_INSTALL[@]} -gt 0 ]]; then
    echo ""
    echo "  Install missing Cargo tools:"
    printf '    cargo install %s\n' "${CARGO_INSTALL[*]}"
  fi
fi

echo ""
echo "== Shared build cache & shell environment"
DEFAULT_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/esp32c6-watch-target}"
info "Add to your shell (or use tools/dev.sh, which sets these automatically):"
echo ""
printf '  export CARGO_TARGET_DIR="%s"\n' "$DEFAULT_TARGET_DIR"
if [[ -n "$LLVM_BIN" ]]; then
  printf '  export PATH="%s:$PATH"\n' "$LLVM_BIN"
fi
if [[ $HAS_SCCACHE -eq 1 ]]; then
  echo '  export RUSTC_WRAPPER=sccache'
  echo '  export CMAKE_C_COMPILER_LAUNCHER=sccache'
else
  echo '  # After installing sccache:'
  echo '  # export RUSTC_WRAPPER=sccache'
  echo '  # export CMAKE_C_COMPILER_LAUNCHER=sccache'
fi

if [[ $CHECK_ONLY -eq 1 && $CONFIG_MISSING -eq 1 ]]; then
  exit 1
fi
