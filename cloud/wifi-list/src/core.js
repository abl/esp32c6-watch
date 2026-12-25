// Pure logic: validation, encryption at rest, device formats, token and Access checks.
// No Workers-only APIs, so `node --test` covers it.
const enc = new TextEncoder(), dec = new TextDecoder("utf-8", { fatal: true });
const b64 = (s) => Uint8Array.from(atob(s), (c) => c.charCodeAt(0));
const b64url = (s) => b64(s.replace(/-/g, "+").replace(/_/g, "/"));
const hex = (u8) => Array.from(u8, (b) => b.toString(16).padStart(2, "0")).join("");

export const MAX_NETWORKS = 12; // the watch caches this many
export const NOTIFY_TITLE_MAX = 32;
export const NOTIFY_BODY_MAX = 96;
export class BadInput extends Error {}

/** SSID: 1-32 bytes. PSK: empty (open network) or 8-63 printable ASCII, the WPA passphrase rule. */
export function checkNetwork(ssid, psk) {
  if (typeof ssid !== "string" || !ssid.isWellFormed()) throw new BadInput("SSID is not valid text");
  const n = enc.encode(ssid).length;
  if (n < 1 || n > 32) throw new BadInput("SSID must be 1 to 32 bytes");
  if (/[\u0000-\u001f\u007f]/.test(ssid)) throw new BadInput("SSID has control characters");
  if (typeof psk !== "string") throw new BadInput("Password is missing");
  if (psk !== "" && !/^[\x20-\x7e]{8,63}$/.test(psk)) throw new BadInput("Password must be 8 to 63 plain characters, or empty for an open network");
}

/** Add (no id) or edit (id). An edit without `psk` keeps the stored one. Returns a new list. */
export function upsert(list, { id, ssid, psk }) {
  const old = id === undefined ? undefined : list.find((n) => n.id === id);
  if (id !== undefined && !old) throw new BadInput("That network no longer exists");
  const next = { id: old?.id ?? crypto.randomUUID(), ssid, psk: psk ?? old?.psk };
  checkNetwork(next.ssid, next.psk);
  if (list.some((n) => n.id !== next.id && n.ssid === ssid)) throw new BadInput("That SSID is already in the list");
  if (!old && list.length >= MAX_NETWORKS) throw new BadInput(`The list holds at most ${MAX_NETWORKS} networks`);
  return old ? list.map((n) => (n.id === id ? next : n)) : [...list, next];
}

/** Watch sigil: 1-32 lowercase ASCII letters, digits, or hyphens (e.g. "eldritch-lantern"). */
export function checkSigil(s) {
  if (typeof s !== "string" || !/^[a-z0-9][a-z0-9-]{0,31}$/.test(s)) throw new BadInput("Invalid watch sigil");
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

const AAD = enc.encode("watch-wifi-list/v1");
const listKey = (k) => {
  const raw = b64(k);
  if (raw.length !== 32) throw new Error("LIST_KEY must be 32 bytes");
  return crypto.subtle.importKey("raw", raw, "AES-GCM", false, ["encrypt", "decrypt"]);
};
export async function seal(key, state) {
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const ct = await crypto.subtle.encrypt({ name: "AES-GCM", iv, additionalData: AAD }, await listKey(key), enc.encode(JSON.stringify(state)));
  return { iv, ct: new Uint8Array(ct) };
}
export async function unseal(key, { iv, ct }) {
  return JSON.parse(dec.decode(await crypto.subtle.decrypt({ name: "AES-GCM", iv, additionalData: AAD }, await listKey(key), ct)));
}

/** What the watch reads: "wifi1 <rev>\n", then "<hex ssid> <hex psk or ->\n" per network. */
export const deviceBody = ({ rev, list }) =>
  `wifi1 ${rev}\n` + list.map((n) => `${hex(enc.encode(n.ssid))} ${hex(enc.encode(n.psk)) || "-"}\n`).join("");

/** Bearer check against a stored SHA-256, comparing every byte. Unset secret: always false. */
export async function deviceOk(header, wantHex) {
  const m = /^Bearer ([\x21-\x7e]{32,128})$/.exec(header ?? "");
  if (!m || !/^[0-9a-f]{64}$/.test(wantHex ?? "")) return false;
  const got = hex(new Uint8Array(await crypto.subtle.digest("SHA-256", enc.encode(m[1]))));
  let diff = 0;
  for (let i = 0; i < 64; i++) diff |= got.charCodeAt(i) ^ wantHex.charCodeAt(i);
  return diff === 0;
}

/** Verify a Cloudflare Access JWT. Returns the email, or null. Unset config: always null. */
export async function accessEmail(jwt, { team, aud, keys, now = Date.now() / 1000 }) {
  if (!jwt || !team || !aud) return null;
  try {
    const [h, p, s, extra] = jwt.split(".");
    if (!s || extra !== undefined) return null;
    const head = JSON.parse(dec.decode(b64url(h))), claims = JSON.parse(dec.decode(b64url(p)));
    if (head.alg !== "RS256") return null;
    const jwk = (await keys()).find((k) => k.kid === head.kid && k.kty === "RSA");
    if (!jwk) return null;
    const key = await crypto.subtle.importKey("jwk", { kty: "RSA", n: jwk.n, e: jwk.e }, { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" }, false, ["verify"]);
    if (!(await crypto.subtle.verify("RSASSA-PKCS1-v1_5", key, b64url(s), enc.encode(`${h}.${p}`)))) return null;
    const auds = [claims.aud].flat();
    if (claims.iss !== `https://${team}` || !auds.includes(aud)) return null;
    if (!(claims.exp > now) || (claims.nbf ?? 0) > now + 60) return null;
    return typeof claims.email === "string" && claims.email ? claims.email : null;
  } catch {
    return null;
  }
}
