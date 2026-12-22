//! Safe mode's read-only check.

use crate::sql::db::Engine;
use sqlparser::ast::{
    Delete, Expr, FromTable, ObjectName, ObjectNamePart, Select, Statement, TableFactor, TableWithJoins, Visit, Visitor,
};
use sqlparser::dialect::{
    BigQueryDialect, ClickHouseDialect, Dialect, DuckDbDialect, GenericDialect, MsSqlDialect, MySqlDialect,
    OracleDialect, PostgreSqlDialect, SQLiteDialect, SnowflakeDialect,
};
use sqlparser::parser::Parser;
use std::ops::ControlFlow;

/// Built-in functions that change something even when called from a SELECT: sequences, sessions, locks, server
/// state, large objects, files, settings and other databases (`dblink`). Matched by name, lowercase, any schema.
const SIDE_EFFECTS: &[&str] = &[
    // Postgres
    "nextval",
    "setval",
    "pg_terminate_backend",
    "pg_cancel_backend",
    "pg_reload_conf",
    "pg_rotate_logfile",
    "pg_switch_wal",
    "pg_create_restore_point",
    "pg_promote",
    "pg_wal_replay_pause",
    "pg_wal_replay_resume",
    "pg_create_physical_replication_slot",
    "pg_create_logical_replication_slot",
    "pg_drop_replication_slot",
    "pg_logical_emit_message",
    "pg_stat_reset",
    "pg_stat_reset_shared",
    "pg_stat_reset_single_table_counters",
    "pg_stat_statements_reset",
    "pg_notify",
    "set_config",
    "lo_creat",
    "lo_create",
    "lo_import",
    "lo_export",
    "lo_unlink",
    "lo_put",
    "lo_truncate",
    "lo_from_bytea",
    "pg_file_write",
    "pg_file_rename",
    "pg_file_unlink",
    "dblink",
    "dblink_exec",
    // Advisory locks outlive the query that takes them (the session-level ones) or block other sessions.
    "pg_advisory_lock",
    "pg_advisory_lock_shared",
    "pg_advisory_xact_lock",
    "pg_advisory_xact_lock_shared",
    "pg_try_advisory_lock",
    "pg_try_advisory_lock_shared",
    "pg_try_advisory_xact_lock",
    "pg_try_advisory_xact_lock_shared",
    "pg_advisory_unlock",
    "pg_advisory_unlock_shared",
    "pg_advisory_unlock_all",
    // MySQL / MariaDB (MariaDB's sequences use nextval and setval, as above)
    "get_lock",
    "release_lock",
    "release_all_locks",
    // SQLite
    "load_extension",
    "writefile",
];

/// True only when every statement, including nested ones (e.g. a DELETE inside a CTE), is a plain query that calls
/// no [`SIDE_EFFECTS`] function and writes no `SELECT … INTO` target. Anything unparseable counts as a write, so it
/// gets the safe-mode prompt.
// ponytail: a user-defined function can write too, and only a read-only transaction would catch that.
pub fn is_read_only(engine: Engine, sql: &str) -> bool {
    let Some(stmts) = parse(engine, sql) else { return false };
    !stmts.is_empty() && stmts.visit(&mut Writes).is_continue()
}

/// The statements in `sql`, parsed in the engine's dialect; None when it doesn't parse or isn't SQL (Redis and the
/// document engines have their own command lists).
fn parse(engine: Engine, sql: &str) -> Option<Vec<Statement>> {
    let dialect: &dyn Dialect = match engine {
        Engine::Postgres => &PostgreSqlDialect {},
        Engine::Mysql | Engine::Mariadb => &MySqlDialect {},
        Engine::Sqlite | Engine::Libsql | Engine::D1 => &SQLiteDialect {},
        Engine::Duckdb => &DuckDbDialect {},
        Engine::Mssql => &MsSqlDialect {},
        Engine::Clickhouse => &ClickHouseDialect {},
        Engine::Oracle => &OracleDialect {},
        Engine::Bigquery => &BigQueryDialect {},
        Engine::Snowflake => &SnowflakeDialect {},
        Engine::Athena => &GenericDialect {}, // both quote characters: DDL has backticks
        Engine::Redis | Engine::Mongodb | Engine::Dynamodb | Engine::Elasticsearch | Engine::Cassandra => return None,
    };
    Parser::parse_sql(dialect, sql).ok()
}

/// The SQL that safe mode judges for a raw filter condition: the condition in a SELECT of its own.
pub fn raw_filter_sql(condition: &str) -> String {
    format!("select 1 where ({condition})")
}

/// Whether a raw filter condition is one condition and nothing more, as SQL Server reads it: it sends the browse
/// SELECT as a batch, where `1=1) DELETE FROM t; SELECT 1 WHERE (1=1` would add statements of its own.
pub fn one_condition(engine: Engine, condition: &str) -> bool {
    parse(engine, &raw_filter_sql(condition)).is_some_and(|s| matches!(s.as_slice(), [Statement::Query(_)]))
}

/// An UPDATE or DELETE without a WHERE: it changes every row of `table`.
#[derive(Debug, PartialEq, Eq)]
pub struct EveryRow {
    pub verb: &'static str,
    pub table: String,
}

/// The first UPDATE or DELETE in `sql` without a WHERE, nested ones included (`WITH d AS (DELETE …)`). None when there
/// is none, or when `sql` doesn't parse: the database then says what is wrong.
pub fn every_row(engine: Engine, sql: &str) -> Option<EveryRow> {
    parse(engine, sql)?.visit(&mut EveryRowFinder).break_value()
}

struct EveryRowFinder;

fn first_table(t: &[TableWithJoins]) -> String {
    t.first().map_or_default(|t| t.relation.to_string())
}

impl Visitor for EveryRowFinder {
    type Break = EveryRow;

    fn pre_visit_statement(&mut self, s: &Statement) -> ControlFlow<EveryRow> {
        match s {
            Statement::Update(u) if u.selection.is_none() => {
                ControlFlow::Break(EveryRow { verb: "UPDATE", table: u.table.relation.to_string() })
            }
            Statement::Delete(Delete { selection: None, tables, from, .. }) => {
                let table = match (tables.first(), from) {
                    (Some(t), _) => t.to_string(), // MySQL's DELETE t FROM …
                    (None, FromTable::WithFromKeyword(t) | FromTable::WithoutKeyword(t)) => first_table(t),
                };
                ControlFlow::Break(EveryRow { verb: "DELETE", table })
            }
            _ => ControlFlow::Continue(()),
        }
    }
}

/// Stops at the first sign of a write.
struct Writes;

fn side_effect(name: &ObjectName) -> bool {
    name.0
        .last()
        .and_then(ObjectNamePart::as_ident)
        .map(|i| i.value.to_lowercase())
        // Snowflake's `system$…` functions cancel queries and end sessions; the harmless ones ask too.
        .is_some_and(|name| SIDE_EFFECTS.contains(&name.as_str()) || name.starts_with("system$"))
}

fn stop_if(write: bool) -> ControlFlow<()> {
    if write { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
}

impl Visitor for Writes {
    type Break = ();

    fn pre_visit_statement(&mut self, s: &Statement) -> ControlFlow<()> {
        // EXPLAIN is as safe as what it explains: the visit goes on into the inner statement, which must be a query
        // too (so EXPLAIN ANALYZE of a write, which runs it, still asks).
        stop_if(!matches!(s, Statement::Query(_) | Statement::Explain { .. }))
    }

    /// `SELECT … INTO new_table` (Postgres) and `INTO OUTFILE` (MySQL) write.
    fn pre_visit_select(&mut self, s: &Select) -> ControlFlow<()> {
        stop_if(s.into.is_some())
    }

    fn pre_visit_expr(&mut self, e: &Expr) -> ControlFlow<()> {
        stop_if(matches!(e, Expr::Function(f) if side_effect(&f.name)))
    }

    /// Set-returning calls in FROM: `select * from dblink(…)`.
    fn pre_visit_table_factor(&mut self, t: &TableFactor) -> ControlFlow<()> {
        stop_if(
            matches!(t, TableFactor::Table { name, args: Some(_), .. } | TableFactor::Function { name, .. } if side_effect(name)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{EveryRow, every_row, is_read_only};
    use crate::sql::db::Engine::{Athena, Mssql, Mysql, Postgres, Redis, Snowflake, Sqlite};

    #[test]
    fn every_row_should_find_updates_and_deletes_without_where() {
        let all = |verb, table: &str| Some(EveryRow { verb, table: table.into() });
        assert_eq!(every_row(Postgres, "update users set admin = true"), all("UPDATE", "users"));
        assert_eq!(every_row(Mysql, "select 1; delete from app.users"), all("DELETE", "app.users"));
        assert_eq!(every_row(Sqlite, "DELETE FROM \"my t\""), all("DELETE", "\"my t\""));
        assert_eq!(every_row(Mssql, "delete from dbo.t"), all("DELETE", "dbo.t"));
        assert_eq!(
            every_row(Postgres, "with d as (delete from t returning *) select * from d"),
            all("DELETE", "t"),
            "a write inside a query counts"
        );
        assert_eq!(every_row(Mysql, "update t set a = 1 limit 5"), all("UPDATE", "t"), "a LIMIT picks any rows");
    }

    #[test]
    fn one_condition_should_refuse_a_filter_that_adds_statements() {
        assert!(super::one_condition(Mssql, "age > 30 and name like 'a%'"));
        assert!(!super::one_condition(Mssql, "1=1) DELETE FROM t; SELECT 1 WHERE (1=1"));
        assert!(!super::one_condition(Mssql, "1=1) delete from t select 1 where (1=1"), "no semicolon needed");
        assert!(!super::one_condition(Mssql, "not ( valid"));
    }

    #[test]
    fn every_row_should_pass_writes_with_where_and_anything_else() {
        for sql in [
            "update users set admin = true where id = 1",
            "delete from t where false",
            "delete from t using u where t.id = u.id",
            "insert into t values (1)",
            "truncate t",
            "select * from t",
            "not sql at all",
        ] {
            assert_eq!(every_row(Postgres, sql), None, "{sql}");
        }
        assert_eq!(every_row(Redis, "DEL k"), None);
    }

    #[test]
    fn plain_queries_are_read_only() {
        assert!(is_read_only(Postgres, "select 1; select * from t where id = 2"));
        assert!(is_read_only(Mysql, "with x as (select 1) select * from x"));
    }

    #[test]
    fn explaining_a_query_is_read_only() {
        assert!(is_read_only(Postgres, "explain select * from t"));
        assert!(is_read_only(Mysql, "explain select * from t"));
        assert!(is_read_only(Sqlite, "explain query plan select * from t"));
        assert!(!is_read_only(Postgres, "explain analyze delete from t"), "ANALYZE runs the delete");
    }

    #[test]
    fn any_write_needs_confirmation() {
        assert!(!is_read_only(Postgres, "update t set a = 1"));
        assert!(!is_read_only(Postgres, "select 1; drop table t"));
        assert!(!is_read_only(Postgres, "with d as (delete from t returning *) select * from d"));
        assert!(!is_read_only(Sqlite, "explain analyze delete from t"), "EXPLAIN may execute");
    }

    #[test]
    fn side_effect_functions_need_confirmation() {
        assert!(!is_read_only(Postgres, "select nextval('s')"));
        assert!(!is_read_only(Postgres, "select pg_catalog.pg_terminate_backend(42)"));
        assert!(!is_read_only(Postgres, "select * from t where id = (select setval('s', 1))"));
        assert!(!is_read_only(Postgres, "select * from dblink('db', 'delete from t') as x(n int)"));
        assert!(!is_read_only(Sqlite, "select load_extension('x')"));
        assert!(!is_read_only(Postgres, "select pg_advisory_lock(1)"));
        assert!(!is_read_only(Mysql, "select get_lock('job', 10)"));
        assert!(!is_read_only(Mysql, "select release_all_locks()"));
        assert!(is_read_only(Postgres, "select currval('s'), lower(name) from t"), "reading a sequence is fine");
    }

    #[test]
    fn snowflake_reads_should_pass_and_its_system_functions_ask() {
        assert!(is_read_only(Snowflake, "select v:name::varchar, $1 from \"DB\".PUBLIC.T // note\nlimit 5"));
        for sql in [
            "select system$cancel_all_queries(1)",
            "copy into @stage from t",
            "create table t clone u",
            "call p()",
            "select 'a\\'; delete from t; --'; delete from t",
        ] {
            assert!(!is_read_only(Snowflake, sql), "{sql}");
        }
    }

    #[test]
    fn athena_reads_should_pass_and_its_own_statements_ask() {
        for sql in ["select \"a b\", x[1] from \"db\".t offset 5 limit 10", "with q as (select 1) select * from q"] {
            assert!(is_read_only(Athena, sql), "{sql}");
        }
        for sql in [
            "unload (select * from t) to 's3://b/x/' with (format = 'PARQUET')",
            "msck repair table `t`",
            "optimize t rewrite data using bin_pack",
            "vacuum t",
            "create table u as select * from t",
            "alter table `t` add columns (`a` int)",
            "execute p using 1",
            "select 1; drop table `t`",
        ] {
            assert!(!is_read_only(Athena, sql), "{sql}");
        }
    }

    #[test]
    fn select_into_needs_confirmation() {
        assert!(!is_read_only(Postgres, "select * into copy from t"));
        assert!(!is_read_only(Mysql, "select * from t into outfile '/tmp/x'"));
    }

    #[test]
    fn unparseable_or_empty_sql_needs_confirmation() {
        assert!(!is_read_only(Postgres, "not valid sql at all"));
        assert!(!is_read_only(Postgres, ""));
    }

    /// Properties over generated input: the check never panics, sees a write after any read, and passes plain
    /// SELECTs of any quoted names.
    mod props {
        use super::is_read_only;
        use crate::sql::db::{Dialect, Engine};
        use proptest::prelude::*;

        const ENGINES: [(Engine, Dialect); 6] = [
            (Engine::Postgres, Dialect::Pg),
            (Engine::Mysql, Dialect::My),
            (Engine::Sqlite, Dialect::Lite),
            (Engine::Duckdb, Dialect::Duck),
            (Engine::Mssql, Dialect::Mssql),
            (Engine::Clickhouse, Dialect::Click),
        ];
        const WRITES: [&str; 5] = [
            "DELETE FROM {}",
            "UPDATE {} SET a = 1",
            "INSERT INTO {} VALUES (1)",
            "DROP TABLE {}",
            "TRUNCATE TABLE {}",
        ];

        proptest! {
            #[test]
            fn is_read_only_never_panics(sql in any::<String>()) {
                for (engine, _) in ENGINES {
                    is_read_only(engine, &sql);
                }
            }

            #[test]
            fn a_write_after_a_read_is_never_read_only(table in "\\PC{1,20}", write in prop::sample::select(&WRITES[..])) {
                for (engine, d) in ENGINES {
                    let sql = format!("SELECT 1; {}", write.replace("{}", &d.ident(&table)));
                    prop_assert!(!is_read_only(engine, &sql), "{}", sql);
                }
            }

            #[test]
            fn a_select_of_any_quoted_names_is_read_only(table in "\\PC{1,20}", column in "\\PC{1,20}") {
                // Not ClickHouse: sqlparser doesn't read its backslash escapes, so a name with one fails to parse,
                // which counts as a write (the safe way to be wrong).
                for (engine, d) in ENGINES.into_iter().filter(|(e, _)| *e != Engine::Clickhouse) {
                    let sql = format!("SELECT {} FROM {}", d.ident(&column), d.ident(&table));
                    prop_assert!(is_read_only(engine, &sql), "{}", sql);
                }
            }
        }
    }
}
