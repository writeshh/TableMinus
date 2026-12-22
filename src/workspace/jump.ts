// Jump (⌘L): go to a column (a hidden one is shown again), a row by its number, or a value in the loaded rows of the
// grid on screen. A row on another page of a table loads that page.

import { openPalette, type Item } from "../shell/openanything";
import { goToCell, gridOnScreen, selection } from "../grid/gridview";
import { valueAt } from "../grid/grid-edit";
import { findJumps, type Jump } from "./jump-text";
import { goToRow, showColumn } from "./tabletab";
import { current } from "./state";

export function openJump() {
  const grid = gridOnScreen();
  if (!grid) return;
  const { r, offset, options } = grid;
  const now = current();
  const tab = now?.kind === "table" && now.result === r ? now : null;
  const hidden = (column: number) => !!tab?.layout.hidden.includes(r.columns[column]);
  // Where the selection is, so a jump to a row keeps the column and a jump to a column keeps the row.
  const [atRow, atColumn] = selection?.r === r ? selection.focus : [0, Math.max(0, r.columns.findIndex((_, i) => !hidden(i)))];
  const edit = options?.edit;
  const value = (row: number, column: number) => {
    const v = edit ? valueAt(edit, row, column) : r.rows[row][column];
    return typeof v === "string" ? v : null;
  };
  const go = ({ target }: Jump) => {
    // Closing the box gives focus back, maybe to the SQL editor; the arrow keys should move from the cell now.
    (document.activeElement as HTMLElement | null)?.blur();
    const column = target.kind === "row" ? atColumn : target.column;
    if (tab && target.kind !== "row") showColumn(tab, r.columns[column]);
    const row = target.kind === "column" ? atRow : target.row - offset;
    if (target.kind === "row" && tab && !r.rows[row]) return goToRow(tab, target.row, column);
    goToCell(r, row, column);
  };
  const item = (jump: Jump): Item => {
    const t = jump.target;
    const detail = t.kind === "value" ? `${r.columns[t.column]} · row ${(t.row + 1).toLocaleString()}` : t.kind === "column" && hidden(t.column) ? "hidden" : "";
    return { label: jump.label, kind: t.kind, detail, run: () => go(jump) };
  };
  const total = tab ? (tab.estimated ? undefined : tab.total) : r.rows.length;
  openPalette("Jump to a column, row number or value…", (query) =>
    findJumps(query, { columns: r.columns, rows: r.rows.length, offset, total, value }).map((j) => ({ item: item(j), at: j.at })));
}
