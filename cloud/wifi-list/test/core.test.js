import test from "node:test";
import assert from "node:assert/strict";
import {
  accessEmail,
  checkBuildId,
  checkNetwork,
  checkNotification,
  checkSigil,
  checkTelemetry,
  deviceBody,
  deviceOk,
  MAX_NETWORKS,
  seal,
  syncBody,
  unseal,
  upsert,
} from "../src/core.js";
const key = btoa(String.fromCharCode(...new Uint8Array(32).fill(7)));

test("network rules", () => {
  checkNetwork("Cafe ", "password"); checkNetwork("open", "");
  for (const [s, p] of [["", "password"], ["x".repeat(33), "password"], ["é".repeat(17), "password"], ["a\n", "password"], ["a", "short"], ["a", "x".repeat(64)], ["a", undefined], [5, ""]])
    assert.throws(() => checkNetwork(s, p));
});
test("edit keeps the password, refuses duplicates and overflow", () => {
  let l = upsert([], { ssid: "a", psk: "password" });
  l = upsert(l, { id: l[0].id, ssid: "b" });
  assert.deepEqual([l[0].ssid, l[0].psk], ["b", "password"]);
  assert.throws(() => upsert(l, { ssid: "b", psk: "password" }));
  assert.throws(() => upsert(l, { id: "nope", ssid: "c", psk: "password" }));
  assert.throws(() => upsert(l, { ssid: "c" }));
  while (l.length < MAX_NETWORKS) l = upsert(l, { ssid: "n" + l.length, psk: "" });
  assert.throws(() => upsert(l, { ssid: "more", psk: "" }));
});
test("sealed list round-trips, hides text, detects tampering", async () => {
  const s = { rev: 3, list: [{ id: "1", ssid: "Home", psk: "secret-psk" }] }, blob = await seal(key, s);
  assert.deepEqual(await unseal(key, blob), s);
  assert.ok(!Buffer.from(blob.ct).includes("secret"));
  blob.ct[0] ^= 1; await assert.rejects(unseal(key, blob));
});
test("device format", () => assert.equal(deviceBody({ rev: 4, list: [{ ssid: "A ", psk: "pw" }, { ssid: "é", psk: "" }] }), "wifi1 4\n4120 7077\nc3a9 -\n"));
test("sigil, build id, telemetry, notifications, sync format", () => {
  assert.equal(checkSigil("eldritch-lantern"), "eldritch-lantern");
  for (const bad of ["", "../x", "UPPER", "-lead", "a".repeat(33)]) assert.throws(() => checkSigil(bad));
  assert.equal(checkBuildId("1735160000\n"), "1735160000");
  for (const bad of ["", "0", "-1", "12a", "1".repeat(20)]) assert.throws(() => checkBuildId(bad));

  const t = checkTelemetry({ sigil: "mythic-throne", build: 100, fw: "0.12.1", batt: 150, mv: 4100, chg: true, steps: -5, uptime: 99, last_nid: 3 });
  assert.deepEqual(t, { sigil: "mythic-throne", build: 100, fw: "0.12.1", batt: 100, mv: 4100, chg: 1, steps: 0, uptime: 99, last_nid: 3 });

  const n = checkNotification({ target: "*", title: "Hello|world\n", body: "Line1\nLine2" });
  assert.deepEqual(n, { target: "*", title: "Helloworld", body: "Line1Line2" });
  assert.throws(() => checkNotification({ target: "*", title: "   ", body: "x" }));
  assert.throws(() => checkNotification({ target: "../bad", title: "Hi", body: "" }));

  assert.equal(
    syncBody({ otaBuild: "1735160000", notifications: [{ id: 7, title: "Alert", body: "Check door" }] }),
    "sync1\nota 1735160000\nnotify 7|Alert|Check door\n",
  );
  assert.equal(syncBody({}), "sync1\n");
});
test("device token", async () => {
  const t = "t".repeat(43), h = Buffer.from(await crypto.subtle.digest("SHA-256", Buffer.from(t))).toString("hex");
  assert.equal(await deviceOk("Bearer " + t, h), true);
  for (const [a, w] of [["Bearer " + "u".repeat(43), h], [t, h], [null, h], ["Bearer " + t, undefined], ["Bearer " + t, ""]]) assert.equal(await deviceOk(a, w), false);
});
test("Access login", async () => {
  const kp = await crypto.subtle.generateKey({ name: "RSASSA-PKCS1-v1_5", modulusLength: 2048, publicExponent: new Uint8Array([1, 0, 1]), hash: "SHA-256" }, true, ["sign", "verify"]);
  const jwk = { ...(await crypto.subtle.exportKey("jwk", kp.publicKey)), kid: "k" }, u = (o) => Buffer.from(JSON.stringify(o)).toString("base64url");
  const sign = async (c, h = { alg: "RS256", kid: "k" }) => { const m = `${u(h)}.${u(c)}`; return `${m}.${Buffer.from(await crypto.subtle.sign("RSASSA-PKCS1-v1_5", kp.privateKey, Buffer.from(m))).toString("base64url")}`; };
  const ok = { iss: "https://t.example", aud: ["A"], exp: 2000, email: "a@b.c" }, o = { team: "t.example", aud: "A", keys: async () => [jwk], now: 1000 };
  const good = await sign(ok);
  assert.equal(await accessEmail(good, o), "a@b.c");
  for (const bad of [{ ...ok, aud: ["B"] }, { ...ok, iss: "https://evil" }, { ...ok, exp: 999 }, { ...ok, nbf: 1500 }, { ...ok, email: undefined }]) assert.equal(await accessEmail(await sign(bad), o), null);
  assert.equal(await accessEmail(await sign(ok, { alg: "none", kid: "k" }), o), null);
  assert.equal(await accessEmail(good.slice(0, -4) + "AAAA", o), null);
  assert.equal(await accessEmail(good, { ...o, aud: undefined }), null);
  assert.equal(await accessEmail(null, o), null);
});
