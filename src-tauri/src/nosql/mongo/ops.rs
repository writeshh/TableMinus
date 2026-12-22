//! The process list for `MongoDB`: the server's running operations (`currentOp`), and stopping one (`killOp`). The
//! process list window calls the same commands as for SQL engines (`sql/processes.rs`), which hand over to here.

use super::{Sessions, open_session};
use crate::connect::store::{self, Saved};
use crate::error::{Error, Result};
use crate::sql::db::{Engine, QueryResult};
use mongodb::bson::{Bson, Document, doc};
use tauri::{AppHandle, Manager};

/// The longest command text a row shows.
const COMMAND_CHARS: usize = 500;

/// The saved connection under session key `name` when it is a `MongoDB` one.
fn mongo_saved(app: &AppHandle, name: &str) -> Result<Option<Saved>> {
    let name = crate::saved_name(name);
    let saved = store::load(&crate::dir(app)?)?.into_iter().find(|c| c.name == name);
    Ok(saved.filter(|c| c.kind == Engine::Mongodb))
}

/// The workspace's session under `name`, opened like the workspace's when there is none (the launcher's Tools).
async fn session(app: &AppHandle, saved: Saved, name: &str) -> Result<tokio::sync::OwnedMutexGuard<super::Session>> {
    let sessions = app.state::<Sessions>();
    if sessions.existing(name).await.is_none() {
        let password = store::password_for(&saved).await?;
        let ssh_secret = if saved.ssh.is_some() { store::stored(store::Secret::Ssh, &saved.name)? } else { None };
        sessions.insert_new(name.to_string(), open_session(saved, password, ssh_secret, None).await?).await;
    }
    sessions.get(name).await
}

/// The running operations, minus the `currentOp` that lists them; None when `name` isn't a `MongoDB` connection.
pub async fn processes(app: &AppHandle, name: &str) -> Result<Option<QueryResult>> {
    let Some(saved) = mongo_saved(app, name)? else { return Ok(None) };
    let s = session(app, saved, name).await?;
    let reply = s.client.database("admin").run_command(doc! { "currentOp": 1 }).await?;
    Ok(Some(table(reply.get_array("inprog").map_err(|e| Error::Mongo(e.to_string()))?)))
}

fn table(ops: &[Bson]) -> QueryResult {
    let columns = ["Op", "Client", "User", "Seconds", "Type", "Namespace", "Command", "Description"];
    let text = |d: &Document, key: &str| match d.get(key) {
        None | Some(Bson::Null) => None,
        Some(Bson::String(s)) => Some(s.clone()),
        Some(v) => Some(v.clone().into_relaxed_extjson().to_string()),
    };
    let rows = ops
        .iter()
        .filter_map(Bson::as_document)
        .filter(|op| !op.get_document("command").is_ok_and(|c| c.contains_key("currentOp")))
        .map(|op| {
            let user = op.get_array("effectiveUsers").ok().and_then(|u| u.first()?.as_document()?.get_str("user").ok());
            let command: Option<String> = text(op, "command").map(|c| c.chars().take(COMMAND_CHARS).collect());
            vec![
                text(op, "opid"),
                text(op, "client").or_else(|| text(op, "client_s")),
                user.map(str::to_string),
                text(op, "secs_running"),
                text(op, "op"),
                text(op, "ns"),
                command,
                text(op, "desc"),
            ]
        })
        .collect();
    QueryResult { columns: columns.map(str::to_string).to_vec(), rows, ..QueryResult::default() }
}

/// Stops operation `id` with `killOp`; None when `name` isn't a `MongoDB` connection. An id is a number, or
/// `shard:number` through mongos.
pub async fn kill(app: &AppHandle, name: &str, id: &str) -> Result<Option<()>> {
    let Some(saved) = mongo_saved(app, name)? else { return Ok(None) };
    let op = op_id(id)?;
    let s = session(app, saved, name).await?;
    s.client.database("admin").run_command(doc! { "killOp": 1, "op": op }).await?;
    Ok(Some(()))
}

fn op_id(id: &str) -> Result<Bson> {
    if let Ok(n) = id.parse::<i64>() {
        return Ok(i32::try_from(n).map_or(Bson::Int64(n), Bson::Int32));
    }
    let sharded = id.split_once(':').is_some_and(|(shard, n)| {
        !shard.is_empty()
            && shard.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            && !n.is_empty()
            && n.bytes().all(|b| b.is_ascii_digit())
    });
    if sharded && id.len() <= 200 {
        Ok(Bson::String(id.to_string()))
    } else {
        Err(Error::Invalid("a MongoDB operation id is a number, or shard:number"))
    }
}

#[cfg(test)]
mod tests {
    use super::{op_id, table};
    use mongodb::bson::{Bson, doc};

    #[test]
    fn table_should_list_operations_but_not_the_one_listing_them() {
        let ops = [
            Bson::Document(doc! { "opid": 7, "client": "10.0.0.2:5000", "effectiveUsers": [{ "user": "ann" }],
            "secs_running": 12_i64, "op": "query", "ns": "app.pets", "command": { "find": "pets" }, "desc": "conn9" }),
            Bson::Document(doc! { "opid": 8, "op": "command", "command": { "currentOp": 1 } }),
        ];
        let r = table(&ops);
        assert_eq!(r.columns[0], "Op");
        assert_eq!(r.rows.len(), 1);
        let row: Vec<_> = r.rows[0].iter().map(|v| v.as_deref().unwrap_or("-")).collect();
        assert_eq!(row, ["7", "10.0.0.2:5000", "ann", "12", "query", "app.pets", r#"{"find":"pets"}"#, "conn9"]);
    }

    #[test]
    fn op_id_should_take_numbers_and_shard_ids_only() {
        assert_eq!(op_id("42").unwrap(), Bson::Int32(42));
        assert_eq!(op_id("5000000000").unwrap(), Bson::Int64(5_000_000_000));
        assert_eq!(op_id("shard-a:42").unwrap(), Bson::String("shard-a:42".into()));
        for bad in ["", "x", "a:b", ":1", "a b:1"] {
            assert!(op_id(bad).is_err(), "{bad}");
        }
    }
}
