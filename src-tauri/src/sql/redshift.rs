//! Amazon Redshift's own catalog queries. It speaks the Postgres protocol, but it comes from Postgres 8.0: there are no
//! row identities, indexes, triggers or sequences, a boolean can't be cast to text, and functions such as
//! `pg_get_functiondef` and `unnest` are missing. The SQL here follows the AWS docs and AWS's JDBC driver.
//!
//! A query may not mix the leader node's catalog (`pg_*`, `generate_series`) with the compute nodes' tables, so the
//! parts are read one by one and put together here.

use crate::error::{Error, Result};
use crate::sql::catalog::{Item, ItemKind, Overview};
use crate::sql::db::{Column, Conn, Dialect};
use crate::sql::objects::{sqlite_view_body, statement};
use crate::sql::structure::{ColumnInfo, ForeignKeyInfo, IndexInfo, Structure};

type Rows = Vec<Vec<Option<String>>>;

/// User schemas only: `left` because Redshift reads a backslash in a LIKE pattern in its own way.
const USER_SCHEMA: &str = "left(table_schema, 3) <> 'pg_' and table_schema <> 'information_schema'";

/// Sessions with the query each is running, minus this one. A regular user sees only their own.
pub const PROCESSES: &str = "select s.process as \"PID\", trim(s.user_name) as \"User\", trim(s.db_name) as \"Database\", \
    s.starttime as \"Connected\", r.starttime as \"Query started\", trim(r.query) as \"Query\" \
    from stv_sessions s left join stv_recents r on r.pid = s.process and r.status = 'Running' \
    where s.process <> pg_backend_pid() order by r.starttime nulls last";

/// One row per column of each primary key, unique constraint and foreign key: table, name, kind, column, referenced
/// table, referenced column. The constraints aren't enforced; Redshift keeps them as hints.
fn constraints_sql(scope: &str) -> String {
    format!(
        "select n.nspname || '.' || c.relname, k.conname::text, \
         case when k.contype = 'p' then 'p' when k.contype = 'u' then 'u' else 'f' end, a.attname::text, \
         rn.nspname || '.' || rc.relname, ra.attname::text \
         from pg_constraint k join pg_class c on c.oid = k.conrelid join pg_namespace n on n.oid = c.relnamespace \
         join generate_series(1, 64) pos(i) on pos.i <= array_upper(k.conkey, 1) \
         join pg_attribute a on a.attrelid = k.conrelid and a.attnum = k.conkey[pos.i] \
         left join pg_class rc on rc.oid = k.confrelid left join pg_namespace rn on rn.oid = rc.relnamespace \
         left join pg_attribute ra on ra.attrelid = k.confrelid and ra.attnum = k.confkey[pos.i] \
         where k.contype in ('p', 'u', 'f') and {scope} order by 1, 2, pos.i"
    )
}

#[derive(Debug, PartialEq)]
struct Constraint {
    table: String,
    name: String,
    kind: char,
    columns: Vec<String>,
    ref_table: String,
    ref_columns: Vec<String>,
}

/// Puts the rows of [`constraints_sql`] together, one constraint each.
fn constraints(rows: Rows) -> Vec<Constraint> {
    let mut out: Vec<Constraint> = Vec::new();
    for row in rows {
        let mut cells = row.into_iter();
        let mut next = || cells.next().flatten();
        let (Some(table), Some(name), Some(kind), Some(column)) = (next(), next(), next(), next()) else { continue };
        let (ref_table, ref_column) = (next().unwrap_or_default(), next());
        if !out.last().is_some_and(|c| c.table == table && c.name == name) {
            let kind = kind.chars().next().unwrap_or_default();
            out.push(Constraint { table, name, kind, columns: vec![], ref_table, ref_columns: vec![] });
        }
        if let Some(c) = out.last_mut() {
            c.columns.push(column);
            c.ref_columns.extend(ref_column);
        }
    }
    out
}

/// A function or procedure, from one row for each of its arguments.
#[derive(Debug, PartialEq)]
struct Routine {
    id: String,
    language: String,
    returns: String,
    volatility: String,
    source: String,
    /// Type and name; SQL functions have no argument names.
    arguments: Vec<(String, Option<String>)>,
}

fn routines(rows: Rows) -> Vec<Routine> {
    let mut out: Vec<Routine> = Vec::new();
    for row in rows {
        let mut cells = row.into_iter();
        let mut next = || cells.next().flatten();
        let Some(id) = next() else { continue };
        let mut text = || next().unwrap_or_default();
        let (language, returns, volatility, source) = (text(), text(), text(), text());
        let (argument, name) = (next(), next());
        if out.last().is_none_or(|r| r.id != id) {
            out.push(Routine { id, language, returns, volatility, source, arguments: vec![] });
        }
        if let (Some(r), Some(argument)) = (out.last_mut(), argument) {
            r.arguments.push((argument, name.filter(|n| !n.is_empty())));
        }
    }
    out
}

impl Routine {
    /// The argument types, which tell overloads apart.
    fn signature(&self) -> String {
        self.arguments.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join(", ")
    }

    /// Redshift has no statement that shows a function, so its CREATE is written from the catalog.
    fn create_function(&self, name: &str) -> Result<String> {
        if !matches!(self.language.as_str(), "sql" | "plpythonu") {
            return Err(Error::Invalid("only SQL and Python functions can be shown; this one runs outside Redshift"));
        }
        let arguments: Vec<String> = self
            .arguments
            .iter()
            .map(|(t, n)| n.as_ref().map_or_else(|| t.clone(), |n| format!("{} {t}", Dialect::Red.ident(n))))
            .collect();
        Ok(format!(
            "CREATE OR REPLACE FUNCTION {name}({})\nRETURNS {}\n{}\nAS $${}$$ LANGUAGE {}",
            arguments.join(", "),
            self.returns,
            self.volatility,
            self.source,
            self.language
        ))
    }
}

/// An identity column's default is a call of an internal function.
fn is_identity(default: &str) -> bool {
    default.starts_with("default_identity") || default.trim_start_matches('"').starts_with("identity")
}

/// The column as text. Booleans, SUPER, VARBYTE and spatial values have no cast to text (or one that isn't readable);
/// text needs none, and a cast could cut it at 256 characters. `c` is the quoted column.
pub fn text_expr(c: &str, data_type: &str) -> String {
    let is = |names: &[&str]| names.iter().any(|n| data_type.starts_with(n));
    if is(&["bool"]) {
        format!("case when {c} then 'true' when not {c} then 'false' end")
    } else if is(&["char", "varchar", "bpchar", "text"]) {
        c.into()
    } else if is(&["super"]) {
        format!("case when {c} is not null then json_serialize({c}) end")
    } else if is(&["binary", "varbyte", "varbinary"]) {
        // As Postgres writes bytea: \x and the hex digits. chr(92) is the backslash.
        format!("chr(92) || 'x' || to_hex({c})")
    } else if is(&["geometry", "geography"]) {
        format!("st_asewkt({c})")
    } else {
        format!("{c}::varchar")
    }
}

/// `marker` (a bound value) as a value for a column of `data_type`, the other way round from [`text_expr`].
pub fn from_text(marker: &str, data_type: &str) -> String {
    if data_type.starts_with("super") {
        format!("json_parse({marker})")
    } else if data_type.starts_with("binary") || data_type.starts_with("varb") {
        format!("from_hex(replace({marker}, chr(92) || 'x', ''))")
    } else {
        marker.into()
    }
}

fn split(name: &str) -> (&str, &str) {
    name.split_once('.').unwrap_or(("public", name))
}

impl Conn {
    /// Tables and views, external ones included.
    pub(crate) async fn red_tables(&mut self, system: bool) -> Result<Vec<String>> {
        let user = if system { "true" } else { USER_SCHEMA };
        let sql = format!("select table_schema || '.' || table_name from svv_tables where {user} order by 1");
        Ok(self.fetch_with(&sql, &[]).await?.into_iter().filter_map(|mut r| r.pop().flatten()).collect())
    }

    pub(crate) async fn red_items(&mut self, system: bool) -> Result<Vec<Item>> {
        let user = if system { "true" } else { "left(n.nspname, 3) <> 'pg_' and n.nspname <> 'information_schema'" };
        let sql = format!(
            "select 'schema', n.nspname::text from pg_namespace n where {user} \
             union all select 'view', n.nspname || '.' || c.relname from pg_class c \
               join pg_namespace n on n.oid = c.relnamespace where c.relkind = 'v' and {user} order by 1, 2"
        );
        let routines = format!(
            "select distinct case when p.prokind = 'p' then 'procedure' else 'function' end, \
             n.nspname || '.' || p.proname from pg_proc_info p join pg_namespace n on n.oid = p.pronamespace \
             where p.prokind in ('f', 'p') and {user} order by 1, 2"
        );
        let mut rows = self.fetch_with(&sql, &[]).await?;
        rows.extend(self.fetch_with(&routines, &[]).await?);
        // The catalog has materialized views as views. This view lists only the user's own (a superuser's: all).
        let matviews: Vec<String> = self
            .fetch_with("select trim(schema_name) || '.' || trim(name) from svv_mv_info", &[])
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|mut r| r.pop().flatten())
            .collect();
        Ok(rows
            .into_iter()
            .filter_map(|mut r| {
                let name = r.pop().flatten()?;
                let kind = match ItemKind::parse(&r.pop().flatten()?)? {
                    ItemKind::View if matviews.contains(&name) => ItemKind::Matview,
                    kind => kind,
                };
                Some(Item { kind, name })
            })
            .collect())
    }

    pub(crate) async fn red_columns(&mut self, table: &str) -> Result<Vec<Column>> {
        let (schema, name) = split(table);
        let at = [Some(schema), Some(name)];
        let rows = self
            .fetch_with(
                "select column_name::text, data_type || case \
                 when character_maximum_length is not null then '(' || character_maximum_length::varchar || ')' \
                 when data_type = 'numeric' and numeric_precision is not null \
                   then '(' || numeric_precision::varchar || ',' || numeric_scale::varchar || ')' else '' end, \
                 is_nullable::text, column_default::text \
                 from svv_columns where table_schema = $1 and table_name = $2 order by ordinal_position",
                &at,
            )
            .await?;
        let key = self.red_constraints("n.nspname = $1 and c.relname = $2", &at).await?;
        let key = key.into_iter().find(|c| c.kind == 'p').map_or_default(|c| c.columns);
        Ok(rows
            .into_iter()
            .map(|mut r| {
                r.resize(4, None);
                let name = r[0].take().unwrap_or_default();
                Column {
                    primary: key.contains(&name),
                    name,
                    data_type: r[1].take().unwrap_or_default(),
                    nullable: r[2].as_deref() == Some("YES"),
                    default: r[3].take(),
                }
            })
            .collect())
    }

    async fn red_constraints(&mut self, scope: &str, params: &[Option<&str>]) -> Result<Vec<Constraint>> {
        Ok(constraints(self.fetch_with(&constraints_sql(scope), params).await?))
    }

    /// Rows and size from `svv_table_info`, which leaves out empty tables and needs a superuser or a grant: without
    /// them there is nothing to show.
    pub(crate) async fn red_overview(&mut self, table: &str) -> Overview {
        let (schema, name) = split(table);
        let row = self
            .fetch_with(
                "select estimated_visible_rows::bigint::varchar, (size * 1048576)::bigint::varchar, create_time::varchar \
                 from svv_table_info where \"schema\" = $1 and \"table\" = $2",
                &[Some(schema), Some(name)],
            )
            .await
            .ok()
            .and_then(|r| r.into_iter().next())
            .unwrap_or_default();
        let cell = |i: usize| row.get(i).cloned().flatten();
        let number = |i: usize| cell(i).and_then(|n| n.parse().ok());
        Overview { rows: number(0), estimated: true, bytes: number(1), created: cell(2) }
    }

    pub(crate) async fn red_structure(&mut self, table: &str) -> Result<Structure> {
        let (schema, name) = split(table);
        let at = [Some(schema), Some(name)];
        let mut columns: Vec<ColumnInfo> = self
            .fetch_with(
                "select a.attname::text, format_type(a.atttypid, a.atttypmod), \
                 case when a.attnotnull then 'NO' else 'YES' end, pg_get_expr(d.adbin, d.adrelid), \
                 col_description(a.attrelid, a.attnum) \
                 from pg_attribute a join pg_class c on c.oid = a.attrelid join pg_namespace n on n.oid = c.relnamespace \
                 left join pg_attrdef d on d.adrelid = a.attrelid and d.adnum = a.attnum \
                 where n.nspname = $1 and c.relname = $2 and a.attnum > 0 and not a.attisdropped order by a.attnum",
                &at,
            )
            .await?
            .into_iter()
            .map(|mut r| {
                r.resize(5, None);
                let default = r[3].take();
                let auto_increment = default.as_deref().is_some_and(is_identity);
                ColumnInfo {
                    name: r[0].take().unwrap_or_default(),
                    data_type: r[1].take().unwrap_or_default(),
                    nullable: r[2].as_deref() == Some("YES"),
                    default: default.filter(|_| !auto_increment),
                    comment: r[4].take(),
                    auto_increment,
                    ..ColumnInfo::default()
                }
            })
            .collect();
        if columns.is_empty() {
            // External tables and late-binding views have no columns in pg_attribute.
            columns = self
                .red_columns(table)
                .await?
                .into_iter()
                .map(|c| ColumnInfo {
                    name: c.name,
                    data_type: c.data_type,
                    nullable: c.nullable,
                    default: c.default,
                    ..ColumnInfo::default()
                })
                .collect();
        }
        if columns.is_empty() {
            return Err(Error::Invalid("no such table"));
        }
        let comment = self
            .fetch_with(
                "select obj_description(c.oid, 'pg_class') from pg_class c join pg_namespace n on n.oid = c.relnamespace \
                 where n.nspname = $1 and c.relname = $2",
                &at,
            )
            .await?
            .into_iter()
            .next()
            .and_then(|mut r| r.pop().flatten());
        let (mut indexes, mut foreign_keys) = (vec![], vec![]);
        for c in self.red_constraints("n.nspname = $1 and c.relname = $2", &at).await? {
            if c.kind == 'f' {
                foreign_keys.push(ForeignKeyInfo {
                    name: c.name,
                    columns: c.columns,
                    ref_table: c.ref_table,
                    ref_columns: c.ref_columns,
                    on_update: "NO ACTION".into(),
                    on_delete: "NO ACTION".into(),
                });
                continue;
            }
            let primary = c.kind == 'p';
            for column in columns.iter_mut().filter(|x| primary && c.columns.contains(&x.name)) {
                column.primary = true;
            }
            let name = c.name;
            indexes.push(IndexInfo { name, columns: c.columns, unique: true, primary, method: None, constraint: true });
        }
        Ok(Structure { columns, indexes, foreign_keys, checks: vec![], triggers: vec![], comment, options: None })
    }

    /// The diagram's rows, as `diagram.rs` describes them.
    pub(crate) async fn red_diagram(&mut self, schema: Option<&str>) -> Result<Rows> {
        let scope = "n.nspname = coalesce($1, current_schema())";
        let keys = self.red_constraints(scope, &[schema]).await?;
        let mut rows = self
            .fetch_with(
                &format!(
                    "select 'c', n.nspname || '.' || c.relname, a.attname::text, format_type(a.atttypid, a.atttypmod), \
                     'false', case when a.attnotnull then 'false' else 'true' end, \
                     case when c.relkind = 'v' then 'true' else 'false' end, a.attnum::varchar \
                     from pg_class c join pg_namespace n on n.oid = c.relnamespace \
                     join pg_attribute a on a.attrelid = c.oid and a.attnum > 0 and not a.attisdropped \
                     where c.relkind in ('r', 'v') and {scope}"
                ),
                &[schema],
            )
            .await?;
        for r in &mut rows {
            let primary = keys.iter().any(|k| {
                k.kind == 'p'
                    && r[1].as_ref() == Some(&k.table)
                    && r[2].as_ref().is_some_and(|name| k.columns.contains(name))
            });
            r[4] = Some(primary.to_string());
        }
        rows.extend(keys.into_iter().filter(|k| k.kind == 'f').map(|k| {
            let list = |v: Vec<String>| Some(v.join("\u{1f}"));
            let (columns, ref_columns) = (list(k.columns), list(k.ref_columns));
            vec![
                Some("f".into()),
                Some(k.table),
                Some(k.name),
                columns,
                Some(k.ref_table),
                ref_columns,
                None,
                Some("0".into()),
            ]
        }));
        Ok(rows)
    }

    /// The one cell a SHOW statement returns.
    async fn red_show(&mut self, sql: &str) -> Result<String> {
        let row = self.query(sql).await?.rows.into_iter().next();
        row.and_then(|mut r| r.pop().flatten()).ok_or(Error::Invalid("the server doesn't show this definition"))
    }

    /// A view's SELECT. SHOW VIEW gives only that for a plain view; a whole CREATE is cut down to it.
    pub(crate) async fn red_view_body(&mut self, view: &str) -> Result<String> {
        let shown = self.red_show(&format!("SHOW VIEW {}", self.table_ident(view))).await?;
        let shown = statement(&shown, "the view is empty")?;
        let whole = shown.get(..6).is_some_and(|w| w.eq_ignore_ascii_case("create"));
        Ok(if whole { sqlite_view_body(&shown).map(String::from).unwrap_or(shown) } else { shown })
    }

    /// A table's or view's CREATE statement, with its distribution and sort keys and its encodings.
    pub(crate) async fn red_ddl(&mut self, table: &str) -> Result<String> {
        let t = self.table_ident(table);
        if self.is_view(table).await? {
            return Ok(format!("CREATE VIEW {t} AS\n{};", self.red_view_body(table).await?));
        }
        let shown = self.red_show(&format!("SHOW TABLE {t}")).await?;
        Ok(format!("{};", statement(&shown, "the table has no definition")?))
    }

    async fn red_routines(&mut self, kind: ItemKind, name: &str) -> Result<Vec<Routine>> {
        let (schema, routine) = split(name);
        let rows = self
            .fetch_with(
                "select p.prooid::varchar, l.lanname::text, format_type(p.prorettype, null), \
                 case when p.provolatile = 'i' then 'IMMUTABLE' when p.provolatile = 's' then 'STABLE' else 'VOLATILE' end, \
                 p.prosrc, format_type(p.proargtypes[pos.i - 1], null), p.proargnames[pos.i] \
                 from pg_proc_info p join pg_namespace n on n.oid = p.pronamespace \
                 join pg_language l on l.oid = p.prolang \
                 left join generate_series(1, 64) pos(i) on pos.i <= p.pronargs \
                 where n.nspname = $1 and p.proname = $2 \
                 and case when p.prokind = 'p' then 'p' when p.prokind = 'f' then 'f' end = $3 \
                 order by p.prooid, pos.i",
                &[Some(schema), Some(routine), Some(if kind == ItemKind::Procedure { "p" } else { "f" })],
            )
            .await?;
        Ok(routines(rows))
    }

    /// The CREATE statement of each overload.
    pub(crate) async fn red_definitions(&mut self, kind: ItemKind, name: &str) -> Result<Vec<String>> {
        let t = self.table_ident(name);
        let mut out = vec![];
        for r in self.red_routines(kind, name).await? {
            out.push(if kind == ItemKind::Procedure {
                self.red_show(&format!("SHOW PROCEDURE {t}({})", r.signature())).await?
            } else {
                r.create_function(&t)?
            });
        }
        Ok(out)
    }

    /// The argument types of each overload.
    pub(crate) async fn red_signatures(&mut self, kind: ItemKind, name: &str) -> Result<Vec<String>> {
        Ok(self.red_routines(kind, name).await?.iter().map(Routine::signature).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(cells: &[&str]) -> Vec<Option<String>> {
        cells.iter().map(|c| (!c.is_empty()).then(|| (*c).to_string())).collect()
    }

    #[test]
    fn constraints_should_gather_each_ones_columns_in_order() {
        let got = constraints(vec![
            row(&["s.a", "a_fk", "f", "x", "s.b", "p"]),
            row(&["s.a", "a_fk", "f", "y", "s.b", "q"]),
            row(&["s.a", "a_pkey", "p", "id", "", ""]),
            row(&["s.b", "a_pkey", "p", "id", "", ""]),
        ]);
        let named: Vec<_> = got.iter().map(|c| (c.table.as_str(), c.kind, c.columns.join(","))).collect();
        assert_eq!(named, [("s.a", 'f', "x,y".into()), ("s.a", 'p', "id".into()), ("s.b", 'p', "id".into())]);
        assert_eq!((got[0].ref_table.as_str(), got[0].ref_columns.join(",").as_str()), ("s.b", "p,q"));
        assert_eq!(got[1].ref_columns, Vec::<String>::new());
    }

    #[test]
    fn routines_should_split_overloads_and_write_a_functions_create() {
        let got = routines(vec![
            row(&["1", "sql", "integer", "STABLE", " select $1 ", "integer", ""]),
            row(&["2", "plpythonu", "integer", "IMMUTABLE", "\nreturn a\n", "integer", "a"]),
            row(&["2", "plpythonu", "integer", "IMMUTABLE", "\nreturn a\n", "character varying", "b"]),
            row(&["3", "exfunc", "integer", "VOLATILE", "arn", "", ""]),
        ]);
        let signatures: Vec<_> = got.iter().map(Routine::signature).collect();
        assert_eq!(signatures, ["integer", "integer, character varying", ""]);
        assert_eq!(
            got[0].create_function("\"s\".\"f\"").unwrap(),
            "CREATE OR REPLACE FUNCTION \"s\".\"f\"(integer)\nRETURNS integer\nSTABLE\nAS $$ select $1 $$ LANGUAGE sql"
        );
        assert!(got[1].create_function("f").unwrap().contains("f(\"a\" integer, \"b\" character varying)"));
        assert!(got[2].create_function("f").is_err(), "its code isn't in the database");
    }

    #[test]
    fn values_should_go_to_text_and_back_by_their_type() {
        assert_eq!(text_expr("\"b\"", "boolean"), "case when \"b\" then 'true' when not \"b\" then 'false' end");
        assert_eq!(text_expr("c", "character varying(256)"), "c", "a cast could cut the text");
        assert_eq!(text_expr("c", "integer"), "c::varchar");
        assert_eq!(text_expr("c", "binary varying(64)"), "chr(92) || 'x' || to_hex(c)");
        assert_eq!(from_text("$1", "binary varying(64)"), "from_hex(replace($1, chr(92) || 'x', ''))");
        assert_eq!(from_text("$1", "super"), "json_parse($1)");
        assert_eq!(from_text("$1", "integer"), "$1");
        assert!(is_identity("\"identity\"(1, 0, '1,1'::text)") && is_identity("default_identity(1, 0, '1,1'::text)"));
        assert!(!is_identity("'identity'::character varying"));
    }

    /// Stand-ins for the views and functions Postgres lacks, ahead of `pg_catalog` in the search path, and a `version()`
    /// that makes the driver take the server for Redshift.
    const STAND_IN: &str = r"
        create schema rs;
        create function rs.version() returns text language sql as $$select 'PostgreSQL 8.0.2 on x, Redshift 1.0.1'::text$$;
        create function rs.to_hex(bytea) returns text language sql as $$select encode($1, 'hex')$$;
        create function rs.from_hex(text) returns bytea language sql as $$select decode($1, 'hex')$$;
        create view rs.svv_tables as select * from information_schema.tables;
        create view rs.svv_columns as select table_schema, table_name, column_name, ordinal_position, column_default,
          is_nullable, case when data_type = 'bytea' then 'binary varying' else data_type end as data_type,
          character_maximum_length, numeric_precision, numeric_scale from information_schema.columns;
        create view rs.svv_mv_info as select 'shop'::char(128) as schema_name, 'recent'::char(128) as name;
        create view rs.svv_table_info as select 'shop'::text as schema, 'orders'::text as table, 2::bigint as size,
          7::numeric(38,0) as estimated_visible_rows, now()::timestamp as create_time;
        create view rs.pg_proc_info as select oid as prooid, * from pg_proc;
        create view rs.stv_sessions as select pid as process, usename::char(50) as user_name, datname::char(50) as db_name,
          backend_start::timestamp as starttime from pg_stat_activity where backend_type = 'client backend';
        create view rs.stv_recents as select pid, 'Running'::char(20) as status, query_start::timestamp as starttime,
          query::char(600) as query from pg_stat_activity;
        create schema shop;
        create table shop.people (id int primary key, nick varchar(20) not null unique, ok boolean, pic bytea);
        create table shop.orders (id int, line int, person int references shop.people (id), total numeric(8,2) default 1,
          primary key (line, id));
        create view shop.recent as select * from shop.orders;
        create view shop.plain as select * from shop.orders;
        create function shop.twice(int) returns int stable language sql as $$ select $1 * 2 $$;
        create function shop.twice(a text, b int) returns text immutable language sql as $$ select a $$;
        comment on table shop.people is 'who';
        insert into shop.people values (1, 'ann', true, decode('6162', 'hex')), (2, 'bo_b', false, null);
    ";

    /// Runs each query for real on a Postgres that says it is Redshift. It shows that the SQL is valid and its rows are
    /// read well, not how Redshift itself answers.
    #[test]
    #[ignore = "needs a local Postgres"]
    fn local_postgres_standing_in_should_answer_every_redshift_query() {
        use crate::connect::tls::Tls;
        use crate::sql::browse::Browse;
        use crate::sql::db::{Engine, Options};
        const DB: &str = "tm_redshift_test";
        tauri::async_runtime::block_on(async {
            let open = |db: &'static str| async move {
                let url = format!("postgres://postgres@127.0.0.1:5432/{db}");
                Conn::open(Engine::Postgres, &url, None, &Tls::default(), &Options::default(), None).await.unwrap()
            };
            let mut admin = open("postgres").await;
            admin.query(&format!("drop database if exists {DB} with (force)")).await.unwrap();
            admin.query(&format!("create database {DB}")).await.unwrap();
            open(DB).await.query(STAND_IN).await.unwrap();
            admin.query(&format!("alter database {DB} set search_path = rs, pg_catalog, public")).await.unwrap();
            let mut c = open(DB).await;
            assert_eq!(c.dialect(), Dialect::Red);
            assert_eq!(c.server_version().await.unwrap(), "Redshift 1.0.1");

            assert!(c.tables(false).await.unwrap().contains(&"shop.people".to_string()));
            assert!(c.tables(true).await.unwrap().contains(&"pg_catalog.pg_class".to_string()));
            assert!(c.schema().await.unwrap().contains(&("shop.people".into(), "nick".into())));
            let items = c.items(false).await.unwrap();
            for (kind, name) in [
                (ItemKind::Schema, "shop"),
                (ItemKind::Matview, "shop.recent"),
                (ItemKind::View, "shop.plain"),
                (ItemKind::Function, "shop.twice"),
            ] {
                assert_eq!(items.iter().filter(|i| i.kind == kind && i.name == name).count(), 1, "{name}");
            }

            let columns = c.columns("shop.orders").await.unwrap();
            let got: Vec<_> = columns.iter().map(|x| (x.name.as_str(), x.data_type.as_str(), x.primary)).collect();
            assert_eq!(
                got,
                [
                    ("id", "integer", true),
                    ("line", "integer", true),
                    ("person", "integer", false),
                    ("total", "numeric(8,2)", false)
                ]
            );
            let s = c.structure("shop.orders").await.unwrap();
            assert_eq!(s.indexes[0].columns, ["line", "id"], "in the key's order");
            assert_eq!(
                (s.foreign_keys[0].ref_table.as_str(), s.foreign_keys[0].ref_columns[0].as_str()),
                ("shop.people", "id")
            );
            let s = c.structure("shop.people").await.unwrap();
            assert_eq!((s.comment.as_deref(), s.columns[0].primary, s.indexes.len()), (Some("who"), true, 2));
            assert!(c.structure("shop.none").await.is_err());
            let o = c.overview("shop.orders").await.unwrap();
            assert_eq!((o.rows, o.bytes), (Some(7), Some(2_097_152)));
            let d = c.diagram(Some("shop")).await.unwrap();
            assert_eq!((d.tables.len(), d.links.len()), (4, 1));
            assert!(d.tables.iter().any(|t| t.name == "shop.plain" && t.view));

            let req: Browse = serde_json::from_value(serde_json::json!({
                "table": "shop.people", "combine": "and", "sort": [{ "column": "id", "desc": false }], "limit": 10,
                "offset": 0, "count": true, "identity": true,
                "filters": [{ "column": null, "op": "contains", "value": "tru", "value2": "" }],
            }))
            .unwrap();
            let select = c.select(&req).await.unwrap();
            assert!(!select.identity, "Redshift has no row identity");
            let page = c.fetch_with(&select.page(Dialect::Red, 10, 0), &select.bound()).await.unwrap();
            assert_eq!(page, [row(&["1", "ann", "true", "\\x6162"])]);
            assert_eq!(c.fetch_with(&select.count, &select.bound()).await.unwrap(), [row(&["1"])]);

            let changes = serde_json::from_value(serde_json::json!({
                "updates": [{ "key": [["id", "2"]], "set": [["pic", "\\x6364"], ["ok", "true"]] }],
            }))
            .unwrap();
            assert_eq!(c.save_rows("shop.people", &changes).await.unwrap(), 1);
            let saved = c.fetch_with("select encode(pic, 'escape') from shop.people where id = 2", &[]).await.unwrap();
            assert_eq!(saved, [row(&["cd"])]);

            let defs = c.routine_definitions(ItemKind::Function, "shop.twice").await.unwrap();
            assert_eq!(defs.len(), 2);
            assert!(defs[1].contains("(\"a\" text, \"b\" integer)\nRETURNS text\nIMMUTABLE"), "{}", defs[1]);
            let drops = c.drop_item_sql(ItemKind::Function, "shop.twice", false).await.unwrap();
            assert_eq!(drops[0], "DROP FUNCTION \"shop\".\"twice\"(integer)");
            assert!(c.is_view("shop.plain").await.unwrap() && !c.is_view("shop.people").await.unwrap());
            assert!(c.query(PROCESSES).await.unwrap().rows.iter().all(|r| r[0].is_some()));

            drop(c);
            admin.query(&format!("drop database {DB} with (force)")).await.unwrap();
        });
    }
}
