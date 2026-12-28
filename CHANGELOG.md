# Changelog

What changed in each version of TableMinus. The app shows a version's section when it offers the update, and
`scripts/latest-json.mjs` copies it into the release's `latest.json`: before a release, rename Unreleased to the
version in `src-tauri/tauri.conf.json`.

## Unreleased

- New: Navigate › Jump to Column, Row or Value… (⌘L, or ⌃G on a Mac) goes to a column, a row number or a value in
  the loaded rows, on tables and SQL results. A hidden column is shown again, and a row on another page of a table
  loads that page.
- New: a connection can get its password from a shell command, for short-lived tokens such as those of
  `aws rds generate-db-auth-token`. Choose "From a command" beside the password. The command runs again for each new
  sign-in: a connect, a reconnect, a backup, an import or an export. Its output is never saved.
- New: AWS IAM sign-in for PostgreSQL, MySQL and MariaDB on RDS and Aurora, and for Amazon Redshift. Choose "AWS IAM"
  beside the password, then enter an AWS profile or an access key. The app makes a new 15-minute password for each
  sign-in. The host must be the server's AWS endpoint, and SSL is always on.
- New: scheduled tasks. Click Schedule… in Backup, Restore or Sync Database to run it every hour, day, week or month.
  A task can keep only its newest files, run a shell script before and after, and catch up on a missed run. Tools ›
  Scheduled Tasks… lists them, with Run now, pause, edit and delete. Tasks run while the app is open and unlocked; it
  can open at login. A task that overwrites a database asks once, when you save it.
- New: Tools › Sync Database… copies chosen tables, or a whole database, from one PostgreSQL, MySQL or MariaDB server to
  another. A review shows which tables are created, replaced or deleted before anything runs, and the target can be
  backed up first. On PostgreSQL a sync that fails or is cancelled leaves the target as it was. It needs the server's
  client tools (`pg_dump` and `psql`, or `mysqldump` and `mysql`).
- New: Amazon Athena connections. Sign in with an access key or an AWS profile, and choose the workgroup and the S3
  place for results. The sidebar, structure and diagram run no queries, so they cost nothing; the grid counts rows only
  when you press Count, because Athena bills by the data a query reads. Rows are read-only in the grid.
- New: Snowflake connections. Sign in with a programmatic access token, an OAuth token, or a private key pasted into the
  form; Snowflake's API for apps takes no password, SSO or Okta sign-in. The sidebar, grid editing, structure, diagram,
  import and export work. Tables without a primary key are read-only, and backup, users and processes are off. It was
  not tried on a real account yet.
- New: Amazon Redshift and Greenplum connections, with their own entries in the engine list. Redshift links
  (`redshift://`) open the form. On Redshift, tables without a primary key are read-only, and backup, restore and user
  management are off. On Greenplum, backup and restore are off. Neither was tried on a real server yet.
- New: export tables and query results to Excel (`.xlsx`). Numbers are numbers in the sheet, except where Excel would
  change them: values with leading zeros or more than 15 digits, and text columns, stay text. Dates are text too.
- New: a `.sql` import can go on after errors. Check "Ignore errors and continue"; the job lists the first 10 errors at
  the end. It still stops when the connection is lost, or at a failed `USE` or `COPY … FROM stdin`, because the
  statements after those could then do harm.
- Changed: startup scripts find tools installed with Homebrew (`/opt/homebrew/bin`, `/usr/local/bin`) when the app
  starts from the Dock.
- Fixed: a `.sql` import and Run All cut the body of a trigger, procedure or function at its semicolons. On SQL Server
  the first part could become the whole procedure, and the rest of its body ran at once. Bodies now stay whole, on every
  engine. MySQL's `DELIMITER` works, and so do SQL Server's `GO` and Oracle's `/` in imports. On SQL Server a procedure
  lasts until the next `GO` or the end of the file, as in SSMS.
- Fixed: importing a `.sql` file from mysqldump left out its `/*!… */` statements without a message, triggers included.
- Fixed: on libSQL and Turso, a trigger with a `CASE … END;` in its body was cut there.
- Fixed: the matched letters in Open Anything were spaced apart.

## 2.0.0

- Security: DuckDB connections no longer let SQL read or write files and URLs other than the database. Before, a
  query that only reads, from an AI agent or a plugin too, could read any file on your Mac, such as your SSH keys.
- Changed: to use `read_csv`, `read_parquet`, `COPY`, `ATTACH` or extensions on a DuckDB connection, turn on "Let SQL
  read and write other files" in the connection's More options. Then reconnect.
- Security: ClickHouse connections on an HTTPS port (8443 or 443) with the default TLS setting now check the
  server's certificate and host name. Before, a machine between you and the server could read the password.
- Security: importing connections now shows each connection's startup SQL too, beside its startup shell command,
  and asks whether to keep or drop them. Startup SQL runs outside safe mode on each connect, so a shared file could
  write to the database, or on DuckDB to a file on your Mac.
- Security: an AI agent's query through the MCP server that looks like a read but calls a function that writes
  (`SELECT purge_audit()`) now waits for your Allow, as a write does. Before, a read-write token ran it unasked.
- Security: the files TableMinus keeps (connections, query history, saved queries, chats, settings) are readable only
  by you, from their next save. Query history saves password literals masked, as the console log shows them.
- Security: a local AI agent (Claude Code, Codex, Gemini CLI) now starts in the app's cache folder. Before, it
  started next to the file that holds the MCP bridge's read-write token.
- Security: restoring a SQL file can no longer run shell commands. psql restores refuse a file with a psql command
  that pg_dump doesn't write, such as `\!`, and MySQL and MariaDB restores turn off the client's own commands.
- Security: the MCP bridge's token file is removed when the MCP server stops or TableMinus quits, and each start
  makes a new token. Before, the bridge could send the token to another program that took the port while the app
  was closed.
- Security: a raw SQL filter on a table now goes through safe mode, as a query in the editor does, because it can call
  a function that writes. On SQL Server, a raw filter must be one condition: before, it could add statements of its
  own, such as a DELETE.
- Security: the first connect to an SSH server now shows its key fingerprint and asks whether to trust it, as `ssh`
  does. Before, the key was trusted without a word, so a machine in the middle on that first connect got the SSH
  password and stayed trusted in ~/.ssh/known_hosts.
- Security: updated serde_json, which could run out of stack on deeply nested JSON from a file or an AI agent,
  and curve25519-dalek, which the SSH library uses.
- New: an UPDATE or DELETE without a WHERE asks first, at every safe mode level, Silent included. The question names
  the table whose rows would all change. AI agents' queries through the MCP server wait for your Allow too. Settings
  › Security turns it off.
- New: back up and restore MongoDB databases with Tools › Backup… and Restore…, also from the Tools button. They use
  mongodump and mongorestore from the MongoDB Database Tools, which you install. A backup is one archive file,
  gzipped when asked, and a restore can go into another database.
- New: File › Export… (⇧⌘E) and Import…, also in the Tools button. Export lists every table of the database to
  tick, with All tables at the top. Import takes a CSV, JSON or SQL file.
- New: export MongoDB collections to JSON (an array of Extended JSON documents, as mongoimport reads) or CSV (a
  column for each top-level field), from File › Export…, the Tools button or a collection's right-click menu.
- New: import a JSON or CSV file into a MongoDB collection, from File › Import…, the Tools button or a collection's
  right-click menu. JSON can be an array or one document per line, as mongoexport writes, in Extended JSON. You can
  rename or skip each field, and choose to stop at, skip or replace a document whose _id is already there.
- New: Tools › Process List for MongoDB shows the server's running operations (currentOp), and Stop ends one
  (killOp).
- Fixed: on Redis, MongoDB, DynamoDB, Elasticsearch and Cassandra, Tools › Show Diagram, Metrics Board and Run Custom
  Script were on but could not work, because they run SQL. They now show only for SQL connections.

## 1.2.0

- Security: updated the bundled SQLite (SQLCipher 4.20, SQLite 3.54.1), the MCP server library and the SSH library
  to versions that fix five published advisories (RUSTSEC-2026-0457, -0459, -0461, -0462 and -0495).
- New: a new logo and app icon, a blue mockingbird. In the Dock it sits on a dark plate with a light edge.
- New: notices about an action (saved, copied, could not export) show as a toast at the bottom right, also above
  an open window. Copies and settings that failed without a word now say why.
- New: menus show a tick beside the chosen item and open submenus to the side. The arrow keys move through a menu.
- Changed: text, secondary text and field outlines have more contrast. All text meets WCAG AA (4.5:1).
- Changed: the launcher's left panel and its mark follow the light or dark theme.
- Changed: every window has one title style, with Cancel and the main action at the right of its footer. A confirm
  window shows its question as its title, and its button is orange only when the step loses data.
- Changed: each question that asks for one value (a name, a password) uses the same small window.
- Changed: Settings keeps one height on every tab.
- Changed: the SQL run bar stays on one line. In a narrow window, Format, Explain and Export move into a More menu.
- Changed: every bar in the window has the same height.
- Changed: scroll bars are thin and show only while the pointer is over the part that scrolls. The setting "Hide
  scroll bars until the pointer is over the grid" is gone, because every scroll bar now works that way.
- Changed: windows and Metrics boards open below the title bar, clear of the window buttons.
- Changed: the sidebar shows a drawn glyph for each kind of object, and MongoDB collections have one too. The
  MongoDB and Redis sidebars match the SQL sidebar.
- Changed: text sizes and rounded corners come from one small set, so screens match. Some labels and
  corners are slightly larger or smaller.
- Changed: the row under the workspace tabs is gone. The database to switch and the file and row-detail
  buttons are now in the top bar, next to the connection pill. The data starts 40px higher.
- Changed: a table has a header with its name, row and column counts, Data and Structure, + Row,
  Filters, Columns and Export. The footer keeps only messages, unsaved edits and the pages.
- Fixed: opening a MongoDB database said "29 tables". It now names only the database.
- Fixed: the Structure view showed page buttons that did nothing.
- Fixed: the Jobs button opened a window named Notifications.

## 1.1.0

- New: Settings has a search box. Type a word to see the matching settings from every tab at once.
- New: Settings › General › Recent folders turns the Recent folder on or off in the Items pane and in the
  launcher. The right-click menu of the Items pane changes the same setting.
- Fixed: the tab close buttons, the table chevrons and the filter row buttons were slightly off centre. They are now
  drawn icons. The filter row's Apply-only button is larger.
- Changed: Settings › Shortcuts shows each key on its own keycap, and the tooltip names the keys in words.

## 1.0.2

- Security: updated the TLS certificate checks, the bundled root certificates, tokio and two cryptography crates to
  versions that fix six published advisories (RUSTSEC-2026-0381, -0382, -0383, -0385, -0386 and -0387).
- Fixed: the start screen said "Version 0.1.0" in every release. It now shows the installed version.

## 1.0.1

- Fixed: the structure editor refused to rename or move a MySQL column with an expression default such as
  `DEFAULT CURRENT_TIMESTAMP`, because it took the column for a generated one.

## 1.0.0

- New engines: Oracle (through Oracle Instant Client, which you install: tables, views, functions and procedures,
  structure editing, PL/SQL scripts, Explain), Google BigQuery (a service account's key; datasets, tables with
  edits, structure editing, scripts), MongoDB (collections, a document grid with edits, and a shell in mongosh syntax), Amazon DynamoDB
  (tables, items with edits, and PartiQL), Elasticsearch (indices, documents with edits, SQL and Dev Tools-style
  requests), Cassandra (keyspaces, rows as JSON with edits, and CQL), libSQL / Turso, and Cloudflare D1.
- In-app updates: TableMinus checks for a new version at startup (Settings › General can turn that off, or take
  beta versions too), shows what changed, and installs it on request. Help › Check for Updates… and Release Notes.
- Find Local Databases also finds Postgres sockets, MongoDB, and database servers on ports other than the usual.
  Postgres connections can use a Unix socket.
- SQL Server: named instances (`host\INSTANCE`); functions, procedures and sequences in the sidebar, with editors;
  column defaults, comments and triggers in the structure editor.
- Fixed: the filter and sort fields of MongoDB, DynamoDB, Elasticsearch and Cassandra tables, and the "Install from Git"
  fields for plugins and themes, took no typing; spaces typed in the structure editor were lost; Oracle connections
  could hang until macOS's local network permission was given; a picked row in a metrics table was unreadable.
- ClickHouse: `SET` and temporary tables last from one statement to the next; user-defined functions show in the
  sidebar, and open, save and drop there.
- Metrics boards: a data table's selected row feeds other widgets' queries (`order.id`), and a button can refresh
  just the widgets it names.
- ⌘T can open an empty tab that the next table or query fills (Settings › General).
- The AI assistant's HTTP proxy can take a user name and password.

## 0.1.0

The first version: PostgreSQL, MySQL, MariaDB, SQLite, Redis, CockroachDB, DuckDB, SQL Server and ClickHouse;
SSH tunnels and TLS; a data grid with filters, inline editing and row detail; the SQL editor with autocomplete,
formatting and parameters; structure editing and table operations; import, export, backup and restore; the ER
diagram, metrics boards, user management and the process list; safe mode levels and a passcode lock; an MCP server
and an AI assistant; plugins, custom scripts and themes.
