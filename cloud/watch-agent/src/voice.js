// Single-connection proxied voice pipeline (`GET /v1/voice` WebSocket).
//
// Watch -> Worker (single TLS connection):
//   - Binary frames: raw 16 kHz mono s16le PCM from the watch mic.
//   - Text frame:    {"type":"end"} when the user releases talk.
//
// Worker -> Watch (same WebSocket):
//   - Text frame:    {"type":"transcript","text":"..."}
//   - Text frame:    {"type":"answer","text":"..."}        (mode=ask, non-empty transcript)
//   - Binary frames: raw 16 kHz mu-law audio, <= 2048 B per frame (speak=1)
//   - Text frame:    {"type":"done"}
//   - Text frame:    {"type":"error","message":"..."}      (on failure)
//
// Keeping binary frames <= 2048 B guarantees every downstream TLS record stays
// well under the watch's 8 KB mbedTLS input buffer (`ssl-in-content-len-8192`),
// eliminating sentence-chunking workarounds and `DEEPGRAM_API_KEY` on devices.

export const DEFAULT_TTS_VOICE = "aura-2-thalia-en";
export const MAX_AUDIO_FRAME = 2048;
const MAX_PENDING_PCM_BYTES = 64 * 1024;
const STT_FINISH_TIMEOUT_MS = 5000;
const MAX_STT_BYTES = 32 * 1024 * 25; // ~25 s @ 32 KB/s

const DEEPGRAM_STT_URL =
  "https://api.deepgram.com/v1/listen?model=nova-3&language=en&encoding=linear16&sample_rate=16000&channels=1&smart_format=true&interim_results=false";

export function sanitizeVoiceModel(raw) {
  const s = typeof raw === "string" ? raw.trim() : "";
  return /^[a-z0-9][a-z0-9-]{1,47}$/.test(s) ? s : DEFAULT_TTS_VOICE;
}

export function parseVoiceParams(url) {
  const rawMode = (url.searchParams.get("mode") || "ask").toLowerCase();
  const mode = rawMode === "stt" ? "stt" : "ask";
  const rawSpeak = url.searchParams.get("speak");
  const speak = mode === "ask" && rawSpeak !== "0" && rawSpeak !== "false";
  const model = (url.searchParams.get("model") || "").slice(0, 80);
  const voice = sanitizeVoiceModel(url.searchParams.get("voice"));
  return { mode, speak, model, voice };
}

/** Extract finalized transcript text from one Deepgram live-STT JSON message. */
export function extractDeepgramTranscript(raw) {
  if (typeof raw !== "string") return "";
  try {
    const msg = JSON.parse(raw);
    if (msg?.type && msg.type !== "Results") return "";
    const alt = msg?.channel?.alternatives?.[0];
    const t = typeof alt?.transcript === "string" ? alt.transcript.trim() : "";
    return t;
  } catch {
    return "";
  }
}

/** Open an upstream Deepgram live-STT WebSocket via Cloudflare Workers fetch upgrade. */
export async function defaultOpenDeepgramStt(apiKey) {
  const resp = await fetch(DEEPGRAM_STT_URL, {
    headers: {
      Upgrade: "websocket",
      Authorization: `Token ${apiKey}`,
    },
  });
  const ws = resp.webSocket;
  if (!ws) {
    throw new Error(`Speech service unavailable (${resp.status})`);
  }
  ws.accept();
  return ws;
}

/** Stream raw 16 kHz mu-law audio from Deepgram TTS. */
export async function defaultFetchDeepgramTts(apiKey, text, voice = DEFAULT_TTS_VOICE) {
  const url = `https://api.deepgram.com/v1/speak?model=${encodeURIComponent(voice)}&encoding=mulaw&sample_rate=16000&container=none`;
  const resp = await fetch(url, {
    method: "POST",
    headers: {
      Authorization: `Token ${apiKey}`,
      "Content-Type": "application/json",
    },
    body: JSON.stringify({ text }),
  });
  if (!resp.ok || !resp.body) {
    throw new Error(`Voice service error (${resp.status})`);
  }
  return resp.body;
}

function toUint8ArraySync(data) {
  if (!data) return null;
  if (data instanceof Uint8Array) return data;
  if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
  if (data instanceof ArrayBuffer || Object.prototype.toString.call(data) === "[object ArrayBuffer]") {
    return new Uint8Array(data);
  }
  if (typeof data.byteLength === "number") {
    return new Uint8Array(data);
  }
  return null;
}

/**
 * Run a single proxied voice session on a watch WebSocket.
 * Set `acceptWatch: true` so listeners are attached before `watchWs.accept()`.
 * All upstream calls are injectable for host unit testing.
 */
export async function runVoiceSession({
  watchWs,
  acceptWatch = false,
  apiKey,
  mode = "ask",
  speak = true,
  voice = DEFAULT_TTS_VOICE,
  runTurn,
  openDeepgramStt = defaultOpenDeepgramStt,
  fetchDeepgramTts = defaultFetchDeepgramTts,
  finishTimeoutMs = STT_FINISH_TIMEOUT_MS,
  span = null,
}) {
  let watchClosed = false;
  const safeSendJson = (obj) => {
    if (watchClosed) return false;
    try {
      watchWs.send(JSON.stringify(obj));
      return true;
    } catch {
      watchClosed = true;
      return false;
    }
  };
  const safeSendBin = (bytes) => {
    if (watchClosed) return false;
    try {
      watchWs.send(bytes);
      return true;
    } catch {
      watchClosed = true;
      return false;
    }
  };
  const safeClose = (code = 1000, reason = "ok") => {
    if (watchClosed) return;
    watchClosed = true;
    try {
      watchWs.close(code, reason);
    } catch {
      // already closed
    }
  };

  if (!apiKey) {
    if (acceptWatch && typeof watchWs.accept === "function") watchWs.accept();
    safeSendJson({ type: "error", message: "Speech key not configured" });
    safeClose(1011, "unconfigured");
    return { ok: false, reason: "no_key" };
  }

  let dgWs = null;
  let dgClosed = false;
  let sttEnded = false;
  let audioBytes = 0;
  let pendingBytes = 0;
  let dgMsgCount = 0;
  let dgSendErr = "";
  let dgCloseInfo = "";
  let firstBinType = "";
  let pendingBlobs = 0;
  let msgQueue = Promise.resolve();
  const pendingChunks = [];
  const phrases = [];

  let resolveEnd;
  const endReceived = new Promise((r) => {
    resolveEnd = r;
  });

  let resolveDgDone;
  const dgDone = new Promise((r) => {
    resolveDgDone = r;
  });

  const markEnded = () => {
    if (!sttEnded) {
      sttEnded = true;
      resolveEnd();
    }
  };

  const handleBinaryBytes = (bytes) => {
    if (sttEnded || !bytes || bytes.byteLength === 0) return;
    if (audioBytes + bytes.byteLength > MAX_STT_BYTES) {
      markEnded();
      return;
    }
    audioBytes += bytes.byteLength;
    if (dgWs && !dgClosed) {
      try {
        dgWs.send(bytes);
      } catch (e) {
        dgSendErr = String(e?.message || e);
        dgClosed = true;
      }
    } else if (pendingBytes + bytes.byteLength <= MAX_PENDING_PCM_BYTES) {
      pendingChunks.push(bytes);
      pendingBytes += bytes.byteLength;
    }
  };

  const handleText = (data) => {
    if (sttEnded) return;
    try {
      const msg = JSON.parse(data);
      if (msg?.type === "end") markEnded();
    } catch {
      // ignore unknown text
    }
  };

  watchWs.addEventListener("close", () => {
    watchClosed = true;
    markEnded();
  });
  watchWs.addEventListener("error", () => {
    watchClosed = true;
    markEnded();
  });
  watchWs.addEventListener("message", (evt) => {
    const data = evt.data;
    if (typeof data === "string") {
      if (pendingBlobs === 0) {
        handleText(data);
      } else {
        msgQueue = msgQueue.then(() => handleText(data));
      }
      return;
    }
    if (!firstBinType) firstBinType = Object.prototype.toString.call(data);
    const syncBytes = toUint8ArraySync(data);
    if (syncBytes) {
      if (pendingBlobs === 0) {
        handleBinaryBytes(syncBytes);
      } else {
        msgQueue = msgQueue.then(() => handleBinaryBytes(syncBytes));
      }
    } else if (data && typeof data.arrayBuffer === "function") {
      pendingBlobs++;
      msgQueue = msgQueue.then(async () => {
        try {
          const ab = await data.arrayBuffer();
          handleBinaryBytes(new Uint8Array(ab));
        } finally {
          pendingBlobs--;
        }
      });
    }
  });

  // Accept AFTER all listeners are registered so early frames are never dropped.
  if (acceptWatch && typeof watchWs.accept === "function") {
    watchWs.accept();
  }

  try {
    dgWs = await openDeepgramStt(apiKey);
    dgWs.addEventListener("message", (evt) => {
      dgMsgCount++;
      const piece = extractDeepgramTranscript(evt.data);
      if (piece) phrases.push(piece);
    });
    dgWs.addEventListener("close", (evt) => {
      dgCloseInfo = `${evt?.code ?? ""}:${evt?.reason ?? ""}`;
      dgClosed = true;
      resolveDgDone();
    });
    dgWs.addEventListener("error", (evt) => {
      dgCloseInfo = `err:${evt?.message ?? evt}`;
      dgClosed = true;
      resolveDgDone();
    });

    // Flush any audio buffered while Deepgram was connecting.
    const flushedCount = pendingChunks.length;
    for (const chunk of pendingChunks) {
      if (dgClosed) break;
      try {
        dgWs.send(chunk);
      } catch (e) {
        dgSendErr = String(e?.message || e);
        dgClosed = true;
        break;
      }
    }
    pendingChunks.length = 0;

    // Wait for the watch to finish streaming audio (or disconnect).
    await endReceived;

    if (!watchClosed && !dgClosed) {
      try {
        dgWs.send(JSON.stringify({ type: "CloseStream" }));
      } catch (e) {
        dgSendErr = String(e?.message || e);
        dgClosed = true;
      }
      // Wait for Deepgram's final results & close, bounded by finishTimeoutMs.
      let timer;
      await Promise.race([
        dgDone,
        new Promise((r) => {
          timer = setTimeout(r, finishTimeoutMs);
        }),
      ]);
      if (timer !== undefined) clearTimeout(timer);
    }

    if (!dgClosed) {
      dgClosed = true;
      try {
        dgWs.close(1000, "done");
      } catch {
        // ignore
      }
    }

    if (watchClosed) return { ok: false, reason: "cancelled" };

    const transcript = phrases.join(" ").trim();
    console.log(
      JSON.stringify({
        event: "voice_stt_done",
        audioBytes,
        flushedCount,
        firstBinType,
        dgMsgCount,
        dgCloseInfo,
        dgSendErr,
        transcriptLen: transcript.length,
      }),
    );
    span?.setAttribute("voice.audio_bytes", audioBytes);
    span?.setAttribute("voice.transcript_len", transcript.length);

    if (!safeSendJson({ type: "transcript", text: transcript })) {
      return { ok: false, reason: "cancelled" };
    }

    if (mode === "stt" || !transcript) {
      safeSendJson({ type: "done" });
      safeClose(1000, "ok");
      return { ok: true, transcript, answer: "" };
    }

    const turnOut = await runTurn(transcript);
    const answer = (typeof turnOut === "string" ? turnOut : turnOut?.text) ?? "";
    const watchCmds = typeof turnOut === "object" && typeof turnOut?.watchCmds === "string" ? turnOut.watchCmds : "";
    span?.setAttribute("voice.answer_len", answer.length);

    if (watchClosed) return { ok: false, reason: "cancelled" };

    if (!answer) {
      safeSendJson({ type: "error", message: "The assistant had no answer" });
      safeClose(1000, "empty");
      return { ok: false, reason: "empty_answer", transcript };
    }

    const answerPayload = watchCmds
      ? { type: "answer", text: answer, cmds: watchCmds }
      : { type: "answer", text: answer };
    if (!safeSendJson(answerPayload)) {
      return { ok: false, reason: "cancelled" };
    }

    if (speak) {
      const body = await fetchDeepgramTts(apiKey, answer, voice);
      const reader = body.getReader();
      let ttsBytes = 0;
      try {
        while (!watchClosed) {
          const { done, value } = await reader.read();
          if (done) break;
          const chunk = toUint8ArraySync(value);
          if (!chunk || chunk.byteLength === 0) continue;
          for (let off = 0; off < chunk.byteLength; off += MAX_AUDIO_FRAME) {
            if (watchClosed) break;
            const end = Math.min(off + MAX_AUDIO_FRAME, chunk.byteLength);
            const slice = chunk.subarray(off, end);
            if (!safeSendBin(slice)) break;
            ttsBytes += slice.byteLength;
          }
        }
      } finally {
        try {
          if (watchClosed) await reader.cancel();
        } catch {
          // ignore
        }
        reader.releaseLock();
      }
      span?.setAttribute("voice.tts_bytes", ttsBytes);
    }

    safeSendJson({ type: "done" });
    safeClose(1000, "ok");
    return { ok: true, transcript, answer };
  } catch (err) {
    if (dgWs && !dgClosed) {
      try {
        dgWs.close(1011, "error");
      } catch {
        // ignore
      }
    }
    const msg = typeof err?.message === "string" && err.message ? err.message.slice(0, 96) : "Voice service error";
    safeSendJson({ type: "error", message: msg });
    safeClose(1011, "error");
    return { ok: false, reason: "error", error: msg };
  }
}
