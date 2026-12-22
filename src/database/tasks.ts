// The Scheduled Tasks window, and the window that schedules a backup, restore or sync from its own window's options
// (Rust side: transfer/tasks.rs, which runs them).

import { invoke } from "../ipc";
import { listen } from "@tauri-apps/api/event";
import { open as openFileDialog } from "@tauri-apps/plugin-dialog";
import { el, revealButton } from "../dom";
import { confirmDialog } from "../shell/dialogs";
import { CANCELLED, guarded } from "../shell/safety";
import { addJob, modal, option, pick, row } from "./backup";
import { notify } from "./jobs";
import { clock, DAYS, overwrites, scheduleText, workText, type Schedule, type Work } from "./schedule";

type Task = { name: string; enabled: boolean; schedule: Schedule; catch_up: boolean; work: Work; before: string; after: string };
type Shown = { task: Task; next: string | null; last: { at: string; error: string | null; file: string | null } | null; running: boolean };

const when = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" });
/** The backend's local time, which has no zone, read as local time here. */
const time = (at: string) => when.format(new Date(at));

/** Asks for a name, a time and the rest, then saves the task. `previous` is the task being edited. */
export function scheduleTask(work: Work, name: string, previous: Task | null = null, saved: () => void = () => {}) {
  const title = el("input", { value: name, maxLength: 100 });
  const every = el("select", {}, option("hour", "Every hour"), option("day", "Every day"), option("week", "Every week"), option("month", "Every month"));
  const s: Schedule = previous?.schedule ?? { every: "day", hour: 2, minute: 0 };
  every.value = s.every;
  const weekday = el("select", { ariaLabel: "Weekday" }, ...DAYS.map((d, i) => option(String(i), d)));
  weekday.value = String(s.every === "week" ? s.day : 0);
  const date = el("input", { type: "number", min: "1", max: "31", ariaLabel: "Day of the month", value: String(s.every === "month" ? s.day : 1) });
  const at = el("input", { type: "time", required: true, ariaLabel: "Time", value: clock(s.every === "hour" ? 0 : s.hour, s.minute) });
  const minute = el("input", { type: "number", min: "0", max: "59", ariaLabel: "Minute of the hour", value: String(s.minute) });
  const shape = () => {
    weekday.hidden = every.value !== "week";
    date.hidden = every.value !== "month";
    minute.hidden = every.value !== "hour";
    at.hidden = every.value === "hour";
  };
  every.onchange = shape;
  shape();
  const catchUp = el("input", { type: "checkbox", checked: previous?.catch_up ?? true });

  const files = work.kind !== "restore";
  const folder = el("input", { value: work.kind === "restore" ? "" : work.folder ?? "", placeholder: work.kind === "sync" ? "No backup of the target" : "Choose a folder", ariaLabel: "Folder" });
  const keep = el("input", { type: "number", min: "0", value: String(work.kind === "restore" ? 0 : work.keep) });
  const chooseFolder = async () => {
    const p = await openFileDialog({ directory: true, title: "Choose a folder for the backups" });
    if (typeof p === "string") folder.value = p;
  };
  const before = el("textarea", { rows: 2, value: previous?.before ?? "", spellcheck: false, placeholder: "Shell script. If it fails, the task doesn't run" });
  const after = el("textarea", { rows: 2, value: previous?.after ?? "", spellcheck: false, placeholder: "Shell script. Reads $TABLEMINUS_STATUS (ok or the error) and $TABLEMINUS_FILE" });

  const { d, footer, setStatus } = modal(previous ? "Edit task" : "Schedule a task", "tools-window",
    el("p", { className: "hint", textContent: workText(work) }),
    el("fieldset", {}, row("Name", title), row("Runs", el("span", { className: "pick" }, every, weekday, date, at, minute)),
      el("label", { className: "check" }, catchUp, "Catch up when a run was missed")),
    ...(files ? [el("fieldset", {}, row(work.kind === "sync" ? "Back up to" : "Folder", pick(folder, chooseFolder)), row("Keep files", keep),
      el("p", { className: "hint", textContent: "The newest files to keep, 0 for all. Only this task's own files are deleted." }))] : []),
    el("details", { className: "more", open: !!(previous?.before || previous?.after) }, el("summary", { textContent: "Scripts" }), el("fieldset", {}, row("Before", before), row("After", after))));
  const cancel = el("button", { type: "button", textContent: "Cancel" });
  const save = el("button", { type: "button", className: "primary", textContent: "Save" });
  cancel.onclick = () => d.close();
  footer.append(el("span", { className: "spacer" }), cancel, save);

  function schedule(): Schedule | null {
    const whole = (i: HTMLInputElement) => (i.value !== "" && i.checkValidity() ? Number(i.value) : null);
    if (every.value === "hour") {
      const m = whole(minute);
      return m === null ? null : { every: "hour", minute: m };
    }
    if (!at.value) return null;
    const [hour, min] = at.value.split(":").map(Number);
    if (every.value === "day") return { every: "day", hour, minute: min };
    if (every.value === "week") return { every: "week", day: Number(weekday.value), hour, minute: min };
    const day = whole(date);
    return day === null ? null : { every: "month", day, hour, minute: min };
  }

  save.onclick = async () => {
    const chosen = schedule();
    if (!title.value.trim()) return setStatus("Name the task.", "error");
    if (!chosen) return setStatus("Enter when the task runs.", "error");
    if (!keep.checkValidity() || keep.value === "") return setStatus("Enter how many files to keep.", "error");
    if (work.kind === "backup" && !folder.value.trim()) return setStatus("Choose a folder for the backups.", "error");
    const place = folder.value.trim();
    const done: Work = work.kind === "backup" ? { ...work, folder: place, keep: Number(keep.value) }
      : work.kind === "sync" ? { ...work, folder: place || null, keep: Number(keep.value) } : work;
    const task: Task = { name: title.value.trim(), enabled: previous?.enabled ?? true, schedule: chosen, catch_up: catchUp.checked, work: done, before: before.value, after: after.value };
    const target = overwrites(done);
    if (target && !(await confirmDialog(`Overwrite ${target.label} on this schedule? ${scheduleText(chosen)}. TableMinus doesn't ask again before each run.`, "Overwrite"))) return;
    save.disabled = true;
    setStatus("Saving…", "busy");
    try {
      const send = (unlock: unknown) => invoke("save_task", { task, previous: previous?.name ?? null, confirmed: true, unlock });
      await (target ? guarded(target.connection, (a) => send(a.unlock)) : send(null));
      d.close();
      saved();
    } catch (e) {
      setStatus(e === CANCELLED ? "" : String(e), "error");
      save.disabled = false;
    }
  };
  d.showModal();
  title.select();
}

let redraw: (() => void) | null = null;

export async function openTasks() {
  const list = el("ul", { className: "notes tasks" });
  const empty = el("p", { className: "hint", textContent: "No tasks yet. Open Backup, Restore or Sync Database for a connection, choose what to do, and click Schedule…" });
  const login = el("input", { type: "checkbox" });
  const loginRow = el("label", { className: "check", hidden: true }, login, "Open TableMinus at login");
  const { d, footer, setStatus } = modal("Scheduled tasks", "tools-window tasks-window", list, empty,
    el("p", { className: "hint", textContent: "Tasks run while TableMinus is open and unlocked." }), loginRow);
  const close = el("button", { type: "button", className: "primary", textContent: "Close" });
  close.onclick = () => d.close();
  footer.append(el("span", { className: "spacer" }), close);
  d.addEventListener("close", () => (redraw = null));

  /** Runs a command, shows its error, then draws what's there now. */
  const act = async (run: () => Promise<unknown>) => {
    setStatus("");
    try {
      await run();
    } catch (e) {
      setStatus(String(e), "error");
    }
    await draw();
  };
  const button = (label: string, disabled: boolean, run: () => void) => {
    const b = el("button", { type: "button", className: "icon", textContent: label, disabled });
    b.onclick = run;
    return b;
  };
  function item({ task, next, last, running }: Shown) {
    const on = el("input", { type: "checkbox", checked: task.enabled });
    on.onchange = () => act(() => invoke("enable_task", { name: task.name, enabled: on.checked }));
    const runNow = async () => {
      const target = overwrites(task.work);
      if (target && !(await confirmDialog(`Run "${task.name}" now? It overwrites ${target.label}.`, "Overwrite"))) return;
      await act(() => invoke("run_task", { name: task.name }));
    };
    const remove = async () => {
      if (await confirmDialog(`Delete the task "${task.name}"? The files it made stay.`, "Delete")) await act(() => invoke("delete_task", { name: task.name }));
    };
    const outcome = running ? "Running now" : last ? `Last run ${time(last.at)}: ${last.error ?? "done"}` : "Not run yet";
    return el("li", { className: last?.error && !running ? "failed" : "" },
      el("div", { className: "note-head" }, el("label", { className: "check" }, on, el("strong", { textContent: task.name })), el("span", { className: "spacer" }),
        button("Run now", running, runNow), button("Edit", running, () => scheduleTask(task.work, task.name, task, () => redraw?.())), button("Delete", running, remove)),
      el("div", { textContent: workText(task.work) }),
      el("div", { className: "hint", textContent: `${scheduleText(task.schedule)}. ${next ? `Next ${time(next)}` : "Paused"}` }),
      el("div", { className: "note-text", textContent: outcome }),
      ...(last?.file && !last.error && !running ? [revealButton([last.file], "icon")] : []));
  }
  async function draw() {
    try {
      const tasks = await invoke<Shown[]>("tasks");
      list.replaceChildren(...tasks.map(item));
      list.hidden = !tasks.length;
      empty.hidden = tasks.length > 0;
    } catch (e) {
      setStatus(String(e), "error"); // an unreadable tasks file, which is left as it is
    }
  }
  redraw = () => void draw();
  login.onchange = async () => {
    try {
      await invoke("open_at_login", { on: login.checked });
    } catch (e) {
      login.checked = !login.checked;
      setStatus(String(e), "error");
    }
  };
  d.showModal();
  await draw();
  const opens = await invoke<boolean | null>("opens_at_login").catch(() => null);
  loginRow.hidden = opens === null; // a development build can't
  login.checked = !!opens;
}

// No event bridge outside the app (the vite preview without Tauri).
listen<{ id: number; task: string; file: string | null }>("task-started", ({ payload: p }) => {
  addJob(p.id, `Task: ${p.task}`, p.file?.split(/[\\/]/).pop() ?? "", p.file);
  redraw?.();
}).catch(() => {});
// `error` is only there when no job card shows it: the task failed before or after its job.
listen<{ task: string; error: string | null }>("task-done", ({ payload: p }) => {
  if (p.error) notify(`Task: ${p.task}`, p.error, false);
  redraw?.();
}).catch(() => {});
