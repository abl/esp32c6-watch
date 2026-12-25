import { DurableObject } from "cloudflare:workers";
import { accessEmail, BadInput, deviceBody, deviceOk, seal, unseal, upsert } from "./core.js";
import { page } from "./page.js";

/** One object holds the whole list, so edits are strictly ordered. Only ciphertext is stored. */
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

export default {
  async fetch(req, env) {
    const url = new URL(req.url), store = env.STORE.get(env.STORE.idFromName("list"));

    if (url.pathname === "/device/networks") {
      if (req.method !== "GET") return reply("method", 405);
      if (!(await deviceOk(req.headers.get("Authorization"), env.DEVICE_TOKEN_SHA256))) return reply("denied", 401);
      const s = await store.read(), tag = `"${s.rev}"`;
      if (req.headers.get("If-None-Match") === tag) return new Response(null, { status: 304, headers: { ...HEADERS, ETag: tag } });
      return reply(deviceBody(s), 200, undefined, { ETag: tag });
    }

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
    if (url.pathname !== "/admin/api/networks") return reply("not found", 404);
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
  },
};
