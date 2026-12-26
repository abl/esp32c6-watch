import test from "node:test";
import assert from "node:assert/strict";
import {
  deviceBody,
  handleDeviceRoute,
  syncBody,
} from "../src/fleet.js";
import { page } from "../src/page.js";
import {
  MAX_AUDIO_FRAME,
  extractDeepgramTranscript,
  parseVoiceParams,
  runVoiceSession,
} from "../src/voice.js";

/** Minimal EventTarget-based WebSocket mock for testing runVoiceSession. */
function makeMockWs() {
  const listeners = new Map();
  const sent = [];
  let closed = false;
  let closeCode = null;
  const emit = (type, evt = {}) => {
    for (const fn of listeners.get(type) ?? []) fn(evt);
  };
  return {
    sent,
    get closed() {
      return closed;
    },
    get closeCode() {
      return closeCode;
    },
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    send(data) {
      if (closed) throw new Error("closed");
      sent.push(data instanceof Uint8Array ? new Uint8Array(data) : data);
    },
    close(code = 1000, reason = "") {
      if (closed) return;
      closed = true;
      closeCode = code;
      emit("close", { code, reason });
    },
    emitMessage(data) {
      emit("message", { data });
    },
  };
}

test("parseVoiceParams and extractDeepgramTranscript handle defaults and edge cases", () => {
  assert.deepEqual(parseVoiceParams(new URL("https://agent.abl.dev/v1/voice")), {
    mode: "ask",
    speak: true,
    model: "",
    voice: "aura-2-thalia-en",
  });
  assert.deepEqual(parseVoiceParams(new URL("https://agent.abl.dev/v1/voice?mode=stt&speak=1")), {
    mode: "stt",
    speak: false,
    model: "",
    voice: "aura-2-thalia-en",
  });
  assert.deepEqual(
    parseVoiceParams(new URL("https://agent.abl.dev/v1/voice?mode=ask&speak=0&voice=aura-2-orion-en")),
    { mode: "ask", speak: false, model: "", voice: "aura-2-orion-en" },
  );
  assert.equal(parseVoiceParams(new URL("https://agent.abl.dev/v1/voice?voice=../bad")).voice, "aura-2-thalia-en");

  assert.equal(
    extractDeepgramTranscript(
      JSON.stringify({
        type: "Results",
        channel: { alternatives: [{ transcript: "What time is it?" }] },
      }),
    ),
    "What time is it?",
  );
  assert.equal(extractDeepgramTranscript(JSON.stringify({ type: "Metadata" })), "");
  assert.equal(extractDeepgramTranscript("not json"), "");
});

test("runVoiceSession pipelines STT -> LLM -> chunked <=2048B mu-law TTS on one WebSocket", async () => {
  const watchWs = makeMockWs();
  const dgWs = makeMockWs();
  const ttsPayload = new Uint8Array(5000);
  for (let i = 0; i < ttsPayload.length; i++) ttsPayload[i] = i & 0xff;

  let seenQuestion = "";
  const session = runVoiceSession({
    watchWs,
    apiKey: "dg-test-key",
    mode: "ask",
    speak: true,
    runTurn: async (q) => {
      seenQuestion = q;
      return "It is six twenty.";
    },
    openDeepgramStt: async () => dgWs,
    fetchDeepgramTts: async () =>
      new ReadableStream({
        start(controller) {
          controller.enqueue(ttsPayload);
          controller.close();
        },
      }),
    finishTimeoutMs: 500,
  });

  // Stream two PCM chunks before Deepgram replies, then signal end.
  await Promise.resolve();
  watchWs.emitMessage(new Uint8Array([1, 2, 3, 4]));
  watchWs.emitMessage(new Uint8Array([5, 6, 7, 8]));
  dgWs.emitMessage(JSON.stringify({ type: "Results", channel: { alternatives: [{ transcript: "What time" }] } }));
  watchWs.emitMessage(JSON.stringify({ type: "end" }));

  // Deepgram emits final phrase after CloseStream and closes.
  await Promise.resolve();
  dgWs.emitMessage(JSON.stringify({ type: "Results", channel: { alternatives: [{ transcript: "is it?" }] } }));
  dgWs.close(1000, "done");

  const res = await session;
  assert.equal(res.ok, true);
  assert.equal(res.transcript, "What time is it?");
  assert.equal(seenQuestion, "What time is it?");
  assert.equal(res.answer, "It is six twenty.");

  // Upstream received PCM frames + CloseStream.
  assert.equal(dgWs.sent.length, 3);
  assert.deepEqual(dgWs.sent[2], JSON.stringify({ type: "CloseStream" }));

  // Watch received transcript, answer, <=2048B binary audio frames, done.
  const texts = watchWs.sent.filter((x) => typeof x === "string").map((s) => JSON.parse(s));
  const bins = watchWs.sent.filter((x) => x instanceof Uint8Array);
  assert.deepEqual(texts, [
    { type: "transcript", text: "What time is it?" },
    { type: "answer", text: "It is six twenty." },
    { type: "done" },
  ]);
  assert.equal(bins.length, 3); // 2048 + 2048 + 904 = 5000
  assert.ok(bins.every((b) => b.byteLength <= MAX_AUDIO_FRAME));
  assert.equal(
    bins.reduce((sum, b) => sum + b.byteLength, 0),
    5000,
  );
  assert.equal(watchWs.closed, true);
  assert.equal(watchWs.closeCode, 1000);
});

test("runVoiceSession stops after transcript in mode=stt and skips LLM/TTS", async () => {
  const watchWs = makeMockWs();
  const dgWs = makeMockWs();
  let llmCalled = false;

  const session = runVoiceSession({
    watchWs,
    apiKey: "dg-test-key",
    mode: "stt",
    speak: false,
    runTurn: async () => {
      llmCalled = true;
      return "should not run";
    },
    openDeepgramStt: async () => dgWs,
    finishTimeoutMs: 500,
  });

  await Promise.resolve();
  watchWs.emitMessage(new Uint8Array(64));
  watchWs.emitMessage(JSON.stringify({ type: "end" }));
  await Promise.resolve();
  dgWs.emitMessage(JSON.stringify({ type: "Results", channel: { alternatives: [{ transcript: "Dinner is ready" }] } }));
  dgWs.close(1000, "done");

  const res = await session;
  assert.equal(res.ok, true);
  assert.equal(llmCalled, false);
  const texts = watchWs.sent.map((s) => JSON.parse(s));
  assert.deepEqual(texts, [
    { type: "transcript", text: "Dinner is ready" },
    { type: "done" },
  ]);
});

test("runVoiceSession reports error cleanly when DEEPGRAM_API_KEY is missing", async () => {
  const watchWs = makeMockWs();
  const res = await runVoiceSession({ watchWs, apiKey: "" });
  assert.equal(res.ok, false);
  assert.deepEqual(JSON.parse(watchWs.sent[0]), { type: "error", message: "Speech key not configured" });
  assert.equal(watchWs.closed, true);
});

test("handleDeviceRoute serves networks ETag/304, sync1, and sliced R2 OTA", async () => {
  const firmware = new Uint8Array([10, 20, 30, 40, 50, 60]);
  const r2Objects = new Map([
    ["targets/default", { text: async () => "1700000100" }],
    ["builds/1700000100/watch.bin.manifest", { size: 22, body: "1700000100|6|deadbeef\n" }],
    ["builds/1700000100/watch.bin", { size: firmware.length, body: firmware }],
  ]);
  const env = {
    STORE: {
      getByName: () => ({
        read: async () => ({ rev: 7, list: [{ ssid: "Home", psk: "password123" }] }),
      }),
    },
    FLEET: {
      getByName: () => ({
        syncDevice: async () => [{ id: 9, title: "Alert", body: "Hello" }],
      }),
    },
    OTA_BUCKET: {
      get: async (k, opts) => {
        const o = r2Objects.get(k);
        if (!o) return null;
        if (opts?.range && o.body instanceof Uint8Array) {
          const { offset, length } = opts.range;
          return { size: o.size, body: o.body.subarray(offset, offset + length) };
        }
        return o;
      },
      head: async (k) => (r2Objects.has(k) ? { size: 22 } : null),
    },
  };
  const helpers = {
    headers: { "Cache-Control": "no-store" },
    reply: (body, status = 200, type = "text/plain; charset=utf-8", more = {}) =>
      new Response(body, { status, headers: { "Content-Type": type, ...more } }),
  };

  // Networks 200 + ETag
  const r1 = await handleDeviceRoute(
    new Request("https://agent.abl.dev/device/networks"),
    new URL("https://agent.abl.dev/device/networks"),
    env,
    helpers,
  );
  assert.equal(r1.status, 200);
  assert.equal(r1.headers.get("ETag"), '"7"');
  assert.equal(await r1.text(), deviceBody({ rev: 7, list: [{ ssid: "Home", psk: "password123" }] }));

  // Networks 304
  const r2 = await handleDeviceRoute(
    new Request("https://agent.abl.dev/device/networks", { headers: { "If-None-Match": '"7"' } }),
    new URL("https://agent.abl.dev/device/networks"),
    env,
    helpers,
  );
  assert.equal(r2.status, 304);

  // Sync returns ota + notify
  const r3 = await handleDeviceRoute(
    new Request("https://agent.abl.dev/device/sync", {
      method: "POST",
      body: JSON.stringify({ sigil: "eldritch-lantern", build: 1700000000, fw: "0.12.1", batt: 88 }),
    }),
    new URL("https://agent.abl.dev/device/sync"),
    env,
    helpers,
  );
  assert.equal(r3.status, 200);
  assert.equal(
    await r3.text(),
    syncBody({ otaBuild: "1700000100", notifications: [{ id: 9, title: "Alert", body: "Hello" }] }),
  );

  // Firmware slice
  const r4 = await handleDeviceRoute(
    new Request("https://agent.abl.dev/device/ota/firmware?build=1700000100&offset=2&len=3"),
    new URL("https://agent.abl.dev/device/ota/firmware?build=1700000100&offset=2&len=3"),
    env,
    helpers,
  );
  assert.equal(r4.status, 200);
  assert.equal(r4.headers.get("Content-Length"), "3");
  assert.deepEqual(new Uint8Array(await r4.arrayBuffer()), new Uint8Array([30, 40, 50]));
});

test("admin console page includes WiFi & Fleet tab with valid inline script", () => {
  const html = page("test-nonce-123", { parentEmail: "parent@example.com" });
  assert.match(html, /id="tab-fleet"/);
  assert.match(html, /id="view-fleet"/);
  assert.match(html, /\/admin\/api\/networks/);
  assert.match(html, /\/admin\/api\/fleet/);
  assert.match(html, /\/admin\/api\/notify/);
  assert.match(html, /\/admin\/api\/notifications/);
  const scriptMatch = html.match(/<script nonce="test-nonce-123">([\s\S]*?)<\/script>/);
  assert.ok(scriptMatch, "expected inline script with nonce");
  // Verify the rendered inline script parses cleanly as JavaScript.
  new Function(scriptMatch[1]);
});
