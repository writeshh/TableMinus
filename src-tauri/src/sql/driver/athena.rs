//! Amazon Athena through its JSON API, signed with Signature Version 4: `StartQueryExecution` runs a statement,
//! `GetQueryExecution` says when it's done, and `GetQueryResults` pages through its rows. Athena keeps results in S3,
//! in the workgroup's place or the connection's.
//!
//! A query is billed by the data it reads, so the databases, tables and columns come from the metadata calls
//! (`ListDatabases`, `ListTableMetadata`, `GetTableMetadata`), which cost nothing. The API keeps no session: the
//! current database lives here and goes along with every statement. There are no transactions.
// ponytail: GetQueryResults gives 1,000 rows a call, so a very large export is slow; read the CSV that Athena leaves
// in S3 then. Only the account's Glue Data Catalog is read; other catalogs need a name in the settings.

use super::http::{Endpoint, https_connector};
use super::mssql::percent_decode;
use super::snowflake::{Found, written_in};
use super::{Driver, Results, RowSink, Stopper, first_word, only_comments};
use crate::connect::tls::{Tls, TlsMode};
use crate::error::{Error, Result};
use crate::nosql::dynamo::sigv4;
use crate::sql::db::{CONNECT_TIMEOUT, Dialect, Engine};
use async_trait::async_trait;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use std::any::Any;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::sync::futures::Notified;

const CATALOG: &str = "AwsDataCatalog";
/// The most one answer may hold.
const MAX_ANSWER: usize = 64 * 1024 * 1024;
/// Rows asked for per page, the most the API gives.
const PAGE: u32 = 1000;
/// The first pause between two looks at a running query, and the longest.
const WAIT: (Duration, Duration) = (Duration::from_millis(100), Duration::from_secs(2));
/// A profile's keys are asked for again when they end within this many seconds.
const RENEW: i64 = 120;
/// Safe mode's bounds: Athena has no read-only transaction, so read-only rests on the app's parse of the SQL, as for
/// D1. These are comments, which [`Athena::one`] skips.
const READ_ONLY_ON: &str = "-- read-only on";
const READ_ONLY_OFF: &str = "-- read-only off";

type OnColumns<'a> = &'a mut (dyn FnMut(Vec<String>) -> Result<()> + Send);
type OnRow<'a> = &'a mut (dyn FnMut(Vec<Option<String>>) -> Result<bool> + Send);

pub struct Athena {
    endpoint: Endpoint,
    region: String,
    auth: Auth,
    database: Option<String>,
    workgroup: Option<String>,
    /// Where results go, `s3://bucket/path/`; None leaves it to the workgroup.
    output: Option<String>,
    cancel: Arc<Notify>,
}

enum Auth {
    Keys(sigv4::Keys),
    /// A profile of the AWS CLI, with the keys it gave last and when they end (seconds since 1970).
    Profile(String, Option<(sigv4::Keys, i64)>),
}

fn is_local(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

/// The host an `athena://` URL means: a region alone is that region's endpoint.
pub fn host(u: &url::Url) -> String {
    let host = u.host_str().unwrap_or_default();
    if is_local(host) || host.contains('.') {
        return host.to_string();
    }
    let cn = if host.starts_with("cn-") { ".cn" } else { "" };
    format!("athena.{host}.amazonaws.com{cn}")
}

/// The region requests are signed for: the label after `athena` (or `athena-fips`) in the host, or `?region=`.
fn region(u: &url::Url, host: &str) -> Result<String> {
    let mut labels = host.split('.').skip_while(|l| !l.starts_with("athena"));
    let named = u.query_pairs().find(|(k, _)| k == "region").map(|(_, v)| v.into_owned());
    named.or_else(|| labels.nth(1).map(String::from)).ok_or(Error::Invalid(
        "enter the AWS region, e.g. us-east-1, or an endpoint such as athena.us-east-1.amazonaws.com",
    ))
}

/// One setting of `profile` in the text of `~/.aws/credentials` or `~/.aws/config`, where sections are `[name]` or
/// `[profile name]`.
fn setting(text: &str, profile: &str, key: &str) -> Option<String> {
    let mut here = false;
    for line in text.lines() {
        if let Some(name) = line.trim_end().strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            let name = name.trim();
            here = name.strip_prefix("profile ").map_or(name, str::trim) == profile;
        } else if let Some((k, v)) = line.split_once('=').filter(|_| here)
            && k.trim().eq_ignore_ascii_case(key)
        {
            return Some(v.trim().to_string());
        }
    }
    None
}

/// `profile`'s own keys in the files' texts; None when it gets them another way (a role, SSO, a program).
fn kept_keys(files: &[String], profile: &str) -> Option<sigv4::Keys> {
    let find = |text: &String, key: &str| setting(text, profile, key);
    if files.iter().any(|f| find(f, "role_arn").is_some()) {
        return None;
    }
    files.iter().find_map(|f| {
        Some(sigv4::Keys {
            id: find(f, "aws_access_key_id")?,
            secret: find(f, "aws_secret_access_key")?.into(),
            token: find(f, "aws_session_token").map(SecretString::from),
        })
    })
}

/// What `aws configure export-credentials --format process` prints: keys, and when they end.
fn exported_keys(json: &[u8]) -> Option<(sigv4::Keys, i64)> {
    let v: Value = serde_json::from_slice(json).ok()?;
    let text = |key: &str| v[key].as_str().map(String::from);
    let until = text("Expiration").and_then(|t| chrono::DateTime::parse_from_rfc3339(&t).ok());
    let keys = sigv4::Keys {
        id: text("AccessKeyId")?,
        secret: text("SecretAccessKey")?.into(),
        token: text("SessionToken").map(SecretString::from),
    };
    Some((keys, until.map_or(i64::MAX, |t| t.timestamp())))
}

async fn profile_keys(profile: &str) -> Result<(sigv4::Keys, i64)> {
    let mut files = vec![];
    for (env, path) in [("AWS_SHARED_CREDENTIALS_FILE", "~/.aws/credentials"), ("AWS_CONFIG_FILE", "~/.aws/config")] {
        let path = std::env::var(env).unwrap_or_else(|_| path.into());
        files.push(tokio::fs::read_to_string(crate::connect::ssh::expand_home(&path)?).await.unwrap_or_default());
    }
    if let Some(keys) = kept_keys(&files, profile) {
        return Ok((keys, 0)); // read again for each request, since a tool may write new ones
    }
    // Roles, SSO and credential programs are the AWS CLI's to work out. The name goes in the environment, so the shell
    // reads nothing of it as code.
    let command = r#"aws configure export-credentials --format process --profile="$TABLEMINUS_AWS_PROFILE""#;
    let printed = crate::sql::db::run_shell(command, CONNECT_TIMEOUT, &[("TABLEMINUS_AWS_PROFILE", profile)])
        .await
        .map_err(|why| Error::Server {
            engine: "Athena",
            message: format!("no keys for the AWS profile {profile}: the AWS CLI (version 2.13 or later) {why}"),
        })?;
    exported_keys(&printed).ok_or(Error::Invalid("the AWS CLI printed no keys for this profile"))
}

/// The SQL that turns a text parameter `mark` into a value of `data_type`, a type as the Data Catalog writes it;
/// Athena compares no other type to a varchar.
pub fn from_text(mark: &str, data_type: &str) -> Result<String> {
    let lower = data_type.to_ascii_lowercase();
    let target = match lower.split(['(', '<']).next().unwrap_or_default().trim() {
        "string" | "varchar" | "char" | "" => return Ok(mark.to_string()),
        "binary" => return Ok(format!("from_hex({mark})")),
        "array" | "map" | "struct" | "uniontype" => {
            return Err(Error::Invalid("compare an array, map or struct with a raw SQL filter"));
        }
        "int" => "integer",
        "float" => "real",
        _ => &lower,
    };
    Ok(format!("cast({mark} as {target})"))
}

/// The column `c` (quoted) as text.
pub fn text_expr(c: &str, data_type: &str) -> String {
    let base = data_type.split(['(', '<']).next().unwrap_or_default().trim().to_ascii_lowercase();
    match base.as_str() {
        "array" | "map" | "struct" => format!("json_format(cast({c} as json))"),
        "binary" => format!("to_hex({c})"),
        _ => format!("cast({c} as varchar)"),
    }
}

/// The cells of one page of a result.
fn rows(answer: &Value) -> impl Iterator<Item = Vec<Option<String>>> + '_ {
    let rows = answer["ResultSet"]["Rows"].as_array().map_or_default(Vec::as_slice);
    // NULL is a cell without a value.
    let cells = |r: &Value| {
        r["Data"]
            .as_array()
            .map_or_default(|d| d.iter().map(|c| c["VarCharValue"].as_str().map(String::from)).collect())
    };
    rows.iter().map(cells)
}

impl Athena {
    /// Opens `athena://[key id@]region[/database][?profile=…&workgroup=…&output=s3://…]`; the region may be an
    /// endpoint's host. `secret` is the secret access key, which a profile doesn't need.
    pub async fn open(url: &str, secret: Option<&SecretString>, tls: &Tls, tunnel_port: Option<u16>) -> Result<Athena> {
        let u = url::Url::parse(url)?;
        let host = host(&u);
        let option = |key: &str| u.query_pairs().find(|(k, v)| k == key && !v.is_empty()).map(|(_, v)| v.into_owned());
        let id = percent_decode(u.username());
        let auth = match (option("profile"), id.is_empty()) {
            (Some(profile), _) => Auth::Profile(profile, None),
            (None, true) => return Err(Error::Invalid("enter an access key ID, or an AWS profile")),
            (None, false) => {
                let secret = secret.filter(|s| !s.expose_secret().is_empty()).cloned();
                let secret = secret.ok_or(Error::Invalid("enter the secret access key as the password"))?;
                Auth::Keys(sigv4::Keys { id, secret, token: None })
            }
        };
        let plain = is_local(&host) && tls.mode == TlsMode::Prefer && tunnel_port.is_none();
        let connector = if plain { None } else { https_connector(tls)? };
        if connector.is_none() && !is_local(&host) {
            return Err(Error::Invalid("Athena answers over HTTPS only; choose another SSL mode than Disable"));
        }
        let port = u.port().unwrap_or(if connector.is_some() { 443 } else { 80 });
        let mut c = Athena {
            region: region(&u, &host)?,
            endpoint: Endpoint::new("Athena", &host, port, connector, tunnel_port),
            auth,
            database: None,
            workgroup: option("workgroup"),
            output: option("output"),
            cancel: Arc::new(Notify::new()),
        };
        // Free, and says now whether the keys and the region are right.
        let known = c.databases().await?;
        let wanted = percent_decode(u.path().trim_matches('/')).to_lowercase(); // as the Data Catalog keeps names
        if wanted.is_empty() {
            c.database = known.iter().find(|d| *d == "default").or(known.first()).cloned();
        } else if known.contains(&wanted) {
            c.database = Some(wanted);
        } else {
            return Err(Error::Invalid("there is no such database in this region's Data Catalog"));
        }
        Ok(c)
    }

    async fn call(&mut self, action: &str, body: &Value) -> Result<Value> {
        if let Auth::Profile(name, kept) = &mut self.auth
            && kept.as_ref().is_none_or(|(_, until)| *until < chrono::Utc::now().timestamp() + RENEW)
        {
            *kept = Some(profile_keys(name).await?);
        }
        let keys = match &self.auth {
            Auth::Keys(keys) | Auth::Profile(_, Some((keys, _))) => keys,
            Auth::Profile(_, None) => return Err(Error::Invalid("the AWS profile has no keys")),
        };
        let body = body.to_string().into_bytes();
        let headers = sigv4::json_headers(
            &self.endpoint.host_header(),
            &format!("AmazonAthena.{action}"),
            "application/x-amz-json-1.1",
            keys,
            &self.region,
            "athena",
            &body,
        )?;
        let (status, bytes) = self.endpoint.post("/", &headers, body, MAX_ANSWER).await?;
        sigv4::answer(status, &bytes).map_err(|message| self.endpoint.error(message))
    }

    /// Every page of a metadata call's `list`.
    async fn all(&mut self, action: &str, mut body: Value, list: &str) -> Result<Vec<Value>> {
        body["CatalogName"] = json!(CATALOG);
        body["MaxResults"] = json!(50);
        if let Some(w) = &self.workgroup {
            body["WorkGroup"] = json!(w);
        }
        let mut out = vec![];
        loop {
            let mut page = self.call(action, &body).await?;
            if let Value::Array(items) = page[list].take() {
                out.extend(items);
            }
            match page["NextToken"].take() {
                Value::String(token) => body["NextToken"] = json!(token),
                _ => return Ok(out),
            }
        }
    }

    /// Starts `sql` and waits until it's done; returns its id and what kind of statement it was. A stop ends it on the
    /// server.
    async fn finish(&mut self, sql: &str, mut stop: Pin<&mut Notified<'_>>) -> Result<(String, String)> {
        let token: [u8; 16] = ring::rand::generate(&ring::rand::SystemRandom::new())
            .map_err(|_| Error::Invalid("the system gave no random numbers"))?
            .expose();
        let mut body = json!({ "QueryString": sql, "ClientRequestToken": sigv4::hex(&token) });
        body["QueryExecutionContext"] = json!({ "Catalog": CATALOG });
        if let Some(database) = &self.database {
            body["QueryExecutionContext"]["Database"] = json!(database);
        }
        if let Some(w) = &self.workgroup {
            body["WorkGroup"] = json!(w);
        }
        if let Some(output) = &self.output {
            body["ResultConfiguration"] = json!({ "OutputLocation": output });
        }
        // The request that starts it isn't stopped: only its answer says what to stop.
        let started = self.call("StartQueryExecution", &body).await?;
        let id = started["QueryExecutionId"].as_str().unwrap_or_default().to_string();
        let query = json!({ "QueryExecutionId": id });
        let mut pause = WAIT.0;
        loop {
            let run = tokio::select! {
                biased;
                () = stop.as_mut() => None,
                r = self.call("GetQueryExecution", &query) => Some(r?),
            };
            if let Some(run) = &run {
                let run = &run["QueryExecution"];
                match run["Status"]["State"].as_str().unwrap_or_default() {
                    "SUCCEEDED" => return Ok((id, run["StatementType"].as_str().unwrap_or_default().to_string())),
                    "CANCELLED" => return Err(Error::Cancelled),
                    "FAILED" => {
                        let why = run["Status"]["StateChangeReason"].as_str().unwrap_or("the query failed");
                        return Err(self.endpoint.error(why));
                    }
                    _ => {}
                }
            }
            let stopped = run.is_none()
                || tokio::select! {
                    () = stop.as_mut() => true,
                    () = tokio::time::sleep(pause) => false,
                };
            if stopped {
                // Best effort: the app stopped waiting either way.
                let _ = self.call("StopQueryExecution", &query).await;
                return Err(Error::Cancelled);
            }
            pause = (pause * 2).min(WAIT.1);
        }
    }

    /// Runs one statement and hands its rows to `on_row` (columns first); returns the rows it changed, for a statement
    /// that has no rows of its own.
    async fn one(
        &mut self,
        sql: &str,
        params: &[Option<&str>],
        on_columns: OnColumns<'_>,
        on_row: OnRow<'_>,
    ) -> Result<Option<u64>> {
        if only_comments(sql) {
            return Ok(None); // safe mode's bounds
        }
        let cancel = self.cancel.clone();
        let mut stop = std::pin::pin!(cancel.notified());
        let sql = written_in(Dialect::Ath, sql, params);
        let (id, kind) = self.finish(&sql, stop.as_mut()).await?;
        let word = first_word(&sql);
        let mut body = json!({ "QueryExecutionId": id, "MaxResults": PAGE });
        let mut first = true;
        loop {
            let answer = tokio::select! {
                () = stop.as_mut() => return Err(Error::Cancelled),
                r = self.call("GetQueryResults", &body) => r?,
            };
            if matches!(
                word.as_str(),
                "insert"
                    | "update"
                    | "delete"
                    | "merge"
                    | "create"
                    | "alter"
                    | "drop"
                    | "unload"
                    | "msck"
                    | "vacuum"
                    | "optimize"
            ) {
                return Ok(Some(answer["UpdateCount"].as_u64().unwrap_or(0)));
            }
            let mut skip = false;
            if first {
                let info =
                    answer["ResultSet"]["ResultSetMetadata"]["ColumnInfo"].as_array().map_or_default(Vec::as_slice);
                let names: Vec<String> =
                    info.iter().map(|c| c["Name"].as_str().unwrap_or_default().to_string()).collect();
                // A query's first row is its column names; SHOW and DESCRIBE have none.
                skip = (kind == "DML" || word == "explain")
                    && rows(&answer)
                        .next()
                        .is_some_and(|r| r.iter().map(Option::as_deref).eq(names.iter().map(|n| Some(n.as_str()))));
                on_columns(names)?;
                first = false;
            }
            for row in rows(&answer).skip(usize::from(skip)) {
                if !on_row(row)? {
                    return Ok(None);
                }
            }
            match answer["NextToken"].as_str() {
                Some(token) => body["NextToken"] = json!(token),
                None => return Ok(None),
            }
        }
    }
}

#[async_trait]
impl Driver for Athena {
    fn dialect(&self) -> Dialect {
        Dialect::Ath
    }

    async fn batch(&mut self, sql: &str) -> Result<()> {
        self.run(sql, &mut Results::new(Some(0))).await
    }

    async fn run(&mut self, sql: &str, out: &mut Results) -> Result<()> {
        for statement in crate::transfer::import::split(Engine::Athena, sql)? {
            let mut found = Found::new(&mut *out);
            let shared = std::sync::Mutex::new(&mut found);
            let lock = || shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let n = self.one(&statement, &[], &mut |names| lock().columns(names), &mut |row| lock().row(row)).await?;
            found.end(n);
        }
        Ok(())
    }

    async fn execute_with(&mut self, sql: &str, params: &[Option<&str>]) -> Result<u64> {
        Ok(self.one(sql, params, &mut |_| Ok(()), &mut |_| Ok(true)).await?.unwrap_or(0))
    }

    async fn fetch_with(&mut self, sql: &str, params: &[Option<&str>]) -> Result<Vec<Vec<Option<String>>>> {
        let mut rows = vec![];
        self.one(sql, params, &mut |_| Ok(()), &mut |r| {
            rows.push(r);
            Ok(true)
        })
        .await?;
        Ok(rows)
    }

    async fn stream(&mut self, sql: &str, params: &[Option<&str>], sink: &mut dyn RowSink) -> Result<()> {
        let sink = std::sync::Mutex::new(sink);
        let lock = || sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.one(sql, params, &mut |names| lock().columns(names), &mut |row| lock().row(row).map(|()| true))
            .await
            .map(|_| ())
    }

    /// Nothing: there is no connection to keep open, and a query costs money.
    async fn ping(&mut self) -> Result<()> {
        Ok(())
    }

    fn stopper(&self) -> Stopper {
        Stopper::Notify(self.cancel.clone())
    }

    fn read_only_bounds(&self) -> (&'static str, &'static str) {
        (READ_ONLY_ON, READ_ONLY_OFF)
    }

    fn database(&self) -> Option<String> {
        self.database.clone()
    }

    async fn use_database(&mut self, db: &str) -> Result<()> {
        if !self.databases().await?.iter().any(|d| d == db) {
            return Err(Error::Invalid("no such database in this region's Data Catalog"));
        }
        self.database = Some(db.to_string());
        Ok(())
    }

    async fn databases(&mut self) -> Result<Vec<String>> {
        let list = self.all("ListDatabases", json!({}), "DatabaseList").await?;
        let mut names: Vec<String> = list.iter().filter_map(|d| d["Name"].as_str().map(String::from)).collect();
        names.sort();
        Ok(names)
    }

    async fn list_tables(&mut self) -> Result<Vec<(String, String)>> {
        let text = |t: &Value, key: &str| t[key].as_str().unwrap_or_default().to_string();
        Ok(self.describe_all().await?.iter().map(|t| (text(t, "Name"), text(t, "TableType"))).collect())
    }

    /// The current database's tables and views as the Data Catalog has them, by name.
    async fn describe_all(&mut self) -> Result<Vec<Value>> {
        let Some(database) = self.database.clone() else { return Ok(vec![]) };
        let mut tables =
            self.all("ListTableMetadata", json!({ "DatabaseName": database }), "TableMetadataList").await?;
        tables.sort_by(|a, b| a["Name"].as_str().cmp(&b["Name"].as_str()));
        Ok(tables)
    }

    async fn describe(&mut self, table: &str) -> Result<Value> {
        let database = self.database.clone().ok_or(Error::Invalid("choose a database first"))?;
        let mut body = json!({ "CatalogName": CATALOG, "DatabaseName": database, "TableName": table });
        if let Some(w) = &self.workgroup {
            body["WorkGroup"] = json!(w);
        }
        Ok(self.call("GetTableMetadata", &body).await?["TableMetadata"].take())
    }

    fn param(&self, _n: usize) -> String {
        "?".into()
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::super::snowflake::tests::{Seen, serve};
    use super::{Athena, exported_keys, from_text, host, kept_keys, region};
    use crate::connect::tls::{Tls, TlsMode};
    use crate::error::Error;
    use crate::sql::browse::Browse;
    use crate::sql::db::{Conn, Engine, Options, Stopper};
    use secrecy::{ExposeSecret, SecretString};
    use serde_json::{Value, json};
    use std::time::Duration;

    const TABLE: &str = "GetTableMetadata";

    fn u(url: &str) -> url::Url {
        url::Url::parse(url).unwrap()
    }

    #[test]
    fn a_region_should_mean_its_endpoint() {
        for (url, wanted, signed) in [
            ("athena://k@eu-north-1/db", "athena.eu-north-1.amazonaws.com", "eu-north-1"),
            ("athena://k@cn-north-1", "athena.cn-north-1.amazonaws.com.cn", "cn-north-1"),
            ("athena://k@athena-fips.us-east-2.amazonaws.com", "athena-fips.us-east-2.amazonaws.com", "us-east-2"),
            (
                "athena://k@vpce-1.athena.us-west-2.vpce.amazonaws.com",
                "vpce-1.athena.us-west-2.vpce.amazonaws.com",
                "us-west-2",
            ),
            ("athena://k@127.0.0.1?region=us-east-1", "127.0.0.1", "us-east-1"),
        ] {
            let u = u(url);
            assert_eq!(host(&u), wanted);
            assert_eq!(region(&u, wanted).unwrap(), signed);
        }
        assert!(region(&u("athena://k@proxy.example.com"), "proxy.example.com").is_err());
    }

    #[test]
    fn a_profile_should_give_its_own_keys_and_leave_the_rest_to_the_cli() {
        let credentials =
            "[default]\naws_access_key_id = A\naws_secret_access_key=S=1\n\n[temp]\naws_access_key_id=B\n\
                           aws_secret_access_key=T\naws_session_token = tok\n"
                .to_string();
        let config = "[default]\nregion = us-east-1\n[profile sso]\nsso_session = x\n[profile role]\nrole_arn = arn\n\
                      aws_access_key_id = no\naws_secret_access_key = no\n"
            .to_string();
        let files = [credentials, config];
        let keys = |profile| kept_keys(&files, profile);
        let first = keys("default").unwrap();
        assert_eq!((first.id.as_str(), first.secret.expose_secret(), first.token.is_none()), ("A", "S=1", true));
        assert_eq!(keys("temp").unwrap().token.unwrap().expose_secret(), "tok");
        assert!(keys("sso").is_none() && keys("role").is_none() && keys("other").is_none());

        let printed = br#"{"Version":1,"AccessKeyId":"A","SecretAccessKey":"S","SessionToken":"t","Expiration":"2026-01-01T00:00:00+00:00"}"#;
        let (keys, until) = exported_keys(printed).unwrap();
        assert_eq!((keys.id.as_str(), until), ("A", 1_767_225_600));
        assert!(exported_keys(b"{}").is_none());
    }

    #[test]
    fn from_text_should_name_the_types_queries_know() {
        let cast = |t| from_text("?", t).unwrap();
        assert_eq!(cast("int"), "cast(? as integer)");
        assert_eq!(cast("float"), "cast(? as real)");
        assert_eq!(cast("decimal(10,2)"), "cast(? as decimal(10,2))");
        assert_eq!(cast("varchar(20)"), "?");
        assert_eq!(cast("binary"), "from_hex(?)");
        assert!(from_text("?", "array<int>").is_err());
    }

    /// What a request asks for, told by its body: the stand-in server doesn't pass on the headers.
    fn asked(body: &Value) -> &'static str {
        let has = |key: &str| body.get(key).is_some();
        if has("QueryString") {
            "StartQueryExecution"
        } else if has("QueryExecutionId") {
            if has("MaxResults") { "GetQueryResults" } else { "GetQueryExecution" }
        } else if has("TableName") {
            TABLE
        } else if has("DatabaseName") {
            "ListTableMetadata"
        } else {
            "ListDatabases"
        }
    }

    fn table(name: &str, kind: &str) -> Value {
        json!({
            "Name": name, "TableType": kind, "CreateTime": 1_700_000_000.5,
            "Columns": [{ "Name": "id", "Type": "int" }, { "Name": "note", "Type": "string", "Comment": "free text" }],
            "PartitionKeys": [{ "Name": "day", "Type": "date" }], "Parameters": { "numRows": "7", "comment": "logs" },
        })
    }

    fn rows(cells: &[&[Option<&str>]], next: Option<&str>) -> Value {
        let cell = |c: Option<&str>| c.map_or_else(|| json!({}), |v| json!({ "VarCharValue": v }));
        let rows: Vec<Value> =
            cells.iter().map(|r| json!({ "Data": r.iter().copied().map(cell).collect::<Vec<_>>() })).collect();
        let info: Vec<Value> = ["id", "note", "day"].iter().map(|n| json!({ "Name": n, "Type": "x" })).collect();
        json!({ "ResultSet": { "Rows": rows, "ResultSetMetadata": { "ColumnInfo": info } }, "NextToken": next })
    }

    /// The API with one database of a table and a view; a query's state is `state`.
    fn api(state: &'static str) -> (u16, Seen) {
        serve(move |_, body| {
            let answer = match asked(body) {
                "ListDatabases" if body.get("NextToken").is_none() => {
                    json!({ "DatabaseList": [{ "Name": "web" }], "NextToken": "2" })
                }
                "ListDatabases" => json!({ "DatabaseList": [{ "Name": "logs" }] }),
                "ListTableMetadata" => {
                    json!({ "TableMetadataList": [table("v", "VIRTUAL_VIEW"), table("t", "EXTERNAL_TABLE")] })
                }
                TABLE => json!({ "TableMetadata": table(body["TableName"].as_str().unwrap(), "EXTERNAL_TABLE") }),
                "StartQueryExecution" => json!({ "QueryExecutionId": "q" }),
                "GetQueryExecution" => json!({ "QueryExecution": {
                    "StatementType": "DML", "Status": { "State": state, "StateChangeReason": "TABLE_NOT_FOUND: no t" },
                } }),
                _ if body.get("NextToken").is_none() => rows(
                    &[&[Some("id"), Some("note"), Some("day")], &[Some("1"), None, Some("2024-01-31")]],
                    Some("more"),
                ),
                _ => rows(&[&[Some("id"), Some("note"), Some("day")]], None),
            };
            (200, answer.to_string().into_bytes())
        })
    }

    async fn open(port: u16) -> Conn {
        let url = format!("athena://AKID@127.0.0.1:{port}/logs?region=eu-north-1&workgroup=team&output=s3://b/r/");
        let secret = SecretString::from("secret".to_string());
        Conn::open(Engine::Athena, &url, Some(&secret), &Tls::default(), &Options::default(), None).await.unwrap()
    }

    /// The requests that asked for `action`, by the header that names it.
    fn sent(seen: &Seen, action: &str) -> Vec<(String, Value)> {
        let target = format!("AmazonAthena.{action}\r\n");
        seen.lock().unwrap().iter().filter(|(head, _)| head.contains(&target)).cloned().collect()
    }

    #[test]
    fn browse_should_sign_page_and_leave_out_the_row_of_names() {
        tauri::async_runtime::block_on(async {
            let (port, seen) = api("SUCCEEDED");
            let mut c = open(port).await;
            let req: Browse = serde_json::from_value(json!({
                "table": "t", "combine": "and", "sort": [{ "column": "id" }], "limit": 300, "offset": 600, "count": true,
                "filters": [
                    { "column": "id", "op": "ge", "value": "5" },
                    { "column": "note", "op": "contains", "value": "O'K_" },
                ],
            }))
            .unwrap();
            let page = c.browse(&req).await.unwrap();
            assert_eq!(page.columns, ["id", "note", "day"]);
            let text = |v: &str| Some(v.to_string());
            // A later page starts with a row, even one that reads like the names.
            assert_eq!(page.rows, [[text("1"), None, text("2024-01-31")], [text("id"), text("note"), text("day")]]);
            assert_eq!(page.total, None, "a count would be billed");

            let starts = sent(&seen, "StartQueryExecution");
            let [(head, body)] = starts.as_slice() else { panic!("{} queries", starts.len()) };
            assert_eq!(
                body["QueryString"],
                "select \"id\", \"note\", \"day\" from \"t\" where \"id\" >= cast('5' as integer) and \
                 lower(cast(\"note\" as varchar)) like '%o''k!_%' escape '!' order by \"id\" asc offset 600 limit 300"
            );
            assert_eq!(body["QueryExecutionContext"], json!({ "Catalog": "AwsDataCatalog", "Database": "logs" }));
            assert_eq!(body["WorkGroup"], "team");
            assert_eq!(body["ResultConfiguration"]["OutputLocation"], "s3://b/r/");
            assert!(body["ClientRequestToken"].as_str().unwrap().len() >= 32);
            let head = head.to_lowercase();
            assert!(head.contains("content-type: application/x-amz-json-1.1\r\n"), "{head}");
            assert!(
                head.contains(
                    "/eu-north-1/athena/aws4_request, signedheaders=content-type;host;x-amz-date;x-amz-target,"
                )
            );
        });
    }

    #[test]
    fn the_catalog_should_come_from_metadata_not_queries() {
        tauri::async_runtime::block_on(async {
            let (port, seen) = api("SUCCEEDED");
            let mut c = open(port).await;
            assert_eq!(c.databases().await.unwrap(), ["logs", "web"]);
            assert_eq!(c.tables(false).await.unwrap(), ["t", "v"]);
            assert_eq!(c.items(false).await.unwrap().len(), 1, "the view");
            let s = c.structure("t").await.unwrap();
            assert_eq!(s.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "note", "day"]);
            assert_eq!((s.columns[1].comment.as_deref(), s.comment.as_deref()), (Some("free text"), Some("logs")));
            assert_eq!(c.schema().await.unwrap().len(), 6);
            assert_eq!(c.diagram(None).await.unwrap().tables.len(), 2);
            let o = c.overview("t").await.unwrap();
            assert_eq!((o.rows, o.created.as_deref()), (Some(7), Some("2023-11-14 22:13:20 UTC")));
            c.use_database("web").await.unwrap();
            assert_eq!(c.current_database().await.unwrap().as_deref(), Some("web"));
            assert!(c.use_database("nope").await.is_err());
            assert!(sent(&seen, "StartQueryExecution").is_empty(), "a query is billed");
        });
    }

    #[test]
    fn a_failed_query_should_say_why_and_a_stopped_one_end_on_the_server() {
        tauri::async_runtime::block_on(async {
            let (port, _) = api("FAILED");
            let err = open(port).await.query("select * from t").await.unwrap_err();
            assert!(err.to_string().contains("TABLE_NOT_FOUND"), "{err}");

            let (port, seen) = api("RUNNING");
            let mut c = open(port).await;
            let Stopper::Notify(stop) = c.stopper() else { panic!("no stopper") };
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                stop.notify_waiters();
            });
            assert!(matches!(c.query("select 1").await, Err(Error::Cancelled)));
            assert_eq!(sent(&seen, "StopQueryExecution")[0].1["QueryExecutionId"], "q");
        });
    }

    #[test]
    fn open_should_refuse_a_wrong_database_and_a_plain_connection() {
        tauri::async_runtime::block_on(async {
            let secret = SecretString::from("s".to_string());
            let (port, _) = api("SUCCEEDED");
            let url = format!("athena://A@127.0.0.1:{port}/other?region=us-east-1");
            assert!(Athena::open(&url, Some(&secret), &Tls::default(), None).await.is_err());
            let plain = Tls { mode: TlsMode::Disable, ..Tls::default() };
            let err = Athena::open("athena://A@us-east-1", Some(&secret), &plain, None).await.err().unwrap();
            assert!(err.to_string().contains("HTTPS"), "{err}");
            assert!(Athena::open("athena://us-east-1", None, &Tls::default(), None).await.is_err(), "no keys");
        });
    }
}
