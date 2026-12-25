import { DurableObject, tracing } from "cloudflare:workers";
import {
  BadInput,
  DEFAULT_MODEL,
  MAX_MEMORIES,
  accessEmail,
  buildSystemPrompt,
  deviceOk,
  extractFlagAndShapeReply,
  extractQuestion,
  formatOpenAiCompletion,
  isQuietHours,
  localParts,
  normalizeSigil,
  validateMemoryInput,
  validateProfile,
} from "./core.js";
import { executeTool, toolDefinitionsFor } from "./tools.js";
import { page } from "./page.js";

const HEADERS = {
  "Cache-Control": "no-store",
  "X-Content-Type-Options": "nosniff",
  "Referrer-Policy": "no-referrer",
  "X-Frame-Options": "DENY",
};

const reply = (body, status = 200, type = "text/plain; charset=utf-8", more = {}) =>
  new Response(body, { status, headers: { ...HEADERS, "Content-Type": type, ...more } });
const json = (v, status = 200, more = {}) => reply(JSON.stringify(v), status, "application/json", more);

const FOLLOWUP_WINDOW_MS = 10 * 60 * 1000;
const MAX_FOLLOWUP_TURNS = 6;
const MAX_TOOL_ROUNDS = 3;
const TURN_DEADLINE_MS = 15_000;

function randomTraceId() {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

function traceIdFromHeader(req) {
  const tp = req.headers.get("traceparent") ?? "";
  const m = /^00-([0-9a-f]{32})-[0-9a-f]{16}-[0-9a-f]{2}$/i.exec(tp.trim());
  return m ? m[1].toLowerCase() : randomTraceId();
}

async function withSpan(name, attrs, fn) {
  const run = async (span) => {
    if (span && attrs) {
      for (const [k, v] of Object.entries(attrs)) {
        if (v !== undefined && v !== null) span.setAttribute(k, v);
      }
    }
    try {
      return await fn(span);
    } catch (err) {
      span?.recordException?.(err);
      throw err;
    }
  };
  if (tracing && typeof tracing.enterSpan === "function") {
    return tracing.enterSpan(name, run);
  }
  return run(null);
}

// ============================================================================
// WatchRegistry (singleton SQLite Durable Object)
// Maps hardware sigils -> family profiles, keeping nicknames & rules backend-only.
// ============================================================================

export class WatchRegistry extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    ctx.blockConcurrencyWhile(async () => {
      this.ctx.storage.sql.exec(`
        CREATE TABLE IF NOT EXISTS profiles (
          id TEXT PRIMARY KEY,
          nickname TEXT NOT NULL,
          role TEXT NOT NULL,
          age_band TEXT NOT NULL DEFAULT '',
          system_prompt TEXT NOT NULL DEFAULT '',
          model TEXT NOT NULL DEFAULT '',
          allowed_tools_json TEXT NOT NULL,
          memory_policy TEXT NOT NULL DEFAULT 'review',
          timezone TEXT NOT NULL DEFAULT 'America/New_York',
          default_lat REAL NOT NULL DEFAULT 42.4337,
          default_lon REAL NOT NULL DEFAULT -71.4547,
          default_location TEXT NOT NULL DEFAULT '48 Summer St, Maynard, MA',
          quiet_start TEXT NOT NULL DEFAULT '',
          quiet_end TEXT NOT NULL DEFAULT '',
          daily_limit INTEGER NOT NULL DEFAULT 0,
          paused INTEGER NOT NULL DEFAULT 0,
          created_at INTEGER NOT NULL,
          updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS watches (
          sigil TEXT PRIMARY KEY,
          profile_id TEXT,
          notes TEXT NOT NULL DEFAULT '',
          first_seen_at INTEGER NOT NULL,
          last_seen_at INTEGER NOT NULL
        );
      `);
    });
  }

  #rowToProfile(r) {
    return {
      id: r.id,
      nickname: r.nickname,
      role: r.role,
      ageBand: r.age_band,
      systemPrompt: r.system_prompt,
      model: r.model,
      allowedTools: JSON.parse(r.allowed_tools_json || "[]"),
      memoryPolicy: r.memory_policy,
      timezone: r.timezone,
      defaultLat: r.default_lat,
      defaultLon: r.default_lon,
      defaultLocation: r.default_location,
      quietStart: r.quiet_start,
      quietEnd: r.quiet_end,
      dailyLimit: r.daily_limit,
      paused: Boolean(r.paused),
      createdAt: r.created_at,
      updatedAt: r.updated_at,
    };
  }

  listAll() {
    const profiles = this.ctx.storage.sql
      .exec("SELECT * FROM profiles ORDER BY role ASC, nickname ASC")
      .toArray()
      .map((r) => this.#rowToProfile(r));
    const watches = this.ctx.storage.sql
      .exec("SELECT sigil, profile_id, notes, first_seen_at, last_seen_at FROM watches ORDER BY sigil ASC")
      .toArray()
      .map((w) => ({
        sigil: w.sigil,
        profileId: w.profile_id ?? null,
        notes: w.notes,
        firstSeenAt: w.first_seen_at,
        lastSeenAt: w.last_seen_at,
      }));
    return { profiles, watches };
  }

  getProfile(id) {
    const rows = this.ctx.storage.sql.exec("SELECT * FROM profiles WHERE id = ?", id).toArray();
    return rows.length ? this.#rowToProfile(rows[0]) : null;
  }

  /** Record watch heartbeat and resolve its assigned profile (or null if unassigned). */
  resolveWatch(sigil) {
    const now = Date.now();
    this.ctx.storage.sql.exec(
      `INSERT INTO watches (sigil, profile_id, notes, first_seen_at, last_seen_at)
       VALUES (?, NULL, '', ?, ?)
       ON CONFLICT(sigil) DO UPDATE SET last_seen_at = excluded.last_seen_at`,
      sigil,
      now,
      now,
    );
    const w = this.ctx.storage.sql.exec("SELECT profile_id FROM watches WHERE sigil = ?", sigil).one();
    if (!w.profile_id) return { sigil, profile: null };
    return { sigil, profile: this.getProfile(w.profile_id) };
  }

  upsertProfile(input, id = null) {
    const existing = id ? this.getProfile(id) : null;
    if (id && !existing) throw new BadInput("Profile not found");
    const p = validateProfile(input, existing);
    const now = Date.now();
    if (existing) {
      this.ctx.storage.sql.exec(
        `UPDATE profiles SET
          nickname = ?, role = ?, age_band = ?, system_prompt = ?, model = ?,
          allowed_tools_json = ?, memory_policy = ?, timezone = ?,
          default_lat = ?, default_lon = ?, default_location = ?,
          quiet_start = ?, quiet_end = ?, daily_limit = ?, paused = ?, updated_at = ?
         WHERE id = ?`,
        p.nickname,
        p.role,
        p.ageBand,
        p.systemPrompt,
        p.model,
        JSON.stringify(p.allowedTools),
        p.memoryPolicy,
        p.timezone,
        p.defaultLat,
        p.defaultLon,
        p.defaultLocation,
        p.quietStart,
        p.quietEnd,
        p.dailyLimit,
        p.paused ? 1 : 0,
        now,
        p.id,
      );
    } else {
      this.ctx.storage.sql.exec(
        `INSERT INTO profiles (
          id, nickname, role, age_band, system_prompt, model, allowed_tools_json,
          memory_policy, timezone, default_lat, default_lon, default_location,
          quiet_start, quiet_end, daily_limit, paused, created_at, updated_at
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
        p.id,
        p.nickname,
        p.role,
        p.ageBand,
        p.systemPrompt,
        p.model,
        JSON.stringify(p.allowedTools),
        p.memoryPolicy,
        p.timezone,
        p.defaultLat,
        p.defaultLon,
        p.defaultLocation,
        p.quietStart,
        p.quietEnd,
        p.dailyLimit,
        p.paused ? 1 : 0,
        now,
        now,
      );
    }
    return this.getProfile(p.id);
  }

  deleteProfile(id) {
    this.ctx.storage.sql.exec("UPDATE watches SET profile_id = NULL WHERE profile_id = ?", id);
    this.ctx.storage.sql.exec("DELETE FROM profiles WHERE id = ?", id);
    return { ok: true };
  }

  assignWatch(rawSigil, { profileId, notes }) {
    const sigil = normalizeSigil(rawSigil);
    if (!sigil) throw new BadInput("Invalid watch sigil");
    if (profileId !== null && profileId !== "" && !this.getProfile(profileId)) {
      throw new BadInput("Assigned profile does not exist");
    }
    const cleanProfileId = profileId || null;
    const cleanNotes = typeof notes === "string" ? notes.trim().slice(0, 120) : "";
    const now = Date.now();
    this.ctx.storage.sql.exec(
      `INSERT INTO watches (sigil, profile_id, notes, first_seen_at, last_seen_at)
       VALUES (?, ?, ?, ?, ?)
       ON CONFLICT(sigil) DO UPDATE SET profile_id = excluded.profile_id, notes = excluded.notes`,
      sigil,
      cleanProfileId,
      cleanNotes,
      now,
      now,
    );
    return { ok: true, sigil, profileId: cleanProfileId, notes: cleanNotes };
  }
}

// ============================================================================
// WatchAgent (one SQLite Durable Object per profile_id)
// Isolated audit log, follow-up window, live memories, and immutable memory_audit.
// ============================================================================

export class WatchAgent extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    ctx.blockConcurrencyWhile(async () => {
      this.ctx.storage.sql.exec(`
        CREATE TABLE IF NOT EXISTS turns (
          id TEXT PRIMARY KEY,
          created_at INTEGER NOT NULL,
          day_key TEXT NOT NULL,
          sigil TEXT NOT NULL,
          question TEXT NOT NULL,
          answer TEXT NOT NULL,
          tool_calls_json TEXT NOT NULL DEFAULT '[]',
          model TEXT NOT NULL DEFAULT '',
          prompt_tokens INTEGER NOT NULL DEFAULT 0,
          completion_tokens INTEGER NOT NULL DEFAULT 0,
          latency_ms INTEGER NOT NULL DEFAULT 0,
          flagged INTEGER NOT NULL DEFAULT 0,
          flag_reason TEXT NOT NULL DEFAULT '',
          trace_id TEXT NOT NULL DEFAULT '',
          status TEXT NOT NULL DEFAULT 'ok'
        );
        CREATE INDEX IF NOT EXISTS idx_turns_created ON turns(created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_turns_day ON turns(day_key, status);

        CREATE TABLE IF NOT EXISTS memories (
          id TEXT PRIMARY KEY,
          key TEXT NOT NULL,
          value TEXT NOT NULL,
          status TEXT NOT NULL DEFAULT 'active',
          locked INTEGER NOT NULL DEFAULT 0,
          created_at INTEGER NOT NULL,
          updated_at INTEGER NOT NULL,
          updated_by TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_memories_key ON memories(key);

        CREATE TABLE IF NOT EXISTS memory_audit (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          memory_id TEXT NOT NULL,
          ts INTEGER NOT NULL,
          action TEXT NOT NULL,
          actor_type TEXT NOT NULL,
          actor_id TEXT NOT NULL,
          old_key TEXT,
          new_key TEXT,
          old_value TEXT,
          new_value TEXT,
          reason TEXT NOT NULL DEFAULT '',
          trace_id TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX IF NOT EXISTS idx_memory_audit_ts ON memory_audit(ts DESC);
        CREATE INDEX IF NOT EXISTS idx_memory_audit_mem ON memory_audit(memory_id, ts DESC);
      `);
    });
  }

  #rowToMemory(r) {
    return {
      id: r.id,
      key: r.key,
      value: r.value,
      status: r.status,
      locked: Boolean(r.locked),
      createdAt: r.created_at,
      updatedAt: r.updated_at,
      updatedBy: r.updated_by,
    };
  }

  #recordMemoryAudit({ memoryId, action, actorType, actorId, oldKey = null, newKey = null, oldValue = null, newValue = null, reason = "", traceId = "" }) {
    this.ctx.storage.sql.exec(
      `INSERT INTO memory_audit (memory_id, ts, action, actor_type, actor_id, old_key, new_key, old_value, new_value, reason, trace_id)
       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
      memoryId,
      Date.now(),
      action,
      actorType,
      actorId,
      oldKey,
      newKey,
      oldValue,
      newValue,
      reason,
      traceId,
    );
  }

  #saveTurn(t) {
    this.ctx.storage.sql.exec(
      `INSERT INTO turns (
        id, created_at, day_key, sigil, question, answer, tool_calls_json, model,
        prompt_tokens, completion_tokens, latency_ms, flagged, flag_reason, trace_id, status
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
      t.id,
      t.createdAt,
      t.dayKey,
      t.sigil,
      t.question,
      t.answer,
      JSON.stringify(t.toolCalls ?? []),
      t.model ?? "",
      t.promptTokens ?? 0,
      t.completionTokens ?? 0,
      t.latencyMs ?? 0,
      t.flagged ? 1 : 0,
      t.flagReason ?? "",
      t.traceId ?? "",
      t.status ?? "ok",
    );
  }

  /** Summary counts for /admin overview badges. */
  getStats() {
    const pendingMemories = this.ctx.storage.sql.exec("SELECT COUNT(*) AS c FROM memories WHERE status = 'pending'").one().c;
    const activeMemories = this.ctx.storage.sql.exec("SELECT COUNT(*) AS c FROM memories WHERE status = 'active'").one().c;
    const flaggedTurns = this.ctx.storage.sql.exec("SELECT COUNT(*) AS c FROM turns WHERE flagged = 1").one().c;
    const totalTurns = this.ctx.storage.sql.exec("SELECT COUNT(*) AS c FROM turns").one().c;
    return { pendingMemories, activeMemories, flaggedTurns, totalTurns };
  }

  /** Agent tool: remember a fact (honors parent locks and memoryPolicy). */
  agentRemember({ key, value, reason, turnId, traceId, policy }) {
    if (policy === "parent_only") return { ok: false, error: "Memories are managed by parents only." };
    const clean = validateMemoryInput({ key, value, reason });
    const now = Date.now();
    const actorId = `agent:${turnId}`;

    const activeMatch = this.ctx.storage.sql
      .exec("SELECT * FROM memories WHERE key = ? AND status = 'active' LIMIT 1", clean.key)
      .toArray()[0];

    if (activeMatch?.locked) {
      return { ok: false, action: "blocked_locked", key: clean.key, error: "This memory is locked by a parent." };
    }

    const totalLive = this.ctx.storage.sql
      .exec("SELECT COUNT(*) AS c FROM memories WHERE status IN ('active', 'pending')")
      .one().c;
    if (!activeMatch && totalLive >= MAX_MEMORIES) {
      return { ok: false, error: "Memory list is full." };
    }

    if (policy === "review") {
      // Stage as a pending proposal without overwriting any active row until a parent approves.
      const pendingMatch = this.ctx.storage.sql
        .exec("SELECT * FROM memories WHERE key = ? AND status = 'pending' LIMIT 1", clean.key)
        .toArray()[0];
      if (pendingMatch) {
        this.ctx.storage.sql.exec(
          "UPDATE memories SET value = ?, updated_at = ?, updated_by = ? WHERE id = ?",
          clean.value,
          now,
          actorId,
          pendingMatch.id,
        );
        this.#recordMemoryAudit({
          memoryId: pendingMatch.id,
          action: "update",
          actorType: "agent",
          actorId: turnId,
          oldKey: pendingMatch.key,
          newKey: clean.key,
          oldValue: pendingMatch.value,
          newValue: clean.value,
          reason: clean.reason || "Updated pending proposal",
          traceId,
        });
        return { ok: true, action: "proposed_update", status: "pending", key: clean.key, value: clean.value };
      }
      const id = crypto.randomUUID();
      this.ctx.storage.sql.exec(
        "INSERT INTO memories (id, key, value, status, locked, created_at, updated_at, updated_by) VALUES (?, ?, ?, 'pending', 0, ?, ?, ?)",
        id,
        clean.key,
        clean.value,
        now,
        now,
        actorId,
      );
      this.#recordMemoryAudit({
        memoryId: id,
        action: "create",
        actorType: "agent",
        actorId: turnId,
        newKey: clean.key,
        newValue: clean.value,
        reason: clean.reason || "Proposed by watch (awaiting parent approval)",
        traceId,
      });
      return { ok: true, action: "proposed", status: "pending", key: clean.key, value: clean.value };
    }

    // policy === 'auto'
    if (activeMatch) {
      this.ctx.storage.sql.exec(
        "UPDATE memories SET value = ?, updated_at = ?, updated_by = ? WHERE id = ?",
        clean.value,
        now,
        actorId,
        activeMatch.id,
      );
      this.#recordMemoryAudit({
        memoryId: activeMatch.id,
        action: "update",
        actorType: "agent",
        actorId: turnId,
        oldKey: activeMatch.key,
        newKey: clean.key,
        oldValue: activeMatch.value,
        newValue: clean.value,
        reason: clean.reason,
        traceId,
      });
      return { ok: true, action: "updated", status: "active", key: clean.key, value: clean.value };
    }

    const id = crypto.randomUUID();
    this.ctx.storage.sql.exec(
      "INSERT INTO memories (id, key, value, status, locked, created_at, updated_at, updated_by) VALUES (?, ?, ?, 'active', 0, ?, ?, ?)",
      id,
      clean.key,
      clean.value,
      now,
      now,
      actorId,
    );
    this.#recordMemoryAudit({
      memoryId: id,
      action: "create",
      actorType: "agent",
      actorId: turnId,
      newKey: clean.key,
      newValue: clean.value,
      reason: clean.reason,
      traceId,
    });
    return { ok: true, action: "created", status: "active", key: clean.key, value: clean.value };
  }

  /** Agent tool: soft-delete an unlocked memory by key. */
  agentForget({ key, reason, turnId, traceId, policy }) {
    if (policy === "parent_only") return { ok: false, error: "Memories are managed by parents only." };
    const cleanKey = String(key ?? "").trim().toLowerCase().replace(/\s+/g, "_");
    const row = this.ctx.storage.sql
      .exec("SELECT * FROM memories WHERE key = ? AND status IN ('active', 'pending') LIMIT 1", cleanKey)
      .toArray()[0];
    if (!row) return { ok: false, error: `No memory found for '${cleanKey}'.` };
    if (row.locked) return { ok: false, action: "blocked_locked", key: cleanKey, error: "This memory is locked by a parent." };

    const now = Date.now();
    this.ctx.storage.sql.exec(
      "UPDATE memories SET status = 'deleted', updated_at = ?, updated_by = ? WHERE id = ?",
      now,
      `agent:${turnId}`,
      row.id,
    );
    this.#recordMemoryAudit({
      memoryId: row.id,
      action: "delete",
      actorType: "agent",
      actorId: turnId,
      oldKey: row.key,
      oldValue: row.value,
      reason: String(reason ?? "").slice(0, 240),
      traceId,
    });
    return { ok: true, action: "deleted", key: row.key };
  }

  /** Parent API: create a memory directly (active immediately, optional lock). */
  parentCreateMemory({ key, value, locked = false, reason = "", parentEmail, traceId = "" }) {
    const clean = validateMemoryInput({ key, value, reason });
    const now = Date.now();
    const id = crypto.randomUUID();
    this.ctx.storage.sql.exec(
      "INSERT INTO memories (id, key, value, status, locked, created_at, updated_at, updated_by) VALUES (?, ?, ?, 'active', ?, ?, ?, ?)",
      id,
      clean.key,
      clean.value,
      locked ? 1 : 0,
      now,
      now,
      `parent:${parentEmail}`,
    );
    this.#recordMemoryAudit({
      memoryId: id,
      action: "create",
      actorType: "parent",
      actorId: parentEmail,
      newKey: clean.key,
      newValue: clean.value,
      reason: clean.reason || "Created by parent",
      traceId,
    });
    return this.#rowToMemory(this.ctx.storage.sql.exec("SELECT * FROM memories WHERE id = ?", id).one());
  }

  /** Parent API: update key/value/status/locked with full audit logging. */
  parentUpdateMemory(memId, patch, { parentEmail, traceId = "" }) {
    const row = this.ctx.storage.sql.exec("SELECT * FROM memories WHERE id = ?", memId).toArray()[0];
    if (!row) throw new BadInput("Memory not found");

    const nextKey = patch.key !== undefined ? validateMemoryInput({ key: patch.key, value: row.value }).key : row.key;
    const nextValue = patch.value !== undefined ? validateMemoryInput({ key: nextKey, value: patch.value }).value : row.value;
    const nextStatus = patch.status ?? row.status;
    if (!["active", "pending", "deleted"].includes(nextStatus)) throw new BadInput("Invalid memory status");
    const nextLocked = patch.locked !== undefined ? (patch.locked ? 1 : 0) : row.locked;
    const reason = typeof patch.reason === "string" ? patch.reason.trim().slice(0, 240) : "";

    let action = "update";
    if (row.status === "pending" && nextStatus === "active") action = "approve";
    else if (row.status === "pending" && nextStatus === "deleted") action = "reject";
    else if (row.status !== "deleted" && nextStatus === "deleted") action = "delete";
    else if (row.status === "deleted" && nextStatus === "active") action = "restore";
    else if (row.locked !== nextLocked && row.key === nextKey && row.value === nextValue) {
      action = nextLocked ? "lock" : "unlock";
    }

    const now = Date.now();
    // If approving a pending proposal whose key already has an active row, supersede that active row cleanly.
    if (action === "approve") {
      const existingActive = this.ctx.storage.sql
        .exec("SELECT * FROM memories WHERE key = ? AND status = 'active' AND id != ? LIMIT 1", nextKey, row.id)
        .toArray()[0];
      if (existingActive) {
        this.ctx.storage.sql.exec(
          "UPDATE memories SET status = 'deleted', updated_at = ?, updated_by = ? WHERE id = ?",
          now,
          `parent:${parentEmail}`,
          existingActive.id,
        );
        this.#recordMemoryAudit({
          memoryId: existingActive.id,
          action: "delete",
          actorType: "parent",
          actorId: parentEmail,
          oldKey: existingActive.key,
          oldValue: existingActive.value,
          reason: `Superseded by approved memory ${row.id}`,
          traceId,
        });
      }
    }

    this.ctx.storage.sql.exec(
      "UPDATE memories SET key = ?, value = ?, status = ?, locked = ?, updated_at = ?, updated_by = ? WHERE id = ?",
      nextKey,
      nextValue,
      nextStatus,
      nextLocked,
      now,
      `parent:${parentEmail}`,
      row.id,
    );
    this.#recordMemoryAudit({
      memoryId: row.id,
      action,
      actorType: "parent",
      actorId: parentEmail,
      oldKey: row.key,
      newKey: nextKey,
      oldValue: row.value,
      newValue: nextValue,
      reason,
      traceId,
    });
    return {
      action,
      oldValue: row.value,
      memory: this.#rowToMemory(this.ctx.storage.sql.exec("SELECT * FROM memories WHERE id = ?", row.id).one()),
    };
  }

  /** Parent API: revert a memory to the value recorded in an audit log entry. */
  parentRevertMemory(memId, auditId, { parentEmail, traceId = "" }) {
    const row = this.ctx.storage.sql.exec("SELECT * FROM memories WHERE id = ?", memId).toArray()[0];
    if (!row) throw new BadInput("Memory not found");
    const entry = this.ctx.storage.sql
      .exec("SELECT * FROM memory_audit WHERE id = ? AND memory_id = ?", Number(auditId), memId)
      .toArray()[0];
    if (!entry) throw new BadInput("Audit entry not found");
    const targetKey = entry.old_key || entry.new_key || row.key;
    const targetValue = entry.old_value ?? entry.new_value;
    if (!targetValue) throw new BadInput("Audit entry has no restorable value");

    const now = Date.now();
    this.ctx.storage.sql.exec(
      "UPDATE memories SET key = ?, value = ?, status = 'active', updated_at = ?, updated_by = ? WHERE id = ?",
      targetKey,
      targetValue,
      now,
      `parent:${parentEmail}`,
      row.id,
    );
    this.#recordMemoryAudit({
      memoryId: row.id,
      action: "restore",
      actorType: "parent",
      actorId: parentEmail,
      oldKey: row.key,
      newKey: targetKey,
      oldValue: row.value,
      newValue: targetValue,
      reason: `Reverted to audit #${entry.id}`,
      traceId,
    });
    return this.#rowToMemory(this.ctx.storage.sql.exec("SELECT * FROM memories WHERE id = ?", row.id).one());
  }

  listMemoriesAndAudit() {
    const memories = this.ctx.storage.sql
      .exec("SELECT * FROM memories ORDER BY CASE status WHEN 'pending' THEN 0 WHEN 'active' THEN 1 ELSE 2 END, updated_at DESC")
      .toArray()
      .map((r) => this.#rowToMemory(r));
    const audit = this.ctx.storage.sql
      .exec("SELECT * FROM memory_audit ORDER BY id DESC LIMIT 200")
      .toArray()
      .map((a) => ({
        id: a.id,
        memoryId: a.memory_id,
        ts: a.ts,
        action: a.action,
        actorType: a.actor_type,
        actorId: a.actor_id,
        oldKey: a.old_key,
        newKey: a.new_key,
        oldValue: a.old_value,
        newValue: a.new_value,
        reason: a.reason,
        traceId: a.trace_id,
      }));
    return { memories, audit };
  }

  listTurns({ flaggedOnly = false, limit = 60 } = {}) {
    const cap = Math.min(200, Math.max(1, Number(limit) || 60));
    const rows = flaggedOnly
      ? this.ctx.storage.sql.exec("SELECT * FROM turns WHERE flagged = 1 ORDER BY created_at DESC LIMIT ?", cap).toArray()
      : this.ctx.storage.sql.exec("SELECT * FROM turns ORDER BY created_at DESC LIMIT ?", cap).toArray();
    return rows.map((t) => ({
      id: t.id,
      createdAt: t.created_at,
      sigil: t.sigil,
      question: t.question,
      answer: t.answer,
      toolCalls: JSON.parse(t.tool_calls_json || "[]"),
      model: t.model,
      promptTokens: t.prompt_tokens,
      completionTokens: t.completion_tokens,
      latencyMs: t.latency_ms,
      flagged: Boolean(t.flagged),
      flagReason: t.flag_reason,
      traceId: t.trace_id,
      status: t.status,
    }));
  }

  /** Run a full watch conversation turn: guardrails -> context -> bounded tool loop -> audit log. */
  async handleTurn({ sigil, profile, question, requestedModel, traceId }) {
    const startedAt = Date.now();
    const turnId = crypto.randomUUID();
    const now = new Date(startedAt);
    const { dayKey } = localParts(now, profile.timezone);
    const model = profile.model || this.env.DEFAULT_MODEL || requestedModel || DEFAULT_MODEL;

    return withSpan(
      "agent.turn",
      {
        "watch.sigil": sigil,
        "watch.profile_id": profile.id,
        "watch.nickname": profile.nickname,
        "watch.role": profile.role,
        "watch.question": question,
        "gen_ai.request.model": model,
        "agent.turn_id": turnId,
      },
      async (turnSpan) => {
        const finishEarly = (status, answer) => {
          const latencyMs = Date.now() - startedAt;
          this.#saveTurn({ id: turnId, createdAt: startedAt, dayKey, sigil, question, answer, model, latencyMs, traceId, status });
          turnSpan?.setAttribute("agent.status", status);
          turnSpan?.setAttribute("watch.answer", answer);
          return formatOpenAiCompletion({ id: `chatcmpl-${turnId}`, model, text: answer });
        };

        // 1. Pre-LLM guardrails
        if (profile.paused) {
          return finishEarly("paused", "The assistant is paused right now. Ask a parent if you need it turned on.");
        }
        if (isQuietHours(now, profile.timezone, profile.quietStart, profile.quietEnd)) {
          return finishEarly("quiet_hours", "It is quiet time right now. Ask me again later.");
        }
        if (profile.dailyLimit > 0) {
          const count = this.ctx.storage.sql
            .exec("SELECT COUNT(*) AS c FROM turns WHERE day_key = ? AND status = 'ok'", dayKey)
            .one().c;
          if (count >= profile.dailyLimit) {
            return finishEarly("rate_limited", "You have used all your questions for today. Ask me again tomorrow.");
          }
        }

        // 2. Load active memories & rolling follow-up turns
        const { memories, history } = await withSpan("agent.load_context", { "watch.profile_id": profile.id }, async () => {
          const mems = this.ctx.storage.sql
            .exec("SELECT * FROM memories WHERE status = 'active' ORDER BY updated_at DESC LIMIT ?", MAX_MEMORIES)
            .toArray()
            .map((r) => this.#rowToMemory(r));
          const cutoff = startedAt - FOLLOWUP_WINDOW_MS;
          const recent = this.ctx.storage.sql
            .exec(
              "SELECT question, answer FROM turns WHERE status = 'ok' AND created_at >= ? ORDER BY created_at DESC LIMIT ?",
              cutoff,
              MAX_FOLLOWUP_TURNS,
            )
            .toArray()
            .reverse();
          return { memories: mems, history: recent };
        });

        turnSpan?.setAttribute("watch.history_turns", history.length);
        turnSpan?.setAttribute("watch.active_memories", memories.length);

        const messages = [{ role: "system", content: buildSystemPrompt(profile, memories, now) }];
        for (const h of history) {
          messages.push({ role: "user", content: h.question });
          messages.push({ role: "assistant", content: h.answer });
        }
        messages.push({ role: "user", content: question });

        const tools = toolDefinitionsFor(profile);
        const toolLog = [];
        let promptTokens = 0;
        let completionTokens = 0;
        let finalRaw = "";

        const upstreamBase = (this.env.UPSTREAM_BASE_URL || "https://llm.abl.dev").replace(/\/+$/, "");
        const upstreamKey = this.env.UPSTREAM_API_KEY || "";
        if (!upstreamKey) {
          return finishEarly("error", "The assistant is not connected to a model yet.");
        }

        const deadline = startedAt + TURN_DEADLINE_MS;

        for (let round = 0; round <= MAX_TOOL_ROUNDS; round++) {
          const remaining = deadline - Date.now();
          if (remaining < 1500) break;

          const allowToolsThisRound = tools.length > 0 && round < MAX_TOOL_ROUNDS;
          const payload = {
            model,
            max_tokens: 700,
            messages,
            ...(allowToolsThisRound ? { tools, tool_choice: "auto" } : {}),
          };

          const data = await withSpan(
            "llm.completion",
            { "gen_ai.request.model": model, "agent.round": round, "watch.nickname": profile.nickname },
            async (llmSpan) => {
              const ac = new AbortController();
              const timer = setTimeout(() => ac.abort(), remaining);
              try {
                const res = await fetch(`${upstreamBase}/v1/chat/completions`, {
                  method: "POST",
                  signal: ac.signal,
                  headers: {
                    Authorization: `Bearer ${upstreamKey}`,
                    "Content-Type": "application/json",
                    "User-Agent": "watch-agent/1.0",
                    "X-Watch-Sigil": sigil,
                  },
                  body: JSON.stringify(payload),
                });
                llmSpan?.setAttribute("http.response.status_code", res.status);
                if (!res.ok) {
                  const errText = (await res.text()).slice(0, 200);
                  throw new Error(`Upstream ${res.status}: ${errText}`);
                }
                const body = await res.json();
                const u = body?.usage ?? {};
                llmSpan?.setAttribute("gen_ai.usage.input_tokens", u.prompt_tokens ?? 0);
                llmSpan?.setAttribute("gen_ai.usage.output_tokens", u.completion_tokens ?? 0);
                return body;
              } finally {
                clearTimeout(timer);
              }
            },
          );

          promptTokens += data?.usage?.prompt_tokens ?? 0;
          completionTokens += data?.usage?.completion_tokens ?? 0;
          const msg = data?.choices?.[0]?.message;
          if (!msg) break;

          const calls = Array.isArray(msg.tool_calls) ? msg.tool_calls : [];
          if (!calls.length || !allowToolsThisRound) {
            finalRaw = typeof msg.content === "string" ? msg.content : "";
            break;
          }

          messages.push({ role: "assistant", content: msg.content ?? null, tool_calls: calls });
          for (const call of calls.slice(0, 4)) {
            const toolName = call?.function?.name ?? "";
            const toolArgs = call?.function?.arguments ?? "{}";
            const result = await executeTool(toolName, toolArgs, {
              profile,
              agent: this,
              turnId,
              traceId,
              withSpan,
            });
            toolLog.push({ name: toolName, args: toolArgs, result });
            messages.push({
              role: "tool",
              tool_call_id: call.id,
              name: toolName,
              content: JSON.stringify(result),
            });
          }
        }

        const shaped = extractFlagAndShapeReply(finalRaw);
        const answer = shaped.text || "Sorry, I did not have an answer for that.";
        const latencyMs = Date.now() - startedAt;

        await withSpan("audit.save", { "watch.profile_id": profile.id, "agent.flagged": shaped.flagged }, async () => {
          this.#saveTurn({
            id: turnId,
            createdAt: startedAt,
            dayKey,
            sigil,
            question,
            answer,
            toolCalls: toolLog,
            model,
            promptTokens,
            completionTokens,
            latencyMs,
            flagged: shaped.flagged,
            flagReason: shaped.flagReason,
            traceId,
            status: "ok",
          });
        });

        turnSpan?.setAttribute("watch.answer", answer);
        turnSpan?.setAttribute("gen_ai.usage.input_tokens", promptTokens);
        turnSpan?.setAttribute("gen_ai.usage.output_tokens", completionTokens);
        turnSpan?.setAttribute("agent.tool_count", toolLog.length);
        turnSpan?.setAttribute("agent.tool_names", toolLog.map((t) => t.name).join(","));
        turnSpan?.setAttribute("agent.flagged", shaped.flagged);
        turnSpan?.setAttribute("agent.flag_reason", shaped.flagReason);
        turnSpan?.setAttribute("agent.status", "ok");

        return formatOpenAiCompletion({
          id: `chatcmpl-${turnId}`,
          model,
          text: answer,
          usage: { prompt_tokens: promptTokens, completion_tokens: completionTokens },
        });
      },
    );
  }
}

// ============================================================================
// Worker entrypoint (device API + Cloudflare Access parent /admin console)
// ============================================================================

let certs = { at: 0, keys: [] };
async function accessKeys(team) {
  if (Date.now() - certs.at > 3_600_000) {
    const r = await fetch(`https://${team}/cdn-cgi/access/certs`);
    if (!r.ok) throw new Error("access certs");
    certs = { at: Date.now(), keys: (await r.json()).keys };
  }
  return certs.keys;
}

function registryStub(ctx) {
  return ctx.exports.WatchRegistry.get(ctx.exports.WatchRegistry.idFromName("registry"));
}

function agentStub(ctx, profileId) {
  return ctx.exports.WatchAgent.get(ctx.exports.WatchAgent.idFromName(profileId));
}

async function readJsonBody(req, maxBytes = 16_384) {
  const raw = (await req.text()).slice(0, maxBytes);
  try {
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object") throw new Error("not object");
    return parsed;
  } catch {
    throw new BadInput("Invalid JSON body");
  }
}

export default {
  async fetch(req, env, ctx) {
    const url = new URL(req.url);
    const traceId = traceIdFromHeader(req);
    const extra = { "X-Trace-Id": traceId };

    if (url.pathname === "/health" && req.method === "GET") {
      return json({ ok: true, service: "watch-agent" }, 200, extra);
    }

    // ---- Device OpenAI-compatible API (/v1/models, /v1/chat/completions) ----
    if (url.pathname === "/v1/models" || url.pathname === "/v1/chat/completions") {
      if (!(await deviceOk(req.headers.get("Authorization"), env.DEVICE_TOKEN_SHA256))) {
        return json({ error: { message: "Unauthorized" } }, 401, extra);
      }

      if (url.pathname === "/v1/models") {
        if (req.method !== "GET") return reply("method", 405, undefined, extra);
        const model = env.DEFAULT_MODEL || DEFAULT_MODEL;
        return json({ object: "list", data: [{ id: model, object: "model" }] }, 200, extra);
      }

      if (req.method !== "POST") return reply("method", 405, undefined, extra);

      let body;
      let question;
      try {
        body = await readJsonBody(req, 16_384);
        question = extractQuestion(body);
      } catch (e) {
        return json({ error: { message: e.message } }, 400, extra);
      }

      const sigil = normalizeSigil(req.headers.get("X-Watch-Sigil")) ?? "unknown-watch";
      const reg = registryStub(ctx);
      const { profile } = await withSpan("registry.resolve", { "watch.sigil": sigil }, () => reg.resolveWatch(sigil));

      if (!profile) {
        const msg = "This watch is not set up yet. Ask a parent to assign it online.";
        return json(
          formatOpenAiCompletion({ id: `chatcmpl-unassigned-${Date.now()}`, model: env.DEFAULT_MODEL || DEFAULT_MODEL, text: msg }),
          200,
          extra,
        );
      }

      try {
        const completion = await agentStub(ctx, profile.id).handleTurn({
          sigil,
          profile,
          question,
          requestedModel: typeof body.model === "string" ? body.model : "",
          traceId,
        });
        return json(completion, 200, extra);
      } catch (e) {
        return json({ error: { message: e?.message ?? "Agent error" } }, 502, extra);
      }
    }

    // ---- Parent Admin UI & API (Cloudflare Access) ----
    if (url.pathname !== "/admin" && !url.pathname.startsWith("/admin/")) {
      return reply("not found", 404, undefined, extra);
    }

    const team = env.ACCESS_TEAM_DOMAIN;
    const email = await accessEmail(req.headers.get("Cf-Access-Jwt-Assertion"), {
      team,
      aud: env.ACCESS_AUD,
      keys: () => accessKeys(team),
    });
    if (!email) return reply("Sign in through Cloudflare Access.", 403, undefined, extra);

    if (url.pathname === "/admin" || url.pathname === "/admin/") {
      if (req.method !== "GET") return reply("method", 405);
      const nonce = crypto.randomUUID();
      return reply(page(nonce, { parentEmail: email, honeycombUrlTemplate: env.HONEYCOMB_TRACE_URL_TEMPLATE || "" }), 200, "text/html; charset=utf-8", {
        "Content-Security-Policy": `default-src 'none'; script-src 'nonce-${nonce}'; style-src 'nonce-${nonce}'; connect-src 'self'; form-action 'none'; base-uri 'none'; frame-ancestors 'none'`,
      });
    }

    // Mutations must originate from our own /admin page with application/json.
    if (req.method !== "GET") {
      if (req.headers.get("Origin") !== url.origin || !req.headers.get("Content-Type")?.startsWith("application/json")) {
        return reply("denied", 403);
      }
    }

    const reg = registryStub(ctx);
    const p = url.pathname;

    try {
      if (p === "/admin/api/overview" && req.method === "GET") {
        const { profiles, watches } = await reg.listAll();
        const stats = {};
        await Promise.all(
          profiles.map(async (pr) => {
            stats[pr.id] = await agentStub(ctx, pr.id).getStats();
          }),
        );
        return json({ parentEmail: email, profiles, watches, stats }, 200, extra);
      }

      if (p === "/admin/api/profiles" && req.method === "POST") {
        const b = await readJsonBody(req);
        const created = await reg.upsertProfile(b, null);
        return json({ profile: created }, 201, extra);
      }

      let m = /^\/admin\/api\/profiles\/([0-9a-f-]{8,64})$/.exec(p);
      if (m) {
        const profileId = m[1];
        if (req.method === "PUT") {
          const b = await readJsonBody(req);
          const updated = await reg.upsertProfile(b, profileId);
          return json({ profile: updated }, 200, extra);
        }
        if (req.method === "DELETE") {
          return json(await reg.deleteProfile(profileId), 200, extra);
        }
        return reply("method", 405);
      }

      m = /^\/admin\/api\/watches\/([a-z0-9-]{1,32})$/i.exec(p);
      if (m && req.method === "PUT") {
        const b = await readJsonBody(req);
        return json(await reg.assignWatch(m[1], { profileId: b.profileId ?? null, notes: b.notes ?? "" }), 200, extra);
      }

      m = /^\/admin\/api\/profiles\/([0-9a-f-]{8,64})\/turns$/.exec(p);
      if (m && req.method === "GET") {
        const flaggedOnly = url.searchParams.get("flagged") === "1";
        const limit = Number(url.searchParams.get("limit") || 60);
        const turns = await agentStub(ctx, m[1]).listTurns({ flaggedOnly, limit });
        return json({ turns }, 200, extra);
      }

      m = /^\/admin\/api\/profiles\/([0-9a-f-]{8,64})\/memories$/.exec(p);
      if (m) {
        const profileId = m[1];
        if (req.method === "GET") {
          return json(await agentStub(ctx, profileId).listMemoriesAndAudit(), 200, extra);
        }
        if (req.method === "POST") {
          const b = await readJsonBody(req);
          const profile = await reg.getProfile(profileId);
          if (!profile) return json({ error: "Profile not found" }, 404, extra);
          const mem = await withSpan(
            "admin.memory_edit",
            {
              "watch.profile_id": profileId,
              "watch.nickname": profile.nickname,
              "memory.action": "create",
              "memory.actor": email,
              "memory.key": String(b.key ?? ""),
              "memory.new_value": String(b.value ?? ""),
            },
            () =>
              agentStub(ctx, profileId).parentCreateMemory({
                key: b.key,
                value: b.value,
                locked: Boolean(b.locked),
                reason: b.reason ?? "",
                parentEmail: email,
                traceId,
              }),
          );
          return json({ memory: mem }, 201, extra);
        }
        return reply("method", 405);
      }

      m = /^\/admin\/api\/profiles\/([0-9a-f-]{8,64})\/memories\/([0-9a-f-]{8,64})$/.exec(p);
      if (m && req.method === "PUT") {
        const [, profileId, memId] = m;
        const b = await readJsonBody(req);
        const profile = await reg.getProfile(profileId);
        if (!profile) return json({ error: "Profile not found" }, 404, extra);
        const res = await withSpan(
          "admin.memory_edit",
          { "watch.profile_id": profileId, "watch.nickname": profile.nickname, "memory.actor": email },
          async (span) => {
            const out = await agentStub(ctx, profileId).parentUpdateMemory(memId, b, { parentEmail: email, traceId });
            span?.setAttribute("memory.action", out.action);
            span?.setAttribute("memory.key", out.memory.key);
            span?.setAttribute("memory.old_value", out.oldValue ?? "");
            span?.setAttribute("memory.new_value", out.memory.value);
            return out;
          },
        );
        return json({ memory: res.memory }, 200, extra);
      }

      m = /^\/admin\/api\/profiles\/([0-9a-f-]{8,64})\/memories\/([0-9a-f-]{8,64})\/revert$/.exec(p);
      if (m && req.method === "POST") {
        const [, profileId, memId] = m;
        const b = await readJsonBody(req);
        const profile = await reg.getProfile(profileId);
        if (!profile) return json({ error: "Profile not found" }, 404, extra);
        const mem = await withSpan(
          "admin.memory_edit",
          { "watch.profile_id": profileId, "watch.nickname": profile.nickname, "memory.action": "revert", "memory.actor": email },
          () => agentStub(ctx, profileId).parentRevertMemory(memId, b.auditId, { parentEmail: email, traceId }),
        );
        return json({ memory: mem }, 200, extra);
      }

      return reply("not found", 404, undefined, extra);
    } catch (e) {
      if (e instanceof BadInput) return json({ error: e.message }, 400, extra);
      return json({ error: e?.message ?? "Server error" }, 500, extra);
    }
  },
};
