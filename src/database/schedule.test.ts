import { test } from "node:test";
import assert from "node:assert/strict";
import { overwrites, scheduleText, workText, type Work } from "./schedule.ts";

test("scheduleText names the time", () => {
  assert.equal(scheduleText({ every: "hour", minute: 5 }), "Every hour at :05");
  assert.equal(scheduleText({ every: "week", day: 6, hour: 9, minute: 0 }), "Every Sunday at 09:00");
  assert.equal(scheduleText({ every: "month", day: 31, hour: 0, minute: 30 }), "Every month on day 31 (or the last day) at 00:30");
});

test("workText and overwrites say what a task touches", () => {
  const side = (connection: string) => ({ connection, database: "shop", tools: null });
  const sync: Work = { kind: "sync", source: side("Prod"), target: side("Local"), tables: ["a"], folder: null, keep: 0 };
  assert.equal(workText(sync), "Sync 1 table from shop on Prod into shop on Local");
  assert.equal(workText({ ...sync, tables: null }), "Sync the whole database from shop on Prod into shop on Local");
  assert.deepEqual(overwrites(sync), { connection: "Local", label: '"shop" on Local' });
  const file: Work = { kind: "restore", connection: "File", database: "", tools: null, flags: "", path: "/b.sqlite" };
  assert.equal(overwrites(file)?.label, '"File"');
});
