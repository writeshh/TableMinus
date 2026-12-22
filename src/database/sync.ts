// The Sync Database window: a source and a target, a review of what happens to each table, then a background job shown
// in the jobs panel like a backup (Rust side: transfer/backup/sync.rs).

import { invoke } from "../ipc";
import { save as saveFileDialog } from "@tauri-apps/plugin-dialog";
import { connName, el } from "../dom";
import { syncs, type Saved } from "../connections/engines";
import { guarded } from "../shell/safety";
import { addJob, folderOf, loadSetup, modal, option, pick, row, toolsPicker, type Confirm, type Setup } from "./backup";
import { losses, summary, type Plan } from "./sync-plan";
import { scheduleTask } from "./tasks";

/** Connections that `c` can sync with. The backend tells MySQL from MariaDB by the server itself. */
const family = (c: { kind: string }) => (c.kind === "postgres" ? "postgres" : "mysql");

/** A connection and one of its databases; `made` offers to create the database. */
function side(label: string, connections: Saved[], made: boolean, changed: () => void, setStatus: Parameters<typeof loadSetup>[1]) {
  const conn = el("select", { ariaLabel: `${label} connection` }, ...connections.map((c) => option(c.name)));
  const db = el("select", { ariaLabel: `${label} database` });
  const newName = el("input", { placeholder: "new database name", ariaLabel: "New database name", hidden: true });
  const toolsRow = el("div", { hidden: true });
  let setup: Setup | null = null;
  let tools: ReturnType<typeof toolsPicker> | null = null;
  let turn = 0;
  const isNew = () => made && setup !== null && db.value === "";
  db.onchange = () => ((newName.hidden = !isNew()), !newName.hidden && newName.focus(), changed());
  newName.oninput = changed;
  async function load(database?: string | null) {
    const mine = ++turn;
    setup = null;
    db.replaceChildren();
    newName.hidden = toolsRow.hidden = true;
    changed();
    const got = await loadSetup({ name: conn.value, kind: "" }, setStatus);
    if (mine !== turn || !got) return; // another connection was picked meanwhile
    setup = got;
    db.append(...got.databases.map((n) => option(n)), ...(made ? [option("", "New database…")] : []));
    db.value = database ?? got.database ?? got.databases[0] ?? "";
    newName.hidden = !isNew();
    tools = toolsPicker(got);
    toolsRow.replaceChildren(tools.node, tools.hint);
    toolsRow.hidden = got.matched !== null; // only a problem to solve is worth showing
    changed();
  }
  conn.onchange = () => load();
  return {
    conn, load, isNew,
    node: el("div", { className: "sync-side" }, row(label, el("span", { className: "pick" }, conn, db, newName)), toolsRow),
    server: () => setup?.server ?? "",
    value: () => ({ connection: conn.value, database: isNew() ? newName.value.trim() : db.value, tools: tools?.value() ?? null }),
    later: () => tools?.later() ?? null,
    ready: () => setup !== null && (db.value !== "" || newName.value.trim() !== ""),
  };
}

export async function openSync(c: Saved, database: string | null | undefined, confirm: Confirm) {
  const what = el("select", {}, option("tables", "Chosen tables"), option("all", "Whole database"));
  const about = el("p", { className: "hint" });
  const list = el("div", { className: "sync-plan", role: "group", ariaLabel: "Tables" });
  const total = el("p", { className: "hint" });
  const backup = el("input", { type: "checkbox", checked: true });
  const path = el("input", { placeholder: "Choose where to save", ariaLabel: "Backup file" });
  const backupRow = el("fieldset", {}, el("label", { className: "check" }, backup, "Back up the target database first"), row("File", pick(path, () => choosePath())));
  const review = el("div", { hidden: true }, el("fieldset", {}, row("Copy", what), about, list, total), backupRow);
  const sides = el("fieldset", {});
  const { d, footer, setStatus } = modal("Sync database", "tools-window sync", sides, review);
  const cancel = el("button", { type: "button", textContent: "Cancel" });
  const go = el("button", { type: "button", className: "primary", textContent: "Review", disabled: true });
  cancel.onclick = () => d.close();
  const later = el("button", { type: "button", textContent: "Schedule…", hidden: true });
  footer.append(later, el("span", { className: "spacer" }), cancel, go);
  d.showModal();

  let connections: Saved[];
  try {
    connections = (await invoke<{ connections: Saved[] }>("launcher")).connections.filter((o) => syncs(o) && family(o) === family(c));
  } catch (e) {
    return setStatus(String(e), "error");
  }

  let plan: Plan | null = null;
  let chosen = new Set<string>();
  const whole = () => what.value === "all";
  const picked = () => (whole() ? null : chosen);

  /** A changed side makes the review out of date. */
  const changed = () => {
    plan = null;
    review.hidden = later.hidden = true;
    go.textContent = "Review";
    go.className = "primary";
    go.disabled = !from.ready() || !to.ready();
  };
  const from = side("From", connections, false, changed, setStatus);
  const to = side("To", connections, true, changed, setStatus);
  sides.append(from.node, to.node);

  const rows = (n: number | null) => (n === null ? "" : `about ${n.toLocaleString("en")} rows`);
  function draw() {
    if (!plan) return;
    const all = el("input", { type: "checkbox", checked: whole() || chosen.size === plan.tables.length, disabled: whole() });
    all.indeterminate = !whole() && chosen.size > 0 && chosen.size < plan.tables.length;
    all.onchange = () => ((chosen = new Set(all.checked ? plan!.tables.map((t) => t.name) : [])), draw());
    const line = (check: HTMLElement, name: string, detail: string, action: string) =>
      el("label", { className: "check" }, check, el("span", { className: "sync-name", textContent: name, title: name }),
        el("small", { textContent: detail }), el("span", { className: `sync-action ${action.toLowerCase()}`, textContent: action }));
    const top = list.scrollTop;
    const focused = [...list.querySelectorAll("input")].indexOf(document.activeElement as HTMLInputElement);
    list.replaceChildren(
      line(all, "All tables", "", ""),
      ...plan.tables.map((t) => {
        const on = whole() || chosen.has(t.name);
        const check = el("input", { type: "checkbox", checked: on, disabled: whole() });
        check.onchange = () => ((check.checked ? chosen.add(t.name) : chosen.delete(t.name)), draw());
        const before = t.exists && t.target_rows !== null ? ` over ${rows(t.target_rows)}` : "";
        return line(check, t.name, rows(t.rows) + before, on ? (t.exists ? "Replace" : "Create") : "Skip");
      }),
      ...(whole() ? plan.only_in_target.map((n) => line(el("input", { type: "checkbox", disabled: true }), n, "only in the target", "Delete")) : []),
    );
    list.scrollTop = top;
    if (focused >= 0) list.querySelectorAll("input")[focused]?.focus({ preventScroll: true });
    total.textContent = summary(plan, picked());
    const postgres = family(c) === "postgres";
    about.textContent = (whole()
      ? "The target becomes a copy of the source: tables, views, functions and types. Everything else in the target is deleted."
      : "A replaced table loses its own rows and structure. Views, functions and types aren't copied.")
      + (postgres ? " Replaced tables lose their grants, because grants aren't copied. If anything fails, the target stays as it is." : " Events aren't copied or deleted. If it fails halfway, some tables may be changed already.");
    const lose = losses(plan, picked()).length > 0;
    go.textContent = lose ? "Sync…" : "Sync";
    go.className = lose ? "danger" : "primary";
    go.disabled = later.disabled = !whole() && !chosen.size;
  }
  what.onchange = draw;
  backup.onchange = () => (path.closest("label")!.hidden = !backup.checked);

  async function choosePath() {
    const ext = family(c) === "postgres" ? ".dump" : ".sql.gz";
    const p = await saveFileDialog({ defaultPath: path.value || `${to.value().database}-before-sync-${new Date().toISOString().slice(0, 10)}${ext}` });
    if (typeof p === "string") path.value = p;
  }

  async function showPlan() {
    const [source, target, create] = [from.value(), to.value(), to.isNew()];
    go.disabled = true;
    setStatus("Comparing the two databases…", "busy");
    try {
      const got = await invoke<Plan>("sync_plan", { source, target, create });
      if (JSON.stringify([source, target, create]) !== JSON.stringify([from.value(), to.value(), to.isNew()])) return changed();
      plan = got;
      chosen = new Set(got.tables.map((t) => t.name));
      path.value = "";
      backupRow.hidden = create; // nothing in it to keep
      review.hidden = false;
      later.hidden = create; // a task needs a target that exists
      setStatus("");
      draw();
    } catch (e) {
      setStatus(String(e), "error");
      go.disabled = false;
    }
  }

  async function run(plan: Plan) {
    const [source, target, create] = [from.value(), to.value(), to.isNew()];
    const keep = !create && backup.checked;
    if (keep && !path.value) await choosePath();
    if (keep && !path.value) return;
    const lost = losses(plan, picked());
    const where = `"${target.database}" on ${connName(target.connection)}`;
    const saved = keep ? "It is backed up first." : "There is no backup of it.";
    if (!create && !(await confirm(`Sync into ${where}? ${summary(plan, picked())}. ${saved}`, lost.length || whole() ? "Overwrite" : "Sync"))) return;
    const request = { source, target, create, tables: whole() ? null : [...chosen], losses: lost, backup: keep ? path.value : null };
    go.disabled = true;
    setStatus("Starting…", "busy");
    try {
      const id = await guarded(target.connection, (a) => invoke<number>("start_sync", { request, confirmed: true, unlock: a.unlock }));
      d.close();
      addJob(id, `Syncing into ${target.database}`, `From ${source.database} on ${connName(source.connection)}`, request.backup);
    } catch (e) {
      setStatus(String(e), "error");
      go.disabled = false;
    }
  }
  later.onclick = () => {
    const [source, target] = [{ ...from.value(), tools: from.later() }, { ...to.value(), tools: to.later() }];
    d.close();
    const folder = backup.checked && path.value ? folderOf(path.value) : null;
    scheduleTask({ kind: "sync", source, target, tables: whole() ? null : [...chosen], folder, keep: 7 }, `Sync ${target.database}`);
  };
  go.onclick = () => (plan ? run(plan) : showPlan());

  from.conn.value = connName(c.name);
  // The first other connection is a likelier target than the source itself.
  to.conn.value = connections.find((o) => o.name !== from.conn.value)?.name ?? from.conn.value;
  // One after the other: they share the status line, and both can ask for a password or a host key.
  await from.load(database);
  await to.load();
}
