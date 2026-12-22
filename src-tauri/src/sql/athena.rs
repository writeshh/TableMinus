//! Athena's catalog, from the Data Catalog's metadata rather than SQL, and its DDL. DDL is Hive's: names in backticks
//! and a backslash as the escape character, where queries take double quotes. Tables have no keys and no constraints.

use crate::error::{Error, Result};
use crate::sql::catalog::{Item, ItemKind, Overview};
use crate::sql::db::{Column, Conn, Dialect};
use crate::sql::ddl::{Change, ColumnDef, DbOp, TableOp};
use crate::sql::structure::{ColumnInfo, Structure};
use serde_json::Value;

pub const NO_KEYS: &str = "Athena tables have no indexes, keys, checks or triggers";
pub const SESSIONS: &str = "Athena's running queries are in the AWS console, under Recent queries";
pub const USERS: &str = "Athena access is managed in AWS IAM and Lake Formation";
pub const BACKUP: &str = "Athena's tables are files in Amazon S3; copy those, or use UNLOAD in a SQL tab";
pub const READ_ONLY: &str = "Athena changes rows only in Iceberg tables, with INSERT, UPDATE and DELETE in a SQL tab";
pub const IMPORT: &str = "Put the file in Amazon S3 and make a table over it with CREATE EXTERNAL TABLE, in a SQL tab";
const CREATE: &str = "a new Athena table needs its place in S3; write CREATE TABLE … LOCATION in a SQL tab";
pub const PLAIN: &str = "Athena columns have only a name, a type and a comment";

fn ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// A string in Hive's DDL. The quote is written by its code, so nothing that splits SQL at semicolons sees a string end.
fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\u0027").replace('\n', "\\n").replace('\r', "\\r"))
}

fn not_blank<'a>(text: &'a str, what: &'static str) -> Result<&'a str> {
    Some(text.trim()).filter(|t| !t.is_empty()).ok_or(Error::Invalid(what))
}

fn comment(c: &ColumnDef) -> Option<&str> {
    c.comment.as_deref().map(str::trim).filter(|c| !c.is_empty())
}

/// The table's columns, those it's partitioned by last, as queries show them.
fn fields(table: &Value) -> impl Iterator<Item = &Value> {
    let list = |key: &str| table[key].as_array().map_or_default(Vec::as_slice).iter();
    // An Iceberg table lists its partition columns among the others too.
    let twice = |k: &&Value| !list("Columns").any(|c| c["Name"] == k["Name"]);
    let keys: Vec<&Value> = list("PartitionKeys").filter(twice).collect();
    list("Columns").chain(keys)
}

fn text(v: &Value, key: &str) -> Option<String> {
    v[key].as_str().filter(|t| !t.is_empty()).map(String::from)
}

pub fn columns(table: &Value) -> Vec<Column> {
    fields(table)
        .map(|c| Column {
            name: text(c, "Name").unwrap_or_default(),
            data_type: text(c, "Type").unwrap_or_default(),
            nullable: true,
            default: None,
            primary: false,
        })
        .collect()
}

pub fn structure(table: &Value) -> Structure {
    let columns = fields(table)
        .map(|c| ColumnInfo {
            name: text(c, "Name").unwrap_or_default(),
            data_type: text(c, "Type").unwrap_or_default(),
            nullable: true,
            comment: text(c, "Comment"),
            ..ColumnInfo::default()
        })
        .collect();
    Structure {
        columns,
        indexes: vec![],
        foreign_keys: vec![],
        checks: vec![],
        triggers: vec![],
        comment: text(&table["Parameters"], "comment"),
        options: None,
    }
}

pub fn is_view(table: &Value) -> bool {
    table["TableType"].as_str().is_some_and(|t| t.contains("VIEW"))
}

/// The row count and size a Glue crawler or ANALYZE left with the table, where one ran.
pub fn overview(table: &Value) -> Overview {
    let number = |keys: [&str; 2]| keys.iter().find_map(|k| table["Parameters"][k].as_str()?.parse::<u64>().ok());
    #[expect(clippy::cast_possible_truncation, reason = "seconds since 1970, with a fraction")]
    let created = table["CreateTime"].as_f64().and_then(|t| chrono::DateTime::from_timestamp(t as i64, 0));
    Overview {
        rows: number(["numRows", "recordCount"]),
        estimated: true,
        bytes: number(["totalSize", "sizeKey"]),
        created: created.map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string()),
    }
}

/// The statements that make `changes` to `table`, the rename last.
pub fn alter_sql(table: &str, current: Option<&Structure>, changes: &[Change]) -> Result<Vec<String>> {
    let Some(current) = current else { return Err(Error::Invalid(CREATE)) };
    let t = ident(not_blank(table, "the table needs a name")?);
    let change = |from: &str, c: &ColumnDef| -> Result<String> {
        let (name, kind) =
            (not_blank(&c.name, "every column needs a name")?, not_blank(&c.data_type, "every column needs a type")?);
        let comment = literal(comment(c).unwrap_or_default());
        Ok(format!("ALTER TABLE {t} CHANGE COLUMN {} {} {kind} COMMENT {comment}", ident(from), ident(name)))
    };
    let (mut out, mut rename) = (vec![], None);
    for one in changes {
        match one {
            Change::AddColumn { column: c } | Change::ModifyColumn { column: c, .. }
                if c.primary
                    || c.auto_increment
                    || !c.nullable
                    || c.default.as_ref().is_some_and(|d| !d.trim().is_empty()) =>
            {
                return Err(Error::Invalid(PLAIN));
            }
            Change::AddColumn { column: c } => {
                let name = not_blank(&c.name, "every column needs a name")?;
                let kind = not_blank(&c.data_type, "every column needs a type")?;
                out.push(format!("ALTER TABLE {t} ADD COLUMNS ({} {kind})", ident(name)));
                if comment(c).is_some() {
                    out.push(change(name, c)?);
                }
            }
            Change::ModifyColumn { from, column } => {
                if !current.columns.iter().any(|c| &c.name == from) {
                    return Err(Error::Invalid("a changed column no longer exists; reopen the structure"));
                }
                out.push(change(from, column)?);
            }
            Change::DropColumn { name } => out.push(format!("ALTER TABLE {t} DROP COLUMN {}", ident(name))),
            Change::Rename { to } => {
                rename = Some(format!("ALTER TABLE {t} RENAME TO {}", ident(not_blank(to, "the table needs a name")?)));
            }
            Change::Comment { comment } => {
                let text = literal(comment.as_deref().unwrap_or_default().trim());
                out.push(format!("ALTER TABLE {t} SET TBLPROPERTIES ('comment' = {text})"));
            }
            _ => return Err(Error::Invalid(NO_KEYS)),
        }
    }
    out.extend(rename);
    Ok(out)
}

/// The statement for a table operation; `view` says whether the table is a view, for a drop.
pub fn op_sql(op: &TableOp, view: bool) -> Result<String> {
    let query = |name: &str| Dialect::Ath.ident(name);
    Ok(match op {
        TableOp::Rename { table, to } => {
            format!("ALTER TABLE {} RENAME TO {}", ident(table), ident(not_blank(to, "the table needs a name")?))
        }
        // In the place the workgroup keeps for it, as Parquet.
        TableOp::Clone { table, to, data } => format!(
            "CREATE TABLE {} AS SELECT * FROM {}{}",
            query(not_blank(to, "the copy needs a name")?),
            query(table),
            if *data { "" } else { " WITH NO DATA" }
        ),
        TableOp::Truncate { table, .. } => format!("DELETE FROM {}", query(table)), // Iceberg only
        TableOp::Drop { table, .. } if view => format!("DROP VIEW {}", query(table)),
        TableOp::Drop { table, .. } => format!("DROP TABLE {}", ident(table)),
        TableOp::ResetAutoIncrement { .. } => return Err(Error::Invalid(PLAIN)),
        TableOp::CreateSchema { .. } | TableOp::RenameSchema { .. } | TableOp::DropSchema { .. } => {
            return Err(Error::Invalid("Athena's schemas are its databases"));
        }
    })
}

pub fn database_sql(op: &DbOp) -> Result<String> {
    match op {
        DbOp::Create { name, .. } => {
            Ok(format!("CREATE DATABASE {}", ident(not_blank(name, "the database needs a name")?)))
        }
        DbOp::Rename { .. } => Err(Error::Invalid("Athena can't rename a database")),
        // CASCADE: like DROP DATABASE elsewhere, it takes the database's tables with it.
        DbOp::Drop { name } => Ok(format!("DROP DATABASE {} CASCADE", ident(name))),
    }
}

impl Conn {
    pub(crate) async fn athena_items(&mut self) -> Result<Vec<Item>> {
        let views = self.driver_tables().await?.into_iter().filter(|(_, kind)| kind.contains("VIEW"));
        Ok(views.map(|(name, _)| Item { kind: ItemKind::View, name }).collect())
    }

    /// SHOW CREATE's lines, each a row.
    pub(crate) async fn athena_ddl(&mut self, table: &str) -> Result<String> {
        let sql = if is_view(&self.describe(table).await?) {
            format!("SHOW CREATE VIEW {}", self.ident(table))
        } else {
            format!("SHOW CREATE TABLE {}", ident(table))
        };
        let lines = self.fetch_with(&sql, &[]).await?;
        let lines: Vec<String> = lines.into_iter().filter_map(|mut r| r.pop().flatten()).collect();
        Ok(format!("{};", lines.join("\n").trim_end()))
    }
}

/// The diagram's rows, as `diagram.rs` describes them: tables without links, since there are no keys.
pub fn diagram(tables: &[Value]) -> Vec<Vec<Option<String>>> {
    let cells = |t: &Value| {
        let (table, view) = (text(t, "Name").unwrap_or_default(), is_view(t));
        let row = move |(i, c): (usize, Column)| {
            [
                "c".into(),
                table.clone(),
                c.name,
                c.data_type,
                "false".into(),
                "true".into(),
                view.to_string(),
                i.to_string(),
            ]
            .map(Some)
            .into()
        };
        columns(t).into_iter().enumerate().map(row).collect::<Vec<_>>()
    };
    tables.iter().flat_map(cells).collect()
}

#[cfg(test)]
mod tests {
    use super::{alter_sql, database_sql, op_sql, structure};
    use crate::sql::ddl::{Change, DbOp, TableOp};
    use serde_json::{Value, json};

    fn changes(v: Value) -> Vec<Change> {
        serde_json::from_value(v).unwrap()
    }

    fn column(name: &str, kind: &str, comment: &str) -> Value {
        json!({
            "name": name, "data_type": kind, "nullable": true, "default": null, "primary": false,
            "auto_increment": false, "comment": comment,
        })
    }

    #[test]
    fn alter_should_be_written_as_hive_does() {
        let table = structure(&json!({ "Columns": [{ "Name": "a", "Type": "int" }] }));
        let sql = alter_sql(
            "my`t",
            Some(&table),
            &changes(json!([
                { "op": "rename", "to": "u" },
                { "op": "add_column", "column": column("b", "array<string>", "it's; \\") },
                { "op": "modify_column", "from": "a", "column": column("a2", "bigint", "") },
                { "op": "drop_column", "name": "c" },
            ])),
        )
        .unwrap();
        assert_eq!(
            sql,
            [
                "ALTER TABLE `my``t` ADD COLUMNS (`b` array<string>)",
                "ALTER TABLE `my``t` CHANGE COLUMN `b` `b` array<string> COMMENT 'it\\u0027s; \\\\'",
                "ALTER TABLE `my``t` CHANGE COLUMN `a` `a2` bigint COMMENT ''",
                "ALTER TABLE `my``t` DROP COLUMN `c`",
                "ALTER TABLE `my``t` RENAME TO `u`",
            ]
        );
        let mut required = column("b", "int", "");
        required["nullable"] = json!(false);
        let required = changes(json!([{ "op": "add_column", "column": required }]));
        assert!(alter_sql("t", Some(&table), &required).is_err());
        assert!(alter_sql("t", None, &[]).unwrap_err().to_string().contains("LOCATION"));
    }

    #[test]
    fn table_operations_should_quote_for_queries_and_for_ddl() {
        let op = |v: Value, view| op_sql(&serde_json::from_value::<TableOp>(v).unwrap(), view).unwrap();
        let drop = json!({ "op": "drop", "table": "t", "cascade": false, "ignore_fk": false });
        assert_eq!(op(drop.clone(), false), "DROP TABLE `t`");
        assert_eq!(op(drop, true), "DROP VIEW \"t\"");
        let clone = json!({ "op": "clone", "table": "t", "to": "u", "data": false });
        assert_eq!(op(clone, false), "CREATE TABLE \"u\" AS SELECT * FROM \"t\" WITH NO DATA");
        assert_eq!(database_sql(&DbOp::Drop { name: "d".into() }).unwrap(), "DROP DATABASE `d` CASCADE");
    }
}
