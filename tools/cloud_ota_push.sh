#!/usr/bin/env bash
# Build, Ed25519-sign, and publish an ESP32-C6 watch OTA image to Cloudflare R2
# (`watch-ota` bucket served over verified HTTPS by `cloud/wifi-list`).
#
# Usage:
#   tools/cloud_ota_push.sh                       # build + publish fleet-wide (targets/default)
#   tools/cloud_ota_push.sh --target <sigil>      # build + target one watch (targets/<sigil>)
#   tools/cloud_ota_push.sh --skip-build          # package + sign + upload existing release ELF
#   tools/cloud_ota_push.sh --build-id <epoch>    # override unix-seconds build id
#   tools/cloud_ota_push.sh --profile <name>      # cargo profile (default: release)
#
# Signing key:
#   Reads Ed25519 private key PEM from $WATCH_OTA_SIGNING_KEY
#   (default: ~/.config/esp32c6-watch/ota-signing.pem). Never committed.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

BUCKET="${WATCH_OTA_BUCKET:-watch-ota}"
KEY_FILE="${WATCH_OTA_SIGNING_KEY:-$HOME/.config/esp32c6-watch/ota-signing.pem}"
TARGET="default"
SKIP_BUILD=0
EPOCH="$(date +%s)"
PROFILE="release"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --target) TARGET="$2"; shift 2 ;;
    --skip-build) SKIP_BUILD=1; shift ;;
    --build-id) EPOCH="$2"; shift 2 ;;
    --profile) PROFILE="$2"; shift 2 ;;
    -h|--help) sed -n '2,14p' "$0"; exit 0 ;;
    *) echo "cloud_ota_push: unknown arg $1" >&2; exit 2 ;;
  esac
done

if [[ ! -f .cargo/config.toml ]]; then
  echo "cloud_ota_push: missing .cargo/config.toml (gitignored)" >&2
  exit 2
fi
if [[ ! -f "$KEY_FILE" ]]; then
  echo "cloud_ota_push: missing Ed25519 signing key at $KEY_FILE" >&2
  exit 2
fi
if ! [[ "$EPOCH" =~ ^[1-9][0-9]{0,17}$ ]]; then
  echo "cloud_ota_push: invalid build id '$EPOCH'" >&2
  exit 2
fi

if command -v brew >/dev/null 2>&1; then
  LLVM_PREFIX="$(brew --prefix llvm@22 2>/dev/null || true)"
  if [[ -n "$LLVM_PREFIX" && -d "$LLVM_PREFIX/bin" ]]; then
    export PATH="$LLVM_PREFIX/bin:$PATH"
  fi
fi

TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
PROFILE_DIR="$PROFILE"
[[ "$PROFILE" == "dev" ]] && PROFILE_DIR="debug"
ELF="$TARGET_DIR/riscv32imac-unknown-none-elf/$PROFILE_DIR/esp32c6-watch"
if [[ $SKIP_BUILD -eq 0 ]]; then
  echo "cloud_ota_push: building $PROFILE firmware with OTA_BUILD=$EPOCH ..."
  if [[ "$PROFILE" == "release" ]]; then
    OTA_BUILD="$EPOCH" cargo build --release --bin esp32c6-watch
  else
    OTA_BUILD="$EPOCH" cargo build --profile "$PROFILE" --bin esp32c6-watch
  fi
fi
if [[ ! -f "$ELF" ]]; then
  echo "cloud_ota_push: missing ELF at $ELF" >&2
  exit 2
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

BIN="$TMP/watch.bin"
MANIFEST="$TMP/watch.bin.manifest"
TARGET_FILE="$TMP/target.txt"

echo "cloud_ota_push: converting ELF -> app image ..."
espflash save-image --chip esp32c6 --flash-size 16mb --partition-table "$ROOT/partitions.csv" "$ELF" "$BIN"

SIZE="$(stat -f%z "$BIN" 2>/dev/null || stat -c%s "$BIN")"
SHA="$(shasum -a 256 "$BIN" | awk '{print $1}')"
M="${EPOCH}|${SIZE}|${SHA}"

printf '%s' "$M" > "$TMP/msg.bin"
SIG="$(openssl pkeyutl -sign -rawin -inkey "$KEY_FILE" -in "$TMP/msg.bin" | xxd -p -c 64)"
if [[ "${#SIG}" -ne 128 ]] || ! [[ "$SIG" =~ ^[0-9a-f]{128}$ ]]; then
  echo "cloud_ota_push: Ed25519 signing failed" >&2
  exit 4
fi
printf '%s\n%s\n' "$M" "$SIG" > "$MANIFEST"
printf '%s\n' "$EPOCH" > "$TARGET_FILE"

echo "cloud_ota_push: uploading build $EPOCH ($SIZE bytes, sha256=${SHA:0:12}...) to R2 bucket '$BUCKET' ..."
wrangler r2 object put --remote "$BUCKET/builds/$EPOCH/watch.bin" \
  --file "$BIN" --content-type "application/octet-stream"
wrangler r2 object put --remote "$BUCKET/builds/$EPOCH/watch.bin.manifest" \
  --file "$MANIFEST" --content-type "text/plain; charset=utf-8"
wrangler r2 object put --remote "$BUCKET/targets/$TARGET" \
  --file "$TARGET_FILE" --content-type "text/plain; charset=utf-8"

echo "cloud_ota_push: published build $EPOCH -> targets/$TARGET"
