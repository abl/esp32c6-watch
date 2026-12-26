// Fleet WiFi list, telemetry sync, notifications, and signed HTTPS OTA helpers
// consolidated into `watch-agent` so watches talk to one Cloudflare host.
//
// Backed by the existing `WifiStore` & `FleetStore` Durable Objects (bound from
// `watch-wifi-list`) and the `watch-ota` R2 bucket — zero data migration and
// full backward compatibility with watches still pointing at `watch-wifi-list`.

import { BadInput } from "./core.js";

const enc = new TextEncoder();
const hex = (u8) => Array.from(u8, (b) => b.toString(16).padStart(2, "0")).join("");

export const NOTIFY_TITLE_MAX = 32;
export const NOTIFY_BODY_MAX = 96;

/** Watch sigil: 1-32 lowercase ASCII letters, digits, or hyphens (e.g. "eldritch-lantern"). */
export function checkSigil(s) {
  if (typeof s !== "string" || !/^[a-z0-9][a-z0-9-]{0,31}$/.test(s)) {
    throw new BadInput("Invalid watch sigil");
  }
  return s;
}

/** Positive integer OTA build epoch string (1-18 decimal digits, > 0). */
export function checkBuildId(s) {
  const t = typeof s === "string" ? s.trim() : "";
  if (!/^[1-9][0-9]{0,17}$/.test(t)) throw new BadInput("Invalid build id");
  return t;
}

const cleanAscii = (s, max, stripPipe = false) => {
  if (typeof s !== "string") return "";
  let out = "";
  for (const ch of s) {
    const c = ch.charCodeAt(0);
    if (c < 0x20 || c > 0x7e) continue;
    if (stripPipe && ch === "|") continue;
    out += ch;
    if (out.length >= max) break;
  }
  return out.trim();
};

/** Validate an admin notification payload for "*" (all watches) or one sigil. */
export function checkNotification(b) {
  if (!b || typeof b !== "object") throw new BadInput("Bad notification");
  const target = b.target === "*" || !b.target ? "*" : checkSigil(b.target);
  const title = cleanAscii(b.title ?? "", NOTIFY_TITLE_MAX, true);
  const body = cleanAscii(b.body ?? "", NOTIFY_BODY_MAX, false);
  if (!title) throw new BadInput("Title is required (printable ASCII)");
  return { target, title, body };
}

const clampInt = (v, min, max, fallback = 0) => {
  const n = Number(v);
  if (!Number.isFinite(n)) return fallback;
  return Math.max(min, Math.min(max, Math.trunc(n)));
};

/** Validate a watch telemetry/sync POST body. */
export function checkTelemetry(b) {
  if (!b || typeof b !== "object") throw new BadInput("Bad sync payload");
  const sigil = checkSigil(b.sigil);
  const fw = cleanAscii(b.fw ?? "", 24, true) || "unknown";
  return {
    sigil,
    build: clampInt(b.build, 0, Number.MAX_SAFE_INTEGER, 0),
    fw,
    batt: clampInt(b.batt, 0, 100, 0),
    mv: clampInt(b.mv, 0, 10000, 0),
    chg: b.chg ? 1 : 0,
    steps: clampInt(b.steps, 0, 10000000, 0),
    uptime: clampInt(b.uptime, 0, Number.MAX_SAFE_INTEGER, 0),
    last_nid: clampInt(b.last_nid, 0, Number.MAX_SAFE_INTEGER, 0),
  };
}

/** What the watch reads from GET /device/networks: "wifi1 <rev>\n", then "<hex ssid> <hex psk or ->\n". */
export const deviceBody = ({ rev, list }) =>
  `wifi1 ${rev}\n` +
  list.map((n) => `${hex(enc.encode(n.ssid))} ${hex(enc.encode(n.psk)) || "-"}\n`).join("");

/** What the watch reads from POST /device/sync: line-based, zero JSON parser on device. */
export function syncBody({ otaBuild = null, notifications = [] }) {
  let out = "sync1\n";
  if (otaBuild) out += `ota ${checkBuildId(String(otaBuild))}\n`;
  for (const n of notifications) {
    const id = clampInt(n.id, 1, Number.MAX_SAFE_INTEGER, 0);
    if (!id) continue;
    const title = cleanAscii(n.title ?? "", NOTIFY_TITLE_MAX, true);
    const body = cleanAscii(n.body ?? "", NOTIFY_BODY_MAX, false);
    if (!title) continue;
    out += `notify ${id}|${title}|${body}\n`;
  }
  return out;
}

/** Read target build id for `sigil` (per-device override, else fleet default) from R2. */
export async function resolveTargetBuild(bucket, sigil) {
  if (!bucket) return null;
  const keys = sigil ? [`targets/${sigil}`, "targets/default"] : ["targets/default"];
  for (const key of keys) {
    const obj = await bucket.get(key);
    if (!obj) continue;
    try {
      return checkBuildId(await obj.text());
    } catch {
      continue;
    }
  }
  return null;
}

/**
 * Handle consolidated `/device/*` routes (`networks`, `sync`, `ota/manifest`, `ota/firmware`).
 * Caller has already verified the bearer token.
 */
export async function handleDeviceRoute(req, url, env, { reply, headers }) {
  if (url.pathname === "/device/networks") {
    if (req.method !== "GET") return reply("method", 405);
    if (!env.STORE) return reply("wifi store not configured", 503);
    const store = env.STORE.getByName("list");
    const s = await store.read();
    const tag = `"${s.rev}"`;
    if (req.headers.get("If-None-Match") === tag) {
      return new Response(null, { status: 304, headers: { ...headers, ETag: tag } });
    }
    return reply(deviceBody(s), 200, undefined, { ETag: tag });
  }

  if (url.pathname === "/device/sync") {
    if (req.method !== "POST") return reply("method", 405);
    if (!env.FLEET) return reply("fleet not configured", 503);
    let t;
    try {
      t = checkTelemetry(JSON.parse((await req.text()).slice(0, 1024)));
    } catch (e) {
      return reply(e instanceof BadInput ? e.message : "bad sync", 400);
    }
    const fleet = env.FLEET.getByName("fleet");
    const notifications = await fleet.syncDevice(t);
    let otaBuild = null;
    const targetBuild = await resolveTargetBuild(env.OTA_BUCKET, t.sigil);
    if (targetBuild && Number(targetBuild) > t.build) {
      const head = await env.OTA_BUCKET.head(`builds/${targetBuild}/watch.bin.manifest`);
      if (head) otaBuild = targetBuild;
    }
    return reply(syncBody({ otaBuild, notifications }));
  }

  if (url.pathname === "/device/ota/manifest" || url.pathname === "/device/ota/firmware") {
    if (req.method !== "GET") return reply("method", 405);
    if (!env.OTA_BUCKET) return reply("ota not configured", 503);
    let build = null;
    const rawBuild = url.searchParams.get("build");
    if (rawBuild) {
      try {
        build = checkBuildId(rawBuild);
      } catch {
        return reply("bad build", 400);
      }
    } else {
      let sigil = null;
      const rawSigil = url.searchParams.get("sigil");
      if (rawSigil) {
        try {
          sigil = checkSigil(rawSigil);
        } catch {
          return reply("bad sigil", 400);
        }
      }
      build = await resolveTargetBuild(env.OTA_BUCKET, sigil);
    }
    if (!build) return reply("no ota build", 404);

    if (url.pathname === "/device/ota/manifest") {
      const obj = await env.OTA_BUCKET.get(`builds/${build}/watch.bin.manifest`);
      if (!obj) return reply("manifest not found", 404);
      return new Response(obj.body, {
        status: 200,
        headers: {
          ...headers,
          "Content-Type": "text/plain; charset=utf-8",
          "Content-Length": String(obj.size),
        },
      });
    }

    const rawOff = url.searchParams.get("offset");
    const rawLen = url.searchParams.get("len");
    if (rawOff !== null || rawLen !== null) {
      const offset = Number(rawOff);
      const length = Number(rawLen);
      if (
        !Number.isSafeInteger(offset) ||
        offset < 0 ||
        !Number.isSafeInteger(length) ||
        length < 1 ||
        length > 262144
      ) {
        return reply("bad range", 400);
      }
      const obj = await env.OTA_BUCKET.get(`builds/${build}/watch.bin`, { range: { offset, length } });
      if (!obj) return reply("firmware not found", 404);
      if (offset >= obj.size) return reply("range out of bounds", 416);
      const actual = Math.min(length, obj.size - offset);
      return new Response(obj.body, {
        status: 200,
        headers: {
          ...headers,
          "Content-Type": "application/octet-stream",
          "Content-Length": String(actual),
        },
      });
    }

    const obj = await env.OTA_BUCKET.get(`builds/${build}/watch.bin`);
    if (!obj) return reply("firmware not found", 404);
    return new Response(obj.body, {
      status: 200,
      headers: {
        ...headers,
        "Content-Type": "application/octet-stream",
        "Content-Length": String(obj.size),
      },
    });
  }

  return reply("not found", 404);
}
