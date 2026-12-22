// What a database sync would do to each table, for the review (sync.ts). Tested on its own (sync-plan.test.ts).

/** From `sync_plan` (transfer/backup/sync.rs). Row counts are the servers' estimates; null when there's none. */
export type Plan = {
  tables: { name: string; rows: number | null; exists: boolean; target_rows: number | null }[];
  only_in_target: string[];
};
export type Action = "Create" | "Replace" | "Delete";

/** What happens to the tables: all of them when `chosen` is null (the whole database), else only the chosen ones. */
export function actions(plan: Plan, chosen: Set<string> | null): { name: string; action: Action }[] {
  return [
    ...plan.tables.filter((t) => !chosen || chosen.has(t.name)).map((t) => ({ name: t.name, action: (t.exists ? "Replace" : "Create") as Action })),
    ...(chosen ? [] : plan.only_in_target.map((name) => ({ name, action: "Delete" as Action }))),
  ];
}

/** The target's tables that are replaced or deleted. The backend refuses a sync that would lose any other. */
export const losses = (plan: Plan, chosen: Set<string> | null) => actions(plan, chosen).filter((a) => a.action !== "Create").map((a) => a.name);

/** "2 created, 1 replaced", with nothing for what doesn't happen. */
export function summary(plan: Plan, chosen: Set<string> | null): string {
  const all = actions(plan, chosen);
  const count = (action: Action, word: string) => {
    const n = all.filter((a) => a.action === action).length;
    return n ? [`${n.toLocaleString("en")} ${word}`] : [];
  };
  return [...count("Create", "created"), ...count("Replace", "replaced"), ...count("Delete", "deleted")].join(", ") || "No tables chosen";
}
