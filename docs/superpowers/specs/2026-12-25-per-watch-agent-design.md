# Per-Watch Family Agent (`cloud/watch-agent`) — Design Spec

**Date:** 2026-12-25
**Branch:** `feat/per-watch-hermes-agent`
**Status:** approved 2026-12-25
**Goal:** give each watch in the family fleet its own isolated, auditable voice assistant backed by a Cloudflare Worker + SQLite Durable Objects, with online parental audit and memory management, OpenTelemetry tracing, and minimal firmware changes.

---

## 0. TL;DR

1. **One SQLite Durable Object per family profile**, decoupled from hardware sigils via a singleton `WatchRegistry` DO. Swapping or replacing a watch reassigns the sigil in `/admin` without losing memories or audit logs.
2. **Backend-only identity:** child nicknames, ages, guardrails, and memories never touch firmware or BLE/mesh broadcasts. The watch sends only its hardware `X-Watch-Sigil` header alongside its bearer token.
3. **Auditable, editable memories:** every profile keeps both a live `memories` table and an append-only `memory_audit` changelog recording every create/update/delete/approve/lock/unlock action with actor (`agent:<turn_id>` or parent Cloudflare Access `email`), before/after values, and `trace_id`.
4. **Safe day-1 tools:** `get_time` (pure `Intl`), `get_weather` (Open-Meteo, matching `src/net/weather.rs`), `calculate` (pure recursive-descent evaluator, no `eval`), and `remember`/`forget` (subject to per-profile write policy and parent locks). Bounded to max 3 tool rounds and a 15 s server deadline inside the watch's 20 s `ANSWER_TIMEOUT`.
5. **Upstream LLM via Bifrost (`llm.abl.dev`):** zero extra compute cost, ~15–50 ms edge hop, configurable via `UPSTREAM_BASE_URL` / `UPSTREAM_API_KEY` secrets.
6. **Full-content OpenTelemetry tracing:** native `cloudflare:workers` `tracing.enterSpan` spans at 100% sampling with full transcripts and nicknames, persisted in Cloudflare Traces and exportable via OTLP to Honeycomb (or `otlp.abl.dev`).

---

## 1. Architecture

```
ESP32-C6 Watch (ask.rs)
  POST https://agent.abl.dev/v1/chat/completions
  Authorization: Bearer <device-token>
  X-Watch-Sigil: <efuse-sigil>
        │
        ▼
Cloudflare Worker (cloud/watch-agent)
  ├── /v1/chat/completions  (device bearer auth -> WatchRegistry -> WatchAgent DO)
  ├── /v1/models            (device bearer auth -> lightweight health/proof endpoint)
  ├── /health               (unauthenticated liveness check, no secrets)
  └── /admin, /admin/api/*  (Cloudflare Access JWT -> parent dashboard)
        │
        ├── WatchRegistry (singleton SQLite DO)
        │     ├── profiles (nickname, role, age_band, prompt, model, tools, memory_policy, quiet_hours, daily_limit, paused, tz, lat/lon)
        │     └── watches  (sigil -> profile_id, notes, last_seen_at)
        │
        └── WatchAgent (one SQLite DO per profile_id)
              ├── turns        (append-only audit log: question, answer, tool_calls, tokens, latency, flagged, trace_id, status)
              ├── memories     (live facts: key, value, status [active|pending|deleted], locked, updated_at, updated_by)
              └── memory_audit (append-only diff log: action, actor_type, actor_id, old_value, new_value, reason, trace_id)
        │
        ▼
Upstream LLM Gateway (https://llm.abl.dev/v1/chat/completions, OpenAI-compatible)
  + Open-Meteo API (weather / geocoding)
  + OTel Traces (Cloudflare Workers Traces + OTLP destination)
```

---

## 2. Auditable Memory Model

Each `WatchAgent` DO maintains two SQLite tables:

- **`memories`**
  - `id TEXT PRIMARY KEY`
  - `key TEXT NOT NULL` (normalized topic/label, e.g. `"favorite_dino"`, `"bedtime"`, `"math_focus"`)
  - `value TEXT NOT NULL`
  - `status TEXT NOT NULL` (`'active'` | `'pending'` | `'deleted'`)
  - `locked INTEGER NOT NULL DEFAULT 0` (when `1`, agent tools cannot modify or delete this row)
  - `created_at INTEGER NOT NULL`, `updated_at INTEGER NOT NULL`
  - `updated_by TEXT NOT NULL` (`agent:<turn_id>` or `parent:<email>`)
- **`memory_audit`**
  - `id INTEGER PRIMARY KEY AUTOINCREMENT`
  - `memory_id TEXT NOT NULL`
  - `ts INTEGER NOT NULL`
  - `action TEXT NOT NULL` (`create` | `update` | `delete` | `restore` | `approve` | `reject` | `lock` | `unlock`)
  - `actor_type TEXT NOT NULL` (`agent` | `parent`)
  - `actor_id TEXT NOT NULL` (`turn_id` or parent's verified Cloudflare Access email)
  - `old_key TEXT`, `new_key TEXT`, `old_value TEXT`, `new_value TEXT`
  - `reason TEXT`
  - `trace_id TEXT`

### Per-profile memory write policy (`memory_policy`)
- `auto`: agent `remember`/`forget` updates active memories immediately (still logged in `memory_audit` and OTel).
- `review`: agent `remember` creates/updates a `pending` proposal; it does not enter the LLM prompt until a parent clicks **Approve** in `/admin`.
- `parent_only`: agent can read active memories in its system prompt, but `remember`/`forget` tools are not exposed.

### Parental capabilities in `/admin`
- View active, pending, and deleted memories per profile.
- Add, edit, soft-delete, restore, approve/reject, or lock/unlock any memory (each action appends a `memory_audit` entry stamped with the parent's Cloudflare Access email).
- Inspect the full per-memory or per-profile audit timeline, including links to the originating Q&A turn (`turn_id`) and OTel `trace_id`.

---

## 3. Tools & Guardrails

### Guardrails (checked before calling upstream LLM)
1. **Unassigned watch:** unknown `X-Watch-Sigil` auto-registers in `watches` with `profile_id = NULL`, logs `last_seen_at`, and returns a polite spoken message: *"This watch is not set up yet. Ask a parent to assign it."*
2. **Paused profile:** returns *"The assistant is paused right now."* (logged in `turns` with `status = 'paused'`).
3. **Quiet hours (bedtime):** evaluated in the profile's `timezone`; returns *"It is quiet time right now. Ask me again later."* (`status = 'quiet_hours'`).
4. **Daily turn limit:** counts today's `ok` turns in profile's local day; returns *"You have used all your questions for today."* (`status = 'rate_limited'`).

### Day-1 tools (allowlisted per profile)
- `get_time`: returns local time, weekday, and calendar date in the profile's IANA `timezone` (`Intl.DateTimeFormat`, 0 ms).
- `get_weather`: queries Open-Meteo (`api.open-meteo.com`, optional `geocoding-api.open-meteo.com` when a city is passed) for current temperature, conditions, today's high/low, and rain chance; cached 5 minutes per location.
- `calculate`: pure recursive-descent arithmetic evaluator (`+ - * / ^ % ()`, `sqrt`, `abs`, `round`, `floor`, `ceil`, `pi`) with strict input-length and exponent bounds—no `eval` or `Function`.
- `remember` / `forget`: creates, updates, or soft-deletes a memory in the profile's DO (blocked on `locked` rows; respects `memory_policy`).

### Spoken-reply shaping & follow-ups
- Server builds the system prompt from the profile's role (`adult`/`child`), nickname, age band, active memories, custom instructions, and wristwatch speech rules (plain spoken English, 1–3 short sentences, no Markdown/lists/emoji, ≤ 400 characters).
- Rolling follow-up context: includes up to 6 recent `ok` turns from the last 10 minutes as `user`/`assistant` message pairs.
- Tool loop capped at **3 rounds** and a **15 s** wall-clock deadline.
- Final reply is stripped of Markdown/control characters and clamped to ≤ 400 chars so the response fits `MAX_ANSWER = 400` and stays far below the watch's 8 KB TLS record ceiling.
- Optional safety flag: child system prompt instructs the model to prefix `[FLAG: <short reason>]` if a question involves unsafe/sensitive topics; the Worker strips the prefix before replying to the watch and records `flagged = 1` + `flag_reason` in `turns` and on the OTel span.

---

## 4. OpenTelemetry Tracing

- Uses Cloudflare Workers native tracing (`import { tracing } from "cloudflare:workers"`), `observability.traces.enabled = true`, `headSamplingRate = 1.0`, `persist = true`, plus optional OTLP export destination (Honeycomb `https://api.honeycomb.io/v1/traces` with `x-honeycomb-team`, or existing `otlp.abl.dev`).
- Spans: `registry.resolve`, `agent.turn`, `agent.load_context`, `llm.completion`, `tool.get_time`, `tool.get_weather`, `tool.calculate`, `tool.remember`, `tool.forget`, `audit.save`, and `admin.memory_edit`.
- Span attributes include:
  - `watch.sigil`, `watch.profile_id`, `watch.nickname`, `watch.role`
  - `watch.question` (full transcript), `watch.answer` (full spoken reply)
  - `gen_ai.request.model`, `gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens`
  - `agent.tool_count`, `agent.tool_names`, `agent.flagged`, `agent.flag_reason`, `agent.status`
  - `memory.action`, `memory.key`, `memory.old_value`, `memory.new_value`, `memory.actor`
- Returns `X-Trace-Id` in the HTTP response header for 1:1 correlation with watch logs and `/admin` audit rows.

---

## 5. Watch Firmware Changes

Minimal, backward-compatible diff:

1. [`src/net/ask.rs`](../../../src/net/ask.rs): add `("X-Watch-Sigil", crate::net::sigil::get().sigil.as_str())` to `/v1/chat/completions` headers.
2. [`src/net/https.rs`](../../../src/net/https.rs): allow `AGENT_API_KEY` (falling back to `BIFROST_API_KEY`) so watches talking to `agent.abl.dev` hold only the scoped device token while the real Bifrost key stays on Cloudflare.
3. [`src/net/tls.rs`](../../../src/net/tls.rs): allow `LLM_HOST_ROOT="cloudflare"` (using the already-embedded `certs/gts_root_r4.der`) while keeping `ISRG Root X2` as the default when talking directly to `llm.abl.dev`.
