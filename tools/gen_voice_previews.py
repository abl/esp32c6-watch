#!/usr/bin/env python3
"""Generate short 16 kHz mu-law preview clips for the watch Settings VOICE page.

Calls Deepgram Aura-2 (`/v1/speak?model=...&encoding=mulaw&sample_rate=16000&container=none`)
for each voice in `crates/stt-proto/src/voice.rs` (`TtsVoice`), trims excessive
leading/trailing digital silence, and writes `assets/voice_previews/<name>.ulaw`.

Reads `DEEPGRAM_API_KEY` from the environment, falling back to `.cargo/config.toml`.
Never prints the API key.
"""

from __future__ import annotations

import json
import os
import re
import sys
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT_DIR = ROOT / "assets" / "voice_previews"

# Must stay in sync with `crates/stt-proto/src/voice.rs::TtsVoice`.
VOICES = [
    ("thalia", "aura-2-thalia-en", "Hello, I am Thalia."),
    ("apollo", "aura-2-apollo-en", "Hello, I am Apollo."),
    ("helena", "aura-2-helena-en", "Hello, I am Helena."),
    ("orion", "aura-2-orion-en", "Hello, I am Orion."),
    ("pandora", "aura-2-pandora-en", "Hello, I am Pandora."),
    ("draco", "aura-2-draco-en", "Hello, I am Draco."),
]


def load_api_key() -> str:
    key = os.environ.get("DEEPGRAM_API_KEY", "").strip()
    if key:
        return key
    cfg_path = ROOT / ".cargo" / "config.toml"
    if cfg_path.exists():
        m = re.search(r'DEEPGRAM_API_KEY\s*=\s*"([^"]+)"', cfg_path.read_text())
        if m and m.group(1).strip():
            return m.group(1).strip()
    sys.exit("DEEPGRAM_API_KEY not found in env or .cargo/config.toml")


def mulaw_to_linear(byte: int) -> int:
    u = (~byte) & 0xFF
    mag = ((((u & 0x0F) << 3) + 0x84) << ((u >> 4) & 7))
    return (0x84 - mag) if (u & 0x80) else (mag - 0x84)


def trim_silence(data: bytes, threshold: int = 450, pad_samples: int = 320) -> bytes:
    """Trim leading/trailing silence while keeping a small natural margin (25 ms)."""
    n = len(data)
    start = 0
    while start < n and abs(mulaw_to_linear(data[start])) < threshold:
        start += 1
    end = n
    while end > start and abs(mulaw_to_linear(data[end - 1])) < threshold:
        end -= 1
    if start >= end:
        return data
    start = max(0, start - pad_samples)
    end = min(n, end + pad_samples)
    return data[start:end]


def fetch_clip(api_key: str, model: str, text: str) -> bytes:
    url = (
        f"https://api.deepgram.com/v1/speak"
        f"?model={model}&encoding=mulaw&sample_rate=16000&container=none"
    )
    req = urllib.request.Request(
        url,
        data=json.dumps({"text": text}).encode("utf-8"),
        headers={
            "Authorization": f"Token {api_key}",
            "Content-Type": "application/json",
            "User-Agent": "esp32c6-watch-preview-gen",
        },
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=30) as resp:
        if resp.status != 200:
            raise RuntimeError(f"Deepgram HTTP {resp.status} for {model}")
        return resp.read()


def main() -> None:
    api_key = load_api_key()
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    total = 0
    for slug, model, text in VOICES:
        raw = fetch_clip(api_key, model, text)
        trimmed = trim_silence(raw)
        out = OUT_DIR / f"{slug}.ulaw"
        out.write_bytes(trimmed)
        total += len(trimmed)
        print(
            f"  {slug:8s} ({model}): raw={len(raw):6d} B -> trimmed={len(trimmed):6d} B "
            f"({len(trimmed) / 16000:.2f}s)"
        )
    print(f"Total: {total} B ({total / 1024:.1f} KiB) across {len(VOICES)} clips")


if __name__ == "__main__":
    main()
