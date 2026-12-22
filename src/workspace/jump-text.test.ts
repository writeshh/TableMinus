import assert from "node:assert/strict";
import { test } from "node:test";
import { findJumps } from "./jump-text.ts";

const rows = [["1", "Ada", null], ["2", "Grace", "42 Main St"]];
const grid = { columns: ["id", "name", "created_at"], rows: 2, offset: 300, total: 1000, value: (r: number, c: number) => rows[r][c] };
const targets = (query: string, g = grid) => findJumps(query, g).map((j) => j.target);

test("an empty query lists every column in order", () => {
  assert.deepEqual(findJumps(" ", grid).map((j) => j.label), ["id", "name", "created_at"]);
});

test("a number goes to that row of the table first, then to values holding it", () => {
  assert.deepEqual(targets("42"), [{ kind: "row", row: 41 }, { kind: "value", row: 301, column: 2 }]);
  assert.deepEqual(targets("1,000")[0], { kind: "row", row: 999 });
});

test("a row past a known total is not offered, and one past an unknown total is", () => {
  assert.deepEqual(targets("1001"), []);
  assert.deepEqual(targets("0"), []);
  assert.deepEqual(targets("1001", { ...grid, total: undefined as unknown as number }), [{ kind: "row", row: 1000 }]);
});

test("a value ranks above a column that only matches loosely", () => {
  const g = { ...grid, columns: ["id", "name", "a_d_a"] };
  assert.deepEqual(targets("ada", g), [{ kind: "value", row: 300, column: 1 }, { kind: "column", column: 2 }]);
  assert.deepEqual(targets("name")[0], { kind: "column", column: 1 });
});

test("a match deep in a long value is shown with what surrounds it, on one line", () => {
  const long = `${"x".repeat(200)}\nneedle${"y".repeat(200)}`;
  const [jump] = findJumps("NEEDLE", { columns: ["t"], rows: 1, offset: 0, value: () => long });
  assert.match(jump.label, /^…x+ needley+…$/);
  assert.equal(jump.at.map((i) => jump.label[i]).join(""), "needle");
});

test("values stop at 100", () => {
  assert.equal(findJumps("a", { columns: ["t"], rows: 5000, offset: 0, value: () => "a" }).length, 100);
});
