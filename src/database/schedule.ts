// Scheduled tasks in words, for their window (tasks.ts). Tested on its own (schedule.test.ts).

export type Schedule =
  | { every: "hour"; minute: number }
  | { every: "day"; hour: number; minute: number }
  | { every: "week"; day: number; hour: number; minute: number }
  | { every: "month"; day: number; hour: number; minute: number };
export type Side = { connection: string; database: string; tools: string | null };
/** What a task does; transfer/tasks.rs has the same. */
export type Work =
  | { kind: "backup"; connection: string; database: string; tools: string | null; contents: string; format: string; gzip: boolean; flags: string; folder: string; keep: number }
  | { kind: "restore"; connection: string; database: string; tools: string | null; flags: string; path: string }
  | { kind: "sync"; source: Side; target: Side; tables: string[] | null; folder: string | null; keep: number };

export const DAYS = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
const two = (n: number) => String(n).padStart(2, "0");
/** "09:05", as a time input holds it. */
export const clock = (hour: number, minute: number) => `${two(hour)}:${two(minute)}`;

export function scheduleText(s: Schedule): string {
  if (s.every === "hour") return `Every hour at :${two(s.minute)}`;
  const at = `at ${clock(s.hour, s.minute)}`;
  if (s.every === "day") return `Every day ${at}`;
  if (s.every === "week") return `Every ${DAYS[s.day]} ${at}`;
  return `Every month on day ${s.day}${s.day > 28 ? " (or the last day)" : ""} ${at}`;
}

export function workText(w: Work): string {
  const place = (database: string, connection: string) => (database ? `${database} on ${connection}` : connection);
  if (w.kind === "backup") return `Back up ${place(w.database, w.connection)} to ${w.folder || "a folder"}`;
  if (w.kind === "restore") return `Restore ${w.path} into ${place(w.database, w.connection)}`;
  const what = w.tables ? `${w.tables.length} table${w.tables.length === 1 ? "" : "s"}` : "the whole database";
  return `Sync ${what} from ${place(w.source.database, w.source.connection)} into ${place(w.target.database, w.target.connection)}`;
}

/** The database a task overwrites, as "name on connection"; null for a backup. */
export function overwrites(w: Work): { connection: string; label: string } | null {
  if (w.kind === "backup") return null;
  const [connection, database] = w.kind === "sync" ? [w.target.connection, w.target.database] : [w.connection, w.database];
  return { connection, label: database ? `"${database}" on ${connection}` : `"${connection}"` };
}
