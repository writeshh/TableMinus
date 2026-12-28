//! Sync Database: copies chosen tables, or a whole database, from one server to another with the client tools. The
//! source is dumped to a private temporary file first, so a dump that fails never touches the target.

use super::{
    BackupRequest, Contents, Feed, Format, Progress, Report, Stop, Tools, backup_with_tool, check_psql_script,
    dump_command, open_dump, parse_version, restore_command, run_tool, sign_in_tools, start, tools_for, version_key,
};
use crate::Live;
use crate::error::{Error, Result};
use crate::safety::Consent;
use crate::sql::catalog::ItemKind;
use crate::sql::db::{Conn, Dialect, Engine};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use tauri::AppHandle;

/// Makes room for a whole Postgres database: drops everything a user made in it. `public` itself stays, with its
/// owner and grants, and so do extensions, whose own objects can't be dropped one by one.
const PG_WIPE: &str = r"do $wipe$
declare r record;
begin
  for r in select n.nspname from pg_namespace n
    where n.nspname !~ '^pg_' and n.nspname not in ('information_schema', 'public')
      and not exists (select 1 from pg_depend d where d.classid = 'pg_namespace'::regclass and d.objid = n.oid and d.deptype = 'e')
  loop execute format('drop schema if exists %I cascade', r.nspname); end loop;
  for r in select case c.relkind when 'v' then 'view' when 'm' then 'materialized view' when 'f' then 'foreign table'
      when 'S' then 'sequence' else 'table' end as kind, c.relname
    from pg_class c where c.relnamespace = 'public'::regnamespace and c.relkind in ('r', 'p', 'v', 'm', 'f', 'S')
      and not exists (select 1 from pg_depend d where d.classid = 'pg_class'::regclass and d.objid = c.oid and d.deptype = 'e')
    order by c.relkind = 'S' -- after the tables, which take the sequences they own along
  loop execute format('drop %s if exists public.%I cascade', r.kind, r.relname); end loop;
  for r in select p.oid::regprocedure::text as name from pg_proc p where p.pronamespace = 'public'::regnamespace
      and not exists (select 1 from pg_depend d where d.classid = 'pg_proc'::regclass and d.objid = p.oid and d.deptype in ('e', 'i'))
  loop execute 'drop routine if exists ' || r.name || ' cascade'; end loop;
  for r in select t.typname from pg_type t where t.typnamespace = 'public'::regnamespace
      and (t.typtype in ('e', 'd', 'r') or t.typtype = 'c' and exists
        (select 1 from pg_class c where c.oid = t.typrelid and c.relkind = 'c'))
      and not exists (select 1 from pg_depend d where d.classid = 'pg_type'::regclass and d.objid = t.oid and d.deptype = 'e')
  loop execute format('drop type if exists public.%I cascade', r.typname); end loop;
  perform lo_unlink(oid) from pg_largeobject_metadata;
end $wipe$;
";

/// One database of a saved connection.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Side {
    pub connection: String,
    pub database: String,
    /// The tools' folder; None picks the installed version matching the server.
    pub tools: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncRequest {
    pub source: Side,
    pub target: Side,
    /// Create the target database first.
    pub create: bool,
    /// The tables to copy; None copies the whole database and drops what only the target has.
    pub tables: Option<Vec<String>>,
    /// The target's tables that the user saw would be replaced or deleted. Any other loss stops the sync. None for a
    /// scheduled one, which was agreed to whatever the target holds by then.
    pub losses: Option<BTreeSet<String>>,
    /// Where to back up the target first.
    pub backup: Option<PathBuf>,
}

/// A table, or something else that holds a table's name, in one of the databases.
#[derive(Debug, Clone, Default)]
struct Entry {
    name: String,
    table: bool,
    /// The partitioned table this is a partition of, at any depth; its own name for any other table.
    root: String,
    /// The server's estimate.
    rows: Option<u64>,
}

/// A source table, and what the target has under its name.
#[derive(Debug, Serialize, PartialEq)]
struct Planned {
    name: String,
    rows: Option<u64>,
    /// The target has it (or one of its partitions), so copying it replaces that.
    exists: bool,
    target_rows: Option<u64>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Plan {
    tables: Vec<Planned>,
    /// Tables that only the target has, which copying the whole database deletes.
    only_in_target: Vec<String>,
}

/// `fold`: names that differ only in case can be one table on the target (MySQL's `lower_case_table_names`).
fn plan(source: &[Entry], target: &[Entry], fold: bool) -> Plan {
    let key = |name: &str| if fold { name.to_lowercase() } else { name.to_string() };
    let there: HashMap<String, &Entry> = target.iter().map(|e| (key(&e.name), e)).collect();
    let here: BTreeSet<String> = source.iter().map(|e| key(&e.name)).collect();
    let mut taken: BTreeSet<&str> = BTreeSet::new();
    taken.extend(source.iter().filter(|e| there.contains_key(&key(&e.name))).map(|e| e.root.as_str()));
    Plan {
        tables: source
            .iter()
            .filter(|e| e.table && e.root == e.name)
            .map(|e| Planned {
                name: e.name.clone(),
                rows: e.rows,
                exists: taken.contains(e.name.as_str()),
                target_rows: there.get(&key(&e.name)).and_then(|t| t.rows),
            })
            .collect(),
        only_in_target: target
            .iter()
            .filter(|e| e.table && e.root == e.name && !here.contains(&key(&e.name)))
            .map(|e| e.name.clone())
            .collect(),
    }
}

impl Plan {
    /// What the target loses by copying `tables`, or everything.
    fn losses(&self, tables: Option<&[String]>) -> BTreeSet<String> {
        let replaced = self.tables.iter().filter(|t| t.exists && tables.is_none_or(|c| c.contains(&t.name)));
        let deleted = self.only_in_target.iter().filter(|_| tables.is_none());
        replaced.map(|t| &t.name).chain(deleted).cloned().collect()
    }
}

/// Every table and view of the current database, with estimated row counts.
async fn list(conn: &mut Conn) -> Result<Vec<Entry>> {
    let sql = if conn.dialect() == Dialect::My {
        "select table_name, case when table_type in ('VIEW', 'SYSTEM VIEW', 'SEQUENCE') then 'other' else 'table' end, \
           table_name, table_rows from information_schema.tables where table_schema = database() order by 1"
    } else {
        "with recursive part(oid, root) as (\
           select c.oid, c.oid from pg_class c where c.relkind in ('r', 'p', 'v', 'm', 'f') and not c.relispartition \
           union all select c.oid, p.root from part p join pg_inherits i on i.inhparent = p.oid \
             join pg_class c on c.oid = i.inhrelid and c.relispartition) \
         select n.nspname || '.' || c.relname, case when c.relkind in ('r', 'p') then 'table' else 'other' end, \
           rn.nspname || '.' || r.relname, nullif(greatest(c.reltuples, -1), -1)::bigint \
         from part join pg_class c on c.oid = part.oid join pg_namespace n on n.oid = c.relnamespace \
           join pg_class r on r.oid = part.root join pg_namespace rn on rn.oid = r.relnamespace \
         where n.nspname !~ '^pg_' and n.nspname <> 'information_schema' and not exists (select 1 from pg_depend d \
           where d.classid = 'pg_class'::regclass and d.objid = c.oid and d.deptype = 'e') order by 1"
    };
    let text = |row: &mut Vec<Option<String>>, i: usize| row[i].take().unwrap_or_default();
    Ok(conn
        .query(sql)
        .await?
        .rows
        .into_iter()
        .map(|mut row| Entry {
            name: text(&mut row, 0),
            table: text(&mut row, 1) == "table",
            root: text(&mut row, 2),
            rows: row[3].take().and_then(|n| n.parse().ok()),
        })
        .collect())
}

/// Opens one side, in its database unless `database` is false (it doesn't exist yet).
async fn open_side(app: &AppHandle, side: &Side, database: bool) -> Result<Live> {
    if side.database.trim().is_empty() {
        return Err(Error::Invalid("choose both databases"));
    }
    let open = tauri::Manager::state::<crate::Open>(app);
    let mut live = crate::open_saved(&open, &crate::dir(app)?, &side.connection).await?;
    server_name(&mut live).await?;
    if database {
        crate::switch_database(&mut live, &side.database).await?;
    }
    Ok(live)
}

/// The server's name, for one the client tools work with. `CockroachDB`, Redshift and Greenplum only speak Postgres's
/// protocol, and name themselves.
async fn server_name(live: &mut Live) -> Result<&'static str> {
    let version = live.conn.server_version().await?;
    ["PostgreSQL", "MySQL", "MariaDB"]
        .into_iter()
        .find(|name| version.starts_with(name))
        .ok_or(Error::Invalid("only PostgreSQL, MySQL and MariaDB databases can be synced"))
}

/// Both servers have to be the same kind: the dump holds the source's own SQL.
async fn compatible(source: &mut Live, target: &mut Live) -> Result<()> {
    if server_name(source).await? != server_name(target).await? {
        return Err(Error::Invalid(
            "the two servers have to be the same kind: PostgreSQL, MySQL or MariaDB on both sides",
        ));
    }
    Ok(())
}

/// Whether both connections reach the same server, as far as their settings tell.
fn same_server(a: &Live, b: &Live) -> bool {
    let address = |l: &Live| {
        let u = url::Url::parse(&l.saved.url).ok();
        let host =
            u.as_ref().and_then(|u| u.host_str()).map(|h| if h == "localhost" { "127.0.0.1" } else { h }.to_string());
        let default = if l.saved.kind == Engine::Postgres { 5432 } else { 3306 };
        let port = u.as_ref().and_then(url::Url::port).unwrap_or(default);
        let ssh = l.saved.ssh.as_ref().map(|s| (s.host.clone(), s.port));
        (host, port, ssh, l.saved.options.socket.clone())
    };
    address(a) == address(b)
}

/// The tables of both databases and what a sync would do to the target's.
#[tauri::command]
pub async fn sync_plan(app: AppHandle, source: Side, target: Side, create: bool) -> Result<Plan> {
    let (mut from, mut to) = tokio::try_join!(open_side(&app, &source, true), open_side(&app, &target, !create))?;
    compatible(&mut from, &mut to).await?;
    let there = if create { vec![] } else { list(&mut to.conn).await? };
    Ok(plan(&list(&mut from.conn).await?, &there, to.conn.dialect() == Dialect::My))
}

/// Starts a sync; progress and the outcome arrive as a backup's do. Safe mode applies to the target.
#[tauri::command]
pub async fn start_sync(
    app: AppHandle,
    request: SyncRequest,
    confirmed: bool,
    unlock: Option<crate::safety::Unlock>,
) -> Result<u64> {
    sync(&app, request, Consent::Asked { confirmed, unlock }).await
}

pub(in crate::transfer) async fn sync(app: &AppHandle, request: SyncRequest, consent: Consent) -> Result<u64> {
    let (source, target) = (&request.source, &request.target);
    let (mut from, mut to) = tokio::try_join!(open_side(app, source, true), open_side(app, target, !request.create))?;
    consent.check(to.saved.safety, to.password.as_ref()).await?;
    let job = prepare(&mut from, &mut to, &request).await?;
    // ponytail: the tools sign in with the password read now; a token that expires during a long dump fails the write.
    let tunnels = (from.tunnel.take(), to.tunnel.take()); // the tools connect through them
    Ok(start(app, move |stop, report| {
        let _tunnels = tunnels;
        job.run(stop, report)
    }))
}

/// The commands of one sync, in the order they run.
struct Sync {
    backup: Option<(Command, PathBuf)>,
    dump: Command,
    restore: Command,
    /// SQL that makes room in the target, sent ahead of the dump.
    before: String,
    /// Whether the target is written in one transaction (Postgres).
    atomic: bool,
    /// The target doesn't know the `transaction_timeout` setting that newer tools write.
    before_17: bool,
}

async fn prepare(from: &mut Live, to: &mut Live, r: &SyncRequest) -> Result<Sync> {
    compatible(from, to).await?;
    if same_server(from, to) && r.source.database == r.target.database {
        return Err(Error::Invalid("the source and the target are the same database"));
    }
    let entries = list(&mut from.conn).await?;
    let there = if r.create { vec![] } else { list(&mut to.conn).await? };
    let d = to.conn.dialect();
    let plan = plan(&entries, &there, d == Dialect::My);
    if let Some(chosen) = &r.tables {
        if chosen.is_empty() {
            return Err(Error::Invalid("choose at least one table"));
        }
        if let Some(gone) = chosen.iter().find(|c| !plan.tables.iter().any(|t| t.name == **c)) {
            return Err(Error::Tool(format!("{gone} isn't in the source any more. Review the sync again.")));
        }
        let same = |a: &str, b: &str| if d == Dialect::My { a.eq_ignore_ascii_case(b) } else { a == b };
        if let Some(view) = there.iter().find(|e| !e.table && chosen.iter().any(|c| same(c, &e.name))) {
            return Err(Error::Tool(format!("{} isn't a table in the target. Drop or rename it first.", view.name)));
        }
    }
    let losses = plan.losses(r.tables.as_deref());
    if let Some(new) = r.losses.as_ref().and_then(|seen| losses.difference(seen).next()) {
        return Err(Error::Tool(format!(
            "The target changed since the review: {new} would be replaced or deleted too. Review the sync again."
        )));
    }

    let from_tools = tools_for(from, r.source.tools.as_deref()).await?;
    let to_tools = tools_for(to, r.target.tools.as_deref()).await?;
    tokio::try_join!(sign_in_tools(from), sign_in_tools(to))?;
    let backup = match &r.backup {
        Some(path) if !r.create => Some((backup_of(to, &to_tools, r, path)?, path.clone())),
        _ => None,
    };
    let postgres = d == Dialect::Pg;
    let family = |e: &&Entry| r.tables.as_ref().is_some_and(|c| c.contains(&e.root));
    let chosen: Vec<&str> = entries.iter().filter(family).map(|e| e.name.as_str()).collect();
    let mut dump = source_dump(from, &from_tools, &r.source.database, r.tables.is_none())?;
    if postgres {
        // Quoted, a name in a pattern stands for itself.
        dump.args(chosen.iter().map(|t| format!("--table={}", d.table_ident(t))));
    } else {
        dump.args(&chosen);
    }
    // pg_dump's scripts are for the psql beside it. A mysql client has to suit the server it signs in to.
    let tools = if postgres { &from_tools } else { &to_tools };
    let port = to.tunnel.as_ref().map(|t| t.port);
    let restore = restore_command(&to.saved, to.password.as_ref(), port, tools, &r.target.database, false, "")?;
    let before = match (postgres, r.tables.is_some()) {
        (true, true) => pg_make_room(&chosen),
        (true, false) => PG_WIPE.to_string(),
        (false, true) => String::new(), // mysqldump writes a DROP TABLE IF EXISTS ahead of each table
        (false, false) => my_wipe(&there, &if r.create { vec![] } else { to.conn.items(false).await? }),
    };
    let version = parse_version(&to.conn.server_version().await?).map_or_default(|v| version_key(to.saved.kind, &v));
    if r.create {
        // Last, so a request that's refused leaves no empty database behind.
        let sql = format!("create database {}", to.conn.ident(&r.target.database));
        to.conn.query(&sql).await?;
    }
    Ok(Sync { backup, dump, restore, before, atomic: postgres, before_17: postgres && version.0 < 17 })
}

fn request(database: &str, format: Format, flags: &str) -> BackupRequest {
    BackupRequest {
        database: database.into(),
        tools: None,
        contents: Contents::All,
        format,
        gzip: true,
        flags: flags.into(),
        path: PathBuf::new(),
    }
}

/// A backup of the target that Restore can read: everything the sync can change.
fn backup_of(to: &Live, tools: &Tools, r: &SyncRequest, path: &Path) -> Result<Command> {
    if path.as_os_str().is_empty() {
        return Err(Error::Invalid("choose where to save the backup of the target"));
    }
    let routines = to.saved.kind != Engine::Postgres && r.tables.is_none();
    let flags = if routines { "--routines" } else { "" };
    let port = to.tunnel.as_ref().map(|t| t.port);
    dump_command(&to.saved, to.password.as_ref(), port, tools, &request(&r.target.database, Format::Custom, flags))
}

/// The dump of the source. It leaves out owners, grants, publications and subscriptions (Postgres) and events (MySQL):
/// the target may lack the roles, and must not start replicating or running the source's jobs.
fn source_dump(from: &Live, tools: &Tools, database: &str, whole: bool) -> Result<Command> {
    let flags = if from.saved.kind == Engine::Postgres {
        "--no-owner --no-privileges --no-publications --no-subscriptions --strict-names".to_string()
    } else {
        // --loose- options are skipped by tools that don't have them.
        let gtid = if tools.mariadb { "" } else { " --set-gtid-purged=OFF" };
        let routines = if whole { " --routines" } else { "" };
        format!("--no-tablespaces --loose-column-statistics=0{gtid}{routines}")
    };
    let port = from.tunnel.as_ref().map(|t| t.port);
    dump_command(&from.saved, from.password.as_ref(), port, tools, &request(database, Format::Sql, &flags))
}

/// Drops the chosen tables in one statement, so keys between them don't matter. Without CASCADE: a view or a key of a
/// table that stays stops the sync instead of vanishing.
fn pg_make_room(tables: &[&str]) -> String {
    let d = Dialect::Pg;
    let schemas: BTreeSet<&str> = tables.iter().filter_map(|t| t.split_once('.')).map(|(s, _)| s).collect();
    let mut sql = String::new();
    for schema in schemas {
        let _ = writeln!(sql, "create schema if not exists {};", d.ident(schema)); // a String takes any write
    }
    let names: Vec<String> = tables.iter().map(|t| d.table_ident(t)).collect();
    let _ = writeln!(sql, "drop table if exists {};", names.join(", "));
    sql
}

/// Drops every table, view and routine of a MySQL database.
fn my_wipe(entries: &[Entry], items: &[crate::sql::catalog::Item]) -> String {
    let d = Dialect::My;
    let mut sql = String::from("set foreign_key_checks = 0;\n");
    let kinds = items.iter().filter_map(|i| match i.kind {
        ItemKind::View => Some(("view", &i.name)),
        ItemKind::Function => Some(("function", &i.name)),
        ItemKind::Procedure => Some(("procedure", &i.name)),
        ItemKind::Sequence => Some(("sequence", &i.name)),
        _ => None,
    });
    for (kind, name) in entries.iter().filter(|e| e.table).map(|e| ("table", &e.name)).chain(kinds) {
        let _ = writeln!(sql, "drop {kind} if exists {};", d.ident(name)); // a String takes any write
    }
    sql + "set foreign_key_checks = 1;\n"
}

/// A folder only this user can read, for the dump; removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Scratch> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("tableminus-sync-{}-{n}", std::process::id()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&dir).map_err(|source| Error::Write { path: dir.display().to_string(), source })?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // What can't be removed stays private, and the system empties its temporary folder.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs a step with its name ahead of the tool's lines, and `failed` ahead of its error.
fn step(name: &str, failed: &str, report: Report, run: impl FnOnce(Report) -> Result<()>) -> Result<()> {
    let named = |p: Progress| report(Progress { line: p.line.map(|l| format!("{name}: {l}")), ..p });
    named(Progress { line: Some("starting".into()), ..Progress::default() });
    run(&named).map_err(|e| if matches!(e, Error::Cancelled) { e } else { Error::Tool(format!("{failed}\n{e}")) })
}

impl Sync {
    fn run(self, stop: &Stop, report: Report) -> Result<()> {
        let Sync { backup, dump, restore, before, atomic, before_17 } = self;
        let saved = backup.as_ref().map(|(_, path)| path.display().to_string());
        if let Some((cmd, path)) = backup {
            // pg_dump's custom archive is compressed already.
            step("Backing up the target", "The target couldn't be backed up, so nothing was changed.", report, |r| {
                backup_with_tool(cmd, &path, !atomic, stop, r)
            })?;
        }
        if stop.cancelled() {
            return Err(Error::Cancelled);
        }
        let scratch = Scratch::new()?;
        let path = scratch.0.join("dump.sql.gz");
        step("Reading the source", "The source couldn't be read, so the target wasn't changed.", report, |r| {
            backup_with_tool(dump, &path, true, stop, r)?;
            // The source's names and data end up in a script for psql.
            if atomic { check_psql_script(&path) } else { Ok(()) }
        })?;
        if stop.cancelled() {
            return Err(Error::Cancelled);
        }
        let mut dump = open_dump(&path)?;
        dump.reader =
            if atomic { in_transaction(dump.reader, &before, before_17)? } else { chain(&before, dump.reader, "") };
        let kept = saved.map_or_default(|p| format!(" Its backup is {p}."));
        let failed = if atomic {
            "The target couldn't be written and is as it was before.".to_string()
        } else {
            format!("The target couldn't be written, and some of its tables may be changed already.{kept}")
        };
        let written = step("Writing the target", &failed, report, |r| run_tool(restore, Feed::In(dump), stop, r));
        match written {
            Err(Error::Cancelled) if !atomic => Err(Error::Tool(format!(
                "Stopped while writing the target. Some of its tables may be changed already.{kept}"
            ))),
            r => r,
        }
    }
}

type Reader = Box<dyn Read + Send>;

fn chain(before: &str, dump: Reader, after: &'static str) -> Reader {
    Box::new(Cursor::new(before.as_bytes().to_vec()).chain(dump).chain(after.as_bytes()))
}

/// The dump between BEGIN and COMMIT. The COMMIT is only sent once the whole dump was read, so psql stopping, or a
/// dump cut short, changes nothing.
fn in_transaction(mut dump: Reader, before: &str, before_17: bool) -> Result<Reader> {
    let before = format!("begin;\nset local client_min_messages = warning;\nset local lock_timeout = '30s';\n{before}");
    let mut head = vec![];
    if before_17 {
        const SETTING: &[u8] = b"\nSET transaction_timeout = 0;";
        (&mut dump).take(4096).read_to_end(&mut head)?; // the settings are at the top
        if let Some(at) = head.windows(SETTING.len()).position(|w| w == SETTING) {
            head.drain(at..at + SETTING.len());
        }
    }
    Ok(chain(&before, Box::new(Cursor::new(head).chain(dump)), "\ncommit;\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect::tls::Tls;
    use crate::sql::db::Options;

    fn entry(name: &str, root: &str, rows: u64) -> Entry {
        Entry { name: name.into(), table: true, root: root.into(), rows: Some(rows) }
    }

    #[test]
    fn plan_should_tell_what_each_table_does_to_the_target() {
        let source =
            [entry("s.a", "s.a", 5), entry("s.log", "s.log", 0), entry("s.log_1", "s.log", 9), entry("s.n", "s.n", 1)];
        // The target has a plain table under the name of the source's partition.
        let target = [entry("s.a", "s.a", 2), entry("s.log_1", "s.log_1", 4), entry("s.old", "s.old", 3)];
        let p = plan(&source, &target, false);
        let got: Vec<_> = p.tables.iter().map(|t| (t.name.as_str(), t.exists, t.target_rows)).collect();
        assert_eq!(got, [("s.a", true, Some(2)), ("s.log", true, None), ("s.n", false, None)]);
        assert_eq!(p.only_in_target, ["s.old"]);
        let names = |l: BTreeSet<String>| l.into_iter().collect::<Vec<_>>();
        assert_eq!(names(p.losses(Some(&["s.a".into(), "s.n".into()]))), ["s.a"]);
        assert_eq!(names(p.losses(None)), ["s.a", "s.log", "s.old"]);
    }

    #[test]
    fn plan_should_treat_names_that_differ_in_case_as_one_on_mysql() {
        let (source, target) = ([entry("Users", "Users", 1)], [entry("users", "users", 1)]);
        assert!(plan(&source, &target, true).tables[0].exists);
        assert!(!plan(&source, &target, false).tables[0].exists);
    }

    #[test]
    fn in_transaction_should_drop_the_new_setting_only_for_older_servers() {
        let read = |old| {
            let dump: Reader = Box::new(Cursor::new(&b"SET a = 0;\nSET transaction_timeout = 0;\nselect 1;\n"[..]));
            let mut text = String::new();
            in_transaction(dump, "drop table t;\n", old).unwrap().read_to_string(&mut text).unwrap();
            text
        };
        assert!(
            read(true).ends_with("drop table t;\nSET a = 0;\nselect 1;\n\ncommit;\n")
                && read(true).starts_with("begin;")
        );
        assert!(read(false).contains("SET transaction_timeout = 0;"));
    }

    async fn live(kind: Engine, url: &str) -> Live {
        let mut saved = super::super::tests::saved(kind, url);
        saved.tls = Tls::default();
        let conn = Conn::open(kind, url, None, &saved.tls, &Options::default(), None).await.unwrap();
        Live { url: url.into(), saved, password: None, conn, tunnel: None }
    }

    fn sync(source: &str, target: &str, tables: Option<&[&str]>, losses: &[&str]) -> SyncRequest {
        let side = |d: &str| Side { connection: "t".into(), database: d.into(), tools: None };
        SyncRequest {
            source: side(source),
            target: side(target),
            create: false,
            tables: tables.map(|t| t.iter().map(ToString::to_string).collect()),
            losses: Some(losses.iter().map(ToString::to_string).collect()),
            backup: None,
        }
    }

    /// Prepares and runs a sync, as `start_sync` does.
    async fn run(from: &mut Live, to: &mut Live, r: &SyncRequest) -> Result<()> {
        prepare(from, to, r).await?.run(&Stop::default(), &|_| ())
    }

    async fn value(l: &mut Live, sql: &str) -> String {
        l.conn.query(sql).await.unwrap().rows[0][0].clone().unwrap_or_default()
    }

    #[test]
    #[ignore = "needs a local Postgres and its client tools; creates and drops scratch databases"]
    fn postgres_sync_should_replace_tables_or_the_whole_database_at_once() {
        tauri::async_runtime::block_on(async {
            const URL: &str = "postgres://postgres@127.0.0.1:5432";
            let (a, b) = (format!("tm_sync_a_{}", std::process::id()), format!("tm_sync_b_{}", std::process::id()));
            let mut admin = live(Engine::Postgres, &format!("{URL}/postgres")).await;
            for db in [&a, &b] {
                admin.conn.query(&format!("create database {db}")).await.unwrap();
            }
            let mut from = live(Engine::Postgres, &format!("{URL}/{a}")).await;
            let mut to = live(Engine::Postgres, &format!("{URL}/{b}")).await;
            from.conn
                .query(
                    r#"create schema "My Shop"; create type mood as enum ('ok', 'bad');
                    create table people (id serial primary key, name text, extra serial);
                    insert into people (name) values ('Ada'), (E'back\\slash'), (E'\\! echo');
                    create table "My Shop"."Odd ""T" (id int primary key, person int references people (id));
                    insert into "My Shop"."Odd ""T" values (1, 2);
                    create table log (at date) partition by range (at);
                    create table log_26 partition of log for values from ('2026-01-01') to ('2027-01-01');
                    create index on log (at); insert into log values ('2026-05-05');
                    create table feeling (m mood); insert into feeling values ('ok');
                    create view names as select name from people;
                    create function one() returns int language sql as 'select 1'"#,
                )
                .await
                .unwrap();
            // An older people: no `extra` column, which pg_restore --clean would fail on.
            to.conn
                .query("create table people (id serial primary key, name text); insert into people (name) values ('old'); create table mine (id int)")
                .await
                .unwrap();

            let odd = "My Shop.Odd \"T";
            let some = ["public.people", odd, "public.log"];
            // Not what was reviewed: nothing runs.
            assert!(run(&mut from, &mut to, &sync(&a, &b, Some(&some), &[])).await.is_err());
            assert_eq!(value(&mut to, "select name from people").await, "old");
            run(&mut from, &mut to, &sync(&a, &b, Some(&some), &["public.people"])).await.unwrap();
            assert_eq!(
                value(&mut to, "select string_agg(name, ',' order by id) from people").await,
                "Ada,back\\slash,\\! echo"
            );
            assert_eq!(value(&mut to, r#"select person from "My Shop"."Odd ""T""#).await, "2");
            assert_eq!(value(&mut to, "select count(*) from log_26").await, "1", "partitions come along");
            assert_eq!(value(&mut to, "select nextval('people_id_seq')").await, "4");
            assert_eq!(value(&mut to, "select count(*) from mine").await, "0", "other tables stay");

            // A type the target lacks fails, and takes the drop of the other table back with it.
            let r =
                run(&mut from, &mut to, &sync(&a, &b, Some(&["public.people", "public.feeling"]), &["public.people"]))
                    .await;
            assert!(r.unwrap_err().to_string().contains("is as it was before"));
            assert_eq!(value(&mut to, "select count(*) from people").await, "3");

            // The whole database, twice: into other content, then over its own copy. Replacing what a view uses works.
            let all = ["public.people", "public.log", "public.feeling", "public.mine", odd];
            let backup = std::env::temp_dir().join(format!("{b}.dump"));
            for _ in 0..2 {
                let request = SyncRequest { backup: Some(backup.clone()), ..sync(&a, &b, None, &all) };
                run(&mut from, &mut to, &request).await.unwrap();
                assert_eq!(value(&mut to, "select one() + count(*) from names, feeling where m = 'ok'").await, "4");
                assert_eq!(value(&mut to, "select to_regclass('mine') is null").await, "t");
            }
            assert!(open_dump(&backup).unwrap().archive);
            std::fs::remove_file(&backup).unwrap();
            // A view that stays stops its table from being replaced.
            assert!(
                run(&mut from, &mut to, &sync(&a, &b, Some(&["public.people"]), &["public.people"])).await.is_err()
            );
            assert_eq!(value(&mut to, "select count(*) from names").await, "3");
            assert!(
                run(&mut from, &mut live(Engine::Postgres, &format!("{URL}/{a}")).await, &sync(&a, &a, None, &all))
                    .await
                    .is_err()
            );

            drop((from, to));
            for db in [&a, &b] {
                admin.conn.query(&format!("drop database {db} with (force)")).await.unwrap();
            }
        });
    }

    #[test]
    #[ignore = "needs a local MySQL (root, no password) and its client tools; creates and drops scratch databases"]
    fn mysql_sync_should_replace_tables_or_the_whole_database() {
        tauri::async_runtime::block_on(async {
            const URL: &str = "mysql://root@127.0.0.1:3306";
            let (a, b) = (format!("tm_sync_a_{}", std::process::id()), format!("tm_sync_b_{}", std::process::id()));
            let (mut from, mut to) = (live(Engine::Mysql, URL).await, live(Engine::Mysql, URL).await);
            for sql in [
                format!("create database {a}"),
                format!("use {a}"),
                "create table people (id int primary key, name text)".into(),
                "insert into people values (1, 'Ada'), (2, 'a\\\\b')".into(),
                "create table `odd ``t` (id int primary key, person int, foreign key (person) references people (id))"
                    .into(),
                "insert into `odd ``t` values (1, 2)".into(),
                "create view names as select name from people".into(),
                "create function uno() returns int deterministic return 1".into(),
            ] {
                from.conn.query(&sql).await.unwrap();
            }
            for sql in [
                format!("create database {b}"),
                format!("use {b}"),
                "create table people (id int primary key)".into(),
                "create table mine (id int, person int, foreign key (person) references people (id))".into(),
                "create view names as select id from mine".into(),
            ] {
                to.conn.query(&sql).await.unwrap();
            }
            run(&mut from, &mut to, &sync(&a, &b, Some(&["people", "odd `t"]), &["people"])).await.unwrap();
            assert_eq!(value(&mut to, "select group_concat(name order by id) from people").await, "Ada,a\\b");
            assert_eq!(value(&mut to, "select person from `odd ``t`").await, "2");
            assert_eq!(value(&mut to, "select count(*) from names").await, "0", "the target's own view stays");
            let backup = std::env::temp_dir().join(format!("{b}.sql.gz"));
            let all = ["people", "odd `t", "mine"];
            let request = SyncRequest { backup: Some(backup.clone()), ..sync(&a, &b, None, &all) };
            run(&mut from, &mut to, &request).await.unwrap();
            assert_eq!(value(&mut to, "select uno() + count(*) from names").await, "3");
            assert!(to.conn.query("select * from mine").await.is_err(), "deleted");
            assert!(std::fs::metadata(&backup).unwrap().len() > 0);
            std::fs::remove_file(&backup).unwrap();
            for db in [&a, &b] {
                from.conn.query(&format!("drop database {db}")).await.unwrap();
            }
        });
    }
}
