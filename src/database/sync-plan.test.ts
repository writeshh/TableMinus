import { test } from "node:test";
import assert from "node:assert/strict";
import { actions, losses, summary, type Plan } from "./sync-plan.ts";

const plan: Plan = {
  tables: [
    { name: "a", rows: 5, exists: true, target_rows: 2 },
    { name: "b", rows: null, exists: false, target_rows: null },
  ],
  only_in_target: ["old"],
};

test("the whole database replaces, creates and deletes", () => {
  assert.deepEqual(actions(plan, null).map((a) => `${a.name} ${a.action}`), ["a Replace", "b Create", "old Delete"]);
  assert.deepEqual(losses(plan, null), ["a", "old"]);
  assert.equal(summary(plan, null), "1 created, 1 replaced, 1 deleted");
});

test("chosen tables leave the target's others alone", () => {
  assert.deepEqual(losses(plan, new Set(["b"])), []);
  assert.equal(summary(plan, new Set(["a"])), "1 replaced");
  assert.equal(summary(plan, new Set()), "No tables chosen");
});
