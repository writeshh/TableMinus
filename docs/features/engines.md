# Engines

**Purpose:** one app over many databases, as TablePlus does. This page explains how engines are built, so a new one fits the pattern.

## Two kinds

**SQL engines** sit on the `Driver` trait (`src-tauri/src/sql/driver.rs`), held by `db::Conn`: Postgres (and CockroachDB, Redshift, Greenplum), MySQL/MariaDB, SQLite/SQLCipher, DuckDB, SQL Server, ClickHouse, libSQL, D1, Oracle, BigQuery, Snowflake, Amazon Athena. They share the grid, filters, structure view and editor, DDL, export, import, the diagram, Copy Script As, Explain and safe mode. Engine differences are `match`es on `Dialect`.

**Other engines** have their own module, session type and commands: Redis (`nosql/redis.rs`, own view `src/nosql/redis.ts`), MongoDB, DynamoDB, Elasticsearch, Cassandra (each `src-tauri/src/<engine>/mod.rs`, shown in the shared document view `src/nosql/docview.ts` through an adapter `src/<engine>.ts`). Their sessions live in `sessions::Sessions<S>`.

## Adding a SQL engine

How DuckDB, SQL Server and ClickHouse were added:

1. `src-tauri/src/driver/<engine>.rs` implementing `Driver`: `batch`, `run` (every result set, cells as text), `execute_with`/`fetch_with` (bound parameters), `stream` (stops at the row limit), `ping`, `stopper` (how a query timeout cancels on the server), `lost_by` (which errors mean the connection dropped), `read_only_bounds`, and optionally `use_database`, `max_params`, `param`.
2. A `Dialect` variant in `sql/db.rs` (with `ident`, `table_ident`, `literal`, `param`), an `Engine` variant, and an arm in `Conn::open`.
3. Build: the compiler lists every `match` on `Dialect` that needs the engine's SQL (catalog, browse paging and `like_pattern`, structure, DDL, objects, diagram, processes, users, export, import…). Fill each in or return a clear "not supported" error.
4. `safety/readonly.rs`: the sqlparser dialect, and the engine's side-effect functions.
5. UI: the engine list (`ENGINES` and `FORM_SHAPES` in `src/connections/engines.ts`), the form's fields and defaults (every field optional, defaults as placeholders), URL schemes in `src/connections/connections.ts` and `src-tauri/Info.plist`, editor highlighting in `src/editor/editor.ts`, and the feature switches (backup tools, user management, Explain).
6. Discovery: a probe in `connect/discover.rs` if the server can be found locally.
7. A service in `scripts/test-env.yml` and ignored live tests that say what they need. Then say in the pull request which server version it was tried against and what wasn't.

Postgres-compatible servers need little of that: they're a `flavor` on a Postgres connection (CockroachDB, Greenplum). The flavor gives the picker entry, the icon, the default port and the capability checks. What the server is comes from its `version()`, so a server behaves the same when it was saved as PostgreSQL. A server whose catalog differs too much gets a `Dialect` of its own on the Postgres driver (Redshift).

## Shared rules

- Cells are text end to end. Typed values that would lose precision as JavaScript numbers never reach the UI as numbers.
- Every connect has `CONNECT_TIMEOUT`; every query honours the query timeout through `Stopper`.
- Blocking client libraries run through `driver::blocking` (SQLite, DuckDB) or `spawn_blocking` with a channel (Oracle).
- TLS: map the connection's `Tls` modes faithfully (`connect/tls.rs`). When a library can't do a mode exactly (tiberius can't skip the name check for Verify CA; rustls can't skip it for MongoDB's), say so in the pull request and the docs.
- If the server can't enforce read-only, safe mode rests on the parse. Write that down in the docs.

## Engine-specific choices worth knowing

- **Amazon Redshift** comes from Postgres 8.0. It has no row identity, indexes, triggers, checks, sequences or enums, so a
  table without a primary key can't be edited, and the structure editor refuses those changes. Its keys aren't enforced:
  a save that touches more than one row is rolled back. Only a `varchar` column's length can change. DDL comes from
  `SHOW TABLE` and `SHOW VIEW`. A regular user sees only their own sessions and materialized views; other materialized
  views are listed as views. Row counts and sizes need access to `svv_table_info`. Backup, restore and user management
  are off. The queries follow the AWS documentation and were run on a Postgres stand-in, not on a cluster.
- **Greenplum** 7 (from Postgres 12). A `ctid` is unique only within a segment, so rows are found by primary key only.
  The DDL view adds `DISTRIBUTED BY`. Backup and restore are off, because `pg_dump` leaves the distribution out.
  Version 6 comes from Postgres 9.4, whose catalog is too old for the sidebar's queries. Not run on a real server.
- **ClickHouse** over HTTP, not the native protocol; one `session_id` per connection so `SET` and temporary tables persist. The grid is read-only (no row identity).
- **DuckDB:** a table without a primary key can't be edited, because DuckDB's rowid moves.
- **DuckDB file access** (`enable_external_access`) is off unless the connection's File access option is on. Without
  it, SQL that the parse calls read-only could read any file (`read_text('~/.ssh/id_ed25519')`, `FROM 'x.csv'`), and
  safe mode, MCP read-only tokens and plugins can't stop that. DuckDB can't turn it back on for an open database.
- **Oracle:** the `oracle` crate with Instant Client after `oracle-rs` failed. No autocommit on the wire: each statement commits unless the app opened a transaction. Schemas with their own objects act as "databases". PL/SQL blocks end at a `/` line.
- **BigQuery:** REST jobs, datasets as databases. Bound values are STRING parameters, cast in the SQL to their column's type (`bigquery::from_text`); a table's columns, keys and descriptions come from `tables.get`, since the emulator's INFORMATION_SCHEMA lacks most views. Transactions are queued and sent as one script.
- **Snowflake:** REST statements, polled by handle; schemas in the sidebar as on Postgres. The structure view reads `SHOW` and `DESCRIBE` (`sql/snowflake.rs`), which need no running warehouse, so browsing a structure costs no credits. `SHOW` stops at 10,000 rows. Inserts are `INSERT … SELECT`, because `VALUES` takes no function and semi-structured types need one (`from_text`). Sign-in is a programmatic access token, an OAuth token or a private key without a passphrase. No indexes, checks, triggers, backup, users or processes.
- **Amazon Athena:** signed JSON requests, polled by query ID. Athena bills a query by the data it reads, so the sidebar, structure view, diagram and completion use the free metadata calls (`sql/athena.rs`), and the grid counts rows only when you press Count. Queries are Trino SQL (double quotes); DDL is Hive SQL (backticks), so `athena::alter_sql` writes it apart from the other engines. Filter values are cast to the column's type (`from_text`). Sign-in is an access key, or an AWS profile: keys kept in `~/.aws` are read directly, and roles and SSO go through the AWS CLI. The grid is read-only. A new table and a file import need S3, so they are written in a SQL tab. Only the `AwsDataCatalog` catalog. No backup, users or processes.
- **SQL Server:** comments are `MS_Description` extended properties; a default is a named constraint, dropped by looking its name up before it changes or its column goes; triggers are AFTER triggers (`inserted`, `deleted`); routines save as `CREATE OR ALTER`.
- **Cassandra** rows go through `SELECT JSON` and `fromJson()`, so nothing decodes CQL types.
- **MongoDB** shell scripts run in QuickJS that only records operations; a script can't use one operation's result in the next.
- **MongoDB import** (`nosql/mongo/import.rs`) reads a JSON array, one document per line, or CSV. JSON is Extended JSON. A CSV field becomes a number or a boolean only when the text is exactly how that value is written (`007` stays text), an `_id` of 24 hex digits becomes an ObjectId, and an empty field is left out. Dates stay text. Duplicates are by `_id`, and there is no transaction: documents written before an error stay.
- **D1** transactions are queued and sent as one batch.
