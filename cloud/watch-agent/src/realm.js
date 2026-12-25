// Bedrock Realms presence client, Xbox Live auth (device-code + refresh),
// XUID -> Gamertag resolution, presence diffing, and watch notification formatting.
// Pure web-standard APIs (fetch + Web Crypto) so it runs in both Cloudflare Workers and `node --test`.

import { BadInput } from "./core.js";

export const LIVE_CLIENT_ID = "00000000441cc96b"; // Minecraft Bedrock first-party Live client id
export const LIVE_SCOPE = "service::user.auth.xboxlive.com::MBI_SSL";
export const DEFAULT_CLIENT_VERSION = "1.26.70";

const LIVE_CONNECT_URL = "https://login.live.com/oauth20_connect.srf";
const LIVE_TOKEN_URL = "https://login.live.com/oauth20_token.srf";
const XBL_AUTH_URL = "https://user.auth.xboxlive.com/user/authenticate";
const XSTS_AUTH_URL = "https://xsts.auth.xboxlive.com/xsts/authorize";
const REALMS_BASE_URL = "https://pocket.realms.minecraft.net";
const XBL_PROFILE_URL = "https://profile.xboxlive.com/users/batch/profile/settings";

const REALMS_RELYING_PARTY = "https://pocket.realms.minecraft.net/";
const XBL_RELYING_PARTY = "http://xboxlive.com";

const TOKEN_SKEW_MS = 60_000;

async function fetchWithTimeout(fetchImpl, url, init = {}, timeoutMs = 8_000) {
  const ac = new AbortController();
  const timer = setTimeout(() => ac.abort(), timeoutMs);
  try {
    return await fetchImpl(url, { ...init, signal: ac.signal });
  } finally {
    clearTimeout(timer);
  }
}

async function readErrorSnippet(res) {
  try {
    return (await res.text()).replace(/\s+/g, " ").trim().slice(0, 180);
  } catch {
    return "";
  }
}

// ============================================================================
// Microsoft Live Device Code & Refresh Token Flow
// ============================================================================

/** Step 1: Request a user_code + verification_uri for browser sign-in. */
export async function startDeviceAuth(fetchImpl = fetch) {
  const body = new URLSearchParams({
    client_id: LIVE_CLIENT_ID,
    scope: LIVE_SCOPE,
    response_type: "device_code",
  });
  const res = await fetchWithTimeout(fetchImpl, LIVE_CONNECT_URL, {
    method: "POST",
    headers: { "Content-Type": "application/x-www-form-urlencoded" },
    body: body.toString(),
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok || !data.device_code || !data.user_code) {
    throw new Error(`Microsoft device-code request failed (${res.status}): ${data.error_description || data.error || "unknown"}`);
  }
  const expiresIn = Math.max(60, Number(data.expires_in) || 900);
  const interval = Math.max(3, Number(data.interval) || 5);
  return {
    deviceCode: String(data.device_code),
    userCode: String(data.user_code),
    verificationUri: String(data.verification_uri || "https://www.microsoft.com/link"),
    expiresAt: Date.now() + expiresIn * 1000,
    interval,
  };
}

/** Step 2: Poll Microsoft token endpoint once for device_code completion. */
export async function pollDeviceAuth(deviceCode, fetchImpl = fetch) {
  const body = new URLSearchParams({
    client_id: LIVE_CLIENT_ID,
    device_code: deviceCode,
    grant_type: "urn:ietf:params:oauth:grant-type:device_code",
  });
  const res = await fetchWithTimeout(fetchImpl, LIVE_TOKEN_URL, {
    method: "POST",
    headers: { "Content-Type": "application/x-www-form-urlencoded" },
    body: body.toString(),
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) {
    const err = String(data.error || "");
    if (err === "authorization_pending") return { status: "pending" };
    if (err === "slow_down") return { status: "slow_down" };
    if (err === "expired_token" || err === "authorization_declined" || err === "access_denied") {
      return { status: "expired", error: data.error_description || err };
    }
    throw new Error(`Microsoft token poll failed (${res.status}): ${data.error_description || err || "unknown"}`);
  }
  if (!data.access_token || !data.refresh_token) {
    throw new Error("Microsoft token response missing access_token or refresh_token");
  }
  const expiresIn = Math.max(60, Number(data.expires_in) || 3600);
  return {
    status: "complete",
    accessToken: String(data.access_token),
    refreshToken: String(data.refresh_token),
    expiresAt: Date.now() + expiresIn * 1000,
  };
}

/** Refresh an expired Microsoft Live access token using the stored refresh token. */
export async function refreshLiveToken(refreshToken, fetchImpl = fetch) {
  const body = new URLSearchParams({
    client_id: LIVE_CLIENT_ID,
    scope: LIVE_SCOPE,
    grant_type: "refresh_token",
    refresh_token: refreshToken,
  });
  const res = await fetchWithTimeout(fetchImpl, LIVE_TOKEN_URL, {
    method: "POST",
    headers: { "Content-Type": "application/x-www-form-urlencoded" },
    body: body.toString(),
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok || !data.access_token) {
    throw new Error(`Microsoft token refresh failed (${res.status}): ${data.error_description || data.error || "re-sign in required"}`);
  }
  const expiresIn = Math.max(60, Number(data.expires_in) || 3600);
  return {
    accessToken: String(data.access_token),
    refreshToken: String(data.refresh_token || refreshToken),
    expiresAt: Date.now() + expiresIn * 1000,
  };
}

// ============================================================================
// Xbox Live (XBL) & XSTS Token Exchange
// ============================================================================

/** Exchange a Microsoft Live access token for an Xbox Live User Token + user hash (uhs). */
export async function authenticateXboxLive(liveAccessToken, fetchImpl = fetch) {
  const res = await fetchWithTimeout(fetchImpl, XBL_AUTH_URL, {
    method: "POST",
    headers: { "Content-Type": "application/json", Accept: "application/json" },
    body: JSON.stringify({
      RelyingParty: "http://auth.xboxlive.com",
      TokenType: "JWT",
      Properties: {
        AuthMethod: "RPS",
        SiteName: "user.auth.xboxlive.com",
        RpsTicket: `t=${liveAccessToken}`,
      },
    }),
  });
  if (!res.ok) {
    throw new Error(`Xbox Live auth failed (${res.status}): ${await readErrorSnippet(res)}`);
  }
  const data = await res.json();
  const uhs = data?.DisplayClaims?.xui?.[0]?.uhs;
  if (!data?.Token || !uhs) throw new Error("Xbox Live auth returned incomplete token");
  return {
    token: String(data.Token),
    uhs: String(uhs),
    expiresAt: data.NotAfter ? Date.parse(data.NotAfter) : Date.now() + 12 * 3600_000,
  };
}

/** Exchange an XBL User Token for an XSTS token scoped to `relyingParty`. */
export async function authorizeXsts(xblToken, relyingParty, fetchImpl = fetch) {
  const res = await fetchWithTimeout(fetchImpl, XSTS_AUTH_URL, {
    method: "POST",
    headers: { "Content-Type": "application/json", Accept: "application/json" },
    body: JSON.stringify({
      RelyingParty: relyingParty,
      TokenType: "JWT",
      Properties: {
        SandboxId: "RETAIL",
        UserTokens: [xblToken],
      },
    }),
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok || !data?.Token) {
    const xerr = data?.XErr ? ` (XErr ${data.XErr})` : "";
    throw new Error(`XSTS auth failed (${res.status})${xerr}: ${data?.Message || "unauthorized"}`);
  }
  const xui = data?.DisplayClaims?.xui?.[0] ?? {};
  return {
    token: String(data.Token),
    uhs: String(xui.uhs || ""),
    xuid: xui.xid ? String(xui.xid) : "",
    gamertag: xui.gtg ? String(xui.gtg) : "",
    expiresAt: data.NotAfter ? Date.parse(data.NotAfter) : Date.now() + 12 * 3600_000,
  };
}

/** Ensure fresh XBL + XSTS tokens (mutates and returns an updated token cache). */
export async function ensureAuthTokens(auth, { needProfile = false, now = Date.now(), fetchImpl = fetch } = {}) {
  if (!auth?.refreshToken) throw new Error("Microsoft account not connected");
  const next = { ...auth };
  let changed = false;

  if (!next.accessToken || (next.accessExpiresAt || 0) <= now + TOKEN_SKEW_MS) {
    const refreshed = await refreshLiveToken(next.refreshToken, fetchImpl);
    next.accessToken = refreshed.accessToken;
    next.refreshToken = refreshed.refreshToken;
    next.accessExpiresAt = refreshed.expiresAt;
    // Invalidate downstream Xbox tokens so they refresh against the new Live token if needed.
    changed = true;
  }

  if (!next.xblToken || !next.xblUhs || (next.xblExpiresAt || 0) <= now + TOKEN_SKEW_MS) {
    const xbl = await authenticateXboxLive(next.accessToken, fetchImpl);
    next.xblToken = xbl.token;
    next.xblUhs = xbl.uhs;
    next.xblExpiresAt = xbl.expiresAt;
    changed = true;
  }

  if (!next.realmsXsts || (next.realmsXstsExpiresAt || 0) <= now + TOKEN_SKEW_MS) {
    const xsts = await authorizeXsts(next.xblToken, REALMS_RELYING_PARTY, fetchImpl);
    next.realmsXsts = xsts.token;
    if (xsts.uhs) next.xblUhs = xsts.uhs;
    next.realmsXstsExpiresAt = xsts.expiresAt;
    changed = true;
  }

  if (needProfile && (!next.profileXsts || (next.profileXstsExpiresAt || 0) <= now + TOKEN_SKEW_MS)) {
    const xsts = await authorizeXsts(next.xblToken, XBL_RELYING_PARTY, fetchImpl);
    next.profileXsts = xsts.token;
    if (xsts.uhs) next.xblUhs = xsts.uhs;
    if (xsts.xuid) next.ownerXuid = xsts.xuid;
    if (xsts.gamertag) next.ownerGamertag = xsts.gamertag;
    next.profileXstsExpiresAt = xsts.expiresAt;
    changed = true;
  }

  return { auth: next, changed };
}

// ============================================================================
// Bedrock Realms & Xbox Live Profile APIs
// ============================================================================

function realmsHeaders(uhs, xstsToken, clientVersion) {
  return {
    Authorization: `XBL3.0 x=${uhs};${xstsToken}`,
    "Client-Version": clientVersion || DEFAULT_CLIENT_VERSION,
    "User-Agent": "MCPE/UWP",
    Accept: "application/json",
  };
}

/** Fetch all Realms accessible to the authenticated Bedrock account. */
export async function fetchBedrockWorlds({ uhs, realmsXsts, clientVersion }, fetchImpl = fetch) {
  const res = await fetchWithTimeout(fetchImpl, `${REALMS_BASE_URL}/worlds`, {
    method: "GET",
    headers: realmsHeaders(uhs, realmsXsts, clientVersion),
  });
  if (!res.ok) {
    throw new Error(`Realms /worlds failed (${res.status}): ${await readErrorSnippet(res)}`);
  }
  const data = await res.json();
  const servers = Array.isArray(data?.servers) ? data.servers : [];
  return servers.map((s) => ({
    id: String(s.id ?? ""),
    name: String(s.name ?? "Minecraft Realm"),
    state: String(s.state ?? ""),
    owner: String(s.owner ?? ""),
    ownerUUID: String(s.ownerUUID ?? ""),
    maxPlayers: Number(s.maxPlayers ?? 10),
    expired: Boolean(s.expired),
    players: Array.isArray(s.players) ? s.players : [],
  }));
}

/** Fetch live online players across owned Bedrock Realms. */
export async function fetchLivePlayers({ uhs, realmsXsts, clientVersion }, fetchImpl = fetch) {
  const res = await fetchWithTimeout(fetchImpl, `${REALMS_BASE_URL}/activities/live/players`, {
    method: "GET",
    headers: realmsHeaders(uhs, realmsXsts, clientVersion),
  });
  if (!res.ok) {
    throw new Error(`Realms /activities/live/players failed (${res.status}): ${await readErrorSnippet(res)}`);
  }
  const data = await res.json();
  // Realms returns `{ servers: [{ id, players: [{ uuid, name?, ... }] }] }` or occasionally an array.
  const servers = Array.isArray(data?.servers) ? data.servers : Array.isArray(data) ? data : [];
  return servers.map((s) => ({
    serverId: String(s.id ?? s.serverId ?? ""),
    players: extractPlayersFromList(s.players),
  }));
}

/** Extract normalized `{ xuid, name }` entries from a Realms player array. */
export function extractPlayersFromList(rawPlayers) {
  if (!Array.isArray(rawPlayers)) return [];
  const seen = new Set();
  const out = [];
  for (const p of rawPlayers) {
    if (!p) continue;
    // Some endpoints return player objects with `online: false` in `/worlds`; only treat
    // explicit `online === false` as offline.
    if (typeof p === "object" && p.online === false) continue;
    const xuid = String(typeof p === "string" ? p : (p.uuid ?? p.xuid ?? p.id ?? "")).trim();
    if (!xuid || seen.has(xuid)) continue;
    seen.add(xuid);
    const name = typeof p === "object" ? String(p.name ?? p.username ?? p.gamertag ?? "").trim() : "";
    out.push({ xuid, name });
  }
  return out;
}

/** Resolve unknown Xbox User IDs (XUIDs) to Gamertags in one batch request. */
export async function lookupGamertags({ uhs, profileXsts, xuids }, fetchImpl = fetch) {
  const numericXuids = [...new Set(xuids.filter((x) => /^\d{6,24}$/.test(String(x))))];
  if (!numericXuids.length) return {};
  const res = await fetchWithTimeout(fetchImpl, XBL_PROFILE_URL, {
    method: "POST",
    headers: {
      Authorization: `XBL3.0 x=${uhs};${profileXsts}`,
      "Content-Type": "application/json",
      Accept: "application/json",
      "x-xbl-contract-version": "2",
    },
    body: JSON.stringify({
      userIds: numericXuids,
      settings: ["Gamertag"],
    }),
  });
  if (!res.ok) return {};
  const data = await res.json().catch(() => ({}));
  const map = {};
  for (const u of data?.profileUsers ?? []) {
    const id = String(u?.id ?? "");
    const gt = (u?.settings ?? []).find((s) => s?.id === "Gamertag")?.value;
    if (id && gt) map[id] = String(gt).trim();
  }
  return map;
}

// ============================================================================
// Pure Presence Diffing, Config Validation, and Watch Formatting
// ============================================================================

/** Pick the active online players for the configured Realm (or first owned/matching server). */
export function selectRealmPlayers({ liveServers, worlds = [], realmId = "" }) {
  const wantId = String(realmId || "").trim();
  let matchedLive = null;
  if (wantId) {
    matchedLive = liveServers.find((s) => s.serverId === wantId) || null;
  } else {
    matchedLive = liveServers[0] || null;
  }

  let matchedWorld = null;
  const effectiveId = wantId || matchedLive?.serverId || "";
  if (effectiveId) {
    matchedWorld = worlds.find((w) => w.id === effectiveId) || null;
  } else if (worlds.length) {
    matchedWorld = worlds[0];
  }

  // Prefer live/players list; fall back to `worlds[].players` filtered to online if live list omitted the server.
  const players = matchedLive
    ? matchedLive.players
    : matchedWorld
      ? extractPlayersFromList(matchedWorld.players.filter((p) => p && p.online === true))
      : [];

  return {
    realmId: effectiveId || matchedWorld?.id || "",
    realmName: matchedWorld?.name || "Minecraft Realm",
    players,
  };
}

/**
 * Diff previous online map (`Map<xuid, { online, joinedAt, lastNotifiedAt }>`) against
 * current online XUIDs.
 *
 * When `seeded` is false (first successful poll after setup), joins are recorded silently
 * without emitting alerts so enabling monitoring doesn't flood watches.
 */
export function diffPresence({ prevByXuid, currentPlayers, now = Date.now(), cooldownSec = 180, seeded = true }) {
  const cooldownMs = Math.max(0, Number(cooldownSec) || 0) * 1000;
  const nextSet = new Set(currentPlayers.map((p) => p.xuid));
  const joinedToNotify = [];
  const leftToNotify = [];
  const active = [];

  for (const p of currentPlayers) {
    const prev = prevByXuid.get(p.xuid);
    const wasOnline = Boolean(prev?.online);
    const joinedAt = wasOnline && prev?.joinedAt ? prev.joinedAt : now;
    const lastNotifiedAt = prev?.lastNotifiedAt || 0;
    const shouldNotify = seeded && !wasOnline && now - lastNotifiedAt >= cooldownMs;
    if (shouldNotify) joinedToNotify.push(p.xuid);
    active.push({
      xuid: p.xuid,
      name: p.name,
      joinedAt,
      lastNotifiedAt: shouldNotify ? now : lastNotifiedAt,
    });
  }

  const wentOffline = [];
  for (const [xuid, prev] of prevByXuid.entries()) {
    if (prev.online && !nextSet.has(xuid)) {
      wentOffline.push(xuid);
      if (seeded) leftToNotify.push(xuid);
    }
  }

  return { active, wentOffline, joinedToNotify, leftToNotify };
}

/** Keep printable ASCII only and strip `|` / control chars (matches watch `notify.rs` & `wifi-list`). */
export function sanitizeWatchText(raw, maxLen) {
  const cleaned = String(raw ?? "")
    .replace(/\|/g, "/")
    .replace(/[\r\n\t]+/g, " ")
    .replace(/[^\x20-\x7e]/g, "")
    .replace(/\s+/g, " ")
    .trim();
  if (cleaned.length <= maxLen) return cleaned;
  return cleaned.slice(0, Math.max(0, maxLen - 3)).trimEnd() + "...";
}

/** Join names naturally: "Sam", "Sam and Maya", "Sam, Maya and 2 more". */
export function joinNames(names) {
  const clean = names.map((n) => String(n || "").trim()).filter(Boolean);
  if (!clean.length) return "Someone";
  if (clean.length === 1) return clean[0];
  if (clean.length === 2) return `${clean[0]} and ${clean[1]}`;
  return `${clean[0]}, ${clean[1]} and ${clean.length - 2} more`;
}

/** Build a watch-safe `{ title, body }` notification for join/leave events. */
export function formatPresenceNotification({ event, names, realmName }) {
  const title = sanitizeWatchText(realmName || "Minecraft", 32) || "Minecraft";
  const who = joinNames(names);
  const verb = event === "leave" ? "left the Realm" : "joined the Realm";
  const body = sanitizeWatchText(`${who} ${verb}`, 96) || "Realm activity";
  return { title, body };
}

/** Parse comma-separated notification targets ("*" or sigils like "eldritch-lantern, mythic-throne"). */
export function parseNotifyTargets(raw) {
  const s = String(raw ?? "*").trim();
  if (!s || s === "*") return ["*"];
  const out = [];
  for (const part of s.split(",")) {
    const t = part.trim().toLowerCase();
    if (/^[a-z0-9][a-z0-9-]{0,31}$/.test(t) && !out.includes(t)) out.push(t);
  }
  return out.length ? out : ["*"];
}

/** Validate Realm settings saved from /admin. */
export function validateRealmConfig(input, existing = {}) {
  if (!input || typeof input !== "object") throw new BadInput("Config object required");
  const enabled = Boolean(input.enabled ?? existing.enabled ?? false);
  const realmId = String(input.realmId ?? existing.realmId ?? "").trim().slice(0, 64);
  if (realmId && !/^[a-zA-Z0-9_-]+$/.test(realmId)) throw new BadInput("Invalid realmId");
  const realmName = String(input.realmName ?? existing.realmName ?? "Minecraft Realm").trim().slice(0, 48) || "Minecraft Realm";
  const clientVersion = String(input.clientVersion ?? existing.clientVersion ?? DEFAULT_CLIENT_VERSION).trim().slice(0, 24) || DEFAULT_CLIENT_VERSION;
  if (!/^[0-9]+(\.[0-9]+){1,3}$/.test(clientVersion)) {
    throw new BadInput("clientVersion must look like 1.26.70");
  }
  const notifyEnabled = Boolean(input.notifyEnabled ?? existing.notifyEnabled ?? true);
  const notifyLeaves = Boolean(input.notifyLeaves ?? existing.notifyLeaves ?? false);
  const rawTarget = String(input.notifyTarget ?? existing.notifyTarget ?? "*").trim();
  const notifyTarget = rawTarget === "*" || !rawTarget ? "*" : parseNotifyTargets(rawTarget).join(",");
  const cooldownSec = Number(input.cooldownSec ?? existing.cooldownSec ?? 180);
  if (!Number.isInteger(cooldownSec) || cooldownSec < 0 || cooldownSec > 3600) {
    throw new BadInput("cooldownSec must be an integer from 0 to 3600");
  }
  return {
    enabled,
    realmId,
    realmName,
    clientVersion,
    notifyEnabled,
    notifyLeaves,
    notifyTarget,
    cooldownSec,
  };
}

/** Format a player's best display name (parent nickname > gamertag > fallback). */
export function displayPlayerName(player) {
  return (player?.nickname || player?.gamertag || "A player").trim();
}

/** Format Realm status for the WatchAgent `get_minecraft_realm` LLM tool. */
export function formatRealmToolResult({ connected, enabled, realmName, onlinePlayers, lastOkAt, lastError, now = Date.now() }) {
  if (!connected) {
    return {
      ok: false,
      connected: false,
      error: "The Minecraft Realm is not connected yet. Ask a parent to connect it in the admin console.",
    };
  }
  const list = (onlinePlayers ?? []).map((p) => ({
    name: displayPlayerName(p),
    minutes_online: p.joinedAt ? Math.max(0, Math.round((now - p.joinedAt) / 60_000)) : 0,
  }));
  const updatedSecondsAgo = lastOkAt ? Math.max(0, Math.round((now - lastOkAt) / 1000)) : null;
  return {
    ok: true,
    connected: true,
    polling_enabled: Boolean(enabled),
    realm_name: realmName || "Minecraft Realm",
    online_count: list.length,
    online_players: list,
    updated_seconds_ago: updatedSecondsAgo,
    ...(lastError && updatedSecondsAgo === null ? { note: "Could not reach Minecraft Realms just now." } : {}),
  };
}
