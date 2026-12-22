// What Jump (⌘L) finds in a grid for the text typed: a row number, columns by name, and values in the loaded rows.
// No DOM, so the node tests can import it; jump.ts goes there.

import { rank } from "../shell/fuzzy.ts"; // with the extension, for jump-text.test.ts under node

export type Target = { kind: "row"; row: number } | { kind: "column"; column: number } | { kind: "value"; row: number; column: number };

/** `at`: the label's characters that match, for the bold ones. Rows and columns count from 0. */
export type Jump = { target: Target; label: string; at: number[] };

type Grid = {
  columns: string[];
  /** The loaded rows; the first is row `offset` of the table. */
  rows: number; offset: number;
  /** How many rows there are to go to by number, when that is known exactly. */
  total?: number;
  value: (row: number, column: number) => string | null;
};

const MAX_VALUES = 100;
const LABEL = 80;
const BEFORE = 20; // characters shown before a match deep in a long value

/** Everything `query` can mean, likeliest first: the row, columns that contain it, values, then looser column matches. */
export function findJumps(query: string, grid: Grid): Jump[] {
  const q = query.trim().toLowerCase();
  const columns = rank(q, grid.columns.map((name, column) => ({ name, column })), (c) => c.name)
    .map(({ item, at }): Jump => ({ target: { kind: "column", column: item.column }, label: item.name, at }));
  const close = (j: Jump) => j.label.toLowerCase().includes(q);
  return [...rowJump(q, grid), ...columns.filter(close), ...valueJumps(q, grid), ...columns.filter((j) => !close(j))];
}

function rowJump(q: string, { total }: Grid): Jump[] {
  const digits = q.replaceAll(",", "");
  const n = /^\d{1,15}$/.test(digits) ? Number(digits) : 0;
  if (n < 1 || (total !== undefined && n > total)) return [];
  return [{ target: { kind: "row", row: n - 1 }, label: `Row ${n.toLocaleString("en-US")}`, at: [] }];
}

// ponytail: scans the page on every key, stopping at MAX_VALUES; debounce it if pages of 100,000 rows feel slow.
function valueJumps(q: string, { columns, rows, offset, value }: Grid): Jump[] {
  const found: Jump[] = [];
  if (!q) return found;
  for (let row = 0; row < rows; row++) {
    for (let column = 0; column < columns.length; column++) {
      const v = value(row, column);
      const i = v === null ? -1 : v.toLowerCase().indexOf(q);
      if (i < 0) continue;
      found.push({ target: { kind: "value", row: offset + row, column }, ...excerpt(v!, i, q.length) });
      if (found.length === MAX_VALUES) return found;
    }
  }
  return found;
}

/** The part of `value` around its match, on one line. */
function excerpt(value: string, i: number, length: number) {
  const from = i + length > LABEL ? Math.max(0, i - BEFORE) : 0;
  const lead = from ? "…" : "";
  const label = lead + value.slice(from, from + LABEL).replace(/\s/g, " ") + (value.length > from + LABEL ? "…" : "");
  const start = lead.length + i - from;
  return { label, at: Array.from({ length }, (_, k) => start + k).filter((k) => k < label.length) };
}
