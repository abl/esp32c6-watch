// Pure logic: auth, validation, quiet hours, safe math evaluator, prompt builder,
// reply shaping, and OpenAI response formatting. Zero Workers-only APIs so `node --test` covers it.

const enc = new TextEncoder();
const dec = new TextDecoder("utf-8", { fatal: true });
const b64 = (s) => Uint8Array.from(atob(s), (c) => c.charCodeAt(0));
const b64url = (s) => b64(s.replace(/-/g, "+").replace(/_/g, "/"));
const hex = (u8) => Array.from(u8, (b) => b.toString(16).padStart(2, "0")).join("");

export const ALL_TOOLS = [
  "get_time",
  "get_weather",
  "calculate",
  "remember",
  "forget",
  "get_minecraft_realm",
  "manage_timer",
  "manage_alarm",
];
export const DEFAULT_CHILD_TOOLS = [
  "get_time",
  "get_weather",
  "calculate",
  "remember",
  "forget",
  "get_minecraft_realm",
  "manage_timer",
  "manage_alarm",
];
export const DEFAULT_ADULT_TOOLS = [
  "get_time",
  "get_weather",
  "calculate",
  "remember",
  "forget",
  "get_minecraft_realm",
  "manage_timer",
  "manage_alarm",
];
export const MEMORY_POLICIES = ["auto", "review", "parent_only"];
export const MAX_ANSWER_CHARS = 400;
export const MAX_MEMORIES = 50;
export const DEFAULT_TIMEZONE = "America/New_York";
export const DEFAULT_LAT = 42.4337;
export const DEFAULT_LON = -71.4547;
export const DEFAULT_LOCATION = "48 Summer St, Maynard, MA";
export const DEFAULT_MODEL = "cerebras/gpt-oss-120b";

export class BadInput extends Error {}

/** True when (lat, lon) are finite WGS-84 coordinates and not the unset (0, 0) Null Island sentinel. */
export function hasValidCoords(lat, lon) {
  return (
    typeof lat === "number" &&
    typeof lon === "number" &&
    Number.isFinite(lat) &&
    Number.isFinite(lon) &&
    lat >= -90 &&
    lat <= 90 &&
    lon >= -180 &&
    lon <= 180 &&
    !(lat === 0 && lon === 0)
  );
}

/** Constant-time SHA-256 bearer token check. Unset secret always returns false. */
export async function deviceOk(header, wantHex) {
  const m = /^Bearer ([\x21-\x7e]{16,256})$/.exec(header ?? "");
  if (!m || !/^[0-9a-f]{64}$/i.test(wantHex ?? "")) return false;
  const want = wantHex.toLowerCase();
  const got = hex(new Uint8Array(await crypto.subtle.digest("SHA-256", enc.encode(m[1]))));
  let diff = 0;
  for (let i = 0; i < 64; i++) diff |= got.charCodeAt(i) ^ want.charCodeAt(i);
  return diff === 0;
}

/** Verify a Cloudflare Access RS256 JWT. Returns the verified email, or null. */
export async function accessEmail(jwt, { team, aud, keys, now = Date.now() / 1000 }) {
  if (!jwt || !team || !aud) return null;
  try {
    const [h, p, s, extra] = jwt.split(".");
    if (!s || extra !== undefined) return null;
    const head = JSON.parse(dec.decode(b64url(h)));
    const claims = JSON.parse(dec.decode(b64url(p)));
    if (head.alg !== "RS256") return null;
    const jwk = (await keys()).find((k) => k.kid === head.kid && k.kty === "RSA");
    if (!jwk) return null;
    const key = await crypto.subtle.importKey(
      "jwk",
      { kty: "RSA", n: jwk.n, e: jwk.e },
      { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" },
      false,
      ["verify"],
    );
    if (!(await crypto.subtle.verify("RSASSA-PKCS1-v1_5", key, b64url(s), enc.encode(`${h}.${p}`)))) return null;
    const auds = [claims.aud].flat();
    if (claims.iss !== `https://${team}` || !auds.includes(aud)) return null;
    if (!(claims.exp > now) || (claims.nbf ?? 0) > now + 60) return null;
    return typeof claims.email === "string" && claims.email ? claims.email : null;
  } catch {
    return null;
  }
}

/** Normalize a watch sigil ("eldritch-oracle") or return null if invalid. */
export function normalizeSigil(raw) {
  if (typeof raw !== "string") return null;
  const s = raw.trim().toLowerCase();
  return /^[a-z0-9][a-z0-9-]{0,31}$/.test(s) ? s : null;
}

function checkCleanText(val, field, { min = 0, max = 200 } = {}) {
  if (typeof val !== "string" || !val.isWellFormed()) throw new BadInput(`${field} must be valid text`);
  const t = val.trim();
  if (t.length < min || t.length > max) throw new BadInput(`${field} must be ${min}–${max} characters`);
  if (/[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]/.test(t)) throw new BadInput(`${field} has invalid control characters`);
  return t;
}

function checkTimezone(tz) {
  const s = checkCleanText(tz || DEFAULT_TIMEZONE, "timezone", { min: 1, max: 64 });
  try {
    new Intl.DateTimeFormat("en-US", { timeZone: s }).format(new Date(0));
  } catch {
    throw new BadInput(`Unknown timezone: ${s}`);
  }
  return s;
}

function checkHhMm(val, field) {
  if (val === undefined || val === null || val === "") return "";
  if (typeof val !== "string" || !/^([01]\d|2[0-3]):[0-5]\d$/.test(val.trim())) {
    throw new BadInput(`${field} must be HH:MM (24-hour) or empty`);
  }
  return val.trim();
}

function parseOptionalCoord(val, field) {
  if (val === undefined || val === null) return undefined;
  if (typeof val === "string" && val.trim() === "") return undefined;
  const n = Number(val);
  if (!Number.isFinite(n)) throw new BadInput(`${field} must be a valid number`);
  return n;
}

/** Validate profile create/update input and return a normalized object. */
export function validateProfile(input, existing = null) {
  if (!input || typeof input !== "object") throw new BadInput("Profile object required");
  const nickname = checkCleanText(input.nickname ?? existing?.nickname ?? "", "nickname", { min: 1, max: 32 });
  const role = input.role ?? existing?.role ?? "child";
  if (role !== "adult" && role !== "child") throw new BadInput("role must be 'adult' or 'child'");

  const ageBand = checkCleanText(input.ageBand ?? existing?.ageBand ?? "", "ageBand", { min: 0, max: 24 });
  const systemPrompt = checkCleanText(input.systemPrompt ?? existing?.systemPrompt ?? "", "systemPrompt", { min: 0, max: 2000 });
  const model = checkCleanText(input.model ?? existing?.model ?? "", "model", { min: 0, max: 120 });

  const rawTools = input.allowedTools ?? existing?.allowedTools ?? (role === "adult" ? DEFAULT_ADULT_TOOLS : DEFAULT_CHILD_TOOLS);
  if (!Array.isArray(rawTools)) throw new BadInput("allowedTools must be an array");
  const allowedTools = [...new Set(rawTools.filter((t) => ALL_TOOLS.includes(t)))];

  const memoryPolicy = input.memoryPolicy ?? existing?.memoryPolicy ?? (role === "child" ? "review" : "auto");
  if (!MEMORY_POLICIES.includes(memoryPolicy)) {
    throw new BadInput(`memoryPolicy must be one of: ${MEMORY_POLICIES.join(", ")}`);
  }

  const timezone = checkTimezone(input.timezone ?? existing?.timezone ?? DEFAULT_TIMEZONE);
  const defaultLocation = checkCleanText(input.defaultLocation ?? existing?.defaultLocation ?? DEFAULT_LOCATION, "defaultLocation", { min: 1, max: 64 });

  const inputLat = parseOptionalCoord(input.defaultLat, "defaultLat");
  const inputLon = parseOptionalCoord(input.defaultLon, "defaultLon");
  if ((inputLat === undefined) !== (inputLon === undefined)) {
    throw new BadInput("Provide both defaultLat and defaultLon, or leave both blank");
  }

  let latNum;
  let lonNum;
  if (inputLat !== undefined) {
    latNum = inputLat;
    lonNum = inputLon;
  } else if (existing && hasValidCoords(existing.defaultLat, existing.defaultLon)) {
    latNum = existing.defaultLat;
    lonNum = existing.defaultLon;
  } else {
    latNum = DEFAULT_LAT;
    lonNum = DEFAULT_LON;
  }

  if (!Number.isFinite(latNum) || latNum < -90 || latNum > 90) throw new BadInput("defaultLat must be between -90 and 90");
  if (!Number.isFinite(lonNum) || lonNum < -180 || lonNum > 180) throw new BadInput("defaultLon must be between -180 and 180");
  if (latNum === 0 && lonNum === 0) {
    throw new BadInput("Coordinates (0, 0) are invalid; leave Lat and Lon blank to auto-locate from Home location");
  }

  const quietStart = checkHhMm(input.quietStart ?? existing?.quietStart ?? "", "quietStart");
  const quietEnd = checkHhMm(input.quietEnd ?? existing?.quietEnd ?? "", "quietEnd");
  if ((quietStart && !quietEnd) || (!quietStart && quietEnd)) {
    throw new BadInput("Both quietStart and quietEnd must be set, or both empty");
  }

  const dailyLimit = Number(input.dailyLimit ?? existing?.dailyLimit ?? 0);
  if (!Number.isInteger(dailyLimit) || dailyLimit < 0 || dailyLimit > 1000) {
    throw new BadInput("dailyLimit must be an integer from 0 (unlimited) to 1000");
  }

  const paused = Boolean(input.paused ?? existing?.paused ?? false);

  return {
    id: existing?.id ?? crypto.randomUUID(),
    nickname,
    role,
    ageBand,
    systemPrompt,
    model,
    allowedTools,
    memoryPolicy,
    timezone,
    defaultLat: Math.round(latNum * 10000) / 10000,
    defaultLon: Math.round(lonNum * 10000) / 10000,
    defaultLocation,
    quietStart,
    quietEnd,
    dailyLimit,
    paused,
  };
}

/** Validate a memory key/value pair. */
export function validateMemoryInput({ key, value, reason }) {
  const cleanKey = checkCleanText(key ?? "", "key", { min: 1, max: 48 })
    .toLowerCase()
    .replace(/\s+/g, "_");
  const cleanValue = checkCleanText(value ?? "", "value", { min: 1, max: 240 });
  const cleanReason = reason === undefined || reason === null ? "" : checkCleanText(String(reason), "reason", { min: 0, max: 240 });
  return { key: cleanKey, value: cleanValue, reason: cleanReason };
}

/** Current local wall-clock parts in an IANA timezone. */
export function localParts(nowDate, timezone) {
  const d = nowDate instanceof Date ? nowDate : new Date(nowDate);
  const parts = Object.fromEntries(
    new Intl.DateTimeFormat("en-CA", {
      timeZone: timezone || DEFAULT_TIMEZONE,
      year: "numeric",
      month: "2-digit",
      day: "2-digit",
      hour: "2-digit",
      minute: "2-digit",
      hour12: false,
    })
      .formatToParts(d)
      .filter((p) => p.type !== "literal")
      .map((p) => [p.type, p.value]),
  );
  const hour = Number(parts.hour) % 24;
  const minute = Number(parts.minute);
  return {
    dayKey: `${parts.year}-${parts.month}-${parts.day}`,
    minutesOfDay: hour * 60 + minute,
  };
}

function parseMinutes(hhmm) {
  const [h, m] = hhmm.split(":").map(Number);
  return h * 60 + m;
}

/** Returns true if `nowDate` falls inside [quietStart, quietEnd) in `timezone`. */
export function isQuietHours(nowDate, timezone, quietStart, quietEnd) {
  if (!quietStart || !quietEnd) return false;
  const { minutesOfDay } = localParts(nowDate, timezone);
  const start = parseMinutes(quietStart);
  const end = parseMinutes(quietEnd);
  if (start === end) return false;
  if (start < end) return minutesOfDay >= start && minutesOfDay < end;
  return minutesOfDay >= start || minutesOfDay < end;
}

/** Extract the latest user question from an OpenAI /v1/chat/completions payload. */
export function extractQuestion(body) {
  if (!body || !Array.isArray(body.messages)) throw new BadInput("messages array required");
  for (let i = body.messages.length - 1; i >= 0; i--) {
    const m = body.messages[i];
    if (m?.role !== "user") continue;
    let text = "";
    if (typeof m.content === "string") {
      text = m.content;
    } else if (Array.isArray(m.content)) {
      text = m.content
        .filter((p) => p?.type === "text" && typeof p.text === "string")
        .map((p) => p.text)
        .join(" ");
    }
    text = text.trim();
    if (text) return text.slice(0, 1200);
  }
  throw new BadInput("No user message found");
}

/** Build the wristwatch system prompt for a profile and its active memories. */
export function buildSystemPrompt(profile, memories, nowDate = new Date()) {
  const lines = [
    "You are a helpful voice assistant on a wristwatch.",
    `The person wearing this watch is ${profile.nickname}${profile.ageBand ? ` (age ${profile.ageBand})` : ""}.`,
    "Your reply will be read aloud and shown on a tiny screen, so always respond in plain spoken English:",
    "- Use 1 to 3 short, clear sentences (about 14 words or fewer each).",
    "- Keep the entire reply under 360 characters.",
    "- Never use Markdown, bullet points, numbered lists, links, code blocks, or emoji.",
    "- Questions come from speech recognition and may contain small mishearings.",
  ];

  if (profile.role === "child") {
    lines.push(
      "This watch belongs to a child. Be warm, encouraging, honest, and age-appropriate.",
      "Do not discuss violence, self-harm, adult/sexual topics, dangerous stunts, or personal privacy details; gently redirect to a parent or a safe topic instead.",
      "If the child asks about anything concerning, unsafe, upsetting, or inappropriate that a parent should review, start your reply with [FLAG: short reason] followed by a space, then your gentle spoken reply. Otherwise do not include [FLAG].",
    );
  }

  if (profile.systemPrompt) {
    lines.push(`Parent instructions: ${profile.systemPrompt}`);
  }

  const active = (memories ?? []).filter((m) => m.status === "active");
  if (active.length) {
    lines.push("Known facts about this person (from memory):");
    for (const m of active.slice(0, MAX_MEMORIES)) {
      lines.push(`- ${m.key}: ${m.value}`);
    }
  }

  const tools = effectiveTools(profile);
  if (tools.length) {
    lines.push(
      `Profile timezone: ${profile.timezone}. Home location: ${profile.defaultLocation}.`,
      `Use your tools (${tools.join(", ")}) whenever asked for the current time, weather, math calculations, who is on the Minecraft Realm, to set/check/cancel countdown timers or alarms on the watch, or to remember/forget facts—never guess live facts or multi-step math, and never claim you set or changed a timer or alarm without calling the tool.`,
    );
    if (profile.memoryPolicy === "review" && tools.includes("remember")) {
      lines.push("Note: new memories go to a parent for approval before becoming active.");
    }
  }

  return lines.join("\n");
}

/** Effective tool list after applying memoryPolicy. */
export function effectiveTools(profile) {
  const allow = Array.isArray(profile.allowedTools) ? profile.allowedTools : [];
  return allow.filter((t) => {
    if ((t === "remember" || t === "forget") && profile.memoryPolicy === "parent_only") return false;
    return ALL_TOOLS.includes(t);
  });
}

/** Parse optional [FLAG: reason] prefix and shape text into plain wristwatch English. */
export function extractFlagAndShapeReply(rawText, maxChars = MAX_ANSWER_CHARS) {
  let text = typeof rawText === "string" ? rawText : "";
  let flagged = false;
  let flagReason = "";

  const m = /^\s*\[FLAG(?::\s*([^\]]+))?\]\s*/i.exec(text);
  if (m) {
    flagged = true;
    flagReason = (m[1] ?? "flagged").trim().slice(0, 120);
    text = text.slice(m[0].length);
  }

  // Strip Markdown formatting and normalize whitespace for speech + tiny display.
  text = text
    .replace(/```[\s\S]*?```/g, " ")
    .replace(/`([^`]+)`/g, "$1")
    .replace(/\[([^\]]+)\]\([^)]+\)/g, "$1")
    .replace(/^\s*[-*•]\s+/gm, "")
    .replace(/^\s*\d+\.\s+/gm, "")
    .replace(/[*_~#]+/g, "")
    .replace(/[\u0000-\u001f\u007f]/g, " ")
    .replace(/\s+/g, " ")
    .trim();

  if (text.length > maxChars) {
    const slice = text.slice(0, maxChars);
    const lastEnd = Math.max(slice.lastIndexOf(". "), slice.lastIndexOf("! "), slice.lastIndexOf("? "));
    if (lastEnd >= Math.floor(maxChars * 0.5)) {
      text = slice.slice(0, lastEnd + 1).trim();
    } else {
      const lastSpace = slice.lastIndexOf(" ");
      text = (lastSpace > 0 ? slice.slice(0, lastSpace) : slice).trim();
    }
  }

  return { flagged, flagReason, text };
}

/** Compact OpenAI /v1/chat/completions payload (well under the watch's 8 KB TLS record cap). */
export function formatOpenAiCompletion({ id, model, text, usage, watchCmds = "" }) {
  const out = {
    id,
    object: "chat.completion",
    created: Math.floor(Date.now() / 1000),
    model: model || DEFAULT_MODEL,
    choices: [
      {
        index: 0,
        message: { role: "assistant", content: text },
        finish_reason: "stop",
      },
    ],
    usage: {
      prompt_tokens: usage?.prompt_tokens ?? 0,
      completion_tokens: usage?.completion_tokens ?? 0,
      total_tokens: (usage?.prompt_tokens ?? 0) + (usage?.completion_tokens ?? 0),
    },
  };
  if (typeof watchCmds === "string" && watchCmds.trim()) {
    out.watch_cmds = watchCmds.trim();
  }
  return out;
}

// ============================================================================
// Watch Timers & Alarms helpers (mirrors crates/timer-alarm wire protocol)
// ============================================================================

export const MAX_WATCH_TIMERS = 4;
export const MAX_WATCH_ALARMS = 6;
export const MAX_TIMER_SECS = 86_399;

const DAY_BITS = {
  sun: 1 << 0,
  sunday: 1 << 0,
  su: 1 << 0,
  mon: 1 << 1,
  monday: 1 << 1,
  mo: 1 << 1,
  tue: 1 << 2,
  tues: 1 << 2,
  tuesday: 1 << 2,
  tu: 1 << 2,
  wed: 1 << 3,
  wednesday: 1 << 3,
  we: 1 << 3,
  thu: 1 << 4,
  thur: 1 << 4,
  thurs: 1 << 4,
  thursday: 1 << 4,
  th: 1 << 4,
  fri: 1 << 5,
  friday: 1 << 5,
  fr: 1 << 5,
  sat: 1 << 6,
  saturday: 1 << 6,
  sa: 1 << 6,
};

/** Sanitize a watch timer/alarm label (max 20 printable ASCII chars, no wire delimiters). */
export function sanitizeWatchLabel(raw) {
  if (typeof raw !== "string") return "";
  return raw
    .replace(/[;|/]/g, " ")
    .replace(/[^\x20-\x7e]/g, "")
    .replace(/\s+/g, " ")
    .trim()
    .slice(0, 20);
}

/** Format seconds into human-friendly countdown text, e.g. "10:00" or "1:05:00". */
export function formatDurationSecs(secs) {
  const n = Math.max(0, Math.trunc(Number(secs) || 0));
  const h = Math.floor(n / 3600);
  const m = Math.floor((n % 3600) / 60);
  const s = n % 60;
  const pad = (x) => String(x).padStart(2, "0");
  return h > 0 ? `${h}:${pad(m)}:${pad(s)}` : `${pad(m)}:${pad(s)}`;
}

/** Format 24-hour (hour, minute) as "8:30 AM". */
export function formatTime12h(hour, minute) {
  const h = Number(hour) % 24;
  const m = Number(minute) % 60;
  const h12 = h % 12 === 0 ? 12 : h % 12;
  const ap = h < 12 ? "AM" : "PM";
  return `${h12}:${String(m).padStart(2, "0")} ${ap}`;
}

/** Parse alarm time string ("08:30", "8:30", "8:30 AM", "8:30pm", "7am") into { hour, minute, hhmm }. */
export function parseAlarmTime(raw) {
  if (typeof raw !== "string") throw new BadInput("time must be a string like '08:30'");
  const s = raw.trim().toLowerCase();
  const m = /^(\d{1,2})(?::(\d{2}))?\s*(am|pm)?$/.exec(s);
  if (!m) throw new BadInput(`Invalid alarm time '${raw}'. Use 24-hour HH:MM like '08:30' or '20:15'.`);
  let hour = Number(m[1]);
  const minute = m[2] !== undefined ? Number(m[2]) : 0;
  const meridiem = m[3] || "";
  if (minute < 0 || minute > 59) throw new BadInput("Alarm minute must be 00–59.");
  if (meridiem) {
    if (hour < 1 || hour > 12) throw new BadInput("12-hour alarm hour must be 1–12.");
    if (meridiem === "am") hour = hour === 12 ? 0 : hour;
    else hour = hour === 12 ? 12 : hour + 12;
  } else if (hour < 0 || hour > 23) {
    throw new BadInput("Alarm hour must be 00–23.");
  }
  const hhmm = `${String(hour).padStart(2, "0")}:${String(minute).padStart(2, "0")}`;
  return { hour, minute, hhmm };
}

/** Parse day specification (array or string) into 7-bit mask matching crates/timer-alarm DayMask. */
export function parseDaysSpec(raw) {
  if (raw === undefined || raw === null || raw === "") {
    return { mask: 0x00, label: "Once" };
  }
  const tokens = Array.isArray(raw)
    ? raw.flatMap((x) => String(x ?? "").split(/[,\s]+/))
    : String(raw).split(/[,\s]+/);

  let mask = 0;
  for (const tok of tokens) {
    const k = tok.trim().toLowerCase();
    if (!k || k === "once" || k === "none" || k === "one-time" || k === "onetime") continue;
    if (k === "weekdays" || k === "weekday" || k === "workdays" || k === "mon-fri") {
      mask |= 0x3e;
      continue;
    }
    if (k === "weekends" || k === "weekend") {
      mask |= 0x41;
      continue;
    }
    if (k === "daily" || k === "everyday" || k === "every_day" || k === "all") {
      mask |= 0x7f;
      continue;
    }
    if (Object.hasOwn(DAY_BITS, k)) {
      mask |= DAY_BITS[k];
      continue;
    }
    throw new BadInput(`Unknown weekday '${tok}'. Use sun..sat, weekdays, weekends, daily, or once.`);
  }
  mask &= 0x7f;
  return { mask, label: formatDayMask(mask) };
}

/** Human-readable label for a 7-bit day mask. */
export function formatDayMask(mask) {
  const b = Number(mask) & 0x7f;
  if (b === 0x00) return "Once";
  if (b === 0x3e) return "Weekdays";
  if (b === 0x41) return "Weekends";
  if (b === 0x7f) return "Every day";
  const names = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
  const out = [];
  for (let i = 0; i < 7; i++) {
    if (b & (1 << i)) out.push(names[i]);
  }
  return out.join(" ");
}

/**
 * Parse compact X-Watch-Schedule header sent by the watch:
 *   T<id>=<rem>/<dur>/<r|p>/<label>;A<id>=<HH>:<MM>/<mask_hex>/<1|0>/<label>
 */
export function parseWatchSchedule(raw) {
  const timers = [];
  const alarms = [];
  if (typeof raw !== "string" || !raw.trim()) return { timers, alarms };
  for (const entry of raw.slice(0, 512).split(";")) {
    const s = entry.trim();
    if (!s) continue;
    let m = /^T(\d)=(\d+)\/(\d+)\/([rp])\/(.*)$/.exec(s);
    if (m) {
      const id = Number(m[1]);
      const remainingSeconds = Number(m[2]);
      const durationSeconds = Number(m[3]);
      if (id >= 1 && id <= MAX_WATCH_TIMERS && Number.isFinite(remainingSeconds) && Number.isFinite(durationSeconds)) {
        timers.push({
          id,
          remainingSeconds,
          durationSeconds,
          paused: m[4] === "p",
          label: sanitizeWatchLabel(m[5]),
        });
      }
      continue;
    }
    m = /^A(\d)=(\d{2}):(\d{2})\/([0-9a-fA-F]{1,2})\/([01])\/(.*)$/.exec(s);
    if (m) {
      const id = Number(m[1]);
      const hour = Number(m[2]);
      const minute = Number(m[3]);
      const mask = parseInt(m[4], 16) & 0x7f;
      if (id >= 1 && id <= MAX_WATCH_ALARMS && hour <= 23 && minute <= 59) {
        alarms.push({
          id,
          hour,
          minute,
          time: `${m[2]}:${m[3]}`,
          time12h: formatTime12h(hour, minute),
          mask,
          days: formatDayMask(mask),
          enabled: m[5] === "1",
          label: sanitizeWatchLabel(m[6]),
        });
      }
    }
  }
  return { timers, alarms };
}

// ============================================================================
// Pure recursive-descent calculator (no eval / Function)
// ============================================================================

const MATH_FUNCS = {
  sqrt: (a) => {
    if (a.length !== 1 || a[0] < 0) throw new BadInput("sqrt requires one non-negative number");
    return Math.sqrt(a[0]);
  },
  abs: (a) => {
    if (a.length !== 1) throw new BadInput("abs requires one argument");
    return Math.abs(a[0]);
  },
  round: (a) => {
    if (a.length === 1) return Math.round(a[0]);
    if (a.length === 2) {
      const p = 10 ** Math.min(8, Math.max(0, Math.trunc(a[1])));
      return Math.round(a[0] * p) / p;
    }
    throw new BadInput("round takes 1 or 2 arguments");
  },
  floor: (a) => {
    if (a.length !== 1) throw new BadInput("floor requires one argument");
    return Math.floor(a[0]);
  },
  ceil: (a) => {
    if (a.length !== 1) throw new BadInput("ceil requires one argument");
    return Math.ceil(a[0]);
  },
  min: (a) => {
    if (a.length < 1) throw new BadInput("min requires arguments");
    return Math.min(...a);
  },
  max: (a) => {
    if (a.length < 1) throw new BadInput("max requires arguments");
    return Math.max(...a);
  },
};

const MATH_CONSTS = { pi: Math.PI, e: Math.E };

function tokenizeMath(expr) {
  const tokens = [];
  let i = 0;
  while (i < expr.length) {
    const ch = expr[i];
    if (/\s/.test(ch)) {
      i++;
      continue;
    }
    if (/[0-9.]/.test(ch)) {
      const start = i;
      let dots = 0;
      while (i < expr.length && /[0-9.]/.test(expr[i])) {
        if (expr[i] === ".") dots++;
        i++;
      }
      if (dots > 1) throw new BadInput("Invalid number");
      const n = Number(expr.slice(start, i));
      if (!Number.isFinite(n)) throw new BadInput("Invalid number");
      tokens.push({ type: "num", value: n });
      continue;
    }
    if (/[a-zA-Z]/.test(ch)) {
      const start = i;
      while (i < expr.length && /[a-zA-Z0-9_]/.test(expr[i])) i++;
      tokens.push({ type: "id", value: expr.slice(start, i).toLowerCase() });
      continue;
    }
    if ("+-*/%^(),".includes(ch)) {
      if (ch === "*" && expr[i + 1] === "*") {
        tokens.push({ type: "op", value: "^" });
        i += 2;
      } else {
        tokens.push({ type: "op", value: ch });
        i++;
      }
      continue;
    }
    throw new BadInput(`Unexpected character '${ch}'`);
  }
  return tokens;
}

/** Safely evaluate a math expression string and return { value, formatted }. */
export function evaluateExpression(rawExpr) {
  if (typeof rawExpr !== "string") throw new BadInput("Expression must be a string");
  const expr = rawExpr
    .replace(/×/g, "*")
    .replace(/÷/g, "/")
    .replace(/−/g, "-")
    .replace(/,/g, (m, off, s) => (/\d,\d{3}\b/.test(s.slice(Math.max(0, off - 1), off + 5)) ? "" : m))
    .trim();
  if (!expr || expr.length > 200) throw new BadInput("Expression must be 1–200 characters");

  const tokens = tokenizeMath(expr);
  let pos = 0;
  let depth = 0;
  const peek = () => tokens[pos];
  const take = () => tokens[pos++];

  function guard(fn) {
    if (++depth > 32) throw new BadInput("Expression too deeply nested");
    try {
      return fn();
    } finally {
      depth--;
    }
  }

  function parseAdd() {
    return guard(() => {
      let left = parseMul();
      while (peek()?.type === "op" && (peek().value === "+" || peek().value === "-")) {
        const op = take().value;
        const right = parseMul();
        left = op === "+" ? left + right : left - right;
      }
      return left;
    });
  }

  function parseMul() {
    return guard(() => {
      let left = parsePow();
      while (peek()?.type === "op" && (peek().value === "*" || peek().value === "/" || peek().value === "%")) {
        const op = take().value;
        const right = parsePow();
        if (op === "*") left *= right;
        else if (op === "/") {
          if (right === 0) throw new BadInput("Division by zero");
          left /= right;
        } else {
          if (right === 0) throw new BadInput("Modulo by zero");
          left %= right;
        }
      }
      return left;
    });
  }

  function parsePow() {
    return guard(() => {
      const base = parseUnary();
      if (peek()?.type === "op" && peek().value === "^") {
        take();
        const exp = parsePow();
        if (Math.abs(exp) > 1000) throw new BadInput("Exponent too large");
        return Math.pow(base, exp);
      }
      return base;
    });
  }

  function parseUnary() {
    return guard(() => {
      if (peek()?.type === "op" && (peek().value === "+" || peek().value === "-")) {
        const op = take().value;
        const val = parseUnary();
        return op === "-" ? -val : val;
      }
      return parsePrimary();
    });
  }

  function parsePrimary() {
    const tok = peek();
    if (!tok) throw new BadInput("Unexpected end of expression");
    if (tok.type === "num") {
      take();
      return tok.value;
    }
    if (tok.type === "id") {
      take();
      if (peek()?.type === "op" && peek().value === "(") {
        const fn = MATH_FUNCS[tok.value];
        if (!fn) throw new BadInput(`Unknown function '${tok.value}'`);
        take(); // '('
        const args = [];
        if (!(peek()?.type === "op" && peek().value === ")")) {
          args.push(parseAdd());
          while (peek()?.type === "op" && peek().value === ",") {
            take();
            args.push(parseAdd());
          }
        }
        if (peek()?.type !== "op" || peek().value !== ")") throw new BadInput("Missing ')'");
        take();
        return fn(args);
      }
      if (Object.hasOwn(MATH_CONSTS, tok.value)) return MATH_CONSTS[tok.value];
      throw new BadInput(`Unknown identifier '${tok.value}'`);
    }
    if (tok.type === "op" && tok.value === "(") {
      take();
      const v = parseAdd();
      if (peek()?.type !== "op" || peek().value !== ")") throw new BadInput("Missing ')'");
      take();
      return v;
    }
    throw new BadInput(`Unexpected token '${tok.value}'`);
  }

  const value = parseAdd();
  if (pos !== tokens.length) throw new BadInput("Trailing tokens in expression");
  if (!Number.isFinite(value)) throw new BadInput("Result is not a finite number");

  // Clean up floating-point noise like 0.30000000000000004.
  const rounded = Math.abs(value - Math.round(value)) < 1e-12 ? Math.round(value) : Number(value.toPrecision(12));
  return { value: rounded, formatted: String(rounded) };
}
