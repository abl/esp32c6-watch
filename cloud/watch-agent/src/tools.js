// Day-1 tools for WatchAgent: get_time, get_weather (Open-Meteo), calculate, remember, forget.

import {
  BadInput,
  DEFAULT_LAT,
  DEFAULT_LOCATION,
  DEFAULT_LON,
  DEFAULT_TIMEZONE,
  effectiveTools,
  evaluateExpression,
  hasValidCoords,
} from "./core.js";

const WMO_DESC = {
  0: "clear sky",
  1: "mainly clear",
  2: "partly cloudy",
  3: "overcast",
  45: "foggy",
  48: "icy fog",
  51: "light drizzle",
  53: "drizzle",
  55: "heavy drizzle",
  61: "light rain",
  63: "rain",
  65: "heavy rain",
  66: "freezing rain",
  67: "heavy freezing rain",
  71: "light snow",
  73: "snow",
  75: "heavy snow",
  77: "snow grains",
  80: "light rain showers",
  81: "rain showers",
  82: "heavy rain showers",
  85: "snow showers",
  86: "heavy snow showers",
  95: "thunderstorms",
  96: "thunderstorms with hail",
  99: "severe thunderstorms",
};

const TOOL_SPECS = {
  get_time: {
    type: "function",
    function: {
      name: "get_time",
      description: "Get the current local time, weekday, and calendar date for this watch.",
      parameters: { type: "object", properties: {}, additionalProperties: false },
    },
  },
  get_weather: {
    type: "function",
    function: {
      name: "get_weather",
      description: "Get current weather and today's forecast. Omit location to use the wearer's home location.",
      parameters: {
        type: "object",
        properties: {
          location: { type: "string", description: "Optional city or place name, e.g. 'Boston' or 'Tokyo'." },
        },
        additionalProperties: false,
      },
    },
  },
  calculate: {
    type: "function",
    function: {
      name: "calculate",
      description: "Evaluate a math expression safely, e.g. '(14 * 7) + sqrt(81)'.",
      parameters: {
        type: "object",
        properties: {
          expression: { type: "string", description: "Arithmetic expression to compute." },
        },
        required: ["expression"],
        additionalProperties: false,
      },
    },
  },
  remember: {
    type: "function",
    function: {
      name: "remember",
      description: "Save or update a concise fact about the wearer (favorite things, hobbies, goals, preferences).",
      parameters: {
        type: "object",
        properties: {
          key: { type: "string", description: "Short topic label, e.g. 'favorite_dinosaur' or 'soccer_team'." },
          value: { type: "string", description: "Concise fact to remember (under 200 characters)." },
          reason: { type: "string", description: "Brief note on why this is being remembered." },
        },
        required: ["key", "value"],
        additionalProperties: false,
      },
    },
  },
  forget: {
    type: "function",
    function: {
      name: "forget",
      description: "Forget a previously remembered fact by its topic key when the wearer asks.",
      parameters: {
        type: "object",
        properties: {
          key: { type: "string", description: "Topic label of the memory to remove." },
          reason: { type: "string", description: "Brief note on why it is being removed." },
        },
        required: ["key"],
        additionalProperties: false,
      },
    },
  },
  get_minecraft_realm: {
    type: "function",
    function: {
      name: "get_minecraft_realm",
      description: "Check who is currently online on the family Minecraft Realm.",
      parameters: { type: "object", properties: {}, additionalProperties: false },
    },
  },
};

export function toolDefinitionsFor(profile) {
  return effectiveTools(profile).map((name) => TOOL_SPECS[name]).filter(Boolean);
}

function getDefaultCache() {
  return typeof caches !== "undefined" ? caches.default : null;
}

async function fetchJsonWithTimeout(url, timeoutMs = 4500) {
  const ac = new AbortController();
  const timer = setTimeout(() => ac.abort(), timeoutMs);
  try {
    const res = await fetch(url, { signal: ac.signal, headers: { "User-Agent": "watch-agent/1.0" } });
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    return await res.json();
  } finally {
    clearTimeout(timer);
  }
}

/** Generate Open-Meteo geocoding query candidates for city, state, ZIP, or street address strings. */
export function geocodeCandidates(rawQuery) {
  const clean = String(rawQuery ?? "").trim().replace(/\s+/g, " ");
  if (!clean) return [];

  const out = [];
  const add = (s) => {
    const t = s.trim().replace(/^,\s*|,\s*$/g, "").replace(/\s+/g, " ");
    if (t && !out.some((x) => x.toLowerCase() === t.toLowerCase())) out.push(t);
  };

  add(clean);

  // Strip trailing US ZIP code after a state/city (e.g. "Maynard, MA 01754" -> "Maynard, MA").
  const zipMatch = /^(.+?,?\s+[A-Za-z]{2})\s+(\d{5})(?:-\d{4})?$/.exec(clean);
  const noZip = zipMatch ? zipMatch[1] : clean;
  if (zipMatch) add(noZip);

  // Open-Meteo indexes towns/cities/postcodes, not street addresses ("48 Summer St, Maynard, MA").
  const parts = noZip.split(",").map((s) => s.trim()).filter(Boolean);
  if (parts.length >= 3) {
    for (let i = 1; i <= parts.length - 2; i++) {
      add(parts.slice(i).join(", "));
    }
  }

  // Open-Meteo expects a comma before a 2-letter US/region code ("Maynard MA" -> "Maynard, MA").
  for (const cand of [...out]) {
    if (!cand.includes(",")) {
      const m = /^(.+?)\s+([A-Za-z]{2})$/.exec(cand);
      if (m) add(`${m[1]}, ${m[2]}`);
    }
  }

  if (zipMatch) add(zipMatch[2]);

  return out;
}

/** True when a requested weather location refers to the profile's home location. */
export function matchesHomeLocation(requested, defaultLocation) {
  const norm = (s) => String(s ?? "").trim().toLowerCase().replace(/\s+/g, " ");
  const req = norm(requested);
  const home = norm(defaultLocation);
  if (!req || !home) return false;
  if (req === home) return true;

  const homeParts = home.split(",").map((s) => s.trim()).filter(Boolean);
  const hasStreetPrefix = homeParts.length >= 3 && /^\d+\s/.test(homeParts[0]);
  if (hasStreetPrefix && req === homeParts.slice(1).join(", ")) return true;

  if (!req.includes(",")) {
    const city = hasStreetPrefix ? homeParts[1] : homeParts[0];
    if (city && req === city) return true;
  }

  return false;
}

export async function geocodeLocation(query, { fetchJson = fetchJsonWithTimeout, cache = getDefaultCache() } = {}) {
  const candidates = geocodeCandidates(query);
  for (const cand of candidates) {
    const url = `https://geocoding-api.open-meteo.com/v1/search?name=${encodeURIComponent(cand)}&count=1&language=en&format=json`;
    let data = null;
    const cacheReq = cache ? new Request(url, { method: "GET" }) : null;
    if (cache && cacheReq) {
      const cached = await cache.match(cacheReq);
      if (cached) data = await cached.json();
    }
    if (!data) {
      data = await fetchJson(url, 3500);
      if (cache && cacheReq && data?.results?.length) {
        await cache.put(
          cacheReq,
          new Response(JSON.stringify(data), { headers: { "Content-Type": "application/json", "Cache-Control": "max-age=86400" } }),
        );
      }
    }
    const hit = data?.results?.[0];
    const lat = Number(hit?.latitude);
    const lon = Number(hit?.longitude);
    if (hit && hasValidCoords(lat, lon)) {
      const label = [hit.name, hit.admin1, hit.country_code].filter(Boolean).join(", ");
      return { lat, lon, label };
    }
  }
  return null;
}

function isBlankCoord(val) {
  return val === undefined || val === null || (typeof val === "string" && val.trim() === "");
}

function roundCoord(n) {
  return Math.round(n * 10000) / 10000;
}

/**
 * Resolve missing, Null Island (0, 0), or stale coordinates on profile create/update
 * by geocoding `defaultLocation` when appropriate.
 */
export async function resolveProfileCoords(input, existing = null, { geocode = geocodeLocation } = {}) {
  if (!input || typeof input !== "object") return input;

  const latBlank = isBlankCoord(input.defaultLat);
  const lonBlank = isBlankCoord(input.defaultLon);
  if (latBlank !== lonBlank) return input;

  const nextLocation =
    typeof input.defaultLocation === "string" && input.defaultLocation.trim()
      ? input.defaultLocation.trim()
      : existing?.defaultLocation ?? DEFAULT_LOCATION;

  const rawLat = latBlank ? undefined : Number(input.defaultLat);
  const rawLon = lonBlank ? undefined : Number(input.defaultLon);
  const isZeroPair = rawLat === 0 && rawLon === 0;

  const locMatchesDefault = nextLocation.toLowerCase() === DEFAULT_LOCATION.toLowerCase();
  const locChangedFromExisting = Boolean(existing) && nextLocation.toLowerCase() !== existing.defaultLocation.toLowerCase();
  const locChangedFromDefault = !existing && !locMatchesDefault;

  const existingInvalid = Boolean(existing) && !hasValidCoords(existing.defaultLat, existing.defaultLon);
  const coordsUnchangedFromExisting =
    Boolean(existing) &&
    !latBlank &&
    Number.isFinite(rawLat) &&
    Number.isFinite(rawLon) &&
    roundCoord(rawLat) === existing.defaultLat &&
    roundCoord(rawLon) === existing.defaultLon;
  const coordsUnchangedFromDefault =
    !existing &&
    !latBlank &&
    Number.isFinite(rawLat) &&
    Number.isFinite(rawLon) &&
    roundCoord(rawLat) === DEFAULT_LAT &&
    roundCoord(rawLon) === DEFAULT_LON;

  const shouldResolve =
    isZeroPair ||
    (latBlank && lonBlank && (!existing || locChangedFromExisting || existingInvalid)) ||
    (locChangedFromExisting && coordsUnchangedFromExisting) ||
    (locChangedFromDefault && coordsUnchangedFromDefault);

  if (!shouldResolve) return input;

  if (locMatchesDefault) {
    return { ...input, defaultLat: DEFAULT_LAT, defaultLon: DEFAULT_LON };
  }

  const geo = await geocode(nextLocation);
  if (!geo) {
    throw new BadInput(`Could not find coordinates for '${nextLocation}'. Enter Lat/Lon manually or use 'City, State'.`);
  }
  return { ...input, defaultLat: geo.lat, defaultLon: geo.lon };
}

export async function runWeather(args, profile, { fetchJson = fetchJsonWithTimeout, cache = getDefaultCache(), span = null } = {}) {
  let lat = Number(profile.defaultLat);
  let lon = Number(profile.defaultLon);
  let label = profile.defaultLocation || DEFAULT_LOCATION;
  let source = "profile";

  const requested = typeof args?.location === "string" ? args.location.trim() : "";
  const wantsHome = !requested || matchesHomeLocation(requested, label);

  if (!wantsHome) {
    const geo = await geocodeLocation(requested, { fetchJson, cache });
    if (!geo) return { ok: false, error: `Could not find location '${requested}'.` };
    lat = geo.lat;
    lon = geo.lon;
    label = geo.label;
    source = "geocoded_request";
  } else if (!hasValidCoords(lat, lon)) {
    const query = requested || label;
    const geo = await geocodeLocation(query, { fetchJson, cache });
    if (!geo) return { ok: false, error: `Could not determine coordinates for home location '${query}'.` };
    lat = geo.lat;
    lon = geo.lon;
    label = geo.label;
    source = "geocoded_home";
  }

  span?.setAttribute("tool.weather.lat", Number(lat.toFixed(4)));
  span?.setAttribute("tool.weather.lon", Number(lon.toFixed(4)));
  span?.setAttribute("tool.weather.source", source);

  const cacheUrl = `https://api.open-meteo.com/v1/forecast?latitude=${lat.toFixed(3)}&longitude=${lon.toFixed(3)}&current=temperature_2m,apparent_temperature,weather_code,wind_speed_10m&daily=temperature_2m_max,temperature_2m_min,precipitation_probability_max&temperature_unit=fahrenheit&wind_speed_unit=mph&timezone=auto&forecast_days=1`;

  let data = null;
  const cacheReq = cache ? new Request(cacheUrl, { method: "GET" }) : null;
  if (cache && cacheReq) {
    const cached = await cache.match(cacheReq);
    if (cached) data = await cached.json();
  }
  if (!data) {
    data = await fetchJson(cacheUrl, 4500);
    if (cache && cacheReq) {
      await cache.put(
        cacheReq,
        new Response(JSON.stringify(data), { headers: { "Content-Type": "application/json", "Cache-Control": "max-age=300" } }),
      );
    }
  }

  const cur = data?.current ?? {};
  const daily = data?.daily ?? {};
  const code = Number(cur.weather_code ?? -1);
  return {
    ok: true,
    location: label,
    temp_f: Math.round(Number(cur.temperature_2m)),
    feels_like_f: Math.round(Number(cur.apparent_temperature)),
    conditions: WMO_DESC[code] ?? "variable conditions",
    wind_mph: Math.round(Number(cur.wind_speed_10m ?? 0)),
    high_f: daily.temperature_2m_max?.[0] !== undefined ? Math.round(Number(daily.temperature_2m_max[0])) : null,
    low_f: daily.temperature_2m_min?.[0] !== undefined ? Math.round(Number(daily.temperature_2m_min[0])) : null,
    precip_chance_pct: daily.precipitation_probability_max?.[0] ?? null,
  };
}

function runTime(profile, now = new Date()) {
  const tz = profile.timezone || DEFAULT_TIMEZONE;
  const time = new Intl.DateTimeFormat("en-US", { timeZone: tz, hour: "numeric", minute: "2-digit", hour12: true }).format(now);
  const date = new Intl.DateTimeFormat("en-US", { timeZone: tz, weekday: "long", month: "long", day: "numeric", year: "numeric" }).format(now);
  return { ok: true, timezone: tz, time, date };
}

/** Execute one allowlisted tool call and return a JSON-serializable result object. */
export async function executeTool(name, rawArgs, { profile, agent, realmMonitor = null, turnId, traceId, withSpan }) {
  const allowed = effectiveTools(profile);
  if (!allowed.includes(name)) {
    return { ok: false, error: `Tool '${name}' is not enabled for this watch.` };
  }

  let args = {};
  if (typeof rawArgs === "string" && rawArgs.trim()) {
    try {
      args = JSON.parse(rawArgs);
    } catch {
      return { ok: false, error: "Invalid JSON tool arguments." };
    }
  } else if (rawArgs && typeof rawArgs === "object") {
    args = rawArgs;
  }

  return withSpan(`tool.${name}`, { "gen_ai.tool.name": name, "watch.nickname": profile.nickname }, async (span) => {
    try {
      if (name === "get_time") {
        const res = runTime(profile);
        span?.setAttribute("tool.result.time", res.time);
        return res;
      }
      if (name === "get_weather") {
        const res = await runWeather(args, profile, { span });
        span?.setAttribute("tool.weather.location", res.location ?? String(args.location ?? ""));
        return res;
      }
      if (name === "calculate") {
        span?.setAttribute("tool.calc.expression", String(args.expression ?? "").slice(0, 200));
        const res = evaluateExpression(args.expression);
        span?.setAttribute("tool.calc.result", res.formatted);
        return { ok: true, expression: args.expression, result: res.formatted };
      }
      if (name === "remember") {
        const res = agent.agentRemember({
          key: args.key,
          value: args.value,
          reason: args.reason,
          turnId,
          traceId,
          policy: profile.memoryPolicy,
        });
        span?.setAttribute("memory.action", res.action ?? "noop");
        span?.setAttribute("memory.key", res.key ?? String(args.key ?? ""));
        span?.setAttribute("memory.new_value", res.value ?? String(args.value ?? ""));
        span?.setAttribute("memory.actor", `agent:${turnId}`);
        return res;
      }
      if (name === "forget") {
        const res = agent.agentForget({
          key: args.key,
          reason: args.reason,
          turnId,
          traceId,
          policy: profile.memoryPolicy,
        });
        span?.setAttribute("memory.action", res.action ?? "noop");
        span?.setAttribute("memory.key", res.key ?? String(args.key ?? ""));
        span?.setAttribute("memory.actor", `agent:${turnId}`);
        return res;
      }
      if (name === "get_minecraft_realm") {
        if (!realmMonitor) {
          return { ok: false, error: "Minecraft Realm monitor is not available." };
        }
        const res = await realmMonitor.getStatusForTool();
        span?.setAttribute("realm.connected", Boolean(res.connected));
        span?.setAttribute("realm.online_count", Number(res.online_count ?? 0));
        return res;
      }
      return { ok: false, error: `Unknown tool '${name}'.` };
    } catch (e) {
      if (e instanceof BadInput) return { ok: false, error: e.message };
      span?.recordException?.(e);
      return { ok: false, error: `Tool error: ${e?.message ?? "failed"}` };
    }
  });
}
