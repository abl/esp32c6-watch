// Pure logic: validation, encryption at rest, device format, token and Access checks.
// No Workers-only APIs, so `node --test` covers it.
const enc = new TextEncoder(), dec = new TextDecoder("utf-8", { fatal: true });
const b64 = (s) => Uint8Array.from(atob(s), (c) => c.charCodeAt(0));
const b64url = (s) => b64(s.replace(/-/g, "+").replace(/_/g, "/"));
const hex = (u8) => Array.from(u8, (b) => b.toString(16).padStart(2, "0")).join("");

export const MAX_NETWORKS = 12; // the watch caches this many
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
