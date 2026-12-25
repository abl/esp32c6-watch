import test from "node:test";
import assert from "node:assert/strict";
import {
  diffPresence,
  ensureAuthTokens,
  extractPlayersFromList,
  fetchBedrockWorlds,
  fetchLivePlayers,
  formatPresenceNotification,
  formatRealmToolResult,
  joinNames,
  lookupGamertags,
  parseNotifyTargets,
  pollDeviceAuth,
  sanitizeWatchText,
  selectRealmPlayers,
  startDeviceAuth,
  validateRealmConfig,
} from "../src/realm.js";
import { executeTool, toolDefinitionsFor } from "../src/tools.js";
import { BadInput, validateProfile } from "../src/core.js";

function mockJsonResponse(body, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

test("startDeviceAuth and pollDeviceAuth handle pending and completion", async () => {
  const calls = [];
  const fakeFetch = async (url, init) => {
    calls.push({ url, body: init.body });
    if (url.includes("oauth20_connect.srf")) {
      return mockJsonResponse({
        device_code: "dev-123",
        user_code: "ABCD1234",
        verification_uri: "https://www.microsoft.com/link",
        expires_in: 900,
        interval: 5,
      });
    }
    if (calls.length === 2) {
      return mockJsonResponse({ error: "authorization_pending" }, 400);
    }
    return mockJsonResponse({
      access_token: "live-acc",
      refresh_token: "live-ref",
      expires_in: 3600,
    });
  };

  const flow = await startDeviceAuth(fakeFetch);
  assert.equal(flow.userCode, "ABCD1234");
  assert.equal(flow.deviceCode, "dev-123");

  const pending = await pollDeviceAuth(flow.deviceCode, fakeFetch);
  assert.equal(pending.status, "pending");

  const done = await pollDeviceAuth(flow.deviceCode, fakeFetch);
  assert.equal(done.status, "complete");
  assert.equal(done.refreshToken, "live-ref");
});

test("ensureAuthTokens chains Live refresh -> XBL -> Realms & Profile XSTS and caches", async () => {
  const seen = [];
  const fakeFetch = async (url, init) => {
    seen.push(url);
    if (url.includes("oauth20_token.srf")) {
      return mockJsonResponse({ access_token: "acc-1", refresh_token: "ref-2", expires_in: 3600 });
    }
    if (url.includes("user.auth.xboxlive.com")) {
      const payload = JSON.parse(init.body);
      assert.equal(payload.Properties.RpsTicket, "t=acc-1");
      return mockJsonResponse({
        Token: "xbl-tok",
        NotAfter: new Date(Date.now() + 3600_000).toISOString(),
        DisplayClaims: { xui: [{ uhs: "uhs-999" }] },
      });
    }
    if (url.includes("xsts.auth.xboxlive.com")) {
      const payload = JSON.parse(init.body);
      const isProfile = payload.RelyingParty === "http://xboxlive.com";
      return mockJsonResponse({
        Token: isProfile ? "xsts-profile" : "xsts-realms",
        NotAfter: new Date(Date.now() + 3600_000).toISOString(),
        DisplayClaims: { xui: [{ uhs: "uhs-999", xid: "2535459632708673", gtg: "DadCraft" }] },
      });
    }
    throw new Error(`Unexpected URL: ${url}`);
  };

  const now = Date.now();
  const r1 = await ensureAuthTokens({ refreshToken: "ref-1" }, { needProfile: true, now, fetchImpl: fakeFetch });
  assert.equal(r1.changed, true);
  assert.equal(r1.auth.refreshToken, "ref-2");
  assert.equal(r1.auth.xblUhs, "uhs-999");
  assert.equal(r1.auth.realmsXsts, "xsts-realms");
  assert.equal(r1.auth.profileXsts, "xsts-profile");
  assert.equal(r1.auth.ownerGamertag, "DadCraft");
  assert.equal(seen.length, 4);

  // Second call within TTL uses cache without any HTTP requests.
  const r2 = await ensureAuthTokens(r1.auth, { needProfile: true, now: now + 10_000, fetchImpl: fakeFetch });
  assert.equal(r2.changed, false);
  assert.equal(seen.length, 4);
});

test("fetchBedrockWorlds, fetchLivePlayers, and lookupGamertags parse Bedrock payloads", async () => {
  const fakeFetch = async (url, init) => {
    if (url.endsWith("/worlds")) {
      assert.equal(init.headers["Client-Version"], "1.26.70");
      assert.equal(init.headers["User-Agent"], "MCPE/UWP");
      assert.equal(init.headers.Authorization, "XBL3.0 x=uhs-1;realms-tok");
      return mockJsonResponse({
        servers: [
          {
            id: 4242,
            name: "Family Realm",
            state: "OPEN",
            owner: "DadCraft",
            ownerUUID: "10000001",
            maxPlayers: 10,
            expired: false,
            players: [{ uuid: "2535459632708673", online: true }],
          },
        ],
      });
    }
    if (url.endsWith("/activities/live/players")) {
      return mockJsonResponse({
        servers: [
          {
            id: 4242,
            players: [
              { uuid: "2535459632708673" },
              { uuid: "2535439361006376", name: "MayaCraft" },
            ],
          },
        ],
      });
    }
    if (url.includes("profile.xboxlive.com")) {
      const body = JSON.parse(init.body);
      assert.deepEqual(body.userIds, ["2535459632708673"]);
      return mockJsonResponse({
        profileUsers: [
          { id: "2535459632708673", settings: [{ id: "Gamertag", value: "SamBuilder" }] },
        ],
      });
    }
    throw new Error(`Unexpected URL: ${url}`);
  };

  const worlds = await fetchBedrockWorlds({ uhs: "uhs-1", realmsXsts: "realms-tok", clientVersion: "1.26.70" }, fakeFetch);
  assert.equal(worlds.length, 1);
  assert.equal(worlds[0].id, "4242");

  const live = await fetchLivePlayers({ uhs: "uhs-1", realmsXsts: "realms-tok", clientVersion: "1.26.70" }, fakeFetch);
  const picked = selectRealmPlayers({ liveServers: live, worlds, realmId: "4242" });
  assert.equal(picked.realmName, "Family Realm");
  assert.equal(picked.players.length, 2);

  const gts = await lookupGamertags({ uhs: "uhs-1", profileXsts: "prof-tok", xuids: ["2535459632708673", "not-numeric"] }, fakeFetch);
  assert.deepEqual(gts, { "2535459632708673": "SamBuilder" });
});

test("diffPresence suppresses initial seed flood and enforces per-player re-join cooldown", () => {
  const t0 = 1_000_000;
  // Unseeded first poll records online players without alerting.
  const seed = diffPresence({
    prevByXuid: new Map(),
    currentPlayers: [{ xuid: "111", name: "Sam" }],
    now: t0,
    cooldownSec: 180,
    seeded: false,
  });
  assert.equal(seed.active.length, 1);
  assert.deepEqual(seed.joinedToNotify, []);

  // Second poll: player 222 joins -> notify 222 only.
  const map1 = new Map([["111", { online: true, joinedAt: t0, lastNotifiedAt: 0 }]]);
  const d2 = diffPresence({
    prevByXuid: map1,
    currentPlayers: [
      { xuid: "111", name: "Sam" },
      { xuid: "222", name: "Maya" },
    ],
    now: t0 + 60_000,
    cooldownSec: 180,
    seeded: true,
  });
  assert.deepEqual(d2.joinedToNotify, ["222"]);

  // Player 222 drops and reconnects 30s later (within 180s cooldown) -> no duplicate alert.
  const map2 = new Map([
    ["111", { online: true, joinedAt: t0, lastNotifiedAt: 0 }],
    ["222", { online: false, joinedAt: t0 + 60_000, lastNotifiedAt: t0 + 60_000 }],
  ]);
  const d3 = diffPresence({
    prevByXuid: map2,
    currentPlayers: [
      { xuid: "111", name: "Sam" },
      { xuid: "222", name: "Maya" },
    ],
    now: t0 + 90_000,
    cooldownSec: 180,
    seeded: true,
  });
  assert.deepEqual(d3.joinedToNotify, []);

  // Player 111 leaves -> reported in wentOffline and leftToNotify.
  const d4 = diffPresence({
    prevByXuid: map1,
    currentPlayers: [],
    now: t0 + 300_000,
    cooldownSec: 180,
    seeded: true,
  });
  assert.deepEqual(d4.wentOffline, ["111"]);
  assert.deepEqual(d4.leftToNotify, ["111"]);
});

test("notification formatting sanitizes pipes, non-ASCII, and enforces watch byte caps", () => {
  assert.equal(sanitizeWatchText("Hello | 🎮 World\n!", 32), "Hello / World !");
  assert.equal(joinNames(["Sam"]), "Sam");
  assert.equal(joinNames(["Sam", "Maya"]), "Sam and Maya");
  assert.equal(joinNames(["Sam", "Maya", "Leo", "Zoe"]), "Sam, Maya and 2 more");

  const n = formatPresenceNotification({
    event: "join",
    names: ["Sam", "Maya"],
    realmName: "Family | Craft ⛏️ Realm",
  });
  assert.equal(n.title, "Family / Craft Realm");
  assert.equal(n.body, "Sam and Maya joined the Realm");
  assert.ok(n.title.length <= 32);
  assert.ok(n.body.length <= 96);
  assert.doesNotMatch(n.title + n.body, /\|/);
});

test("validateRealmConfig and parseNotifyTargets guard bad inputs", () => {
  const cfg = validateRealmConfig({
    enabled: true,
    realmId: "12345",
    realmName: "Kids Realm",
    clientVersion: "1.26.70",
    notifyTarget: "Eldritch-Lantern, mythic-throne",
    cooldownSec: 120,
  });
  assert.equal(cfg.notifyTarget, "eldritch-lantern,mythic-throne");
  assert.deepEqual(parseNotifyTargets(cfg.notifyTarget), ["eldritch-lantern", "mythic-throne"]);
  assert.deepEqual(parseNotifyTargets("*"), ["*"]);

  assert.throws(() => validateRealmConfig({ clientVersion: "bad-ver" }), BadInput);
  assert.throws(() => validateRealmConfig({ cooldownSec: -5 }), BadInput);
  assert.throws(() => validateRealmConfig({ realmId: "../evil" }), BadInput);
});

test("get_minecraft_realm tool integrates cleanly with WatchAgent tool allowlist", async () => {
  const profile = validateProfile({ nickname: "Sam", role: "child" });
  const defs = toolDefinitionsFor(profile);
  assert.ok(defs.some((d) => d.function.name === "get_minecraft_realm"));

  const fakeMonitor = {
    async getStatusForTool() {
      return formatRealmToolResult({
        connected: true,
        enabled: true,
        realmName: "Family Realm",
        onlinePlayers: [{ xuid: "1", gamertag: "MayaCraft", nickname: "Maya", joinedAt: Date.now() - 12 * 60_000 }],
        lastOkAt: Date.now() - 5000,
        lastError: "",
      });
    },
  };

  const res = await executeTool("get_minecraft_realm", "{}", {
    profile,
    agent: null,
    realmMonitor: fakeMonitor,
    turnId: "t1",
    traceId: "tr1",
    withSpan: (_n, _a, fn) => fn(null),
  });
  assert.equal(res.ok, true);
  assert.equal(res.online_count, 1);
  assert.equal(res.online_players[0].name, "Maya");
  assert.equal(res.online_players[0].minutes_online, 12);

  // Deduplicates and respects explicit online === false
  const extracted = extractPlayersFromList([
    { uuid: "1", name: "A", online: true },
    { uuid: "1", name: "A", online: true },
    { uuid: "2", name: "B", online: false },
  ]);
  assert.deepEqual(extracted, [{ xuid: "1", name: "A" }]);
});
