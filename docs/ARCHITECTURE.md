# Architecture

How the code fits together, as of version 1.0.0. Module-level detail is in each file's `//!` (Rust) or top comment (TypeScript); this page is the map.

## Shape

```mermaid
flowchart LR
  subgraph Webview["Webview (src/, TypeScript, no framework)"]
    UI[main.ts + modules] --> IPC[ipc.ts invoke]
    Worker[extend/script-worker.ts<br/>custom scripts]
  end
  subgraph Core["Rust core (src-tauri/src)"]
    CMD[lib.rs<br/>~150 Tauri commands]
    SAFE[safety.rs + safety/readonly.rs]
    OPEN[Open: SQL sessions<br/>Conn = Box&lt;dyn Driver&gt;]
    NOSQL[nosql/sessions.rs: Redis, MongoDB,<br/>DynamoDB, Elasticsearch, Cassandra]
    STORE[connect/store.rs, app/locations.rs,<br/>app/secrets.rs]
    MCP[mcp/: HTTP server on 127.0.0.1]
    AI[assistant/ai.rs, assistant/acp.rs]
    JOBS[transfer/jobs.rs, transfer/backup.rs]
  end
  IPC -->|invoke / events| CMD
  CMD --> SAFE --> OPEN
  CMD --> NOSQL
  CMD --> STORE
  CMD --> AI
  CMD --> JOBS
  MCP --> SAFE
  Bridge[tableminus-mcp<br/>stdio bridge binary] -->|HTTP + bearer token| MCP
  Agents[Claude Code, Cursor…] --> Bridge
  OPEN --> DB[(Database servers / files)]
  NOSQL --> DB
  STORE --> Keychain[(OS keychain)]
  STORE --> Files[(JSON files in the config folder)]
  JOBS --> Tools[pg_dump, mysqldump…]
```

## The Rust layout

`src-tauri/src` has `lib.rs` (the commands), `main.rs`, `error.rs`, `bin/` (the MCP server's binary) and one folder per domain, each with a `<folder>.rs` that lists its modules:

| Folder | Holds |
| --- | --- |
| `sql/` | `db.rs` (`Conn`), `driver/` (one file per SQL engine), and what the UI does on them: catalog, browse, rows, DDL, structure, objects, diagram, processes, users |
| `transfer/` | export, import, backup and restore, database sync (`backup/sync.rs`), scheduled tasks (`tasks.rs`), and the background jobs that run them |
| `nosql/` | Redis, MongoDB, DynamoDB, Elasticsearch, Cassandra and their sessions |
| `connect/` | saved connections and the launcher, SSH tunnels, TLS settings, discovery |
| `safety/` | safe mode (`safety.rs`) and its read-only check (`safety/readonly.rs`) |
| `assistant/` | the AI provider, ACP agents and the MCP server |
| `app/` | the console log, file locations, passcode, plugins, themes, updates and the keychain |

A new engine goes in `sql/driver/` or, when it isn't SQL, in `nosql/` (see [features/engines.md](features/engines.md)).

## The backend boundary

- **`lib.rs` is the only surface the UI can call.** Every `#[tauri::command]` is registered in one `generate_handler!` list. The webview runs with `withGlobalTauri: false` and a strict CSP (`tauri.conf.json`); capabilities are limited to window close/drag and the open/save dialogs (`capabilities/default.json`).
- **Errors** are one `error::Error` enum (thiserror). They serialize as `{ code, message }`; `code` is set only for the errors the UI acts on (`confirm`, `password`, `disconnected`, `vault_locked`…). `src/ipc.ts` turns them into `AppError`, and the UI branches on `codeOf(e)`, never on message text.
- **Events** go from Rust to the UI for long work: `job-progress`/`job-done` (imports, exports), `backup-progress`/`backup-done`, `task-started`/`task-done` (scheduled tasks), `connection-lost` (keep-alive), `acp` (agent streaming), `mcp` (approvals and activity), `opened` (files and links the OS hands the app).

## SQL engines: `Conn`, `Driver`, `Dialect`

```mermaid
flowchart TB
  Conn["db::Conn<br/>(catalog, browse, DDL, rows: one code path)"] --> Driver["dyn Driver (sql/driver.rs)<br/>batch, run, execute_with, fetch_with,<br/>stream, ping, stopper, read_only_bounds"]
  Conn -. "match on Dialect<br/>for SQL that differs" .-> Dialect["Dialect: Pg, My, Lite, Duck, Mssql, Click, Ora, Bq"]
  Driver --> PG[postgres.rs<br/>+ CockroachDB, Redshift, Greenplum]
  Driver --> MY[mysql.rs<br/>MySQL, MariaDB]
  Driver --> LITE[sqlite.rs<br/>+ SQLCipher]
  Driver --> DUCK[duckdb.rs]
  Driver --> MS[mssql.rs]
  Driver --> CH[clickhouse.rs]
  Driver --> LIB[libsql.rs]
  Driver --> D1[d1.rs]
  Driver --> ORA[oracle.rs]
  Driver --> BQ[bigquery.rs]
  Driver --> SF[snowflake.rs]
  Driver --> AT[athena.rs]
```

- A driver only runs SQL and returns **every cell as text** (`Option<String>`). Everything above it (catalog queries, browse SQL with filters and paging, DDL generation, staged-row saves, export, import, diagram, users, processes) is written once in `sql/db.rs`, `sql/browse.rs`, `sql/ddl.rs`, `sql/rows.rs`, `sql/structure.rs`, `sql/catalog.rs`, `sql/objects.rs`… and matches on `Dialect` where SQL differs.
- libSQL and D1 are SQLite underneath and use `Dialect::Lite`, so table rebuilds, structure editing and the grid come for free. CockroachDB, Redshift and Greenplum are Postgres connections with a `flavor`. The Postgres driver reads `version()` when it connects: Redshift gets `Dialect::Red`, whose catalog queries are in `sql/redshift.rs`, and the others use `Dialect::Pg`.
- Adding an engine: [features/engines.md](features/engines.md).

## Sessions

- **SQL:** `Open` holds `HashMap<session key, Arc<Mutex<Live>>>`. A `Live` is the saved connection, the URL in use, the password, the `Conn` and its SSH tunnel (the tunnel lives exactly as long as the connection). One lock per connection, so a slow query blocks only its own connection. The map lock is released before waiting on a connection's lock.
- **Session keys:** a workspace's first tab uses the saved connection's name; another database of the same connection in its own tab is `name\u{1f}n`. The MCP server uses the plain name, so it shares the first session.
- **Not SQL:** Redis, MongoDB, DynamoDB, Elasticsearch and Cassandra each have their own session type and commands (`redis_*`, `mongo_*`…), kept in a generic `sessions::Sessions<S>` under the same keys (`nosql/sessions.rs`).
- **Passcode lock:** `Open.locked`; while set, `Open::get` and the other session maps refuse every request, the MCP server's included. The app starts locked until it knows whether a passcode is set.
- **Keep-alive:** a 30 s loop pings idle connections and emits `connection-lost` for ones that don't answer. Busy connections are skipped.
- **Background jobs** (exports, imports, backups, the process list) open a **connection of their own**, so the workspace stays usable and a job can be cancelled independently.
- **Scheduled tasks** run inside the app: `transfer/tasks.rs` looks for due ones every 20 seconds and starts the same jobs as the windows do. There is no background service. While the passcode lock is on, due tasks wait.

## A query's path

1. The SQL editor (`editor/editor.ts`, CodeMirror) splits statements (`editor/statements.ts`), asks for parameters, and calls `run_query` through `invoke`.
2. `lib.rs` gets the session, runs `readonly::is_read_only` (sqlparser, per engine dialect) and `safety::check` for the connection's level. If the level wants a click or a password, the command fails with `confirm`/`password`; the UI asks (`shell/safety.ts`) and resends with `confirmed: true` or an `Unlock`.
3. At Alert 2 and Safe 2, SQL the parse calls read-only runs inside the driver's `read_only_bounds` (a read-only transaction; SQLite `query_only`), so the database itself refuses a write hidden in a function.
4. The driver streams rows, stopping at the row limit (default 1,000; at most 100 result sets per call). The query timeout cancels on the server (Postgres cancel, MySQL `KILL QUERY`, SQLite interrupt, attention/`KILL QUERY`/OCI break elsewhere).
5. `app/console.rs` records each statement sent, with password literals masked (`redact`).

Details: [features/safe-mode.md](features/safe-mode.md).

## The UI

- No framework. `index.html` holds the static shell; modules build DOM with the `el()` helper from `dom.ts`. Styling is hand-written CSS with design tokens on `:root` (`styles.css`) plus per-feature stylesheets ([UI-UX.md](UI-UX.md)).
- **`main.ts` (about 1,000 lines) wires the modules together** and keeps the SQL editor, the tab strip, the sidebar tree, the keyboard handlers and the command list. The workspace on screen is one object, `S` (`workspace/state.ts`), because a module can't assign another's `let`; the modules ask `main.ts` for the few things it still owns through an init host, as `grid-edit.ts` and `sidebar.ts` do. Side-effect imports (Settings tabs, stylesheets) stay in `main.ts` ahead of the modules, because import order is load order.
- **`src/` has one folder per area**, with each module's tests (`*.test.ts`) and stylesheet beside it. `main.ts`, `ipc.ts`, `dom.ts`, `raw.d.ts` and `styles.css` stay at the top:

  | Folder | Holds |
  | --- | --- |
  | `shell/` | commands, menu, Open Anything, shortcuts, dialogs, splitters, preferences, settings, locations, themes, passcode, updates, console, vault, safe mode |
  | `connections/` | the launcher's list, the connection form, the engine list (`engines.ts`), Open a Database |
  | `workspace/` | the workspace on screen (`state.ts`), workspaces and their tabs, table tabs, running SQL, history, favorites, the sidebar, filters, column layout |
  | `grid/` | result grids, editing, cell editors, the virtual body, row detail, staged changes, copying, the results strip |
  | `editor/` | the SQL editor, statement parsing, text transforms, the SQL viewer |
  | `database/` | structure, objects, the ER diagram, users, processes, backup, sync, scheduled tasks, import and export, jobs |
  | `nosql/` | Redis and the document engines (`docview.ts` with an adapter each) |
  | `metrics/` | metrics boards and charts |
  | `extend/` | plugins and custom scripts (with the worker that runs them) |
  | `assistant/` | the AI assistant and Settings › MCP |

- **Commands:** `shell/commands.ts` holds one list of app commands that feeds the keyboard handler, the native menu bar (`shell/menu.ts`, rebuilt when shortcuts change), Open Anything (⌘P) and Settings › Shortcuts.
- **Document view:** `nosql/docview.ts` is one grid-and-console view shared by MongoDB, DynamoDB, Elasticsearch and Cassandra through a small engine adapter each (`nosql/mongo.ts`, `nosql/dynamo.ts`, `nosql/elastic.ts`, `nosql/cassandra.ts`). Redis has its own view (`nosql/redis.ts`).
- **Pure logic is kept out of DOM code** in `*-text.ts`, `editor/statements.ts`, `grid/staging.ts`, `metrics/chartdata.ts`, `database/diagram-layout.ts`… so `node --test` can test it.
- **Grid:** `grid/vgrid.ts` renders only rows near the viewport; `grid/staging.ts` holds staged edits with undo/redo; saves go to `rows::save_rows` as one transaction.
- **Settings** live in `settings.json` through `shell/prefs.ts`; localStorage only keeps a copy for a fast start, and the file wins.

## Sandboxes for user code

| What | Where it runs | What it can reach |
| --- | --- | --- |
| Custom scripts (Tools › Run Custom Script) | A Web Worker (`extend/script-worker.ts`) | Only `query`/`execute`/`print`/`table` posted to the page, which go through `run_query` and safe mode |
| Plugins | QuickJS per action (`app/plugins.rs`), 64 MB, 10 s | No files, network or app; the `query` permission gives read-only SQL |
| mongosh scripts | QuickJS (`nosql/mongo/shell.rs`, `shell.js`) | Nothing: the script only records the operations it asks for; Rust runs them after safe mode |

## MCP and AI

- `assistant/mcp/server.rs`: streamable HTTP on 127.0.0.1 (rmcp, stateless), bearer token on every request, tools `list_connections`, `list_tables`, `describe_table`, `run_query`. `src-tauri/src/bin/tableminus-mcp.rs` is the stdio bridge agents launch; it reads the port and token from `mcp-bridge.json`.
- `assistant/ai.rs`: chat with Anthropic or any OpenAI-compatible endpoint; the model's only tool is `run_query`, which the UI shows and runs only on approval. `assistant/acp.rs`: local agents (Claude Code, Codex, Gemini CLI) as child processes over the Agent Client Protocol, reaching the database through the MCP bridge with an in-memory, read-only token.
- Details: [features/mcp-and-ai.md](features/mcp-and-ai.md).

## Constraints that shape the code

- Strict Clippy (`all` denied, `pedantic`, no `unwrap`/`expect`/`panic`), `unsafe_code` forbidden ([CONVENTIONS.md](CONVENTIONS.md)).
- Blocking engines: SQLite and DuckDB run through `driver::blocking` (`block_in_place`: the connection is borrowed, so not `spawn_blocking`); Oracle calls run in `spawn_blocking` and stream rows back over a channel.
- Both rustls crypto providers are compiled in, so `db::install_tls_provider()` installs ring once, called before any rustls config is built; without it MySQL TLS panics.
- The release profile keeps `overflow-checks = true` and `panic = "unwind"`, so a panic fails one command instead of killing the app.

## Where the code differs from the intent

- `README.md`'s Layout table and `Cargo.toml`'s description still describe the three-engine app.
- Some engines rest on the SQL parse alone for read-only safety because the server can't enforce it: SQL Server, libSQL, D1.
