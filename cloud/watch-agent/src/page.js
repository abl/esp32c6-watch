// Parent admin console served at /admin behind Cloudflare Access.
// Zero external dependencies; strict nonce CSP.

import { DEFAULT_LAT, DEFAULT_LOCATION, DEFAULT_LON, DEFAULT_TIMEZONE } from "./core.js";

const esc = (s) =>
  String(s ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");

export function page(nonce, { parentEmail = "", honeycombUrlTemplate = "" } = {}) {
  const cfg = JSON.stringify({
    parentEmail,
    honeycombUrlTemplate,
    defaultTimezone: DEFAULT_TIMEZONE,
    defaultLocation: DEFAULT_LOCATION,
    defaultLat: DEFAULT_LAT,
    defaultLon: DEFAULT_LON,
  }).replace(/</g, "\\u003c");
  return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Watch Agent — Parent Console</title>
<style nonce="${nonce}">
  :root { --bg:#0f1216; --card:#171c23; --muted:#93a1b3; --fg:#e8eef5; --line:#27313d; --accent:#f59e0b; --danger:#ef4444; --ok:#22c55e; --warn:#eab308; }
  * { box-sizing:border-box; }
  body { margin:0; font:14px/1.5 -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif; background:var(--bg); color:var(--fg); }
  header { display:flex; align-items:center; justify-content:space-between; padding:14px 20px; border-bottom:1px solid var(--line); background:var(--card); }
  header h1 { margin:0; font-size:17px; letter-spacing:.2px; }
  .who { color:var(--muted); font-size:12px; }
  nav { display:flex; gap:8px; padding:12px 20px; border-bottom:1px solid var(--line); flex-wrap:wrap; }
  nav button { background:transparent; color:var(--muted); border:1px solid var(--line); padding:7px 14px; border-radius:8px; cursor:pointer; font-weight:600; }
  nav button.active { background:var(--accent); color:#111; border-color:var(--accent); }
  main { max-width:1080px; margin:0 auto; padding:20px; }
  .card { background:var(--card); border:1px solid var(--line); border-radius:10px; padding:16px; margin-bottom:16px; }
  h2 { margin:0 0 12px; font-size:15px; }
  h3 { margin:14px 0 8px; font-size:13px; color:var(--muted); text-transform:uppercase; letter-spacing:.6px; }
  .grid { display:grid; grid-template-columns:repeat(auto-fit,minmax(260px,1fr)); gap:12px; }
  .row { display:flex; gap:10px; align-items:center; flex-wrap:wrap; margin-bottom:10px; }
  label { display:flex; flex-direction:column; gap:4px; font-size:12px; color:var(--muted); flex:1; min-width:140px; }
  input,select,textarea { background:#0c0f13; color:var(--fg); border:1px solid var(--line); border-radius:6px; padding:7px 9px; font:inherit; }
  textarea { min-height:64px; resize:vertical; }
  button.btn { background:#232c37; color:var(--fg); border:1px solid var(--line); border-radius:7px; padding:6px 12px; cursor:pointer; font:inherit; }
  button.btn.primary { background:var(--accent); color:#111; border-color:var(--accent); font-weight:600; }
  button.btn.danger { background:transparent; color:var(--danger); border-color:var(--danger); }
  button.btn.ok { background:transparent; color:var(--ok); border-color:var(--ok); }
  button.btn.sm { padding:4px 8px; font-size:12px; }
  .pill { display:inline-block; padding:2px 8px; border-radius:999px; font-size:11px; font-weight:600; border:1px solid var(--line); }
  .pill.child { background:#1e293b; color:#93c5fd; border-color:#334155; }
  .pill.adult { background:#1f2937; color:#cbd5e1; }
  .pill.flag { background:#3b1219; color:#fca5a5; border-color:#7f1d1d; }
  .pill.pending { background:#3b2f0b; color:#fde047; border-color:#713f12; }
  .pill.locked { background:#172554; color:#93c5fd; border-color:#1e40af; }
  .pill.deleted { background:#1f1f23; color:#71717a; }
  .pill.online { background:#14532d; color:#86efac; border-color:#166534; }
  .code-box { background:#0c0f13; border:1px solid var(--accent); border-radius:8px; padding:14px; margin:12px 0; }
  .code-big { font:700 24px/1.2 ui-monospace,SFMono-Regular,Menlo,monospace; letter-spacing:3px; color:var(--accent); margin:8px 0; }
  table { width:100%; border-collapse:collapse; font-size:13px; }
  th,td { text-align:left; padding:8px 10px; border-bottom:1px solid var(--line); vertical-align:top; }
  th { color:var(--muted); font-size:11px; text-transform:uppercase; }
  code { font-family:ui-monospace,SFMono-Regular,Menlo,monospace; font-size:12px; background:#0c0f13; padding:1px 5px; border-radius:4px; }
  .muted { color:var(--muted); font-size:12px; }
  .err { color:#fca5a5; margin:8px 0; }
  .ok-msg { color:#86efac; margin:8px 0; font-size:12px; }
  .checks { display:flex; gap:12px; flex-wrap:wrap; margin:6px 0; }
  .checks label { flex-direction:row; align-items:center; flex:0 0 auto; min-width:auto; color:var(--fg); font-size:13px; }
  .hidden { display:none; }
  a { color:var(--accent); }
</style>
</head>
<body>
<header>
  <h1>Watch Agent — Family Parent Console</h1>
  <div class="who">Signed in as ${esc(parentEmail)}</div>
</header>
<nav>
  <button id="tab-watches" class="active">Watches &amp; Profiles</button>
  <button id="tab-fleet">WiFi &amp; Fleet</button>
  <button id="tab-memories">Memories &amp; Audit</button>
  <button id="tab-turns">Conversation Log</button>
  <button id="tab-realm">Minecraft Realm</button>
</nav>
<main>
  <div id="status" class="err hidden"></div>

  <section id="view-watches">
    <div class="card">
      <h2>Watches</h2>
      <div id="watches-list" class="muted">Loading…</div>
    </div>
    <div class="card">
      <h2>Profiles</h2>
      <div id="profiles-list" class="muted">Loading…</div>
      <h3>Create / Edit Profile</h3>
      <form id="profile-form">
        <input type="hidden" id="pf-id">
        <div class="row">
          <label>Nickname <input id="pf-nickname" required maxlength="32" placeholder="e.g. Sam"></label>
          <label>Role
            <select id="pf-role">
              <option value="child">Child</option>
              <option value="adult">Adult</option>
            </select>
          </label>
          <label>Age band <input id="pf-age" maxlength="24" placeholder="e.g. 7"></label>
          <label>Memory policy
            <select id="pf-mempolicy">
              <option value="review">Review (parent approves)</option>
              <option value="auto">Auto (audited immediately)</option>
              <option value="parent_only">Parent only (read-only watch)</option>
            </select>
          </label>
        </div>
        <div class="row">
          <label>Timezone <input id="pf-tz" value="${esc(DEFAULT_TIMEZONE)}"></label>
          <label>Home location <input id="pf-loc" value="${esc(DEFAULT_LOCATION)}"></label>
          <label>Lat <input id="pf-lat" type="number" step="0.0001" placeholder="auto" value="${DEFAULT_LAT}"></label>
          <label>Lon <input id="pf-lon" type="number" step="0.0001" placeholder="auto" value="${DEFAULT_LON}"></label>
        </div>
        <div class="row">
          <label>Quiet start (HH:MM) <input id="pf-qstart" placeholder="20:30"></label>
          <label>Quiet end (HH:MM) <input id="pf-qend" placeholder="07:00"></label>
          <label>Daily turn limit (0 = none) <input id="pf-limit" type="number" min="0" max="1000" value="0"></label>
          <label>Model override (optional) <input id="pf-model" placeholder="default"></label>
        </div>
        <div class="checks">
          <label><input type="checkbox" class="pf-tool" value="get_time" checked> Time</label>
          <label><input type="checkbox" class="pf-tool" value="get_weather" checked> Weather</label>
          <label><input type="checkbox" class="pf-tool" value="calculate" checked> Calculator</label>
          <label><input type="checkbox" class="pf-tool" value="remember" checked> Remember</label>
          <label><input type="checkbox" class="pf-tool" value="forget" checked> Forget</label>
          <label><input type="checkbox" class="pf-tool" value="get_minecraft_realm" checked> Minecraft Realm</label>
          <label><input type="checkbox" class="pf-tool" value="manage_timer" checked> Timers</label>
          <label><input type="checkbox" class="pf-tool" value="manage_alarm" checked> Alarms</label>
          <label><input type="checkbox" id="pf-paused"> Paused</label>
        </div>
        <div class="row">
          <label>Parent instructions (system prompt addendum)
            <textarea id="pf-prompt" placeholder="Optional guidance for tone, interests, or household rules…"></textarea>
          </label>
        </div>
        <div class="row">
          <button type="submit" class="btn primary">Save Profile</button>
          <button type="button" id="pf-reset" class="btn">New Profile</button>
        </div>
      </form>
    </div>
  </section>

  <section id="view-fleet" class="hidden">
    <div class="card">
      <h2>Watch WiFi Networks</h2>
      <p class="muted" style="margin-top:0">Watches pick up changes the next time they connect and join the strongest network listed here. Passwords are encrypted at rest and never sent back to the browser.</p>
      <div id="wifi-list" class="muted">Loading…</div>
      <div id="wifi-msg" class="ok-msg hidden" role="status"></div>
      <h3 id="wifi-form-title">Add a Network</h3>
      <form id="wifi-form">
        <div class="row">
          <label>Network name (SSID)
            <input id="wifi-ssid" required maxlength="32" autocomplete="off" autocapitalize="none" spellcheck="false" placeholder="e.g. HomeWiFi">
          </label>
          <label>Password
            <input id="wifi-psk" type="password" maxlength="63" autocomplete="new-password" placeholder="8 to 63 characters">
          </label>
        </div>
        <div class="row">
          <div id="wifi-hint" class="muted" style="flex:1">8 to 63 characters.</div>
          <label style="flex:0 0 auto;min-width:auto;flex-direction:row;align-items:center;gap:6px;color:var(--fg);font-size:13px">
            <input type="checkbox" id="wifi-open"> Open network (no password)
          </label>
        </div>
        <div class="row">
          <button type="submit" class="btn primary" id="wifi-save">Save Network</button>
          <button type="button" class="btn hidden" id="wifi-cancel">Cancel</button>
        </div>
      </form>
    </div>

    <div class="card">
      <div class="row" style="justify-content:space-between;margin-bottom:8px">
        <h2 style="margin:0">Fleet Status &amp; OTA</h2>
        <div class="row" style="margin:0">
          <span class="muted">Active OTA build: <code id="fleet-ota">none</code></span>
          <button type="button" id="fleet-refresh" class="btn sm">Refresh</button>
        </div>
      </div>
      <div id="fleet-devices" class="muted">Loading…</div>
    </div>

    <div class="card">
      <h2>Send Watch Notification</h2>
      <form id="notify-form">
        <div class="row">
          <label>Target
            <select id="notify-target"><option value="*">All watches</option></select>
          </label>
          <label>Title (max 32)
            <input id="notify-title" maxlength="32" required placeholder="e.g. Dinner time">
          </label>
          <label>Body (max 96)
            <input id="notify-body" maxlength="96" placeholder="Optional message">
          </label>
        </div>
        <div class="row">
          <button type="submit" class="btn primary">Send Notification</button>
          <button type="button" id="notify-clear" class="btn danger">Clear Log</button>
          <span id="notify-msg" class="ok-msg hidden" role="status" style="margin:0"></span>
        </div>
      </form>
      <h3>Recent Notifications</h3>
      <div id="fleet-notifs" class="muted">Loading…</div>
    </div>
  </section>

  <section id="view-memories" class="hidden">
    <div class="card">
      <div class="row">
        <label>Profile <select id="mem-profile"></select></label>
        <button id="mem-refresh" class="btn">Refresh</button>
      </div>
      <h3>Add Parental Memory</h3>
      <form id="mem-add-form" class="row">
        <label>Topic key <input id="mem-key" required maxlength="48" placeholder="e.g. bedtime or allergy"></label>
        <label>Fact value <input id="mem-val" required maxlength="240" placeholder="e.g. Bedtime is 8 PM on school nights"></label>
        <label>Reason (audit note) <input id="mem-reason" maxlength="240" placeholder="Optional note"></label>
        <label style="flex:0 0 auto;min-width:auto;flex-direction:row;align-items:center;gap:6px;padding-top:16px">
          <input type="checkbox" id="mem-lock" checked> Lock
        </label>
        <button type="submit" class="btn primary" style="margin-top:16px">Add</button>
      </form>
      <h3>Current Memories</h3>
      <div id="memories-table" class="muted">Select a profile…</div>
      <h3>Immutable Memory Audit Log</h3>
      <div id="memory-audit-table" class="muted">Select a profile…</div>
    </div>
  </section>

  <section id="view-turns" class="hidden">
    <div class="card">
      <div class="row">
        <label>Profile <select id="turn-profile"></select></label>
        <label style="flex:0 0 auto;min-width:auto;flex-direction:row;align-items:center;gap:6px;padding-top:16px">
          <input type="checkbox" id="turn-flagged"> Flagged only
        </label>
        <button id="turn-refresh" class="btn">Refresh</button>
      </div>
      <div id="turns-table" class="muted">Select a profile…</div>
    </div>
  </section>

  <section id="view-realm" class="hidden">
    <div class="card">
      <h2>Minecraft Bedrock Realm — Live Presence</h2>
      <div class="row" id="realm-auth-bar">
        <span id="realm-conn-pill" class="pill deleted">Not connected</span>
        <button id="realm-connect" class="btn primary">Connect Microsoft Account</button>
        <button id="realm-disconnect" class="btn danger hidden">Disconnect</button>
        <button id="realm-poll-now" class="btn hidden">Poll Now</button>
        <button id="realm-refresh" class="btn">Refresh</button>
      </div>
      <div id="realm-device-box" class="code-box hidden">
        <div>Open <a id="realm-verify-link" href="https://www.microsoft.com/link" target="_blank" rel="noreferrer">https://www.microsoft.com/link</a> and sign in with the <strong>Realm owner</strong> Microsoft account, then enter this code:</div>
        <div id="realm-user-code" class="code-big"></div>
        <div id="realm-auth-hint" class="muted">Waiting for Microsoft sign-in approval…</div>
      </div>
      <div id="realm-live-summary" class="muted">Connect your Microsoft account to poll who is currently online on your Bedrock Realm.</div>
    </div>

    <div class="card">
      <h2>Realm &amp; Watch Shade Notifications</h2>
      <form id="realm-config-form">
        <div class="row">
          <label>Realm
            <select id="rc-realm-id"></select>
          </label>
          <button type="button" id="rc-refresh-worlds" class="btn" style="margin-top:16px">Refresh Realms</button>
          <label>Display name (watch &amp; voice)
            <input id="rc-realm-name" maxlength="48" placeholder="Minecraft Realm">
          </label>
        </div>
        <div class="row">
          <label>Watch notification target (<code>*</code> = all, or comma-separated sigils)
            <input id="rc-target" placeholder="*">
          </label>
          <label>Re-join alert cooldown (seconds)
            <input id="rc-cooldown" type="number" min="0" max="3600" value="180">
          </label>
          <label>Bedrock Client-Version
            <input id="rc-version" maxlength="24" value="1.26.70">
          </label>
        </div>
        <div class="checks">
          <label><input type="checkbox" id="rc-enabled"> Enable background polling (every 2 min)</label>
          <label><input type="checkbox" id="rc-notify" checked> Push join alerts to watch shade</label>
          <label><input type="checkbox" id="rc-leaves"> Also notify when players leave</label>
        </div>
        <div class="row">
          <button type="submit" class="btn primary">Save Settings</button>
        </div>
      </form>
    </div>

    <div class="card">
      <h2>Player Nicknames</h2>
      <p class="muted" style="margin-top:0">Assign friendly names (e.g. &ldquo;Sam&rdquo; instead of an Xbox Gamertag) for spoken Ask replies and watch shade alerts.</p>
      <div id="realm-players-table" class="muted">No players seen yet.</div>
    </div>
  </section>
</main>
<script nonce="${nonce}">
const CFG = ${cfg};
let state = { profiles: [], watches: [], stats: {} };

const $ = (id) => document.getElementById(id);
const fmtTime = (ms) => ms ? new Date(ms).toLocaleString() : "—";

function showErr(msg) {
  const el = $("status");
  if (!msg) { el.classList.add("hidden"); el.textContent = ""; return; }
  el.textContent = msg;
  el.classList.remove("hidden");
}

async function api(path, opts = {}) {
  showErr("");
  const headers = opts.body || (opts.method && opts.method !== "GET") ? { "Content-Type": "application/json" } : {};
  const res = await fetch(path, { ...opts, headers });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(data.error || ("HTTP " + res.status));
  return data;
}

function el(tag, attrs = {}, children = []) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === "class") node.className = v;
    else if (k === "text") node.textContent = v;
    else if (k.startsWith("on")) node.addEventListener(k.slice(2), v);
    else node.setAttribute(k, v);
  }
  for (const c of children) node.append(typeof c === "string" ? document.createTextNode(c) : c);
  return node;
}

function traceNode(traceId) {
  if (!traceId) return el("span", { class: "muted", text: "—" });
  const short = traceId.slice(0, 12);
  if (CFG.honeycombUrlTemplate) {
    return el("a", { href: CFG.honeycombUrlTemplate.replace("{traceId}", encodeURIComponent(traceId)), target: "_blank", rel: "noreferrer", text: short });
  }
  return el("code", { text: short, title: traceId });
}

function switchTab(name) {
  for (const t of ["watches", "fleet", "memories", "turns", "realm"]) {
    $("tab-" + t).classList.toggle("active", t === name);
    $("view-" + t).classList.toggle("hidden", t !== name);
  }
  if (name === "fleet") { loadNetworks(); loadFleet(); }
  if (name === "memories") loadMemories();
  if (name === "turns") loadTurns();
  if (name === "realm") loadRealm();
}

$("tab-watches").onclick = () => switchTab("watches");
$("tab-fleet").onclick = () => switchTab("fleet");
$("tab-memories").onclick = () => switchTab("memories");
$("tab-turns").onclick = () => switchTab("turns");
$("tab-realm").onclick = () => switchTab("realm");

async function loadOverview() {
  try {
    state = await api("/admin/api/overview");
    renderWatches();
    renderProfiles();
    syncSelectors();
  } catch (e) { showErr(e.message); }
}

function syncSelectors() {
  for (const selId of ["mem-profile", "turn-profile"]) {
    const sel = $(selId);
    const prev = sel.value;
    sel.innerHTML = "";
    for (const p of state.profiles) {
      sel.append(el("option", { value: p.id, text: p.nickname + " (" + p.role + ")" }));
    }
    if (prev && state.profiles.some((p) => p.id === prev)) sel.value = prev;
  }
}

function renderWatches() {
  const root = $("watches-list");
  if (!state.watches.length) {
    root.textContent = "No watches have checked in yet. Ask a question on a watch or add one via API.";
    return;
  }
  const tbl = el("table", {}, [
    el("thead", {}, [el("tr", {}, ["Sigil", "Assigned Profile", "Notes", "Last Seen", ""].map((t) => el("th", { text: t })))]),
  ]);
  const tb = el("tbody");
  for (const w of state.watches) {
    const sel = el("select");
    sel.append(el("option", { value: "", text: "— Unassigned —" }));
    for (const p of state.profiles) {
      const opt = el("option", { value: p.id, text: p.nickname + " (" + p.role + ")" });
      if (w.profileId === p.id) opt.selected = true;
      sel.append(opt);
    }
    const notes = el("input", { value: w.notes || "", placeholder: "Band color / owner note" });
    const saveBtn = el("button", {
      class: "btn sm primary",
      text: "Save",
      onclick: async () => {
        try {
          await api("/admin/api/watches/" + encodeURIComponent(w.sigil), {
            method: "PUT",
            body: JSON.stringify({ profileId: sel.value || null, notes: notes.value }),
          });
          await loadOverview();
        } catch (e) { showErr(e.message); }
      },
    });
    tb.append(el("tr", {}, [
      el("td", {}, [el("code", { text: w.sigil })]),
      el("td", {}, [sel]),
      el("td", {}, [notes]),
      el("td", { class: "muted", text: fmtTime(w.lastSeenAt) }),
      el("td", {}, [saveBtn]),
    ]));
  }
  tbl.append(tb);
  root.innerHTML = "";
  root.append(tbl);
}

function fillProfileForm(p) {
  $("pf-id").value = p?.id || "";
  $("pf-nickname").value = p?.nickname || "";
  $("pf-role").value = p?.role || "child";
  $("pf-age").value = p?.ageBand || "";
  $("pf-mempolicy").value = p?.memoryPolicy || "review";
  $("pf-tz").value = p?.timezone || CFG.defaultTimezone;
  $("pf-loc").value = p?.defaultLocation || CFG.defaultLocation;
  const hasCoords = p && typeof p.defaultLat === "number" && typeof p.defaultLon === "number" && !(p.defaultLat === 0 && p.defaultLon === 0);
  $("pf-lat").value = p ? (hasCoords ? p.defaultLat : "") : CFG.defaultLat;
  $("pf-lon").value = p ? (hasCoords ? p.defaultLon : "") : CFG.defaultLon;
  $("pf-qstart").value = p?.quietStart || "";
  $("pf-qend").value = p?.quietEnd || "";
  $("pf-limit").value = p?.dailyLimit ?? 0;
  $("pf-model").value = p?.model || "";
  $("pf-prompt").value = p?.systemPrompt || "";
  $("pf-paused").checked = Boolean(p?.paused);
  const allow = new Set(p?.allowedTools || ["get_time", "get_weather", "calculate", "remember", "forget", "get_minecraft_realm", "manage_timer", "manage_alarm"]);
  for (const cb of document.querySelectorAll(".pf-tool")) cb.checked = allow.has(cb.value);
}

function renderProfiles() {
  const root = $("profiles-list");
  if (!state.profiles.length) {
    root.textContent = "No profiles yet. Create one below for each family member.";
    return;
  }
  const tbl = el("table", {}, [
    el("thead", {}, [el("tr", {}, ["Nickname", "Role", "Memory Policy", "Quiet / Cap", "Activity", ""].map((t) => el("th", { text: t })))]),
  ]);
  const tb = el("tbody");
  for (const p of state.profiles) {
    const st = state.stats[p.id] || {};
    const badges = [el("span", { class: "pill " + p.role, text: p.role + (p.ageBand ? " · " + p.ageBand : "") })];
    if (p.paused) badges.push(" ", el("span", { class: "pill flag", text: "paused" }));
    const activity = [
      el("span", { class: "muted", text: (st.totalTurns || 0) + " turns · " + (st.activeMemories || 0) + " mem" }),
    ];
    if (st.pendingMemories) activity.push(" ", el("span", { class: "pill pending", text: st.pendingMemories + " pending mem" }));
    if (st.flaggedTurns) activity.push(" ", el("span", { class: "pill flag", text: st.flaggedTurns + " flagged" }));

    const editBtn = el("button", { class: "btn sm", text: "Edit", onclick: () => fillProfileForm(p) });
    const memBtn = el("button", { class: "btn sm", text: "Memories", onclick: () => { $("mem-profile").value = p.id; switchTab("memories"); } });
    const delBtn = el("button", {
      class: "btn sm danger",
      text: "Delete",
      onclick: async () => {
        if (!confirm("Delete profile " + p.nickname + "?")) return;
        try { await api("/admin/api/profiles/" + p.id, { method: "DELETE" }); await loadOverview(); }
        catch (e) { showErr(e.message); }
      },
    });
    tb.append(el("tr", {}, [
      el("td", { text: p.nickname }),
      el("td", {}, badges),
      el("td", { text: p.memoryPolicy }),
      el("td", { class: "muted", text: (p.quietStart ? p.quietStart + "–" + p.quietEnd : "no quiet hrs") + " · " + (p.dailyLimit ? p.dailyLimit + "/day" : "∞") }),
      el("td", {}, activity),
      el("td", {}, [editBtn, " ", memBtn, " ", delBtn]),
    ]));
  }
  tbl.append(tb);
  root.innerHTML = "";
  root.append(tbl);
}

$("pf-reset").onclick = () => fillProfileForm(null);
$("profile-form").onsubmit = async (ev) => {
  ev.preventDefault();
  const id = $("pf-id").value;
  const allowedTools = [...document.querySelectorAll(".pf-tool:checked")].map((c) => c.value);
  const rawLat = $("pf-lat").value.trim();
  const rawLon = $("pf-lon").value.trim();
  const body = {
    nickname: $("pf-nickname").value,
    role: $("pf-role").value,
    ageBand: $("pf-age").value,
    memoryPolicy: $("pf-mempolicy").value,
    timezone: $("pf-tz").value,
    defaultLocation: $("pf-loc").value,
    defaultLat: rawLat === "" ? null : Number(rawLat),
    defaultLon: rawLon === "" ? null : Number(rawLon),
    quietStart: $("pf-qstart").value,
    quietEnd: $("pf-qend").value,
    dailyLimit: Number($("pf-limit").value),
    model: $("pf-model").value,
    systemPrompt: $("pf-prompt").value,
    paused: $("pf-paused").checked,
    allowedTools,
  };
  try {
    await api(id ? "/admin/api/profiles/" + id : "/admin/api/profiles", {
      method: id ? "PUT" : "POST",
      body: JSON.stringify(body),
    });
    fillProfileForm(null);
    await loadOverview();
  } catch (e) { showErr(e.message); }
};

async function loadMemories() {
  const pid = $("mem-profile").value;
  if (!pid) return;
  try {
    const data = await api("/admin/api/profiles/" + pid + "/memories");
    renderMemories(pid, data.memories, data.audit);
  } catch (e) { showErr(e.message); }
}

function renderMemories(pid, memories, audit) {
  const mRoot = $("memories-table");
  if (!memories.length) {
    mRoot.textContent = "No memories recorded yet.";
  } else {
    const tbl = el("table", {}, [
      el("thead", {}, [el("tr", {}, ["Key", "Value", "Status", "Updated By", "Actions"].map((t) => el("th", { text: t })))]),
    ]);
    const tb = el("tbody");
    for (const m of memories) {
      const valInput = el("input", { value: m.value, style: "width:100%" });
      const badges = [el("span", { class: "pill " + (m.status === "pending" ? "pending" : m.status === "deleted" ? "deleted" : "adult"), text: m.status })];
      if (m.locked) badges.push(" ", el("span", { class: "pill locked", text: "locked" }));

      const btns = [];
      const patch = async (p) => {
        try {
          await api("/admin/api/profiles/" + pid + "/memories/" + m.id, { method: "PUT", body: JSON.stringify(p) });
          await loadMemories();
          await loadOverview();
        } catch (e) { showErr(e.message); }
      };
      btns.push(el("button", { class: "btn sm primary", text: "Save", onclick: () => patch({ value: valInput.value }) }));
      if (m.status === "pending") {
        btns.push(" ", el("button", { class: "btn sm ok", text: "Approve", onclick: () => patch({ value: valInput.value, status: "active" }) }));
        btns.push(" ", el("button", { class: "btn sm danger", text: "Reject", onclick: () => patch({ status: "deleted" }) }));
      } else if (m.status === "active") {
        btns.push(" ", el("button", { class: "btn sm", text: m.locked ? "Unlock" : "Lock", onclick: () => patch({ locked: !m.locked }) }));
        btns.push(" ", el("button", { class: "btn sm danger", text: "Delete", onclick: () => patch({ status: "deleted" }) }));
      } else {
        btns.push(" ", el("button", { class: "btn sm ok", text: "Restore", onclick: () => patch({ status: "active" }) }));
      }
      tb.append(el("tr", {}, [
        el("td", {}, [el("code", { text: m.key })]),
        el("td", {}, [valInput]),
        el("td", {}, badges),
        el("td", { class: "muted", text: m.updatedBy + " · " + fmtTime(m.updatedAt) }),
        el("td", {}, btns),
      ]));
    }
    tbl.append(tb);
    mRoot.innerHTML = "";
    mRoot.append(tbl);
  }

  const aRoot = $("memory-audit-table");
  if (!audit.length) {
    aRoot.textContent = "No memory changes yet.";
  } else {
    const tbl = el("table", {}, [
      el("thead", {}, [el("tr", {}, ["When", "Action", "Actor", "Key", "Change", "Reason", "Trace", ""].map((t) => el("th", { text: t })))]),
    ]);
    const tb = el("tbody");
    for (const a of audit) {
      const diff = (a.oldValue ? a.oldValue + " → " : "") + (a.newValue ?? "(deleted)");
      const revBtn = a.oldValue
        ? el("button", {
            class: "btn sm",
            text: "Revert",
            onclick: async () => {
              try {
                await api("/admin/api/profiles/" + pid + "/memories/" + a.memoryId + "/revert", {
                  method: "POST",
                  body: JSON.stringify({ auditId: a.id }),
                });
                await loadMemories();
              } catch (e) { showErr(e.message); }
            },
          })
        : el("span", { class: "muted", text: "" });
      tb.append(el("tr", {}, [
        el("td", { class: "muted", text: fmtTime(a.ts) }),
        el("td", {}, [el("code", { text: a.action })]),
        el("td", { class: "muted", text: a.actorType + ":" + a.actorId }),
        el("td", {}, [el("code", { text: a.newKey || a.oldKey || "" })]),
        el("td", { text: diff }),
        el("td", { class: "muted", text: a.reason || "—" }),
        el("td", {}, [traceNode(a.traceId)]),
        el("td", {}, [revBtn]),
      ]));
    }
    tbl.append(tb);
    aRoot.innerHTML = "";
    aRoot.append(tbl);
  }
}

$("mem-profile").onchange = loadMemories;
$("mem-refresh").onclick = loadMemories;
$("mem-add-form").onsubmit = async (ev) => {
  ev.preventDefault();
  const pid = $("mem-profile").value;
  if (!pid) return showErr("Select a profile first");
  try {
    await api("/admin/api/profiles/" + pid + "/memories", {
      method: "POST",
      body: JSON.stringify({
        key: $("mem-key").value,
        value: $("mem-val").value,
        reason: $("mem-reason").value,
        locked: $("mem-lock").checked,
      }),
    });
    $("mem-key").value = "";
    $("mem-val").value = "";
    $("mem-reason").value = "";
    await loadMemories();
    await loadOverview();
  } catch (e) { showErr(e.message); }
};

async function loadTurns() {
  const pid = $("turn-profile").value;
  if (!pid) return;
  try {
    const flagged = $("turn-flagged").checked ? "1" : "0";
    const data = await api("/admin/api/profiles/" + pid + "/turns?flagged=" + flagged + "&limit=80");
    renderTurns(data.turns);
  } catch (e) { showErr(e.message); }
}

function renderTurns(turns) {
  const root = $("turns-table");
  if (!turns.length) {
    root.textContent = "No turns recorded yet.";
    return;
  }
  const tbl = el("table", {}, [
    el("thead", {}, [el("tr", {}, ["When", "Watch", "Question", "Answer", "Tools", "Stats", "Trace"].map((t) => el("th", { text: t })))]),
  ]);
  const tb = el("tbody");
  for (const t of turns) {
    const qCell = [document.createTextNode(t.question)];
    if (t.flagged) qCell.push(" ", el("span", { class: "pill flag", text: "FLAG: " + (t.flagReason || "review") }));
    const toolsText = (t.toolCalls || []).map((c) => c.name).join(", ") || "—";
    const statText = t.status + " · " + t.latencyMs + "ms" + (t.promptTokens ? " · " + (t.promptTokens + t.completionTokens) + " tok" : "");
    tb.append(el("tr", {}, [
      el("td", { class: "muted", text: fmtTime(t.createdAt) }),
      el("td", {}, [el("code", { text: t.sigil })]),
      el("td", {}, qCell),
      el("td", { text: t.answer }),
      el("td", { class: "muted", text: toolsText }),
      el("td", { class: "muted", text: statText }),
      el("td", {}, [traceNode(t.traceId)]),
    ]));
  }
  tbl.append(tb);
  root.innerHTML = "";
  root.append(tbl);
}

$("turn-profile").onchange = loadTurns;
$("turn-flagged").onchange = loadTurns;
$("turn-refresh").onclick = loadTurns;

// ---- Minecraft Realm tab ----
let realmAuthTimer = null;

function stopRealmAuthPoll() {
  if (realmAuthTimer) {
    clearTimeout(realmAuthTimer);
    realmAuthTimer = null;
  }
}

async function loadRealm() {
  try {
    const data = await api("/admin/api/realm");
    renderRealm(data);
  } catch (e) { showErr(e.message); }
}

function renderRealm(data) {
  const { config, auth, fleetBound, state: st, players } = data;
  const pill = $("realm-conn-pill");
  if (auth.connected) {
    pill.className = "pill online";
    pill.textContent = "Connected" + (auth.ownerGamertag ? " · " + auth.ownerGamertag : "");
  } else {
    pill.className = "pill deleted";
    pill.textContent = "Not connected";
  }
  $("realm-disconnect").classList.toggle("hidden", !auth.connected);
  $("realm-poll-now").classList.toggle("hidden", !auth.connected);

  if (auth.pendingAuth && !auth.connected) {
    $("realm-device-box").classList.remove("hidden");
    $("realm-verify-link").href = auth.pendingAuth.verificationUri;
    $("realm-verify-link").textContent = auth.pendingAuth.verificationUri;
    $("realm-user-code").textContent = auth.pendingAuth.userCode;
    scheduleRealmAuthPoll(auth.pendingAuth.interval || 5);
  } else {
    $("realm-device-box").classList.add("hidden");
    stopRealmAuthPoll();
  }

  // Live summary
  const summary = $("realm-live-summary");
  summary.innerHTML = "";
  const online = (players || []).filter((p) => p.online);
  if (!auth.connected) {
    summary.append(el("span", { class: "muted", text: "Connect your Microsoft account to start polling your Bedrock Realm." }));
  } else {
    const row = el("div", { class: "row" });
    if (online.length) {
      row.append(el("strong", { text: "Online now: " }));
      for (const p of online) {
        row.append(el("span", { class: "pill online", text: p.nickname || p.gamertag || p.xuid }));
      }
    } else {
      row.append(el("span", { class: "muted", text: "Nobody is online on the Realm right now." }));
    }
    summary.append(row);
    const meta = [
      "Last check: " + fmtTime(st.lastPollAt),
      "Last OK: " + fmtTime(st.lastOkAt),
      "Watch shade link: " + (fleetBound ? "connected (FleetStore)" : "not bound"),
    ].join(" · ");
    summary.append(el("div", { class: "muted", text: meta }));
    if (st.lastError) {
      summary.append(el("div", { class: "err", text: "Last error: " + st.lastError }));
    }
  }

  // Realm selector & config form
  const sel = $("rc-realm-id");
  sel.innerHTML = "";
  sel.append(el("option", { value: "", text: "— Auto (first owned Realm) —" }));
  for (const w of st.worlds || []) {
    const label = w.name + " (ID " + w.id + (w.expired ? ", expired" : "") + ")";
    const opt = el("option", { value: w.id, text: label });
    if (w.id === config.realmId) opt.selected = true;
    sel.append(opt);
  }
  if (config.realmId && !(st.worlds || []).some((w) => w.id === config.realmId)) {
    const opt = el("option", { value: config.realmId, text: "Realm " + config.realmId });
    opt.selected = true;
    sel.append(opt);
  }
  $("rc-realm-name").value = config.realmName || "Minecraft Realm";
  $("rc-target").value = config.notifyTarget || "*";
  $("rc-cooldown").value = config.cooldownSec ?? 180;
  $("rc-version").value = config.clientVersion || "1.26.70";
  $("rc-enabled").checked = Boolean(config.enabled);
  $("rc-notify").checked = Boolean(config.notifyEnabled);
  $("rc-leaves").checked = Boolean(config.notifyLeaves);

  // Players nickname table
  const pRoot = $("realm-players-table");
  if (!players || !players.length) {
    pRoot.textContent = "No Realm players discovered yet. Connect and click Refresh Realms or Poll Now.";
  } else {
    const tbl = el("table", {}, [
      el("thead", {}, [el("tr", {}, ["Status", "Gamertag", "Friendly Nickname", "XUID", "Last Seen", ""].map((t) => el("th", { text: t })))]),
    ]);
    const tb = el("tbody");
    for (const p of players) {
      const nickInput = el("input", { value: p.nickname || "", maxlength: "32", placeholder: "e.g. Sam" });
      const saveBtn = el("button", {
        class: "btn sm primary",
        text: "Save",
        onclick: async () => {
          try {
            await api("/admin/api/realm/players/" + encodeURIComponent(p.xuid), {
              method: "PUT",
              body: JSON.stringify({ nickname: nickInput.value }),
            });
            await loadRealm();
          } catch (e) { showErr(e.message); }
        },
      });
      tb.append(el("tr", {}, [
        el("td", {}, [el("span", { class: "pill " + (p.online ? "online" : "deleted"), text: p.online ? "online" : "offline" })]),
        el("td", { text: p.gamertag || "—" }),
        el("td", {}, [nickInput]),
        el("td", {}, [el("code", { text: p.xuid })]),
        el("td", { class: "muted", text: fmtTime(p.lastSeenAt) }),
        el("td", {}, [saveBtn]),
      ]));
    }
    tbl.append(tb);
    pRoot.innerHTML = "";
    pRoot.append(tbl);
  }
}

function scheduleRealmAuthPoll(intervalSec) {
  stopRealmAuthPoll();
  realmAuthTimer = setTimeout(async () => {
    try {
      const res = await api("/admin/api/realm/auth/poll", { method: "POST", body: "{}" });
      if (res.status === "complete") {
        stopRealmAuthPoll();
        if (res.setupError) showErr(res.setupError);
        renderRealm(res.state);
      } else if (res.status === "pending") {
        scheduleRealmAuthPoll(intervalSec);
      } else if (res.status === "slow_down") {
        scheduleRealmAuthPoll(intervalSec + 3);
      } else {
        stopRealmAuthPoll();
        if (res.error) showErr(res.error);
        await loadRealm();
      }
    } catch (e) {
      stopRealmAuthPoll();
      showErr(e.message);
    }
  }, Math.max(3, intervalSec) * 1000);
}

$("realm-connect").onclick = async () => {
  try {
    const flow = await api("/admin/api/realm/auth/start", { method: "POST", body: "{}" });
    $("realm-device-box").classList.remove("hidden");
    $("realm-verify-link").href = flow.verificationUri;
    $("realm-verify-link").textContent = flow.verificationUri;
    $("realm-user-code").textContent = flow.userCode;
    $("realm-auth-hint").textContent = "Waiting for Microsoft sign-in approval…";
    scheduleRealmAuthPoll(flow.interval || 5);
  } catch (e) { showErr(e.message); }
};

$("realm-disconnect").onclick = async () => {
  if (!confirm("Disconnect Microsoft account from Realm monitoring?")) return;
  try {
    stopRealmAuthPoll();
    const res = await api("/admin/api/realm/auth/disconnect", { method: "POST", body: "{}" });
    renderRealm(res.state);
  } catch (e) { showErr(e.message); }
};

$("realm-poll-now").onclick = async () => {
  try {
    const res = await api("/admin/api/realm/poll", { method: "POST", body: "{}" });
    if (res.error) showErr(res.error);
    if (res.state) renderRealm(res.state);
  } catch (e) { showErr(e.message); }
};

$("realm-refresh").onclick = loadRealm;

$("rc-refresh-worlds").onclick = async () => {
  try {
    const res = await api("/admin/api/realm/worlds", { method: "POST", body: "{}" });
    if (res.state) renderRealm(res.state);
  } catch (e) { showErr(e.message); }
};

$("realm-config-form").onsubmit = async (ev) => {
  ev.preventDefault();
  try {
    const res = await api("/admin/api/realm/config", {
      method: "PUT",
      body: JSON.stringify({
        realmId: $("rc-realm-id").value,
        realmName: $("rc-realm-name").value,
        notifyTarget: $("rc-target").value,
        cooldownSec: Number($("rc-cooldown").value),
        clientVersion: $("rc-version").value,
        enabled: $("rc-enabled").checked,
        notifyEnabled: $("rc-notify").checked,
        notifyLeaves: $("rc-leaves").checked,
      }),
    });
    if (res.state) renderRealm(res.state);
  } catch (e) { showErr(e.message); }
};

// ---- WiFi & Fleet tab ----
let wifiEditingId = null;

function setFlash(id, msg) {
  const elNode = $(id);
  if (!msg) { elNode.classList.add("hidden"); elNode.textContent = ""; return; }
  elNode.textContent = msg;
  elNode.classList.remove("hidden");
}

function fmtAgo(ms) {
  if (!ms) return "—";
  const s = Math.max(0, Math.floor((Date.now() - ms) / 1000));
  if (s < 60) return s + "s ago";
  if (s < 3600) return Math.floor(s / 60) + "m ago";
  if (s < 86400) return Math.floor(s / 3600) + "h ago";
  return Math.floor(s / 86400) + "d ago";
}

function fmtUptime(sec) {
  if (!sec) return "—";
  const h = Math.floor(sec / 3600);
  const m = Math.floor((sec % 3600) / 60);
  return h > 0 ? h + "h " + m + "m" : m + "m";
}

function editWifi(net) {
  wifiEditingId = net ? net.id : null;
  $("wifi-form-title").textContent = net ? "Edit Network: " + net.ssid : "Add a Network";
  $("wifi-ssid").value = net ? net.ssid : "";
  $("wifi-psk").value = "";
  $("wifi-open").checked = Boolean(net && net.open);
  $("wifi-psk").disabled = $("wifi-open").checked;
  $("wifi-hint").textContent = net && !net.open ? "Leave empty to keep the current password." : "8 to 63 characters.";
  $("wifi-cancel").classList.toggle("hidden", !net);
}

async function loadNetworks() {
  try {
    const nets = await api("/admin/api/networks");
    renderNetworks(nets);
  } catch (e) { showErr(e.message); }
}

function renderNetworks(nets) {
  const root = $("wifi-list");
  if (!nets || !nets.length) {
    root.textContent = "No WiFi networks saved yet. Add one below.";
    return;
  }
  const tbl = el("table", {}, [
    el("thead", {}, [el("tr", {}, ["SSID", "Security", "Actions"].map((t) => el("th", { text: t })))]),
  ]);
  const tb = el("tbody");
  for (const n of nets) {
    const editBtn = el("button", {
      class: "btn sm",
      text: "Edit",
      onclick: () => { editWifi(n); $("wifi-ssid").focus(); },
    });
    const delBtn = el("button", {
      class: "btn sm danger",
      text: "Delete",
      onclick: async () => {
        if (!confirm("Delete WiFi network " + n.ssid + "?")) return;
        try {
          await api("/admin/api/networks", { method: "DELETE", body: JSON.stringify({ id: n.id }) });
          if (wifiEditingId === n.id) editWifi(null);
          await loadNetworks();
          setFlash("wifi-msg", "Deleted " + n.ssid + ".");
        } catch (e) { showErr(e.message); }
      },
    });
    tb.append(el("tr", {}, [
      el("td", {}, [el("code", { text: n.ssid })]),
      el("td", {}, [el("span", { class: "pill " + (n.open ? "pending" : "online"), text: n.open ? "open" : "WPA/WPA2" })]),
      el("td", {}, [editBtn, " ", delBtn]),
    ]));
  }
  tbl.append(tb);
  root.innerHTML = "";
  root.append(tbl);
}

$("wifi-open").onchange = () => { $("wifi-psk").disabled = $("wifi-open").checked; };
$("wifi-cancel").onclick = () => editWifi(null);
$("wifi-form").onsubmit = async (ev) => {
  ev.preventDefault();
  setFlash("wifi-msg", "");
  const psk = $("wifi-open").checked ? "" : ($("wifi-psk").value || undefined);
  if (psk === undefined && !wifiEditingId) {
    return showErr("Enter a password, or check Open network.");
  }
  try {
    await api("/admin/api/networks", {
      method: "PUT",
      body: JSON.stringify({ id: wifiEditingId || undefined, ssid: $("wifi-ssid").value, psk }),
    });
    editWifi(null);
    await loadNetworks();
    setFlash("wifi-msg", "Saved. Watches will sync this list on their next connection.");
  } catch (e) { showErr(e.message); }
};

async function loadFleet() {
  try {
    const data = await api("/admin/api/fleet");
    renderFleet(data);
  } catch (e) { showErr(e.message); }
}

function renderFleet(data) {
  $("fleet-ota").textContent = data.otaDefault || "none";
  const devices = data.devices || [];
  const notifs = data.notifications || [];

  const sel = $("notify-target");
  const prev = sel.value;
  const sigils = new Set(devices.map((d) => d.sigil));
  for (const w of state.watches || []) sigils.add(w.sigil);
  sel.innerHTML = "";
  sel.append(el("option", { value: "*", text: "All watches (*)" }));
  for (const s of [...sigils].sort()) {
    sel.append(el("option", { value: s, text: s }));
  }
  if (prev && [...sel.options].some((o) => o.value === prev)) sel.value = prev;

  const dRoot = $("fleet-devices");
  if (!devices.length) {
    dRoot.textContent = "No watches have synced yet.";
  } else {
    const tbl = el("table", {}, [
      el("thead", {}, [el("tr", {}, ["Sigil", "Battery", "Firmware", "Build", "Steps", "Uptime", "Last Sync"].map((t) => el("th", { text: t })))]),
    ]);
    const tb = el("tbody");
    for (const d of devices) {
      const battCells = [document.createTextNode(d.batt + "%")];
      if (d.chg) battCells.push(" ", el("span", { class: "pill online", text: "chg" }));
      if (d.mv) battCells.push(" ", el("span", { class: "muted", text: "(" + d.mv + "mV)" }));
      tb.append(el("tr", {}, [
        el("td", {}, [el("code", { text: d.sigil })]),
        el("td", {}, battCells),
        el("td", { text: "v" + d.fw }),
        el("td", {}, [el("code", { text: String(d.build || 0) })]),
        el("td", { class: "muted", text: String(d.steps ?? 0) }),
        el("td", { class: "muted", text: fmtUptime(d.uptime) }),
        el("td", { class: "muted", text: fmtAgo(d.last_seen), title: fmtTime(d.last_seen) }),
      ]));
    }
    tbl.append(tb);
    dRoot.innerHTML = "";
    dRoot.append(tbl);
  }

  const nRoot = $("fleet-notifs");
  if (!notifs.length) {
    nRoot.textContent = "No recent notifications.";
  } else {
    const tbl = el("table", {}, [
      el("thead", {}, [el("tr", {}, ["#", "Target", "Title", "Body", "Sent"].map((t) => el("th", { text: t })))]),
    ]);
    const tb = el("tbody");
    for (const n of notifs) {
      tb.append(el("tr", {}, [
        el("td", { class: "muted", text: "#" + n.id }),
        el("td", {}, [el("code", { text: n.target })]),
        el("td", { text: n.title }),
        el("td", { class: "muted", text: n.body || "—" }),
        el("td", { class: "muted", text: fmtAgo(n.created_at), title: fmtTime(n.created_at) }),
      ]));
    }
    tbl.append(tb);
    nRoot.innerHTML = "";
    nRoot.append(tbl);
  }
}

$("fleet-refresh").onclick = () => { loadNetworks(); loadFleet(); };
$("notify-form").onsubmit = async (ev) => {
  ev.preventDefault();
  setFlash("notify-msg", "");
  try {
    await api("/admin/api/notify", {
      method: "POST",
      body: JSON.stringify({
        target: $("notify-target").value,
        title: $("notify-title").value,
        body: $("notify-body").value,
      }),
    });
    $("notify-title").value = "";
    $("notify-body").value = "";
    await loadFleet();
    setFlash("notify-msg", "Queued for next watch sync.");
  } catch (e) { showErr(e.message); }
};
$("notify-clear").onclick = async () => {
  if (!confirm("Clear notification log?")) return;
  try {
    await api("/admin/api/notifications", { method: "DELETE", body: "{}" });
    await loadFleet();
    setFlash("notify-msg", "Notification log cleared.");
  } catch (e) { showErr(e.message); }
};

editWifi(null);
loadOverview();
</script>
</body>
</html>`;
}
