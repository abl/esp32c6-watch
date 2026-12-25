import { DurableObject } from "cloudflare:workers";
import {
  accessEmail,
  BadInput,
  checkBuildId,
  checkNotification,
  checkSigil,
  checkTelemetry,
  deviceBody,
  deviceOk,
  seal,
  syncBody,
  unseal,
  upsert,
} from "./core.js";
import { page } from "./page.js";

/** One object holds the whole WiFi list, so edits are strictly ordered. Only ciphertext is stored. */
export class WifiStore extends DurableObject {
  async #load() {
    const blob = await this.ctx.storage.get("list");
    return blob ? unseal(this.env.LIST_KEY, blob) : { rev: 0, list: [] };
  }
  async read() {
    return this.#load();
  }
  // blockConcurrencyWhile: read, encrypt and write must not interleave with another edit.
  async #edit(change) {
    return this.ctx.blockConcurrencyWhile(async () => {
      try {
        const s = await this.#load();
        const next = { rev: s.rev + 1, list: change(s.list) };
        await this.ctx.storage.put("list", await seal(this.env.LIST_KEY, next));
        return { ok: true };
      } catch (e) {
        if (e instanceof BadInput) return { ok: false, error: e.message };
        throw e;
      }
    });
  }
  async upsert(n) {
    return this.#edit((l) => upsert(l, n));
  }
  async remove(id) {
    return this.#edit((l) => l.filter((n) => n.id !== id));
  }
}

/** Fleet telemetry and queued notifications backed by SQLite in a Durable Object. */
export class FleetStore extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    ctx.blockConcurrencyWhile(async () => {
      this.ctx.storage.sql.exec(`
        CREATE TABLE IF NOT EXISTS devices (
          sigil TEXT PRIMARY KEY,
          last_seen INTEGER NOT NULL,
          build INTEGER NOT NULL,
          fw TEXT NOT NULL,
          batt INTEGER NOT NULL,
          mv INTEGER NOT NULL,
          chg INTEGER NOT NULL,
          steps INTEGER NOT NULL,
          uptime INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS notifications (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          created_at INTEGER NOT NULL,
          target TEXT NOT NULL,
          title TEXT NOT NULL,
          body TEXT NOT NULL
        );
      `);
    });
  }

  /** Record a watch's check-in and return up to 4 unseen notifications for it. */
  syncDevice(t) {
    const now = Date.now();
    this.ctx.storage.sql.exec(
      `INSERT INTO devices (sigil, last_seen, build, fw, batt, mv, chg, steps, uptime)
       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
       ON CONFLICT(sigil) DO UPDATE SET
         last_seen = excluded.last_seen,
         build = excluded.build,
         fw = excluded.fw,
         batt = excluded.batt,
         mv = excluded.mv,
         chg = excluded.chg,
         steps = excluded.steps,
         uptime = excluded.uptime`,
      t.sigil,
      now,
      t.build,
      t.fw,
      t.batt,
      t.mv,
      t.chg,
      t.steps,
      t.uptime,
    );
    return this.ctx.storage.sql
      .exec(
        `SELECT id, title, body FROM notifications
         WHERE id > ? AND (target = '*' OR target = ?)
         ORDER BY id ASC LIMIT 4`,
        t.last_nid,
        t.sigil,
      )
      .toArray();
  }

  postNotification({ target, title, body }) {
    const row = this.ctx.storage.sql
      .exec(
        `INSERT INTO notifications (created_at, target, title, body)
         VALUES (?, ?, ?, ?) RETURNING id`,
        Date.now(),
        target,
        title,
        body,
      )
      .one();
    // Keep only the latest 50 notifications so storage stays bounded.
    this.ctx.storage.sql.exec(
      `DELETE FROM notifications WHERE id NOT IN (SELECT id FROM notifications ORDER BY id DESC LIMIT 50)`,
    );
    return { ok: true, id: row.id };
  }

  listFleet() {
    const devices = this.ctx.storage.sql
      .exec(`SELECT sigil, last_seen, build, fw, batt, mv, chg, steps, uptime FROM devices ORDER BY last_seen DESC`)
      .toArray();
    const notifications = this.ctx.storage.sql
      .exec(`SELECT id, created_at, target, title, body FROM notifications ORDER BY id DESC LIMIT 20`)
      .toArray();
    return { devices, notifications };
  }

  clearNotifications() {
    this.ctx.storage.sql.exec(`DELETE FROM notifications`);
    return { ok: true };
  }
}

const HEADERS = { "Cache-Control": "no-store", "X-Content-Type-Options": "nosniff", "Referrer-Policy": "no-referrer", "X-Frame-Options": "DENY" };
const reply = (body, status = 200, type = "text/plain; charset=utf-8", more = {}) =>
  new Response(body, { status, headers: { ...HEADERS, "Content-Type": type, ...more } });
const json = (v, status = 200) => reply(JSON.stringify(v), status, "application/json");

let certs = { at: 0, keys: [] };
async function accessKeys(team) {
  if (Date.now() - certs.at > 3600_000) {
    const r = await fetch(`https://${team}/cdn-cgi/access/certs`);
    if (!r.ok) throw new Error("access certs");
    certs = { at: Date.now(), keys: (await r.json()).keys };
  }
  return certs.keys;
}

/** Read target build id for `sigil` (per-device override, else fleet default) from R2. */
async function resolveTargetBuild(bucket, sigil) {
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

export default {
  async fetch(req, env) {
    const url = new URL(req.url);

    // ==================== Watch endpoints (bearer token) ====================
    if (url.pathname.startsWith("/device/")) {
      if (!(await deviceOk(req.headers.get("Authorization"), env.DEVICE_TOKEN_SHA256))) return reply("denied", 401);

      if (url.pathname === "/device/networks") {
        if (req.method !== "GET") return reply("method", 405);
        const store = env.STORE.getByName("list");
        const s = await store.read(), tag = `"${s.rev}"`;
        if (req.headers.get("If-None-Match") === tag) return new Response(null, { status: 304, headers: { ...HEADERS, ETag: tag } });
        return reply(deviceBody(s), 200, undefined, { ETag: tag });
      }

      if (url.pathname === "/device/sync") {
        if (req.method !== "POST") return reply("method", 405);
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
              ...HEADERS,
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
            !Number.isSafeInteger(offset) || offset < 0 ||
            !Number.isSafeInteger(length) || length < 1 || length > 262144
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
              ...HEADERS,
              "Content-Type": "application/octet-stream",
              "Content-Length": String(actual),
            },
          });
        }

        const obj = await env.OTA_BUCKET.get(`builds/${build}/watch.bin`);
        if (!obj) return reply("firmware not found", 404);
        // Stream straight out of R2 with exact Content-Length (never buffer 5+ MB in Worker RAM).
        return new Response(obj.body, {
          status: 200,
          headers: {
            ...HEADERS,
            "Content-Type": "application/octet-stream",
            "Content-Length": String(obj.size),
          },
        });
      }

      return reply("not found", 404);
    }

    // ==================== Admin endpoints (Cloudflare Access) ====================
    if (url.pathname !== "/admin" && !url.pathname.startsWith("/admin/")) return reply("not found", 404);
    // Access guards /admin at the edge. Verified again here, so a missing or wrong Access setup locks the page.
    const team = env.ACCESS_TEAM_DOMAIN;
    const email = await accessEmail(req.headers.get("Cf-Access-Jwt-Assertion"), { team, aud: env.ACCESS_AUD, keys: () => accessKeys(team) });
    if (!email) return reply("Sign in through Cloudflare Access.", 403);

    if (url.pathname === "/admin" || url.pathname === "/admin/") {
      if (req.method !== "GET") return reply("method", 405);
      const nonce = crypto.randomUUID();
      return reply(page(nonce), 200, "text/html; charset=utf-8", {
        "Content-Security-Policy": `default-src 'none'; script-src 'nonce-${nonce}'; style-src 'nonce-${nonce}'; connect-src 'self'; form-action 'none'; base-uri 'none'; frame-ancestors 'none'`,
      });
    }

    if (url.pathname === "/admin/api/networks") {
      const store = env.STORE.getByName("list");
      if (req.method === "GET") {
        // Passwords are never sent back to the browser.
        const s = await store.read();
        return json(s.list.map(({ id, ssid, psk }) => ({ id, ssid, open: psk === "" })));
      }
      // The Access cookie is sent cross-site, so changes need our own origin and a JSON body.
      if (req.headers.get("Origin") !== url.origin || req.headers.get("Content-Type") !== "application/json") return reply("denied", 403);
      let b;
      try {
        b = JSON.parse((await req.text()).slice(0, 2000));
        if (!b || typeof b !== "object") throw 0;
      } catch {
        return json({ error: "Bad request" }, 400);
      }
      const r = req.method === "PUT" ? await store.upsert({ id: b.id, ssid: b.ssid, psk: b.psk }) : req.method === "DELETE" ? await store.remove(b.id) : null;
      if (!r) return reply("method", 405);
      return r.ok ? json({}) : json({ error: r.error }, 400);
    }

    if (url.pathname === "/admin/api/fleet") {
      if (req.method !== "GET") return reply("method", 405);
      const fleet = env.FLEET.getByName("fleet");
      const data = await fleet.listFleet();
      const otaDefault = await resolveTargetBuild(env.OTA_BUCKET, null);
      return json({ ...data, otaDefault });
    }

    if (url.pathname === "/admin/api/notify") {
      if (req.method !== "POST") return reply("method", 405);
      if (req.headers.get("Origin") !== url.origin || req.headers.get("Content-Type") !== "application/json") return reply("denied", 403);
      let n;
      try {
        n = checkNotification(JSON.parse((await req.text()).slice(0, 1024)));
      } catch (e) {
        return json({ error: e instanceof BadInput ? e.message : "Bad request" }, 400);
      }
      const fleet = env.FLEET.getByName("fleet");
      return json(await fleet.postNotification(n));
    }

    if (url.pathname === "/admin/api/notifications") {
      if (req.method !== "DELETE") return reply("method", 405);
      if (req.headers.get("Origin") !== url.origin) return reply("denied", 403);
      const fleet = env.FLEET.getByName("fleet");
      return json(await fleet.clearNotifications());
    }

    return reply("not found", 404);
  },
};
