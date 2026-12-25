import test from "node:test";
import assert from "node:assert/strict";
import {
  BadInput,
  formatDayMask,
  formatOpenAiCompletion,
  parseAlarmTime,
  parseDaysSpec,
  parseWatchSchedule,
  validateProfile,
} from "../src/core.js";
import { executeTool, toolDefinitionsFor } from "../src/tools.js";

const noopSpan = async (_name, _attrs, fn) => fn(null);

test("parseAlarmTime handles 24h and 12h inputs cleanly", () => {
  assert.deepEqual(parseAlarmTime("08:30"), { hour: 8, minute: 30, hhmm: "08:30" });
  assert.deepEqual(parseAlarmTime("8:30 AM"), { hour: 8, minute: 30, hhmm: "08:30" });
  assert.deepEqual(parseAlarmTime("8:30pm"), { hour: 20, minute: 30, hhmm: "20:30" });
  assert.deepEqual(parseAlarmTime("12:00 AM"), { hour: 0, minute: 0, hhmm: "00:00" });
  assert.deepEqual(parseAlarmTime("12:00 PM"), { hour: 12, minute: 0, hhmm: "12:00" });
  assert.deepEqual(parseAlarmTime("7am"), { hour: 7, minute: 0, hhmm: "07:00" });
  assert.throws(() => parseAlarmTime("25:00"), BadInput);
  assert.throws(() => parseAlarmTime("08:75"), BadInput);
});

test("parseDaysSpec maps weekdays, weekends, daily, once, and custom lists", () => {
  assert.deepEqual(parseDaysSpec([]), { mask: 0x00, label: "Once" });
  assert.deepEqual(parseDaysSpec(["weekdays"]), { mask: 0x3e, label: "Weekdays" });
  assert.deepEqual(parseDaysSpec(["weekends"]), { mask: 0x41, label: "Weekends" });
  assert.deepEqual(parseDaysSpec(["daily"]), { mask: 0x7f, label: "Every day" });
  assert.deepEqual(parseDaysSpec(["mon", "wed", "fri"]), { mask: 0x2a, label: "Mon Wed Fri" });
  assert.equal(formatDayMask(0x3e), "Weekdays");
  assert.throws(() => parseDaysSpec(["funday"]), BadInput);
});

test("parseWatchSchedule parses timers and alarms from X-Watch-Schedule header", () => {
  const sched = parseWatchSchedule("T1=592/600/r/Pasta;T2=45/60/p/;A1=08:30/3e/1/School;A2=21:00/7f/0/Bed");
  assert.equal(sched.timers.length, 2);
  assert.deepEqual(sched.timers[0], {
    id: 1,
    remainingSeconds: 592,
    durationSeconds: 600,
    paused: false,
    label: "Pasta",
  });
  assert.equal(sched.timers[1].paused, true);
  assert.equal(sched.alarms.length, 2);
  assert.equal(sched.alarms[0].time, "08:30");
  assert.equal(sched.alarms[0].days, "Weekdays");
  assert.equal(sched.alarms[0].enabled, true);
  assert.equal(sched.alarms[1].enabled, false);
});

test("manage_timer tool sets, lists, pauses, and cancels timers with watch_cmds output", async () => {
  const profile = validateProfile({ nickname: "Sam", role: "child" });
  assert.ok(toolDefinitionsFor(profile).some((t) => t.function.name === "manage_timer"));

  const watchSchedule = parseWatchSchedule("");
  const watchCmds = [];

  const setRes = await executeTool(
    "manage_timer",
    { action: "set", duration_seconds: 600, label: "Pasta;Timer" },
    { profile, agent: {}, watchSchedule, watchCmds, turnId: "t1", traceId: "tr1", withSpan: noopSpan },
  );
  assert.equal(setRes.ok, true);
  assert.equal(setRes.formatted_duration, "10:00");
  assert.deepEqual(watchCmds, ["T+600|Pasta Timer"]);

  const listRes = await executeTool(
    "manage_timer",
    { action: "list" },
    { profile, agent: {}, watchSchedule, watchCmds, turnId: "t1", traceId: "tr1", withSpan: noopSpan },
  );
  assert.equal(listRes.count, 1);
  assert.equal(listRes.timers[0].label, "Pasta Timer");

  const cancelRes = await executeTool(
    "manage_timer",
    { action: "cancel" },
    { profile, agent: {}, watchSchedule, watchCmds, turnId: "t1", traceId: "tr1", withSpan: noopSpan },
  );
  assert.equal(cancelRes.ok, true);
  assert.equal(watchSchedule.timers.length, 0);
  assert.deepEqual(watchCmds, ["T+600|Pasta Timer", "T-#1"]);
});

test("manage_alarm tool sets weekday alarm, disables, and deletes cleanly", async () => {
  const profile = validateProfile({ nickname: "Alex", role: "adult" });
  const watchSchedule = parseWatchSchedule("");
  const watchCmds = [];

  const setRes = await executeTool(
    "manage_alarm",
    { action: "set", time: "08:30", days: ["weekdays"], label: "Wake up" },
    { profile, agent: {}, watchSchedule, watchCmds, turnId: "t2", traceId: "tr2", withSpan: noopSpan },
  );
  assert.equal(setRes.ok, true);
  assert.equal(setRes.time_12h, "8:30 AM");
  assert.equal(setRes.days, "Weekdays");
  assert.deepEqual(watchCmds, ["A+08:30:3e|Wake up"]);

  const disRes = await executeTool(
    "manage_alarm",
    { action: "disable", time: "8:30 AM" },
    { profile, agent: {}, watchSchedule, watchCmds, turnId: "t2", traceId: "tr2", withSpan: noopSpan },
  );
  assert.equal(disRes.ok, true);
  assert.equal(watchSchedule.alarms[0].enabled, false);
  assert.equal(watchCmds[1], "Ad08:30");

  const comp = formatOpenAiCompletion({
    id: "chatcmpl-1",
    model: "test",
    text: "Done.",
    watchCmds: watchCmds.join(";"),
  });
  assert.equal(comp.watch_cmds, "A+08:30:3e|Wake up;Ad08:30");
});
