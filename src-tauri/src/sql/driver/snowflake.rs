//! Snowflake through its SQL REST API (`/api/v2/statements`): a statement is sent, waited for by its handle, and its
//! rows read partition by partition. The API takes an access token (a programmatic access token or an OAuth one) or a
//! key pair, which signs a JWT here; it has no sign-in with a password.
//!
//! Each request is a session of its own, so the database, schema, warehouse and role live here and go along with every
//! statement. What needs a session (`USE`, `SET`, `ALTER SESSION`, temporary tables) works among the statements of one
//! run, which are then sent as one request. A transaction is kept here, as BigQuery's is: from `begin` to `commit`
//! statements are queued with their values written in, then sent as one request.
// A queued statement reports no rows changed, and Snowflake doesn't enforce keys, so `Conn::save_rows` counts the rows
// an edit's key matches before it begins.

use super::http::{Endpoint, bearer, https_connector, rsa_key, signed_jwt, urlencode};
use super::mssql::percent_decode;
use super::{Driver, Results, RowSink, Stopper, first_word, only_comments, skip_comments};
use crate::connect::tls::{Tls, TlsMode};
use crate::error::{Error, Result};
use crate::sql::db::{Dialect, Engine};
use async_trait::async_trait;
use base64::Engine as _;
use hyper::{Method, header};
use ring::signature::{KeyPair, RsaKeyPair};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use std::any::Any;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio::sync::futures::Notified;

const DOMAIN: &str = ".snowflakecomputing.com";
/// The most one answer may hold, before and after it's unpacked.
const MAX_ANSWER: usize = 256 * 1024 * 1024;
/// How long to wait before asking whether a statement finished: at first, and at most.
const WAIT: (Duration, Duration) = (Duration::from_millis(50), Duration::from_secs(2));
/// A signed token may last an hour at most.
const TOKEN_LASTS: i64 = 59 * 60;
/// Safe mode's bounds: Snowflake has no read-only transaction, so read-only rests on the app's parse of the SQL, as
/// on BigQuery.
const READ_ONLY_ON: &str = "-- read-only on";
const READ_ONLY_OFF: &str = "-- read-only off";
const CONTEXT: &str = "select current_database(), current_schema(), current_warehouse(), current_role()";

type OnColumns<'a> = &'a mut (dyn FnMut(Vec<String>) -> Result<()> + Send);
type OnRow<'a> = &'a mut (dyn FnMut(Vec<Option<String>>) -> Result<bool> + Send);

pub struct Snowflake {
    endpoint: Endpoint,
    auth: Auth,
    context: Context,
    /// Statements queued since `begin`, with their values written in, sent at `commit`.
    queued: Option<Vec<String>>,
    cancel: Arc<Notify>,
}

/// What a statement runs in; the API reads these names as they are, in their own case.
#[derive(Debug, Default, PartialEq)]
struct Context {
    database: Option<String>,
    schema: Option<String>,
    warehouse: Option<String>,
    role: Option<String>,
}

enum Auth {
    Token(header::HeaderValue),
    Key { key: Box<RsaKeyPair>, account: String, user: String, token: Option<(header::HeaderValue, Instant)> },
}

/// The host a `snowflake://` URL means: an account identifier alone is `<account>.snowflakecomputing.com`.
pub fn host(u: &url::Url) -> String {
    let host = u.host_str().unwrap_or_default();
    if is_local(host) || host.to_ascii_lowercase().contains(".snowflakecomputing.") {
        host.to_string()
    } else {
        format!("{host}{DOMAIN}")
    }
}

fn is_local(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

/// The account a token names, from the host: without the region or `privatelink`, which only the host carries.
fn account(host: &str) -> String {
    let upper = host.to_ascii_uppercase();
    let name = upper.split_once(".SNOWFLAKECOMPUTING.").map_or(upper.as_str(), |(a, _)| a);
    let end = if name.contains(".GLOBAL") { name.find('-') } else { name.find('.') };
    name[..end.unwrap_or(name.len())].to_string()
}

/// A name as typed in the connection form: as Snowflake reads names, in upper case unless it's in double quotes.
fn typed_name(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let quoted = name.strip_prefix('"').and_then(|n| n.strip_suffix('"'));
    Some(quoted.map_or_else(|| name.to_uppercase(), |n| n.replace("\"\"", "\"")))
}

/// `SHA256:` and the hash of the public key as X.509 writes it, which `DESC USER` shows as `RSA_PUBLIC_KEY_FP`.
fn fingerprint(key: &RsaKeyPair) -> String {
    let der = |tag: u8, body: &[u8]| {
        let n = body.len();
        let mut out = vec![tag];
        match n {
            0..=0x7f => out.push(n.to_be_bytes()[7]),
            0x80..=0xff => out.extend([0x81, n.to_be_bytes()[7]]),
            _ => out.extend([0x82, n.to_be_bytes()[6], n.to_be_bytes()[7]]), // no RSA key ring takes is longer
        }
        out.extend_from_slice(body);
        out
    };
    // SEQUENCE { SEQUENCE { rsaEncryption, NULL }, BIT STRING { the key } }
    let algorithm = [0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00];
    let bits = [&[0], key.public_key().as_ref()].concat();
    let spki = der(0x30, &[&algorithm[..], &der(0x03, &bits)].concat());
    let hash = ring::digest::digest(&ring::digest::SHA256, &spki);
    format!("SHA256:{}", base64::engine::general_purpose::STANDARD.encode(hash.as_ref()))
}

impl Auth {
    fn new(secret: &SecretString, host: &str, user: &str) -> Result<Auth> {
        let text = secret.expose_secret().trim();
        if !text.contains("-----BEGIN") {
            return Ok(Auth::Token(bearer(text)?));
        }
        if user.is_empty() {
            return Err(Error::Invalid("a key pair needs the user name it belongs to"));
        }
        let key = Box::new(rsa_key(text)?);
        Ok(Auth::Key { key, account: account(host), user: user.to_uppercase(), token: None })
    }

    /// The request headers that sign in, with a token that's good for another minute at least.
    fn headers(&mut self) -> Result<Vec<(header::HeaderName, header::HeaderValue)>> {
        const TOKEN_TYPE: header::HeaderName = header::HeaderName::from_static("x-snowflake-authorization-token-type");
        match self {
            // The server tells an OAuth token from a programmatic access token itself.
            Auth::Token(token) => Ok(vec![(header::AUTHORIZATION, token.clone())]),
            Auth::Key { key, account, user, token } => {
                let value = match token {
                    Some((t, until)) if Instant::now() + Duration::from_secs(60) < *until => t.clone(),
                    _ => {
                        let jwt = signed_jwt(key, &claims(key, account, user, chrono::Utc::now().timestamp()))?;
                        let fresh = bearer(&jwt)?;
                        let until = Instant::now() + Duration::from_secs(TOKEN_LASTS.unsigned_abs());
                        *token = Some((fresh.clone(), until));
                        fresh
                    }
                };
                Ok(vec![(header::AUTHORIZATION, value), (TOKEN_TYPE, header::HeaderValue::from_static("KEYPAIR_JWT"))])
            }
        }
    }
}

fn claims(key: &RsaKeyPair, account: &str, user: &str, now: i64) -> Value {
    json!({
        "iss": format!("{account}.{user}.{}", fingerprint(key)), "sub": format!("{account}.{user}"),
        "iat": now, "exp": now + TOKEN_LASTS,
    })
}

/// The SQL that turns a text parameter `mark` into a value of `data_type`. Snowflake converts text to most types by
/// itself; semi-structured ones are read as JSON, and bytes as hex, as they show.
pub fn from_text(mark: &str, data_type: &str) -> String {
    let base = data_type.split(['(', ' ']).next().unwrap_or_default().to_ascii_uppercase();
    match base.as_str() {
        "VARIANT" => format!("parse_json({mark})"),
        "ARRAY" | "OBJECT" | "MAP" => format!("parse_json({mark})::{data_type}"),
        "BINARY" | "VARBINARY" => format!("to_binary({mark}, 'HEX')"),
        _ => mark.to_string(),
    }
}

/// `sql` with each `?` outside strings, quoted names and comments replaced by its value as a literal.
pub(super) fn written_in(d: Dialect, sql: &str, params: &[Option<&str>]) -> String {
    let mut out = String::with_capacity(sql.len());
    let (mut rest, mut params) = (sql, params.iter());
    while let Some(c) = rest.chars().next() {
        let end = match c {
            '\'' | '"' => {
                let mut escaped = false;
                let close = rest[1..].find(|x: char| {
                    let closes = x == c && !escaped;
                    escaped = x == '\\' && c == '\'' && !escaped && d == Dialect::Snow;
                    closes
                });
                close.map_or(rest.len(), |n| n + 2) // a doubled quote reads as two strings in a row
            }
            '-' if rest.starts_with("--") => rest.find('\n').unwrap_or(rest.len()),
            '/' if rest.starts_with("/*") => rest.find("*/").map_or(rest.len(), |n| n + 2),
            '?' => {
                out += &params.next().copied().flatten().map_or_else(|| "NULL".into(), |v| d.literal(v));
                rest = &rest[1..];
                continue;
            }
            _ => c.len_utf8(),
        };
        out += &rest[..end];
        rest = &rest[end..];
    }
    out
}

/// The transaction word `sql` is, however it's written: `begin`, `commit` or `rollback`.
fn transaction_word(sql: &str) -> Option<&'static str> {
    let text = skip_comments(sql).trim().trim_end_matches(';').to_ascii_lowercase();
    let words: Vec<&str> = text.split_whitespace().collect();
    match words.as_slice() {
        ["begin"] | ["begin", "transaction" | "work" | "name", ..] | ["start", "transaction", ..] => Some("begin"),
        ["commit"] | ["commit", "work"] => Some("commit"),
        ["rollback"] | ["rollback", "work"] => Some("rollback"),
        _ => None,
    }
}

/// Whether `sql` changes something only its session has, so the statements after it must go along with it.
fn needs_session(sql: &str) -> bool {
    let head: Vec<String> = skip_comments(sql).split_whitespace().take(5).map(str::to_ascii_lowercase).collect();
    let has = |words: &[&str]| head.iter().any(|w| words.contains(&w.as_str()));
    match head.first().map(String::as_str) {
        Some("use" | "set" | "unset") => true,
        Some("alter") => head.get(1).is_some_and(|w| w == "session"),
        Some("create") => has(&["temp", "temporary", "volatile"]),
        _ => false,
    }
}

/// Seconds since 1970 with a fraction, as chrono's time and nanoseconds.
fn epoch(text: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let seconds: i64 = whole.parse().ok()?;
    let nanos: u32 = format!("{fraction:0<9}").get(..9)?.parse().ok()?;
    if text.starts_with('-') && nanos > 0 {
        return chrono::DateTime::from_timestamp(seconds - 1, 1_000_000_000 - nanos);
    }
    chrono::DateTime::from_timestamp(seconds, nanos)
}

/// A date or time as text. The request asks for these formats; a value that comes as a number all the same (days or
/// seconds since 1970, a zoned one with its offset in minutes from -1440) is written out here.
fn moment(kind: &str, text: &str) -> Option<String> {
    if kind == "date" {
        let days: i64 = text.parse().ok()?;
        return Some(chrono::DateTime::from_timestamp(days.checked_mul(86_400)?, 0)?.format("%Y-%m-%d").to_string());
    }
    if let Some((seconds, offset)) = text.split_once(' ').filter(|_| kind == "timestamp_tz") {
        let offset = chrono::FixedOffset::east_opt((offset.parse::<i32>().ok()? - 1440).checked_mul(60)?)?;
        return Some(epoch(seconds)?.with_timezone(&offset).format("%Y-%m-%d %H:%M:%S%.9f %:z").to_string());
    }
    let format = if kind == "time" { "%H:%M:%S%.9f" } else { "%Y-%m-%d %H:%M:%S%.9f" };
    Some(epoch(text)?.format(format).to_string())
}

/// `text` without the zeros that end its fraction of a second.
fn trimmed(text: &str) -> String {
    let Some((whole, rest)) = text.split_once('.') else { return text.to_string() };
    let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    let fraction = rest[..digits].trim_end_matches('0');
    let dot = if fraction.is_empty() { "" } else { "." };
    format!("{whole}{dot}{fraction}{}", &rest[digits..])
}

fn cell(kind: &str, v: &Value) -> Option<String> {
    let text = match v {
        Value::Null => return None,
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    Some(match kind {
        "date" | "time" | "timestamp_ntz" | "timestamp_ltz" | "timestamp_tz" => {
            trimmed(&moment(kind, &text).unwrap_or(text))
        }
        "boolean" if text == "1" => "true".into(),
        "boolean" if text == "0" => "false".into(),
        _ => text,
    })
}

/// A result's columns: names, and types in lower case.
fn columns(answer: &Value) -> Vec<(String, String)> {
    let text = |c: &Value, key: &str| c[key].as_str().unwrap_or_default().to_string();
    let types = answer["resultSetMetaData"]["rowType"].as_array().map_or_default(Vec::as_slice);
    types.iter().map(|c| (text(c, "name"), text(c, "type").to_ascii_lowercase())).collect()
}

fn rows<'a>(columns: &'a [(String, String)], answer: &'a Value) -> impl Iterator<Item = Vec<Option<String>>> + 'a {
    // The first partition comes inside an answer; a later one is the rows alone.
    let data = answer.get("data").unwrap_or(answer).as_array().map_or_default(Vec::as_slice);
    data.iter().map(|r| columns.iter().enumerate().map(|(i, (_, kind))| cell(kind, &r[i])).collect())
}

/// The rows a statement changed, when its answer only says so: `INSERT` and the rest answer with a row of counts, and
/// DDL with its status. These names are in lower case, which a query's own columns are only in quotes.
fn changed(columns: &[(String, String)], answer: &Value) -> Option<u64> {
    if columns.iter().all(|(name, _)| name.starts_with("number of ")) {
        let row = rows(columns, answer).next().unwrap_or_default();
        let counts = columns.iter().zip(row).filter(|((name, _), _)| name.starts_with("number of rows "));
        return Some(counts.filter_map(|(_, v)| v?.parse::<u64>().ok()).sum());
    }
    (columns.len() == 1 && columns[0].0 == "status").then_some(0)
}

/// The body of an answer: rows past the first partition come packed with gzip.
fn unpacked(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    if !bytes.starts_with(&[0x1f, 0x8b]) {
        return Ok(bytes.to_vec());
    }
    let mut out = vec![];
    flate2::read::MultiGzDecoder::new(bytes).take(MAX_ANSWER as u64 + 1).read_to_end(&mut out)?;
    if out.len() > MAX_ANSWER {
        return Err(std::io::Error::other("too large"));
    }
    Ok(out)
}

impl Snowflake {
    /// Opens `snowflake://[user@]account[/database[/schema]][?warehouse=…&role=…]`. `secret` is a programmatic access
    /// token, an OAuth access token, or an RSA private key in PEM.
    pub async fn open(
        url: &str,
        secret: Option<&SecretString>,
        tls: &Tls,
        tunnel_port: Option<u16>,
    ) -> Result<Snowflake> {
        let u = url::Url::parse(url)?;
        if u.host_str().unwrap_or_default().is_empty() {
            return Err(Error::Invalid("enter the account identifier, e.g. myorg-myaccount"));
        }
        let host = host(&u);
        let secret = secret.filter(|s| !s.expose_secret().trim().is_empty()).ok_or(Error::Invalid(
            "paste a programmatic access token, an OAuth token or a private key as the password",
        ))?;
        let plain = is_local(&host) && tls.mode == TlsMode::Prefer && tunnel_port.is_none();
        let connector = if plain { None } else { https_connector(tls)? };
        if connector.is_none() && !is_local(&host) {
            return Err(Error::Invalid("Snowflake answers over HTTPS only; choose another SSL mode than Disable"));
        }
        let port = u.port().unwrap_or(if connector.is_some() { 443 } else { 80 });
        let mut path = u.path().split('/').filter(|p| !p.is_empty()).map(|p| typed_name(&percent_decode(p)));
        let option = |key: &str| u.query_pairs().find(|(k, _)| k == key).and_then(|(_, v)| typed_name(&v));
        let context = Context {
            database: path.next().flatten(),
            schema: path.next().flatten(),
            warehouse: option("warehouse"),
            role: option("role"),
        };
        let mut c = Snowflake {
            auth: Auth::new(secret, &host, &percent_decode(u.username()))?,
            endpoint: Endpoint::new("Snowflake", &host, port, connector, tunnel_port),
            context,
            queued: None,
            cancel: Arc::new(Notify::new()),
        };
        let wanted = c.context.database.clone();
        let mut row = None;
        c.one(CONTEXT, &[], &mut |_| Ok(()), &mut |r| {
            row = Some(r);
            Ok(true)
        })
        .await?;
        c.set_context(row.unwrap_or_default());
        if wanted.is_some() && c.context.database != wanted {
            return Err(Error::Invalid(
                "there is no such database, or the role can't see it (put a name with lower case letters in double quotes)",
            ));
        }
        Ok(c)
    }

    /// Takes a row of [`CONTEXT`] as what later statements run in.
    fn set_context(&mut self, row: Vec<Option<String>>) {
        let mut cells = row.into_iter();
        let mut next = || cells.next().flatten().filter(|v| !v.is_empty());
        self.context = Context { database: next(), schema: next(), warehouse: next(), role: next() };
    }

    /// Sends one request: the answer, and whether the statement still runs.
    async fn request(&mut self, method: Method, path: &str, body: Option<&Value>) -> Result<(bool, Value)> {
        let mut headers = self.auth.headers()?;
        headers.push((header::USER_AGENT, header::HeaderValue::from_static("TableMinus")));
        let body = body.map_or_default(|b| b.to_string().into_bytes());
        let (status, bytes) = self.endpoint.send(method, path, &headers, body, MAX_ANSWER).await?;
        let bytes = unpacked(&bytes).map_err(|e| self.endpoint.error(format!("the answer can't be unpacked: {e}")))?;
        let answer = serde_json::from_slice::<Value>(&bytes);
        if let (200 | 202, Ok(answer)) = (status, &answer) {
            return Ok((status == 202, answer.clone()));
        }
        let message = answer.ok().and_then(|a| a["message"].as_str().map(String::from));
        Err(self.endpoint.error(match (status, message) {
            (401 | 403, m) => format!("sign-in was refused ({status}): {}", m.unwrap_or("no reason given".into())),
            (_, Some(m)) => m,
            (404, None) => "no such account; check the account identifier".into(),
            (_, None) => format!("the request failed ({status})"),
        }))
    }

    /// Waits for the statement with `handle` and returns its answer. A stop cancels it on the server.
    async fn wait(&mut self, handle: &str, mut stop: Pin<&mut Notified<'_>>) -> Result<Value> {
        let path = format!("/api/v2/statements/{}", urlencode(handle));
        let mut pause = WAIT.0;
        loop {
            let stopped = tokio::select! {
                biased;
                () = stop.as_mut() => true,
                r = self.request(Method::GET, &path, None) => {
                    let (running, answer) = r?;
                    if !running {
                        return Ok(answer);
                    }
                    false
                }
            };
            let stopped = stopped
                || tokio::select! {
                    () = stop.as_mut() => true,
                    () = tokio::time::sleep(pause) => false,
                };
            if stopped {
                // Best effort: the app stopped waiting either way.
                let _ = self.request(Method::POST, &format!("{path}/cancel"), Some(&json!({}))).await;
                return Err(Error::Cancelled);
            }
            pause = (pause * 2).min(WAIT.1);
        }
    }

    /// Runs `sql` and returns its answer; with `several`, it's more than one statement, and the answer lists theirs.
    /// The request that starts it isn't stopped: only its answer says what to cancel.
    async fn submit(
        &mut self,
        sql: &str,
        params: &[Option<&str>],
        several: bool,
        stop: Pin<&mut Notified<'_>>,
    ) -> Result<Value> {
        let mut parameters = json!({
            "DATE_OUTPUT_FORMAT": "YYYY-MM-DD",
            "TIME_OUTPUT_FORMAT": "HH24:MI:SS.FF9",
            "TIMESTAMP_NTZ_OUTPUT_FORMAT": "YYYY-MM-DD HH24:MI:SS.FF9",
            "TIMESTAMP_LTZ_OUTPUT_FORMAT": "YYYY-MM-DD HH24:MI:SS.FF9 TZH:TZM",
            "TIMESTAMP_TZ_OUTPUT_FORMAT": "YYYY-MM-DD HH24:MI:SS.FF9 TZH:TZM",
        });
        if several {
            parameters["MULTI_STATEMENT_COUNT"] = json!("0"); // any number of them
        }
        let mut body = json!({ "statement": sql, "parameters": parameters });
        let c = &self.context;
        for (key, value) in
            [("database", &c.database), ("schema", &c.schema), ("warehouse", &c.warehouse), ("role", &c.role)]
        {
            if let Some(value) = value {
                body[key] = json!(value);
            }
        }
        if !params.is_empty() {
            let bound = params.iter().enumerate();
            body["bindings"] =
                bound.map(|(i, v)| ((i + 1).to_string(), json!({ "type": "TEXT", "value": v }))).collect();
        }
        let (running, answer) = self.request(Method::POST, "/api/v2/statements?async=true", Some(&body)).await?;
        if !running {
            return Ok(answer);
        }
        let handle = answer["statementHandle"].as_str().unwrap_or_default().to_string();
        self.wait(&handle, stop).await
    }

    /// Hands an answer's rows to `on_row` (columns first), reading its partitions while more are wanted; or returns
    /// the rows changed, for a statement that has no rows of its own.
    async fn read(
        &mut self,
        mut answer: Value,
        on_columns: OnColumns<'_>,
        on_row: OnRow<'_>,
        mut stop: Pin<&mut Notified<'_>>,
    ) -> Result<Option<u64>> {
        let columns = columns(&answer);
        if let Some(n) = changed(&columns, &answer) {
            return Ok(Some(n));
        }
        on_columns(columns.iter().map(|(name, _)| name.clone()).collect())?;
        let handle = urlencode(answer["statementHandle"].as_str().unwrap_or_default());
        let partitions = answer["resultSetMetaData"]["partitionInfo"].as_array().map_or(1, Vec::len);
        for next in 1.. {
            for row in rows(&columns, &answer) {
                if !on_row(row)? {
                    return Ok(None);
                }
            }
            if next >= partitions {
                break;
            }
            let path = format!("/api/v2/statements/{handle}?partition={next}");
            answer = tokio::select! {
                () = stop.as_mut() => return Err(Error::Cancelled),
                r = self.request(Method::GET, &path, None) => r?.1,
            };
        }
        Ok(None)
    }

    /// Runs one statement and hands its rows to `on_row` (columns first); returns the rows it changed.
    async fn one(
        &mut self,
        sql: &str,
        params: &[Option<&str>],
        on_columns: OnColumns<'_>,
        on_row: OnRow<'_>,
    ) -> Result<Option<u64>> {
        let cancel = self.cancel.clone();
        let mut stop = std::pin::pin!(cancel.notified());
        match transaction_word(sql) {
            Some("begin") if self.queued.is_some() => return Err(Error::Invalid("a transaction is already open")),
            Some("begin") => {
                self.queued = Some(vec![]);
                return Ok(None);
            }
            Some("rollback") => {
                self.queued = None;
                return Ok(None);
            }
            Some(_) => {
                let queued = self.queued.take().unwrap_or_default();
                if !queued.is_empty() {
                    let script = format!("BEGIN;\n{}\n;\nCOMMIT;", queued.join("\n;\n"));
                    self.submit(&script, &[], true, stop).await?;
                }
                return Ok(None);
            }
            // Safe mode's bounds, and anything else without a statement.
            None if only_comments(sql) => return Ok(None),
            None => {}
        }
        if let Some(queue) = &mut self.queued {
            match first_word(sql).as_str() {
                "select" | "with" | "show" | "desc" | "describe" => {}
                "use" => return Err(Error::Invalid("commit or roll back before USE")),
                _ => {
                    queue.push(written_in(Dialect::Snow, sql, params));
                    return Ok(Some(0));
                }
            }
        }
        let answer = self.submit(sql, params, false, stop.as_mut()).await?;
        self.read(answer, on_columns, on_row, stop).await
    }

    /// Runs `statements` in one request, so they share a session, and shows each one's result.
    async fn together(&mut self, statements: &[String], out: &mut Results) -> Result<()> {
        let cancel = self.cancel.clone();
        let mut stop = std::pin::pin!(cancel.notified());
        let moves = statements.iter().any(|s| first_word(s) == "use");
        let mut script = statements.join("\n;\n");
        if moves {
            script = format!("{script}\n;\n{CONTEXT}");
        }
        let several = statements.len() > 1 || moves;
        let answer = self.submit(&script, &[], several, stop.as_mut()).await?;
        let handles: Vec<String> = answer["statementHandles"]
            .as_array()
            .map_or_default(|h| h.iter().filter_map(|h| h.as_str().map(String::from)).collect());
        if handles.is_empty() {
            return self.show(answer, out, stop).await;
        }
        for (i, handle) in handles.iter().enumerate() {
            let answer = self.wait(handle, stop.as_mut()).await?;
            if moves && i + 1 == handles.len() {
                let row = rows(&columns(&answer), &answer).next();
                self.set_context(row.unwrap_or_default());
            } else {
                self.show(answer, out, stop.as_mut()).await?;
            }
        }
        Ok(())
    }

    async fn show(&mut self, answer: Value, out: &mut Results, stop: Pin<&mut Notified<'_>>) -> Result<()> {
        let mut found = Found::new(out);
        let shared = std::sync::Mutex::new(&mut found);
        let lock = || shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let n = self.read(answer, &mut |names| lock().columns(names), &mut |row| lock().row(row), stop).await?;
        found.end(n);
        Ok(())
    }
}

/// One statement's result on its way into the run's results.
pub(super) struct Found<'a> {
    out: &'a mut Results,
    began: bool,
}

impl<'a> Found<'a> {
    pub(super) fn new(out: &'a mut Results) -> Self {
        Found { out, began: false }
    }

    #[expect(clippy::unnecessary_wraps, reason = "the shape the reader calls")]
    pub(super) fn columns(&mut self, names: Vec<String>) -> Result<()> {
        self.began = true;
        self.out.begin(names);
        Ok(())
    }

    #[expect(clippy::unnecessary_wraps, reason = "the shape the reader calls")]
    pub(super) fn row(&mut self, row: Vec<Option<String>>) -> Result<bool> {
        let keep = self.out.keep();
        if keep {
            self.out.push(row);
        }
        Ok(keep)
    }

    pub(super) fn end(self, changed: Option<u64>) {
        if !self.began {
            self.out.begin(vec![]);
        }
        self.out.end(changed.unwrap_or(0));
    }
}

#[async_trait]
impl Driver for Snowflake {
    fn dialect(&self) -> Dialect {
        Dialect::Snow
    }

    async fn batch(&mut self, sql: &str) -> Result<()> {
        self.run(sql, &mut Results::new(Some(0))).await
    }

    async fn run(&mut self, sql: &str, out: &mut Results) -> Result<()> {
        let statements = crate::transfer::import::split(Engine::Snowflake, sql)?;
        // A transaction this run leaves open is queued, and goes out at its COMMIT.
        let left_open = statements.iter().rev().find_map(|s| transaction_word(s)) == Some("begin");
        let shared = |s: &String| needs_session(s) || transaction_word(s) == Some("begin");
        if self.queued.is_none() && !left_open && statements.iter().any(shared) {
            return self.together(&statements, out).await;
        }
        for statement in &statements {
            let mut found = Found::new(&mut *out);
            let shared = std::sync::Mutex::new(&mut found);
            let lock = || shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let n = self.one(statement, &[], &mut |names| lock().columns(names), &mut |row| lock().row(row)).await?;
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

    /// Nothing: there is no connection to keep open, and a statement could start a warehouse, which costs credits.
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
        self.context.database.clone()
    }

    // The API's own limit isn't documented; an import sends this many values at a time.
    fn max_params(&self) -> usize {
        10_000
    }

    fn param(&self, _n: usize) -> String {
        "?".into()
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::{Snowflake, account, cell, claims, needs_session, transaction_word, typed_name, written_in};
    use crate::connect::tls::Tls;
    use crate::error::Error;
    use crate::sql::driver::http::rsa_key;
    use crate::sql::driver::{Driver, Results, Stopper};
    use secrecy::SecretString;
    use serde_json::{Value, json};
    use std::io::{Read as _, Write as _};
    use std::sync::{Arc, Mutex};

    /// A 2048-bit key made for these tests only, on one line as a password field leaves it.
    fn pem() -> String {
        let body = include_str!("testdata/rs256-test-key.b64").trim();
        format!("-----BEGIN PRIVATE KEY-----{body}-----END PRIVATE KEY-----")
    }

    #[test]
    fn claims_should_name_the_account_the_user_and_the_public_key() {
        let c = claims(&rsa_key(&pem()).unwrap(), &account("myorg-acct.snowflakecomputing.com"), "ANN", 1_700_000_000);
        // `openssl pkey -pubout -outform DER | openssl dgst -sha256 -binary | base64` of the same key.
        assert_eq!(c["iss"], "MYORG-ACCT.ANN.SHA256:5Q/WuSiwbEDzFIgTnIZf7Vnq8xlUj0GxXhVJ8s4KHDY=");
        assert_eq!((&c["sub"], &c["exp"]), (&json!("MYORG-ACCT.ANN"), &json!(1_700_003_540)));
    }

    #[test]
    fn a_private_key_with_a_passphrase_should_say_so() {
        let e = rsa_key("-----BEGIN ENCRYPTED PRIVATE KEY-----AAAA-----END ENCRYPTED PRIVATE KEY-----").unwrap_err();
        assert!(e.to_string().contains("passphrase"), "{e}");
        assert!(rsa_key("-----BEGIN PUBLIC KEY-----AAAA-----END PUBLIC KEY-----").is_err());
    }

    #[test]
    fn names_should_read_as_snowflake_reads_them() {
        assert_eq!(account("xy12345.eu-west-1.privatelink.snowflakecomputing.com"), "XY12345");
        assert_eq!(account("acct-ext.global.snowflakecomputing.com"), "ACCT");
        assert_eq!(typed_name(" my_db ").as_deref(), Some("MY_DB"));
        assert_eq!(typed_name("\"My \"\"db\"\"\"").as_deref(), Some("My \"db\""));
        assert_eq!(typed_name(" "), None);
    }

    #[test]
    fn written_in_should_leave_question_marks_in_text_alone() {
        let sql = "update t set \"a?\" = ?, b = 'it''s \\'?' -- ?\n/* ? */ where c = ? and d = ?";
        assert_eq!(
            written_in(crate::sql::db::Dialect::Snow, sql, &[Some("o'k\\"), None, Some("?")]),
            "update t set \"a?\" = 'o''k\\\\', b = 'it''s \\'?' -- ?\n/* ? */ where c = NULL and d = '?'"
        );
    }

    #[test]
    fn statements_should_say_whether_they_need_the_session() {
        for sql in [
            "use schema a",
            "-- x\nset a = 1",
            "alter session set timezone = 'UTC'",
            "create or replace temp table t(a int)",
        ] {
            assert!(needs_session(sql), "{sql}");
        }
        for sql in ["select 1", "alter table t add column temp int", "create table temp_t(a int)"] {
            assert!(!needs_session(sql), "{sql}");
        }
        assert_eq!(transaction_word("BEGIN WORK"), Some("begin"));
        assert_eq!(transaction_word("start transaction"), Some("begin"));
        assert_eq!(transaction_word("begin\n return 1;\nend"), None);
        assert_eq!(transaction_word("commit"), Some("commit"));
    }

    #[test]
    fn cells_should_read_the_same_written_out_or_as_numbers() {
        let read = |kind: &str, v: &str| cell(kind, &json!(v)).unwrap();
        assert_eq!(read("date", "2024-02-29"), "2024-02-29");
        assert_eq!(read("date", "19782"), "2024-02-29");
        assert_eq!(read("time", "09:30:00.500000000"), "09:30:00.5");
        assert_eq!(read("time", "34200.500000000"), "09:30:00.5");
        assert_eq!(read("timestamp_ntz", "2021-01-28 22:11:41.123000000"), "2021-01-28 22:11:41.123");
        assert_eq!(read("timestamp_ntz", "1611871901.123000000"), "2021-01-28 22:11:41.123");
        assert_eq!(read("timestamp_ntz", "-0.500000000"), "1969-12-31 23:59:59.5");
        assert_eq!(read("timestamp_tz", "2021-01-28 22:11:41.000000000 +02:00"), "2021-01-28 22:11:41 +02:00");
        assert_eq!(read("timestamp_tz", "1611871901.000000000 1560"), "2021-01-29 00:11:41 +02:00");
        assert_eq!(read("fixed", "1.500"), "1.500");
        assert_eq!(cell("text", &Value::Null), None);
    }

    pub type Seen = Arc<Mutex<Vec<(String, Value)>>>;

    /// A stand-in for the API on a local port: `answer` gets the method, path and body. Returns what it was sent.
    pub fn serve(answer: impl Fn(&str, &Value) -> (u16, Vec<u8>) + Send + 'static) -> (u16, Seen) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Seen::default();
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let (mut got, mut buf) = (vec![], [0; 4096]);
                let (head, body) = loop {
                    let n = stream.read(&mut buf).unwrap();
                    got.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&got).into_owned();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
                    let length = head
                        .to_lowercase()
                        .split_once("content-length: ")
                        .map_or(0, |(_, l)| l.lines().next().unwrap().trim().parse::<usize>().unwrap());
                    if body.len() >= length {
                        break (head.to_string(), body.to_string());
                    }
                };
                let request = head.lines().next().unwrap().trim_end_matches(" HTTP/1.1").to_string();
                let body: Value = serde_json::from_str(&body).unwrap_or_default();
                let (status, bytes) = answer(&request, &body);
                log.lock().unwrap().push((format!("{request}\n{head}"), body));
                let head =
                    format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len());
                let _ = stream.write_all(&[head.as_bytes(), &bytes].concat()); // a stopped request hangs up
            }
        });
        (port, seen)
    }

    fn result(names: &[(&str, &str)], rows: &Value, partitions: usize) -> Value {
        let types: Vec<_> = names.iter().map(|(n, t)| json!({ "name": n, "type": t })).collect();
        json!({
            "statementHandle": "h", "data": rows,
            "resultSetMetaData": { "rowType": types, "partitionInfo": vec![json!({}); partitions] },
        })
    }

    fn context(schema: &str) -> Value {
        let names = [("D", "text"), ("S", "text"), ("W", "text"), ("R", "text")];
        result(&names, &json!([["DB", schema, "WH", "ANALYST"]]), 1)
    }

    async fn open(port: u16, secret: &str) -> Snowflake {
        let url = format!("snowflake://ann@127.0.0.1:{port}/db/public?warehouse=wh&role=analyst");
        Snowflake::open(&url, Some(&SecretString::from(secret.to_string())), &Tls::default(), None).await.unwrap()
    }

    fn sent(seen: &Seen, n: usize) -> (String, Value) {
        seen.lock().unwrap()[n].clone()
    }

    #[test]
    fn a_query_should_wait_for_its_answer_and_read_every_partition() {
        tauri::async_runtime::block_on(async {
            let (port, seen) = serve(|request, body| {
                let (status, answer) = match request {
                    "POST /api/v2/statements?async=true"
                        if body["statement"].as_str().unwrap().contains("current_") =>
                    {
                        (200, context("PUBLIC"))
                    }
                    "POST /api/v2/statements?async=true" => (202, json!({ "statementHandle": "h" })),
                    "GET /api/v2/statements/h" => {
                        (200, result(&[("N", "fixed"), ("D", "date")], &json!([["1", null]]), 2))
                    }
                    "GET /api/v2/statements/h?partition=1" => {
                        let mut gz = flate2::write::GzEncoder::new(vec![], flate2::Compression::default());
                        gz.write_all(br#"{"data":[["2","2024-01-31"]]}"#).unwrap();
                        return (200, gz.finish().unwrap());
                    }
                    other => panic!("{other}"),
                };
                (status, answer.to_string().into_bytes())
            });
            let mut c = open(port, &pem()).await;
            let (head, body) = sent(&seen, 0);
            assert!(head.contains("KEYPAIR_JWT") && head.contains("user-agent: TableMinus"), "{head}");
            assert_eq!(
                (&body["database"], &body["schema"], &body["warehouse"], &body["role"]),
                (&json!("DB"), &json!("PUBLIC"), &json!("WH"), &json!("ANALYST"))
            );
            let rows = c.fetch_with("select n, d from t where n > ?", &[Some("0")]).await.unwrap();
            assert_eq!(rows, [[Some("1".into()), None], [Some("2".into()), Some("2024-01-31".into())]]);
            assert_eq!(sent(&seen, 1).1["bindings"], json!({ "1": { "type": "TEXT", "value": "0" } }));
        });
    }

    #[test]
    fn a_transaction_should_go_out_as_one_request_at_commit() {
        tauri::async_runtime::block_on(async {
            let (port, seen) = serve(|_, _| (200, context("PUBLIC").to_string().into_bytes()));
            let mut c = open(port, "token").await;
            assert!(!sent(&seen, 0).0.contains("KEYPAIR_JWT"));
            c.batch("begin transaction").await.unwrap();
            c.execute_with("insert into t values (?)", &[Some("it's")]).await.unwrap();
            c.batch("rollback").await.unwrap();
            c.batch("begin transaction").await.unwrap();
            c.execute_with("delete from t where a = ?", &[Some("1")]).await.unwrap();
            c.execute_with("insert into t values (?)", &[Some("it's")]).await.unwrap();
            assert_eq!(seen.lock().unwrap().len(), 1, "nothing is sent before the commit");
            c.batch("commit").await.unwrap();
            let (_, body) = sent(&seen, 1);
            assert_eq!(
                body["statement"],
                "BEGIN;\ndelete from t where a = '1'\n;\ninsert into t values ('it''s')\n;\nCOMMIT;"
            );
            assert_eq!(body["parameters"]["MULTI_STATEMENT_COUNT"], "0");
        });
    }

    #[test]
    fn use_should_share_a_request_and_move_the_connection() {
        tauri::async_runtime::block_on(async {
            let (port, seen) = serve(|request, body| {
                let several = body["parameters"]["MULTI_STATEMENT_COUNT"] == "0";
                let answer = match request {
                    _ if several => json!({ "statementHandles": ["a", "b", "c"] }),
                    "GET /api/v2/statements/a" => {
                        result(&[("status", "text")], &json!([["Statement executed successfully."]]), 1)
                    }
                    "GET /api/v2/statements/b" => result(&[("number of rows inserted", "fixed")], &json!([["3"]]), 1),
                    "GET /api/v2/statements/c" => context("OTHER"),
                    _ => context("PUBLIC"),
                };
                (200, answer.to_string().into_bytes())
            });
            let mut c = open(port, "token").await;
            let mut out = Results::new(None);
            c.run("use schema other; insert into t select * from u;", &mut out).await.unwrap();
            let results = out.finish();
            let shown: Vec<_> = results.iter().map(|r| (r.columns.len(), r.affected)).collect();
            assert_eq!(shown, [(0, 0), (0, 3)]);
            assert!(sent(&seen, 1).1["statement"].as_str().unwrap().contains("current_schema()"));
            c.batch("select 1").await.unwrap();
            assert_eq!(seen.lock().unwrap().last().unwrap().1["schema"], "OTHER");
        });
    }

    #[test]
    fn a_stop_should_cancel_the_statement_on_the_server() {
        tauri::async_runtime::block_on(async {
            let (port, seen) = serve(|_, body| {
                if body["statement"].as_str().is_some_and(|s| s.contains("current_")) {
                    return (200, context("PUBLIC").to_string().into_bytes());
                }
                (202, json!({ "statementHandle": "slow" }).to_string().into_bytes())
            });
            let mut c = open(port, "token").await;
            let Stopper::Notify(stop) = c.stopper() else { panic!("another stopper") };
            let stopping = async {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                stop.notify_waiters();
            };
            let (ran, ()) = tokio::join!(c.batch("select system$wait(60)"), stopping);
            assert!(matches!(ran, Err(Error::Cancelled)), "{ran:?}");
            let last = seen.lock().unwrap().last().unwrap().0.clone();
            assert!(last.starts_with("POST /api/v2/statements/slow/cancel"), "{last}");
        });
    }

    #[test]
    fn a_token_should_never_go_out_without_tls() {
        let tls = Tls { mode: crate::connect::tls::TlsMode::Disable, ..Tls::default() };
        let secret = SecretString::from("token".to_string());
        let opened = tauri::async_runtime::block_on(Snowflake::open("snowflake://acct", Some(&secret), &tls, None));
        assert!(matches!(opened, Err(Error::Invalid(m)) if m.contains("HTTPS")));
    }

    #[test]
    fn a_refused_statement_should_give_the_servers_message() {
        tauri::async_runtime::block_on(async {
            let (port, _) = serve(|_, body| {
                if body["statement"].as_str().is_some_and(|s| s.contains("current_")) {
                    return (200, context("PUBLIC").to_string().into_bytes());
                }
                (422, json!({ "code": "002003", "message": "Object 'T' does not exist" }).to_string().into_bytes())
            });
            let e = open(port, "token").await.batch("select * from t").await.unwrap_err();
            assert!(e.to_string().contains("Object 'T' does not exist"), "{e}");
        });
    }
}
