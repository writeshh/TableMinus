//! Snowflake's own catalog queries. `SHOW` and `DESCRIBE` answer without a running warehouse, which a query of
//! `INFORMATION_SCHEMA` needs, so opening a table's structure costs no credits. Tables are `SCHEMA.TABLE`.
// ponytail: SHOW stops at 10,000 rows, so a larger database lists partly; page with `LIMIT … FROM '<name>'` then.

use crate::error::{Error, Result};
use crate::sql::catalog::{Item, ItemKind, Overview};
use crate::sql::db::{Column, Conn, Dialect};
use crate::sql::structure::{ColumnInfo, ForeignKeyInfo, IndexInfo, Structure};
use std::collections::{BTreeSet, HashMap, HashSet};

/// A row by its column names; NULLs are left out.
type Row = HashMap<String, String>;

pub const SESSIONS: &str = "Snowflake's running queries are in INFORMATION_SCHEMA.QUERY_HISTORY(), in a SQL tab";
pub const USERS: &str = "Snowflake users and roles are managed with CREATE USER and GRANT, in a SQL tab";
pub const BACKUP: &str = "Snowflake keeps its own history (Time Travel); copy data out with COPY INTO, in a SQL tab";
pub const NO_INDEXES: &str =
    "Snowflake tables have no indexes; keys are kept as hints, so set a primary key or a clustering key in a SQL tab";

fn get(row: &Row, key: &str) -> String {
    row.get(key).cloned().unwrap_or_default()
}

fn full_name(row: &Row, schema: &str, name: &str) -> String {
    format!("{}.{}", get(row, schema), get(row, name))
}

fn split(name: &str) -> (&str, &str) {
    name.split_once('.').unwrap_or(("PUBLIC", name))
}

/// `name` in the schema of `table`, unless it names one: Snowflake puts a bare name in the session's schema.
pub fn beside(table: &str, name: &str) -> String {
    if name.contains('.') { name.to_string() } else { format!("{}.{name}", split(table).0) }
}

/// A type as `SHOW COLUMNS` gives it (JSON), written as SQL.
fn sql_type(json: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
    match v["type"].as_str().unwrap_or(json) {
        "FIXED" => format!("NUMBER({},{})", v["precision"], v["scale"]),
        "REAL" => "FLOAT".into(),
        "TEXT" => format!("VARCHAR({})", v["length"]),
        other => other.to_string(),
    }
}

/// An identity column's default, as `DESCRIBE` writes it.
fn is_identity(default: &str) -> bool {
    default.starts_with("IDENTITY") || default.starts_with("AUTOINCREMENT")
}

/// One key (primary, unique or foreign): name, table, columns, and for a foreign key what it references.
#[derive(Debug, Default, PartialEq)]
struct Key {
    name: String,
    table: String,
    columns: Vec<String>,
    ref_table: String,
    ref_columns: Vec<String>,
    on_update: String,
    on_delete: String,
}

/// Puts the rows of `SHOW … KEYS`, one per column, together.
fn keys(mut rows: Vec<Row>, foreign: bool) -> Vec<Key> {
    rows.sort_by_cached_key(|r| get(r, "key_sequence").parse::<u32>().unwrap_or_default());
    let mut out: Vec<Key> = vec![];
    for r in rows {
        let (table, name, column) = if foreign {
            (full_name(&r, "fk_schema_name", "fk_table_name"), get(&r, "fk_name"), get(&r, "fk_column_name"))
        } else {
            (full_name(&r, "schema_name", "table_name"), get(&r, "constraint_name"), get(&r, "column_name"))
        };
        let at = out.iter().position(|k| k.table == table && k.name == name).unwrap_or_else(|| {
            let ref_table = if foreign { full_name(&r, "pk_schema_name", "pk_table_name") } else { String::new() };
            let (on_update, on_delete) = (get(&r, "update_rule"), get(&r, "delete_rule"));
            out.push(Key { name, table, ref_table, on_update, on_delete, ..Key::default() });
            out.len() - 1
        });
        out[at].columns.push(column);
        if foreign {
            out[at].ref_columns.push(get(&r, "pk_column_name"));
        }
    }
    out
}

/// What `GET_DDL` returned for `kind` as a `create` statement (`CREATE`, or `CREATE OR REPLACE`) for `name`, an
/// identifier with its schema: it writes `create or replace` always, and leaves the schema out.
fn qualified(ddl: &str, create: &str, kind: &str, name: &str) -> String {
    let ddl = ddl.trim().trim_end_matches(';').trim_end();
    let upper = ddl.to_ascii_uppercase();
    let found = upper.find(&format!(" {kind} ")).map(|at| at + kind.len() + 2);
    let (Some(rest), Some(at)) = (upper.strip_prefix("CREATE OR REPLACE"), found) else { return ddl.to_string() };
    let words = &rest[..rest.find(&format!(" {kind} ")).unwrap_or(0)]; // TRANSIENT, SECURE…
    let tail = &ddl[at..];
    let end = if tail.starts_with('"') {
        let mut quotes = tail.match_indices('"').skip(1).map(|(i, _)| i).peekable();
        loop {
            match quotes.next() {
                Some(i) if quotes.peek() == Some(&(i + 1)) => _ = quotes.next(), // a doubled quote
                Some(i) => break i + 1,
                None => break tail.len(),
            }
        }
    } else {
        tail.find(|c: char| c == '(' || c.is_whitespace()).unwrap_or(tail.len())
    };
    format!("{create}{words} {kind} {name}{}", &tail[end..])
}

/// A routine's argument types from `SHOW`'s `NAME(NUMBER, DEFAULT VARCHAR) RETURN NUMBER`.
fn argument_types(shown: &str) -> String {
    let inside = shown.split_once('(').map_or("", |(_, r)| r);
    let inside = inside.split_once(") RETURN").map_or(inside, |(a, _)| a);
    inside.trim().split(", ").map(|a| a.strip_prefix("DEFAULT ").unwrap_or(a)).collect::<Vec<_>>().join(", ")
}

impl Conn {
    async fn snow_show(&mut self, sql: &str) -> Result<Vec<Row>> {
        let r = self.query(sql).await?;
        let names = r.columns;
        Ok(r.rows
            .into_iter()
            .map(|row| names.iter().cloned().zip(row).filter_map(|(k, v)| Some((k, v?))).collect())
            .collect())
    }

    /// The current database's tables and views: name and kind. None without a current database.
    async fn snow_objects(&mut self) -> Result<Vec<(String, String)>> {
        if self.current_database().await?.is_none() {
            return Ok(vec![]);
        }
        let rows = self.snow_show("show terse objects in database").await?;
        let mut out: Vec<_> = rows.iter().map(|r| (full_name(r, "schema_name", "name"), get(r, "kind"))).collect();
        out.sort();
        Ok(out)
    }

    pub(crate) async fn snow_databases(&mut self) -> Result<Vec<String>> {
        let mut names: Vec<_> = self.snow_show("show databases").await?.iter().map(|r| get(r, "name")).collect();
        names.sort();
        Ok(names)
    }

    pub(crate) async fn snow_tables(&mut self) -> Result<Vec<String>> {
        let user = |name: &String| !name.starts_with("INFORMATION_SCHEMA.");
        Ok(self.snow_objects().await?.into_iter().map(|(name, _)| name).filter(user).collect())
    }

    /// Every column in the current database, for autocomplete.
    pub(crate) async fn snow_schema(&mut self) -> Result<Vec<(String, String)>> {
        if self.current_database().await?.is_none() {
            return Ok(vec![]);
        }
        let rows = self.snow_show("show columns in database").await?;
        Ok(rows
            .iter()
            .filter(|r| get(r, "schema_name") != "INFORMATION_SCHEMA")
            .map(|r| (full_name(r, "schema_name", "table_name"), get(r, "column_name")))
            .collect())
    }

    pub(crate) async fn snow_items(&mut self) -> Result<Vec<Item>> {
        if self.current_database().await?.is_none() {
            return Ok(vec![]);
        }
        let mut found = BTreeSet::new();
        for r in self.snow_show("show terse schemas in database").await? {
            found.insert((0, get(&r, "name")));
        }
        for r in self.snow_show("show views in database").await? {
            let kind = if get(&r, "is_materialized") == "true" { 2 } else { 1 };
            found.insert((kind, full_name(&r, "schema_name", "name")));
        }
        for (n, what) in [(3, "user functions"), (4, "procedures"), (5, "sequences")] {
            // A role may see the tables and not these.
            for r in self.snow_show(&format!("show {what} in database")).await.unwrap_or_default() {
                // Snowflake's own procedures have no schema.
                if !get(&r, "schema_name").is_empty() {
                    found.insert((n, full_name(&r, "schema_name", "name")));
                }
            }
        }
        let kinds = [
            ItemKind::Schema,
            ItemKind::View,
            ItemKind::Matview,
            ItemKind::Function,
            ItemKind::Procedure,
            ItemKind::Sequence,
        ];
        let system = |name: &str| name == "INFORMATION_SCHEMA" || name.starts_with("INFORMATION_SCHEMA.");
        Ok(found
            .into_iter()
            .filter(|(_, name)| !system(name))
            .map(|(kind, name)| Item { kind: kinds[kind], name })
            .collect())
    }

    async fn snow_describe(&mut self, table: &str) -> Result<Vec<ColumnInfo>> {
        let rows = self.snow_show(&format!("describe table {}", self.table_ident(table))).await?;
        Ok(rows
            .iter()
            .map(|r| {
                let default = r.get("default").filter(|d| !d.is_empty());
                let auto_increment = default.is_some_and(|d| is_identity(d));
                ColumnInfo {
                    name: get(r, "name"),
                    data_type: get(r, "type"),
                    nullable: get(r, "null?") == "Y",
                    default: default.filter(|_| !auto_increment).cloned(),
                    comment: r.get("comment").filter(|c| !c.is_empty()).cloned(),
                    auto_increment,
                    primary: get(r, "primary key") == "Y",
                    generated: get(r, "kind") == "VIRTUAL_COLUMN" || r.get("expression").is_some_and(|e| !e.is_empty()),
                    ..ColumnInfo::default()
                }
            })
            .collect())
    }

    pub(crate) async fn snow_columns(&mut self, table: &str) -> Result<Vec<Column>> {
        let column = |c: ColumnInfo| Column {
            name: c.name,
            data_type: c.data_type,
            nullable: c.nullable,
            default: c.default,
            primary: c.primary,
        };
        Ok(self.snow_describe(table).await?.into_iter().map(column).collect())
    }

    async fn snow_keys(&mut self, kind: &str, scope: &str) -> Result<Vec<Key>> {
        Ok(keys(self.snow_show(&format!("show {kind} keys in {scope}")).await?, kind == "imported"))
    }

    /// `SHOW TABLES`' row for `table`; None for a view.
    async fn snow_table(&mut self, table: &str) -> Result<Option<Row>> {
        let (schema, name) = split(table);
        let d = Dialect::Snow;
        let pattern = name.replace('\\', "\\\\").replace('_', "\\_").replace('%', "\\%");
        let sql = format!("show tables like {} in schema {}", d.literal(&pattern), d.ident(schema));
        Ok(self.snow_show(&sql).await?.into_iter().find(|r| get(r, "name") == name)) // LIKE ignores case
    }

    pub(crate) async fn snow_is_view(&mut self, table: &str) -> Result<bool> {
        Ok(self.snow_objects().await?.iter().any(|(name, kind)| name == table && kind.contains("VIEW")))
    }

    pub(crate) async fn snow_structure(&mut self, table: &str) -> Result<Structure> {
        let columns = self.snow_describe(table).await?;
        let (mut indexes, mut foreign_keys, mut comment) = (vec![], vec![], None);
        if let Some(row) = self.snow_table(table).await? {
            comment = row.get("comment").filter(|c| !c.is_empty()).cloned();
            let scope = format!("table {}", self.table_ident(table));
            for kind in ["primary", "unique"] {
                indexes.extend(self.snow_keys(kind, &scope).await?.into_iter().map(|k| IndexInfo {
                    name: k.name,
                    columns: k.columns,
                    unique: true,
                    primary: kind == "primary",
                    method: None,
                    constraint: true,
                }));
            }
            foreign_keys.extend(self.snow_keys("imported", &scope).await?.into_iter().map(|k| ForeignKeyInfo {
                name: k.name,
                columns: k.columns,
                ref_table: k.ref_table,
                ref_columns: k.ref_columns,
                on_update: k.on_update,
                on_delete: k.on_delete,
            }));
        }
        Ok(Structure { columns, indexes, foreign_keys, checks: vec![], triggers: vec![], comment, options: None })
    }

    pub(crate) async fn snow_overview(&mut self, table: &str) -> Result<Overview> {
        let row = self.snow_table(table).await?.unwrap_or_default();
        let number = |key: &str| row.get(key).and_then(|n| n.parse().ok());
        Ok(Overview {
            rows: number("rows"),
            estimated: false,
            bytes: number("bytes"),
            created: row.get("created_on").cloned(),
        })
    }

    /// The diagram's rows, as `diagram.rs` describes them.
    pub(crate) async fn snow_diagram(&mut self, schema: Option<&str>) -> Result<Vec<Vec<Option<String>>>> {
        let schema = match schema {
            Some(s) => s.to_string(),
            None => match self.query("select current_schema()").await?.rows.pop().and_then(|mut r| r.pop().flatten()) {
                Some(s) => s,
                None => return Ok(vec![]),
            },
        };
        let scope = format!("schema {}", self.ident(&schema));
        let shown = self.snow_objects().await?;
        let views: HashSet<String> =
            shown.into_iter().filter(|(_, kind)| kind.contains("VIEW")).map(|(name, _)| name).collect();
        let primary = self.snow_keys("primary", &scope).await?;
        let columns = self.snow_show(&format!("show columns in {scope}")).await?;
        let mut rows: Vec<Vec<Option<String>>> = columns
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let (table, column) = (full_name(r, "schema_name", "table_name"), get(r, "column_name"));
                let in_key = primary.iter().any(|k| k.table == table && k.columns.contains(&column));
                let nullable = get(r, "null?") != "NOT_NULL" && get(r, "null?") != "false";
                let view = views.contains(&table);
                let cells = [
                    "c".into(),
                    table,
                    column,
                    sql_type(&get(r, "data_type")),
                    in_key.to_string(),
                    nullable.to_string(),
                    view.to_string(),
                    i.to_string(),
                ];
                cells.into_iter().map(Some).collect()
            })
            .collect();
        rows.extend(self.snow_keys("imported", &scope).await?.into_iter().map(|k| {
            let list = |v: Vec<String>| v.join("\u{1f}");
            let mut row: Vec<_> =
                ["f".into(), k.table, k.name, list(k.columns), k.ref_table, list(k.ref_columns)].map(Some).into();
            row.extend([None, Some("0".into())]);
            row
        }));
        Ok(rows)
    }

    /// `object` is a name with its schema, and a routine's argument types.
    async fn snow_get_ddl(&mut self, kind: &str, object: &str) -> Result<String> {
        let rows = self.fetch_with("select get_ddl(?, ?)", &[Some(kind), Some(object)]).await?;
        rows.into_iter().next().and_then(|mut r| r.pop().flatten()).ok_or(Error::Invalid("no such object"))
    }

    pub(crate) async fn snow_ddl(&mut self, table: &str) -> Result<String> {
        let t = self.table_ident(table);
        let kind = if self.snow_is_view(table).await? { "VIEW" } else { "TABLE" };
        Ok(format!("{};", qualified(&self.snow_get_ddl(kind, &t).await?, "CREATE", kind, &t)))
    }

    /// The argument types of each routine of that name.
    pub(crate) async fn snow_signatures(&mut self, what: &str, name: &str) -> Result<Vec<String>> {
        let (schema, routine) = split(name);
        let listed = if what == "PROCEDURE" { "procedures" } else { "user functions" };
        let rows = self.snow_show(&format!("show {listed} in schema {}", self.ident(schema))).await?;
        Ok(rows
            .iter()
            .filter(|r| get(r, "name") == routine && get(r, "schema_name") == schema)
            .map(|r| argument_types(&get(r, "arguments")))
            .collect())
    }

    pub(crate) async fn snow_definitions(&mut self, what: &str, name: &str) -> Result<Vec<String>> {
        let t = self.table_ident(name);
        let mut out = vec![];
        for types in self.snow_signatures(what, name).await? {
            let ddl = self.snow_get_ddl(what, &format!("{t}({types})")).await?;
            out.push(qualified(&ddl, "CREATE OR REPLACE", what, &t));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::{Row, argument_types, beside, keys, qualified, sql_type};

    #[test]
    fn qualified_should_name_the_schema_and_not_replace_a_table() {
        let t = "\"S\".\"T\"";
        let table = "create or replace TRANSIENT TABLE T (\n\tID NUMBER(38,0)\n);";
        assert_eq!(
            qualified(table, "CREATE", "TABLE", t),
            "CREATE TRANSIENT TABLE \"S\".\"T\" (\n\tID NUMBER(38,0)\n)"
        );
        let quoted = "create or replace view \"a \"\"b\"\" (c\"(\n\tX\n) as select 1 as x;";
        assert_eq!(qualified(quoted, "CREATE", "VIEW", t), "CREATE VIEW \"S\".\"T\"(\n\tX\n) as select 1 as x");
        let f = "CREATE OR REPLACE FUNCTION \"F\"(\"X\" NUMBER(38,0))\nRETURNS NUMBER(38,0)\nAS 'x + 1';";
        assert_eq!(
            qualified(f, "CREATE OR REPLACE", "FUNCTION", "\"S\".\"F\""),
            "CREATE OR REPLACE FUNCTION \"S\".\"F\"(\"X\" NUMBER(38,0))\nRETURNS NUMBER(38,0)\nAS 'x + 1'"
        );
    }

    #[test]
    fn names_and_types_should_read_as_show_writes_them() {
        assert_eq!(argument_types("F(NUMBER, DEFAULT VARCHAR) RETURN TABLE (A NUMBER)"), "NUMBER, VARCHAR");
        assert_eq!(argument_types("P() RETURN VARCHAR"), "");
        assert_eq!(sql_type(r#"{"type":"FIXED","precision":10,"scale":2,"nullable":true}"#), "NUMBER(10,2)");
        assert_eq!(sql_type(r#"{"type":"TEXT","length":20}"#), "VARCHAR(20)");
        assert_eq!(sql_type(r#"{"type":"VARIANT","nullable":true}"#), "VARIANT");
        assert_eq!((beside("S.T", "U"), beside("S.T", "R.U")), ("S.U".into(), "R.U".into()));
    }

    #[test]
    fn keys_should_gather_a_keys_columns_in_order() {
        let row = |column: &str, to: &str, n: &str| -> Row {
            [
                ("fk_schema_name", "S"),
                ("fk_table_name", "PETS"),
                ("fk_name", "OWNER"),
                ("fk_column_name", column),
                ("pk_schema_name", "S"),
                ("pk_table_name", "PEOPLE"),
                ("pk_column_name", to),
                ("key_sequence", n),
                ("delete_rule", "CASCADE"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .into()
        };
        let found = keys(vec![row("B", "Y", "2"), row("A", "X", "1")], true);
        assert_eq!(found.len(), 1);
        assert_eq!(
            (&found[0].columns, &found[0].ref_columns),
            (&vec!["A".into(), "B".into()], &vec!["X".into(), "Y".into()])
        );
        assert_eq!((found[0].ref_table.as_str(), found[0].on_delete.as_str()), ("S.PEOPLE", "CASCADE"));
    }
}
