import test from "node:test";
import assert from "node:assert/strict";
import { BadInput, DEFAULT_LAT, DEFAULT_LOCATION, DEFAULT_LON, hasValidCoords, validateProfile } from "../src/core.js";
import { geocodeCandidates, geocodeLocation, matchesHomeLocation, resolveProfileCoords, runWeather } from "../src/tools.js";
import { page } from "../src/page.js";

test("hasValidCoords rejects Null Island (0, 0) and non-finite coords while allowing equator/prime meridian", () => {
  assert.equal(hasValidCoords(42.4337, -71.4547), true);
  assert.equal(hasValidCoords(0, -78.4678), true); // Quito
  assert.equal(hasValidCoords(51.4769, 0), true); // Greenwich
  assert.equal(hasValidCoords(0, 0), false);
  assert.equal(hasValidCoords(NaN, -71.4547), false);
  assert.equal(hasValidCoords(91, 0), false);
  assert.equal(hasValidCoords(42, -181), false);
});

test("validateProfile rejects (0, 0) and does not coerce blank coords to 0", () => {
  const fromBlank = validateProfile({
    nickname: "Madeline",
    role: "child",
    defaultLocation: "Maynard, MA",
    defaultLat: "",
    defaultLon: "",
  });
  assert.equal(fromBlank.defaultLat, DEFAULT_LAT);
  assert.equal(fromBlank.defaultLon, DEFAULT_LON);

  const fromNull = validateProfile({
    nickname: "Madeline",
    role: "child",
    defaultLocation: "Maynard, MA",
    defaultLat: null,
    defaultLon: null,
  });
  assert.equal(fromNull.defaultLat, DEFAULT_LAT);
  assert.equal(fromNull.defaultLon, DEFAULT_LON);

  // Existing broken (0, 0) row is not perpetuated when coords are omitted on update.
  const healed = validateProfile(
    { nickname: "Madeline", dailyLimit: 50 },
    { ...fromBlank, defaultLat: 0, defaultLon: 0 },
  );
  assert.equal(healed.defaultLat, DEFAULT_LAT);
  assert.equal(healed.defaultLon, DEFAULT_LON);

  assert.throws(() => validateProfile({ nickname: "Madeline", defaultLat: 0, defaultLon: 0 }), BadInput);
  assert.throws(() => validateProfile({ nickname: "Madeline", defaultLat: 42.4337 }), BadInput);
});

test("geocodeCandidates handles street addresses, missing commas before state codes, and ZIPs", () => {
  assert.deepEqual(geocodeCandidates("Maynard, MA"), ["Maynard, MA"]);
  assert.deepEqual(geocodeCandidates("48 Summer St, Maynard, MA"), ["48 Summer St, Maynard, MA", "Maynard, MA"]);
  assert.deepEqual(geocodeCandidates("Maynard MA"), ["Maynard MA", "Maynard, MA"]);
  assert.deepEqual(geocodeCandidates("Maynard, MA 01754"), ["Maynard, MA 01754", "Maynard, MA", "01754"]);
  assert.deepEqual(geocodeCandidates("48 Summer St, Maynard, MA 01754"), [
    "48 Summer St, Maynard, MA 01754",
    "48 Summer St, Maynard, MA",
    "Maynard, MA",
    "01754",
  ]);
});

test("matchesHomeLocation matches home city/town without colliding with other states", () => {
  assert.equal(matchesHomeLocation("Maynard, MA", "Maynard, MA"), true);
  assert.equal(matchesHomeLocation("Maynard", "Maynard, MA"), true);
  assert.equal(matchesHomeLocation("Maynard, MA", "48 Summer St, Maynard, MA"), true);
  assert.equal(matchesHomeLocation("Maynard", "48 Summer St, Maynard, MA"), true);
  assert.equal(matchesHomeLocation("48 Summer St, Maynard, MA", "48 Summer St, Maynard, MA"), true);

  assert.equal(matchesHomeLocation("Maynard, IA", "48 Summer St, Maynard, MA"), false);
  assert.equal(matchesHomeLocation("Maynard, Iowa", "Maynard, MA"), false);
  assert.equal(matchesHomeLocation("Boston", "Maynard, MA"), false);
  assert.equal(matchesHomeLocation("MA", "48 Summer St, Maynard, MA"), false);
});

test("geocodeLocation falls back from street address to city/state when Open-Meteo returns no street hit", async () => {
  const seen = [];
  const fetchJson = async (url) => {
    const name = new URL(url).searchParams.get("name");
    seen.push(name);
    if (name === "Maynard, MA") {
      return {
        results: [{ name: "Maynard", admin1: "Massachusetts", country_code: "US", latitude: 42.43343, longitude: -71.44951 }],
      };
    }
    return {};
  };

  const hit = await geocodeLocation("48 Summer St, Maynard, MA", { fetchJson, cache: null });
  assert.deepEqual(seen, ["48 Summer St, Maynard, MA", "Maynard, MA"]);
  assert.deepEqual(hit, { lat: 42.43343, lon: -71.44951, label: "Maynard, Massachusetts, US" });
});

test("runWeather never queries Null Island (0, 0) when a stored profile has invalid coords", async () => {
  const urls = [];
  const fetchJson = async (url) => {
    urls.push(url);
    const u = new URL(url);
    if (u.hostname === "geocoding-api.open-meteo.com") {
      assert.equal(u.searchParams.get("name"), "Maynard, MA");
      return {
        results: [{ name: "Maynard", admin1: "Massachusetts", country_code: "US", latitude: 42.43343, longitude: -71.44951 }],
      };
    }
    assert.equal(u.searchParams.get("latitude"), "42.433");
    assert.equal(u.searchParams.get("longitude"), "-71.450");
    return {
      current: { temperature_2m: 32.6, apparent_temperature: 24.4, weather_code: 0, wind_speed_10m: 7.5 },
      daily: { temperature_2m_max: [61.4], temperature_2m_min: [32.1], precipitation_probability_max: [100] },
    };
  };

  const brokenProfile = {
    defaultLocation: "Maynard, MA",
    defaultLat: 0,
    defaultLon: 0,
  };

  const res = await runWeather({}, brokenProfile, { fetchJson, cache: null });
  assert.equal(res.ok, true);
  assert.equal(res.location, "Maynard, Massachusetts, US");
  assert.equal(res.temp_f, 33);
  assert.equal(res.conditions, "clear sky");
  assert.equal(urls.length, 2);
});

test("runWeather uses profile coords for home city and geocodes other cities", async () => {
  const seenHosts = [];
  const fetchJson = async (url) => {
    const u = new URL(url);
    seenHosts.push(u.hostname);
    if (u.hostname === "geocoding-api.open-meteo.com") {
      return {
        results: [{ name: "Maynard", admin1: "Iowa", country_code: "US", latitude: 42.77387, longitude: -91.88239 }],
      };
    }
    return {
      current: { temperature_2m: 31, apparent_temperature: 25, weather_code: 1, wind_speed_10m: 5 },
      daily: { temperature_2m_max: [38], temperature_2m_min: [24], precipitation_probability_max: [10] },
    };
  };

  const profile = validateProfile({ nickname: "Sam", role: "child" });

  // Asking about "Maynard" uses Maynard, MA profile coordinates directly without geocoding.
  const homeRes = await runWeather({ location: "Maynard" }, profile, { fetchJson, cache: null });
  assert.equal(homeRes.ok, true);
  assert.deepEqual(seenHosts, ["api.open-meteo.com"]);

  // Asking about "Maynard, IA" geocodes Iowa instead of matching Maynard, MA.
  seenHosts.length = 0;
  const iowaRes = await runWeather({ location: "Maynard, IA" }, profile, { fetchJson, cache: null });
  assert.equal(iowaRes.ok, true);
  assert.equal(iowaRes.location, "Maynard, Iowa, US");
  assert.deepEqual(seenHosts, ["geocoding-api.open-meteo.com", "api.open-meteo.com"]);
});

test("resolveProfileCoords auto-geocodes blank, (0, 0), or stale coordinates when location changes", async () => {
  const calls = [];
  const geocode = async (q) => {
    calls.push(q);
    if (q === "Maynard, MA") return { lat: 42.43343, lon: -71.44951, label: "Maynard, Massachusetts, US" };
    if (q === "Boston, MA") return { lat: 42.35843, lon: -71.05977, label: "Boston, Massachusetts, US" };
    return null;
  };

  // Blank coords on new non-default location -> geocodes.
  const fromBlank = await resolveProfileCoords(
    { nickname: "Madeline", defaultLocation: "Maynard, MA", defaultLat: null, defaultLon: null },
    null,
    { geocode },
  );
  assert.equal(fromBlank.defaultLat, 42.43343);
  assert.equal(fromBlank.defaultLon, -71.44951);

  // Changing Home location without updating Seattle coords -> re-geocodes.
  const existingSeattle = { defaultLocation: "Seattle", defaultLat: 47.6, defaultLon: -122.3 };
  const moved = await resolveProfileCoords(
    { nickname: "Madeline", defaultLocation: "Maynard, MA", defaultLat: 47.6, defaultLon: -122.3 },
    existingSeattle,
    { geocode },
  );
  assert.equal(moved.defaultLat, 42.43343);
  assert.equal(moved.defaultLon, -71.44951);

  // New profile with Boston, MA and default Maynard coords still in form -> geocodes Boston.
  const newBoston = await resolveProfileCoords(
    { nickname: "Sam", defaultLocation: "Boston, MA", defaultLat: DEFAULT_LAT, defaultLon: DEFAULT_LON },
    null,
    { geocode },
  );
  assert.equal(newBoston.defaultLat, 42.35843);
  assert.equal(newBoston.defaultLon, -71.05977);

  // Explicit custom coordinates -> preserved with no geocode call.
  const beforeCount = calls.length;
  const custom = await resolveProfileCoords(
    { nickname: "Sam", defaultLocation: "Camp", defaultLat: 44.1234, defaultLon: -70.5678 },
    null,
    { geocode },
  );
  assert.equal(calls.length, beforeCount);
  assert.equal(custom.defaultLat, 44.1234);
  assert.equal(custom.defaultLon, -70.5678);

  // Default Maynard address with blank coords -> uses DEFAULT_LAT/DEFAULT_LON with no geocode call.
  const def = await resolveProfileCoords(
    { nickname: "Sam", defaultLocation: DEFAULT_LOCATION, defaultLat: null, defaultLon: null },
    null,
    { geocode },
  );
  assert.equal(calls.length, beforeCount);
  assert.equal(def.defaultLat, DEFAULT_LAT);
  assert.equal(def.defaultLon, DEFAULT_LON);
});

test("admin console submits null instead of 0 when Lat/Lon fields are blank", () => {
  const html = page("test-nonce");
  assert.match(html, /defaultLat: rawLat === "" \? null : Number\(rawLat\)/);
  assert.match(html, /defaultLon: rawLon === "" \? null : Number\(rawLon\)/);
  assert.doesNotMatch(html, /defaultLat: Number\(\$\("pf-lat"\)\.value\)/);
});
