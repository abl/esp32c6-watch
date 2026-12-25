import test from "node:test";
import assert from "node:assert/strict";
import {
  BadInput,
  DEFAULT_LAT,
  DEFAULT_LOCATION,
  DEFAULT_LON,
  DEFAULT_TIMEZONE,
  buildSystemPrompt,
  deviceOk,
  effectiveTools,
  evaluateExpression,
  extractFlagAndShapeReply,
  extractQuestion,
  isQuietHours,
  normalizeSigil,
  validateMemoryInput,
  validateProfile,
} from "../src/core.js";
import { page } from "../src/page.js";

test("normalizeSigil accepts valid sigils and rejects traversal/junk", () => {
  assert.equal(normalizeSigil("Eldritch-Oracle"), "eldritch-oracle");
  assert.equal(normalizeSigil("  infernal-monolith  "), "infernal-monolith");
  assert.equal(normalizeSigil("../etc"), null);
  assert.equal(normalizeSigil(""), null);
  assert.equal(normalizeSigil("a".repeat(33)), null);
});

test("deviceOk verifies SHA-256 bearer token and fails closed", async () => {
  const token = "super-secret-watch-token-0123456789";
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(token));
  const want = Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, "0")).join("");

  assert.equal(await deviceOk(`Bearer ${token}`, want), true);
  assert.equal(await deviceOk(`Bearer ${token}x`, want), false);
  assert.equal(await deviceOk(`Bearer ${token}`, ""), false);
  assert.equal(await deviceOk(null, want), false);
});

test("validateProfile enforces child defaults and rejects bad timezones/quiet hours", () => {
  const p = validateProfile({ nickname: "Sam", role: "child", ageBand: "7", quietStart: "20:30", quietEnd: "07:00" });
  assert.equal(p.nickname, "Sam");
  assert.equal(p.memoryPolicy, "review");
  assert.equal(p.quietStart, "20:30");
  assert.equal(p.timezone, "America/New_York");
  assert.equal(p.defaultLocation, "48 Summer St, Maynard, MA");
  assert.equal(p.defaultLat, 42.4337);
  assert.equal(p.defaultLon, -71.4547);

  assert.throws(() => validateProfile({ nickname: "Sam", timezone: "Mars/Olympus" }), BadInput);
  assert.throws(() => validateProfile({ nickname: "Sam", quietStart: "20:00" }), BadInput);
  assert.throws(() => validateProfile({ nickname: "Sam", memoryPolicy: "yolo" }), BadInput);
});

test("admin console page renders Maynard default timezone, address, and coordinates", () => {
  const html = page("test-nonce");
  assert.match(html, new RegExp(`id="pf-tz" value="${DEFAULT_TIMEZONE}"`));
  assert.match(html, new RegExp(`id="pf-loc" value="${DEFAULT_LOCATION}"`));
  assert.match(html, new RegExp(`id="pf-lat"[^>]*value="${DEFAULT_LAT}"`));
  assert.match(html, new RegExp(`id="pf-lon"[^>]*value="${DEFAULT_LON}"`));
});

test("effectiveTools drops remember/forget under parent_only", () => {
  const p = validateProfile({ nickname: "Leo", role: "child", memoryPolicy: "parent_only" });
  assert.deepEqual(effectiveTools(p), [
    "get_time",
    "get_weather",
    "calculate",
    "get_minecraft_realm",
    "manage_timer",
    "manage_alarm",
  ]);
});

test("isQuietHours handles overnight and daytime windows", () => {
  // 2026-12-25T21:00:00 PST == 2026-12-26T05:00:00Z
  assert.equal(isQuietHours(new Date("2026-12-26T05:00:00Z"), "America/Los_Angeles", "20:30", "07:00"), true);
  // 2026-12-25T15:00:00 PST == 2026-12-25T23:00:00Z
  assert.equal(isQuietHours(new Date("2026-12-25T23:00:00Z"), "America/Los_Angeles", "20:30", "07:00"), false);
  // Same-day window 13:00-14:00 PST (21:00-22:00Z)
  assert.equal(isQuietHours(new Date("2026-12-25T21:30:00Z"), "America/Los_Angeles", "13:00", "14:00"), true);
});

test("evaluateExpression computes safe arithmetic and rejects injection", () => {
  assert.equal(evaluateExpression("2 + 3 * 4").formatted, "14");
  assert.equal(evaluateExpression("(2 + 3) * 4").formatted, "20");
  assert.equal(evaluateExpression("2 ^ 3 ^ 2").formatted, "512");
  assert.equal(evaluateExpression("sqrt(81) + abs(-5)").formatted, "14");
  assert.equal(evaluateExpression("0.1 + 0.2").formatted, "0.3");
  assert.equal(evaluateExpression("round(pi, 2)").formatted, "3.14");
  assert.throws(() => evaluateExpression("1 / 0"), BadInput);
  assert.throws(() => evaluateExpression("process.exit(1)"), BadInput);
  assert.throws(() => evaluateExpression("2 ^ 10000"), BadInput);
});

test("extractFlagAndShapeReply strips [FLAG], Markdown, and clamps cleanly", () => {
  const flagged = extractFlagAndShapeReply("[FLAG: unsafe stunt] **Please** ask a *parent* first!");
  assert.equal(flagged.flagged, true);
  assert.equal(flagged.flagReason, "unsafe stunt");
  assert.equal(flagged.text, "Please ask a parent first!");

  const long = extractFlagAndShapeReply("Sentence one is short. " + "word ".repeat(120), 80);
  assert.ok(long.text.length <= 80);
});

test("extractQuestion reads last user message and validateMemoryInput normalizes key", () => {
  assert.equal(
    extractQuestion({ messages: [{ role: "system", content: "hi" }, { role: "user", content: "What time is it?" }] }),
    "What time is it?",
  );
  const mem = validateMemoryInput({ key: "Favorite Dino", value: "T-Rex" });
  assert.equal(mem.key, "favorite_dino");
  assert.equal(mem.value, "T-Rex");
});

test("buildSystemPrompt includes child nickname, active memories only, and child safety instructions", () => {
  const p = validateProfile({ nickname: "Maya", role: "child", ageBand: "8", memoryPolicy: "review" });
  const prompt = buildSystemPrompt(p, [
    { key: "favorite_color", value: "purple", status: "active" },
    { key: "secret", value: "unapproved", status: "pending" },
  ]);
  assert.match(prompt, /Maya \(age 8\)/);
  assert.match(prompt, /favorite_color: purple/);
  assert.doesNotMatch(prompt, /unapproved/);
  assert.match(prompt, /\[FLAG:/);
});
