# Integrations

Everything outside the app that TableMinus talks to. This page covers how each connection works, its limits and how to test it locally. No credentials appear here. Test-server credentials are printed by `scripts/test-env.sh up` and live only in `scripts/test-env.yml`.

## Database engines

All connections can go through an SSH tunnel (`connect/ssh.rs`, russh). The host key is checked against `known_hosts`: a changed key is refused, and a new one is refused with its fingerprint (`ssh_new_host`) until the user trusts it; `invoke` in `src/ipc.ts` then asks, records it with `ssh_trust_host` and sends the command again, and TLS follows the libpq modes everywhere: Prefer and Require encrypt without checking the certificate, Verify CA checks the chain, Verify full the chain and the host name. A connect gives up after `CONNECT_TIMEOUT` (20 s).

| Engine | Client | Protocol and auth | Read-only enforced by the server? | Local test server |
| --- | --- | --- | --- | --- |
| PostgreSQL | tokio-postgres | Wire protocol, password or SCRAM, Unix socket, direct TLS | Yes (read-only transaction) | DBngin on 5432; compose Postgres 16 behind sshd |
| CockroachDB | Postgres driver, `flavor: cockroach` | As Postgres | Yes | compose, 26257 |
| Amazon Redshift | Postgres driver, `flavor: redshift`, `Dialect::Red` | As Postgres; user and password, or AWS IAM | Yes (read-only transaction) | none; a stand-in database on a local Postgres |
| Greenplum 7 | Postgres driver, `flavor: greenplum` | As Postgres | Yes | none; a stand-in database on a local Postgres |
| MySQL, MariaDB | mysql_async | Wire protocol; socket; SNI; cleartext plugin opt-in | Yes | DBngin on 3306; compose MySQL 8.0 behind sshd |
| SQLite, SQLCipher | rusqlite | A file; passphrase or raw key in the keychain | Yes (`query_only`) | none needed |
| DuckDB | duckdb (bundled) | A file or `:memory:` | Yes (read-only transaction) | none needed |
| SQL Server | tiberius | TDS, SQL login only; a named instance's port from SQL Browser (UDP 1434) | **No**: rests on the SQL parse | compose 2022 (amd64, emulated on Apple silicon) |
| ClickHouse | own HTTP client | HTTP(S) 8123/8443, one `session_id` per connection | Yes (`readonly=1` per request) | compose 24.8 |
| libSQL / Turso | own HTTP client | Hrana 3 over HTTP, bearer token | **No** (`sqld` refuses `query_only`) | compose `sqld` on 8080 |
| Cloudflare D1 | own HTTP client | Cloudflare API with an API token, account and database IDs | **No** | none: tested against a fake server only |
| Oracle | oracle (ODPI-C) | Easy Connect Plus; `tcps` with system certificates or a wallet | Yes (`SET TRANSACTION READ ONLY`) | compose Oracle 23 Free; Instant Client needed on the host |
| BigQuery | own HTTP client + `ring` | REST (`jobs.query`, `getQueryResults`); a service account's JSON key signs an OAuth token request; the emulator takes none | **No**: rests on the SQL parse | compose BigQuery emulator on 9050 (no key) |
| Snowflake | own HTTP client + `ring` | REST (`/api/v2/statements`); an access token, or a key pair that signs a JWT | **No**: rests on the SQL parse | none; a stand-in HTTP server in the unit tests |
| Amazon Athena | own HTTP client + `nosql/dynamo/sigv4.rs` | JSON API, signed with Signature Version 4; an access key or an AWS profile | **No**: rests on the SQL parse | none; a stand-in HTTP server in the unit tests |
| Redis | own RESP2 client | TCP or TLS, AUTH with an ACL user | Command list (`redis::is_read_only`) | local Redis on 6379 |
| MongoDB | mongodb | `mongodb://` and `+srv`, TLS with CA and client PEM | Operation kinds from the shell recording | compose 8.0 on 27018 |
| DynamoDB | own HTTP client + SigV4 | Access key and secret, region; DynamoDB Local over plain HTTP | Statement class (only SELECT reads) | compose DynamoDB Local on 8001 |
| Elasticsearch, OpenSearch | own HTTP client | Basic auth or API key; TLS | Request class (SQL, GET, HEAD, search endpoints read) | compose 8.15 on 9200, security off |
| Cassandra, ScyllaDB | scylla | CQL native protocol, password, TLS through rustls | Statement class (SELECT, DESCRIBE, LIST read) | compose Cassandra 5 on 9042 |

Notable failure modes:

- **Postgres over SSH** once failed with "invalid number of ports"; found through the Docker sshd and fixed.
- **MySQL over a Unix socket** with a TLS setting failed with "Packets out of sync"; a socket connection now ignores TLS.
- **MySQL `LOAD DATA LOCAL INFILE`:** the server picks the file, so the client sends only the file the statement itself names, once.
- **ClickHouse** holds a session's lock until the server notices a hang-up, so the next request may wait a few seconds after a cancelled one.
- **Oracle** needs Instant Client 19 or later on the user's machine; without it the connection explains where to get it. Bundling it with the app is open.
- **BigQuery** compares a column only with a value of its own type, and the app binds every value as text, so the SQL casts each to its column's type. A transaction exists only inside a script, so it's queued and sent at commit, as D1's is. Sign-in to Google is unit-tested only (the emulator needs no key).
- **Snowflake**'s API gives each request its own session. The driver keeps the current database, schema, warehouse and role, and sends them with every statement. Statements that need a shared session (`USE`, `SET`, temporary tables) go out with the rest of their run as one request, and so does a transaction at commit. Keys aren't enforced, so a grid save first counts the rows each key matches. The API takes no password, MFA, SSO or Okta sign-in. No real account was tried.
- **Amazon Athena** keeps no session: the driver sends the current database, workgroup and S3 result location with every statement. Results go to S3, so the workgroup or the connection needs a result location. For a profile without keys of its own, the app runs `aws configure export-credentials`, which needs AWS CLI 2.13 or later, and keeps the keys until shortly before they end. No real account was tried.
- **AWS IAM sign-in** (`connect/aws.rs`) works for RDS and Aurora (PostgreSQL, MySQL, MariaDB) and Redshift. The app makes the RDS token itself: a signed address, for which it sends no request. For Redshift it calls `GetClusterCredentials`, or `GetCredentials` for a serverless workgroup, where the user is always the caller's IAM identity. The service and region come from the host name, so the host must be the AWS endpoint; to go another way, use an SSH tunnel. The token lasts 15 minutes, so a tool that signs in again later in a long sync can fail. The signing matches the value in the AWS SDK's own test. No real account was tried.
- **D1** refuses `BEGIN`, so the driver queues a transaction's statements and sends them as one batch at commit.
- **Cassandra in Docker or through a tunnel:** every node address is replaced by the one dialled (address translation), or the driver would try the containers' internal addresses.

## External tools

| Tool | Used for | How |
| --- | --- | --- |
| `pg_dump`, `pg_restore`, `psql` | Postgres backup, restore and sync | Found on `PATH`, Homebrew, Postgres.app, DBngin; the oldest version not older than the server wins. The password goes in `PGPASSWORD`, never in arguments. Before psql restores a plain script, the app scans it and refuses any psql meta-command but `\connect`, `\restrict` and `\unrestrict` (outside quotes, comments and COPY data), because some reach the shell (`\!`, `\o |cmd`) |
| `mysqldump`, `mysql` | MySQL/MariaDB backup, restore and sync | Same search; `MYSQL_PWD`; TLS and tunnels mirrored as flags. mysqldump has no connect-timeout flag (Cancel covers it). The mysql client restores with `--binary-mode`, which turns off its own commands (`system`, `\!`, `source`) but DELIMITER |
| `mongodump`, `mongorestore` | MongoDB backup and restore (one `--archive`) | Same search; the newest version wins, since the database tools (100.x) work with every supported server. The password goes in a `--config` file (mode 0600, removed after the job), never in arguments; TLS and tunnels go in the `--uri` |
| `git` | Themes and plugins from a Git repository | Shallow clone, HTTPS only, no prompts, no LFS, two-minute limit |
| `docker ps`, `lsof` | Find Local Databases | Published ports and listening database processes |
| `/bin/sh -c` | A connection's startup script and password command | The user's own code; nothing interpolated into it. 20 seconds at most, with Homebrew's folders added to `PATH`. A password command's output is the password: never logged, saved or put in an error |
| Local AI agents (`claude`, `codex`, `gemini`, any command) | The assistant over ACP | Started without a shell; killed with their chat or at quit |

## AI providers

`src-tauri/src/assistant/ai.rs`. Off until the user turns it on under a consent notice (Settings › AI).

- **Anthropic** Messages API, and any **OpenAI-compatible** chat completions endpoint (OpenAI, Ollama, LM Studio…) with a custom base URL. HTTPS only, except to this computer.
- API keys and the proxy password are in the keychain (`dev.ritesh.tableminus.ai`).
- An optional HTTP proxy (CONNECT tunnel) with Basic credentials.
- The model sees the schema (tables, columns, types, foreign keys) and has one tool, `run_query`, which runs only on the user's approval, only when read-only, at most 50 rows.
- Not done: GitHub Copilot.

## MCP clients

`src-tauri/src/mcp/`. A loopback HTTP server for agents, plus the `tableminus-mcp` stdio bridge. Settings › MCP can add the bridge to Claude Desktop, Cursor and Windsurf config files, keeping the file's other entries and copying the original aside first. Details: [features/mcp-and-ai.md](features/mcp-and-ai.md).

## Updates

`src-tauri/src/app/updater.rs`, `src/shell/updates.ts`. Tauri's updater reads `latest.json` from `https://github.com/writeshh/TableMinus/releases/latest/download/latest.json`, or from the release tagged `beta`. Updates are signed with the minisign key whose public half is in `tauri.conf.json`. The check runs quietly at startup unless Settings › General turns it off. The owner tried it against release 1.0.2 on two Macs (2026-10-29): the prompt came up by itself at startup and the update installed quickly.

## OS services

- **Keychain:** macOS Keychain or the Linux Secret Service (`keyring`), with an encrypted vault file as the Linux fallback ([DATA-MODEL.md](DATA-MODEL.md)).
- **Touch ID:** `robius-authentication`, macOS only: safe mode, the passcode, batch grants.
- **File associations and URL schemes:** `.sqlite`/`.db`/`.duckdb`/`.sql` files (rank Alternate) and `postgresql://`, `mysql://`, `cockroachdb://`, `redshift://`, `redis://`, `mongodb://`… links (`Info.plist`) open the matching form or the SQL viewer. Not tried in a bundled app; macOS only (Linux would need the deep-link plugin).
