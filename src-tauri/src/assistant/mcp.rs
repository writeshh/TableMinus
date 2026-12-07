//! The MCP server agents use to reach the user's databases: settings and access tokens in `mcp.json`, the
//! activity log, query approval, and the Tauri commands behind Settings › MCP. The HTTP side is in [`server`].

mod server;
mod setup;

use crate::error::{Error, Result};
use crate::safety::Unlock;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::oneshot;

/// How long a query waits for Allow before it counts as denied.
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);
/// Activity entries kept; older ones drop off.
const ACTIVITY_CAP: usize = 500;

/// What Settings › MCP edits, kept in `mcp.json` in the app config folder. Tokens are stored as SHA-256 hashes:
/// they are 256 random bits, so a slow password hash would add nothing.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    enabled: bool,
    #[serde(default = "default_port")]
    port: u16,
    /// Ask in the app before running anything that isn't provably read-only.
    #[serde(default = "yes")]
    approval: bool,
    #[serde(default)]
    tokens: Vec<Token>,
}

impl Default for Config {
    fn default() -> Self {
        Config { enabled: false, port: default_port(), approval: true, tokens: vec![] }
    }
}

fn default_port() -> u16 {
    47321
}

fn yes() -> bool {
    true
}

/// An access token: who may call, which connections it reaches and whether it may write.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Token {
    id: String,
    name: String,
    /// Hex SHA-256 of the token value; the value itself is shown once and never kept.
    hash: String,
    /// `None` reaches every open connection; a list also reaches those connections when they aren't open.
    connections: Option<Vec<String>>,
    read_only: bool,
    created: u64,
    /// The token written for the stdio bridge; revoking it gives the bridge a new one.
    #[serde(default)]
    bridge: bool,
}

impl Token {
    /// Whether this token may use the connection. "All connections" means the ones the user has open; a
    /// connection named in the token's list is reachable even when closed (the server opens it).
    fn reaches(&self, name: &str, open: bool) -> bool {
        match &self.connections {
            None => open,
            Some(list) => list.iter().any(|c| c == name),
        }
    }
}

/// One tool call, for Settings › MCP › Activity.
#[derive(Debug, Clone, Serialize)]
pub struct Activity {
    at: u64,
    token: String,
    tool: String,
    connection: Option<String>,
    sql: Option<String>,
    outcome: String,
}

/// An agent seen calling the server, by token. The server is stateless, so this is what there is of a connected
/// client: the token it uses, the name it gave when it initialized, and when it called.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Client {
    token: String,
    token_name: String,
    /// `name version` from the client's `initialize`; None until it sends one.
    agent: Option<String>,
    first: u64,
    last: u64,
    requests: u64,
}

/// What the server tells the UI.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// An agent wants to run this SQL; answer with `mcp_answer`. With `unlock` (a Safe level), allowing it takes
    /// the database password or Touch ID.
    Approval {
        id: u64,
        token: String,
        connection: String,
        sql: String,
        unlock: bool,
    },
    /// The approval was answered or timed out; the dialog can go.
    ApprovalClosed {
        id: u64,
    },
    Activity(Activity),
}

type Notify = Box<dyn Fn(Event) + Send + Sync>;

/// Everything the server and the commands share.
pub struct Shared {
    dir: PathBuf,
    open: crate::Open,
    prefs: crate::Prefs,
    config: Mutex<Config>,
    activity: Mutex<VecDeque<Activity>>,
    /// By token id; forgotten when the token is revoked or the app quits.
    clients: Mutex<HashMap<String, Client>>,
    /// Tokens kept in memory only, for as long as an assistant agent runs (acp.rs); never written to mcp.json.
    temporary: Mutex<Vec<Token>>,
    pending: Mutex<HashMap<u64, Pending>>,
    next_id: AtomicU64,
    server: Mutex<Option<server::Running>>,
    notify: Notify,
}

/// An approval waiting for the user's answer.
struct Pending {
    tx: oneshot::Sender<bool>,
    safe: Option<SafeCheck>,
}

/// At a Safe level, allowing is checked against the connection's stored password (if it has one).
#[derive(Clone)]
pub(crate) struct SafeCheck(pub Option<SecretString>);

/// The Tauri-managed handle on [`Shared`].
pub struct Mcp(pub Arc<Shared>);

/// A std mutex guard; a panic elsewhere while holding it leaves data that is still usable here.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}"); // writing to a String can't fail
        s
    })
}

fn hash(value: &str) -> String {
    hex(&Sha256::digest(value.as_bytes()))
}

/// `len` random bytes as hex: MCP tokens, and safe mode's batch grants.
pub(crate) fn random_hex(len: usize) -> Result<String> {
    let mut bytes = vec![0u8; len];
    getrandom::fill(&mut bytes).map_err(|_| Error::Invalid("the system random number generator failed"))?;
    Ok(hex(&bytes))
}

fn config_file(dir: &Path) -> PathBuf {
    dir.join("mcp.json")
}

/// The file the stdio bridge reads: the port and the bridge's token. The bridge binary has the same path built in.
fn bridge_file(dir: &Path) -> PathBuf {
    dir.join("mcp-bridge.json")
}

/// The settings, or the defaults when there is no file yet. An unreadable file is an error, so a save can't
/// overwrite tokens the user still has.
fn load(dir: &Path) -> Result<Config> {
    let path = config_file(dir);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(Error::McpConfig),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(source) => Err(Error::File { path: path.display().to_string(), source }),
    }
}

/// Writes to a temporary file readable only by the user, then renames it over `path`.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let failed = |source| Error::File { path: path.display().to_string(), source };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(failed)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    // A leftover temporary file would keep its old permissions, as `mode` only applies on creation.
    let _ = std::fs::remove_file(&tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(&tmp).and_then(|mut f| f.write_all(bytes)).map_err(failed)?;
    std::fs::rename(&tmp, path).map_err(failed)
}

#[derive(Serialize, Deserialize)]
struct BridgeFile {
    port: u16,
    token: String,
}

impl Shared {
    pub fn new(dir: PathBuf, open: crate::Open, prefs: crate::Prefs, notify: Notify) -> Result<Arc<Self>> {
        let config = load(&dir)?;
        Ok(Arc::new(Shared {
            dir,
            open,
            prefs,
            config: Mutex::new(config),
            activity: Mutex::new(VecDeque::new()),
            clients: Mutex::new(HashMap::new()),
            temporary: Mutex::new(Vec::new()),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            server: Mutex::new(None),
            notify,
        }))
    }

    /// Changes the settings and saves them; nothing changes in memory if the save fails.
    fn update(&self, change: impl FnOnce(&mut Config)) -> Result<Config> {
        let mut config = lock(&self.config);
        let mut next = config.clone();
        change(&mut next);
        write_private(&config_file(&self.dir), &serde_json::to_vec_pretty(&next)?)?;
        *config = next.clone();
        Ok(next)
    }

    /// The token presented as `Authorization: Bearer …`, if it is one of ours.
    fn caller(&self, bearer: &str) -> Option<Token> {
        use subtle::ConstantTimeEq;
        let given = hash(bearer);
        let matches = |t: &&Token| bool::from(t.hash.as_bytes().ct_eq(given.as_bytes()));
        let kept = lock(&self.config).tokens.iter().find(matches).cloned();
        kept.or_else(|| lock(&self.temporary).iter().find(matches).cloned())
    }

    /// A token that lives in memory only, reaching `connections`; returns its id and its value.
    pub(crate) fn temporary_token(
        &self,
        name: &str,
        connections: Vec<String>,
        read_only: bool,
    ) -> Result<(String, String)> {
        let value = format!("dbm_{}", random_hex(32)?);
        let token = new_token(name, &value, Some(connections), read_only, false)?;
        let id = token.id.clone();
        lock(&self.temporary).push(token);
        Ok((id, value))
    }

    pub(crate) fn drop_temporary(&self, id: &str) {
        lock(&self.temporary).retain(|t| t.id != id);
        lock(&self.clients).remove(id);
    }

    /// The port the server listens on, when it runs.
    pub(crate) fn running_port(&self) -> Option<u16> {
        lock(&self.server).as_ref().map(|r| r.port)
    }

    /// Notes a request made with `token`.
    fn seen(&self, token: &Token) {
        let at = now_ms();
        let mut clients = lock(&self.clients);
        let c = clients.entry(token.id.clone()).or_insert_with(|| Client {
            token: token.id.clone(),
            token_name: token.name.clone(),
            agent: None,
            first: at,
            last: at,
            requests: 0,
        });
        c.last = at;
        c.requests += 1;
    }

    /// Notes the name a client gave in its `initialize`.
    fn introduced(&self, token: &Token, name: &str, version: &str) {
        let label: String = format!("{name} {version}").trim().chars().take(80).collect();
        if let Some(c) = lock(&self.clients).get_mut(&token.id) {
            c.agent = Some(label);
        }
    }

    fn log(&self, entry: Activity) {
        let mut log = lock(&self.activity);
        if log.len() == ACTIVITY_CAP {
            log.pop_back();
        }
        log.push_front(entry.clone());
        drop(log);
        (self.notify)(Event::Activity(entry));
    }

    /// Asks the user to allow `sql`; no answer within [`APPROVAL_TIMEOUT`] is a denial. `safe` is a Safe level's
    /// check on allowing.
    async fn approve(&self, token: &Token, connection: &str, sql: &str, safe: Option<SafeCheck>) -> bool {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let unlock = safe.is_some();
        lock(&self.pending).insert(id, Pending { tx, safe });
        (self.notify)(Event::Approval {
            id,
            token: token.name.clone(),
            connection: connection.to_string(),
            sql: sql.to_string(),
            unlock,
        });
        let allowed = matches!(tokio::time::timeout(APPROVAL_TIMEOUT, rx).await, Ok(Ok(true)));
        lock(&self.pending).remove(&id);
        (self.notify)(Event::ApprovalClosed { id });
        allowed
    }

    fn answer(&self, id: u64, allow: bool) {
        if let Some(p) = lock(&self.pending).remove(&id) {
            // The request may have timed out meanwhile; then the answer has nowhere to go.
            let _ = p.tx.send(allow);
        }
    }

    /// The user's answer from the dialog. At a Safe level, allowing needs the password or Touch ID; a wrong one
    /// leaves the request waiting, so the dialog can ask again.
    async fn answer_checked(&self, id: u64, allow: bool, unlock: Option<&Unlock>) -> Result<()> {
        let safe = lock(&self.pending).get(&id).and_then(|p| p.safe.clone());
        if allow && let Some(SafeCheck(stored)) = safe {
            crate::safety::verify(unlock.ok_or(Error::PasswordRequired)?, stored.as_ref()).await?;
        }
        self.answer(id, allow);
        Ok(())
    }

    /// Makes sure the bridge token exists and its file names the current port.
    fn write_bridge_file(&self, port: u16) -> Result<()> {
        let path = bridge_file(&self.dir);
        let existing = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<BridgeFile>(&b).ok());
        let known = |token: &str| self.caller(token).is_some_and(|t| t.bridge);
        let token = match existing {
            Some(f) if known(&f.token) => f.token,
            _ => {
                let value = format!("dbm_{}", random_hex(32)?);
                let entry = new_token("Local bridge", &value, None, false, true)?;
                self.update(|c| {
                    c.tokens.retain(|t| !t.bridge);
                    c.tokens.push(entry);
                })?;
                value
            }
        };
        write_private(&path, &serde_json::to_vec_pretty(&BridgeFile { port, token })?)
    }

    /// Removes the bridge file once no server answers on its port: the bridge would otherwise send its token to
    /// whatever program takes the port next, another user's too. The next start writes a new token.
    pub(crate) fn remove_bridge_file(&self) {
        // Gone already is fine.
        let _ = std::fs::remove_file(bridge_file(&self.dir));
    }

    /// Starts or stops the server to match the settings.
    async fn apply(self: &Arc<Self>) -> Result<()> {
        let config = lock(&self.config).clone();
        let running = lock(&self.server).take();
        let keep = running.filter(|r| config.enabled && r.preferred == config.port);
        let running = match keep {
            Some(r) => Some(r),
            None if config.enabled => {
                let r = server::start(self.clone(), config.port).await?;
                self.write_bridge_file(r.port)?;
                Some(r)
            }
            None => {
                self.remove_bridge_file();
                None
            }
        };
        *lock(&self.server) = running;
        Ok(())
    }
}

fn new_token(
    name: &str,
    value: &str,
    connections: Option<Vec<String>>,
    read_only: bool,
    bridge: bool,
) -> Result<Token> {
    Ok(Token {
        id: random_hex(8)?,
        name: name.to_string(),
        hash: hash(value),
        connections,
        read_only,
        created: now_ms(),
        bridge,
    })
}

/// Sets up the MCP state and starts the server if it's enabled. A failure here is reported, not fatal: the
/// rest of the app works without MCP.
pub fn setup(app: &AppHandle, open: crate::Open, prefs: crate::Prefs) -> Result<()> {
    let emitter = app.clone();
    let notify: Notify = Box::new(move |event| {
        if matches!(event, Event::Approval { .. })
            && let Some(window) = emitter.get_webview_window("main")
        {
            // Best effort: the approval dialog still shows when the window can't take focus.
            let _ = window.set_focus();
        }
        // Nobody listening (no window yet) is fine; activity is also kept in the log.
        let _ = emitter.emit("mcp", event);
    });
    let shared = Shared::new(app.path().app_config_dir()?, open, prefs, notify)?;
    app.manage(Mcp(shared.clone()));
    tauri::async_runtime::spawn(async move {
        if let Err(e) = shared.apply().await {
            eprintln!("MCP server could not start: {e}");
        }
    });
    Ok(())
}

/// What Settings › MCP shows.
#[derive(Debug, Serialize)]
pub struct Status {
    enabled: bool,
    port: u16,
    /// The port actually in use: the preferred one, or another when that was taken.
    running_port: Option<u16>,
    approval: bool,
    tokens: Vec<Token>,
    /// The stdio bridge binary agents launch, and whether it is there.
    bridge: String,
    bridge_exists: bool,
}

/// The stdio bridge binary, next to the app's executable.
pub(crate) fn bridge_path() -> PathBuf {
    std::env::current_exe()
        .map_or_default(|exe| exe.with_file_name(format!("tableminus-mcp{}", std::env::consts::EXE_SUFFIX)))
}

fn status(shared: &Shared) -> Status {
    let config = lock(&shared.config).clone();
    let bridge = bridge_path();
    Status {
        enabled: config.enabled,
        port: config.port,
        running_port: lock(&shared.server).as_ref().map(|r| r.port),
        approval: config.approval,
        tokens: config.tokens,
        bridge_exists: bridge.is_file(),
        bridge: bridge.display().to_string(),
    }
}

#[tauri::command]
#[expect(clippy::needless_pass_by_value, reason = "Tauri hands command arguments over by value")]
pub fn mcp_status(mcp: State<'_, Mcp>) -> Status {
    status(&mcp.0)
}

/// Adds the bridge to `agent`'s MCP config file (one-click setup; see `setup.rs`).
#[tauri::command]
pub async fn mcp_install(agent: setup::Agent) -> Result<setup::Installed> {
    let bridge = bridge_path();
    if !bridge.is_file() {
        return Err(Error::Invalid(
            "the tableminus-mcp bridge isn't next to the app, so there's nothing to point the agent at",
        ));
    }
    let path = agent.config_path()?;
    tauri::async_runtime::spawn_blocking(move || setup::add_bridge(&path, &bridge.display().to_string())).await?
}

/// Saves the server settings and starts, stops or moves the server to match.
#[tauri::command]
pub async fn mcp_configure(mcp: State<'_, Mcp>, enabled: bool, port: u16, approval: bool) -> Result<Status> {
    if port < 1024 {
        return Err(Error::Invalid("choose a port from 1024 to 65535"));
    }
    mcp.0.update(|c| (c.enabled, c.port, c.approval) = (enabled, port, approval))?;
    mcp.0.apply().await?;
    Ok(status(&mcp.0))
}

/// Creates a token and returns its value, the only time it is shown.
#[tauri::command]
#[expect(clippy::needless_pass_by_value, reason = "Tauri hands command arguments over by value")]
pub fn mcp_create_token(
    mcp: State<'_, Mcp>,
    name: String,
    connections: Option<Vec<String>>,
    read_only: bool,
) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::Invalid("give the token a name"));
    }
    let value = format!("dbm_{}", random_hex(32)?);
    let token = new_token(name, &value, connections, read_only, false)?;
    mcp.0.update(|c| c.tokens.push(token))?;
    Ok(value)
}

#[tauri::command]
#[expect(clippy::needless_pass_by_value, reason = "Tauri hands command arguments over by value")]
pub fn mcp_revoke_token(mcp: State<'_, Mcp>, id: String) -> Result<()> {
    mcp.0.update(|c| c.tokens.retain(|t| t.id != id))?;
    lock(&mcp.0.clients).remove(&id);
    // When it was the bridge's token, the bridge gets a new one straight away.
    let port = lock(&mcp.0.server).as_ref().map(|r| r.port);
    port.map_or(Ok(()), |port| mcp.0.write_bridge_file(port))
}

#[tauri::command]
#[expect(clippy::needless_pass_by_value, reason = "Tauri hands command arguments over by value")]
pub fn mcp_activity(mcp: State<'_, Mcp>) -> Vec<Activity> {
    lock(&mcp.0.activity).iter().cloned().collect()
}

/// The clients seen since the app started, the most recent first.
#[tauri::command]
#[expect(clippy::needless_pass_by_value, reason = "Tauri hands command arguments over by value")]
pub fn mcp_clients(mcp: State<'_, Mcp>) -> Vec<Client> {
    let mut list: Vec<Client> = lock(&mcp.0.clients).values().cloned().collect();
    list.sort_by_key(|c| std::cmp::Reverse(c.last));
    list
}

#[tauri::command]
#[expect(clippy::needless_pass_by_value, reason = "Tauri hands command arguments over by value")]
pub fn mcp_clear_activity(mcp: State<'_, Mcp>) {
    lock(&mcp.0.activity).clear();
}

#[tauri::command]
pub async fn mcp_answer(mcp: State<'_, Mcp>, id: u64, allow: bool, unlock: Option<Unlock>) -> Result<()> {
    mcp.0.answer_checked(id, allow, unlock.as_ref()).await
}

#[cfg(test)]
mod tests;
