// Every command goes through this invoke: the backend's errors arrive as { code, message } (error.rs), and come out as
// AppError, which reads as its message wherever an error is shown (String(e), `${e}`) and carries the code to branch on.

import { invoke as tauriInvoke, type InvokeArgs, type InvokeOptions } from "@tauri-apps/api/core";

/** The errors the UI acts on rather than shows; error.rs's `Error::code` gives the same names. */
export type Code =
  | "confirm" | "password" | "wrong_password" | "ask_password" | "file_password" | "file_unseal_failed"
  | "import_scripts" | "disconnected" | "several_rows" | "vault_locked" | "every_row" | "ssh_new_host";

export class AppError extends Error {
  readonly code: Code | null;
  /** What acting on it needs beyond the code (`ssh_new_host`: the server and its key's fingerprint). */
  readonly data: unknown;
  constructor(code: Code | null, message: string, data: unknown = null) {
    super(message);
    this.code = code;
    this.data = data;
  }
  toString() {
    return this.message;
  }
}

const fromBackend = (e: unknown) =>
  typeof e === "object" && e !== null && "message" in e && typeof e.message === "string"
    ? new AppError(("code" in e ? e.code : null) as Code | null, e.message, "data" in e ? e.data : null)
    : e;

/** An SSH server seen for the first time, as `ssh_new_host` describes it. */
export type NewHost = { host: string; port: number; fingerprint: string };
let trustHost: ((h: NewHost) => Promise<boolean>) | null = null;
/** Sets the question asked when a connect meets an SSH server for the first time (main.ts). */
export const onNewSshHost = (ask: (h: NewHost) => Promise<boolean>) => void (trustHost = ask);

/** Every command. One that meets an SSH server for the first time asks whether to trust its key, wherever it came
 *  from (a workspace, Test, a backup), and on a yes records the key and sends the command again. */
export async function invoke<T>(cmd: string, args?: InvokeArgs, options?: InvokeOptions): Promise<T> {
  for (;;) {
    try {
      return await tauriInvoke<T>(cmd, args, options);
    } catch (raw) {
      const e = fromBackend(raw);
      if (!(e instanceof AppError && e.code === "ssh_new_host" && trustHost && (await trustHost(e.data as NewHost)))) throw e;
      await tauriInvoke("ssh_trust_host", { ...(e.data as NewHost) }).catch((t: unknown) => {
        throw fromBackend(t);
      });
    }
  }
}

/** The code of a backend error, or null for anything else. */
export const codeOf = (e: unknown): Code | null => (e instanceof AppError ? e.code : null);
