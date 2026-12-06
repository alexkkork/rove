//! Rove on the web.
//!
//! The desktop app's engine (accounts, games, launching, clients, execution,
//! scripts) behind an HTTP + WebSocket API, so the same interface runs in a
//! browser. Every visitor gets a private session: their own accounts,
//! clients, scripts and settings.
//!
//! Privacy: Roblox cookies live only in this process's memory (and, for a
//! moment, in a RAM-backed handoff file the worker deletes after reading).
//! When a visitor has been gone for `IDLE_MINUTES`, their clients are stopped
//! and the whole session, cookies included, is erased. The browser keeps its
//! own copy and re-sends it when the visitor comes back.

#[path = "../../src-tauri/src/chat_history.rs"]
mod chat_history;
#[path = "../../src-tauri/src/files.rs"]
mod files;
mod owner;
mod owner_check;
mod owner_rpc;
mod reports;
mod bot;
/// The public API (/api/v1): personal keys for people's own code and bots.
mod api;
#[path = "../../src-tauri/src/instances.rs"]
mod instances;
#[path = "../../src-tauri/src/logbook.rs"]
mod logbook;
#[path = "../../src-tauri/src/library.rs"]
mod library;
#[path = "../../src-tauri/src/roblox.rs"]
mod roblox;
#[path = "../../src-tauri/src/util.rs"]
mod util;
#[path = "../../src-tauri/src/vault.rs"]
mod vault;
/// Load tests of a creator's own experience (shared with the desktop app).
#[path = "../../src-tauri/src/loadtest.rs"]
mod loadtest;
#[path = "../../src-tauri/src/loadtest_owner.rs"]
mod loadtest_owner;
mod loadtest_web;

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, Path as UrlPath, Query, State as AxState,
    },
    http::{HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use instances::{InstanceView, LaunchOptions, LaunchSpec, Manager, UiRequest};
use library::{GameRef, Library};
use roblox::Rbx;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::broadcast;
use tower_http::{cors::CorsLayer, limit::RequestBodyLimitLayer};
use vault::{Account, Vault};

type Res<T> = Result<T, String>;

// ---------- configuration ----------

struct Config {
    /// ROVE_WEB_KEEP_ACCOUNTS=<dir>: a private single-user server (rovesource
    /// /play) keeps accounts in an encrypted vault file there, so they stay
    /// across sessions, restarts and browsers. Off on the public server.
    keep_accounts: Option<PathBuf>,
    worker: PathBuf,
    data_root: PathBuf,
    profile_root: PathBuf,
    /// ROVE_WEB_LOGS: each session's full client output, for the console's
    /// search (on disk, not under /run: it can reach 100 MB a client). Each
    /// rove-web process uses its own folder in it; a session's folder goes
    /// when the session ends.
    log_root: PathBuf,
    idle: Duration,
    max_clients: usize,
    max_clients_per_session: usize,
    max_sessions: usize,
    max_sessions_per_ip: usize,
    max_accounts_per_session: usize,
    origins: Vec<String>,
    /// The older rove-webs still running (rolling deploys): a session this
    /// one doesn't have is looked up in each, in order, so their clients keep
    /// running while every new visitor gets this version.
    /// ROVE_PEER, comma-separated, e.g. http://127.0.0.1:8798,http://127.0.0.1:8790.
    peers: Vec<String>,
    /// ROVE_WEB_OWNER_VAULT: a private, single-owner rove-web
    /// (rovesource /play). Accounts, settings, scripts, files and games live
    /// on this machine in this directory, in one owner profile and one
    /// session that never expires. Off (unset) on play.rove.wtf.
    owner_vault: Option<PathBuf>,
}

fn env_num(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

impl Config {
    fn from_env() -> Self {
        Self {
            worker: std::env::var_os("ROVE_WORKER_BIN")
                .map(PathBuf::from)
                .unwrap_or_else(|| "/home/rove/rove/bin/rove-session-worker".into()),
            // RAM-backed (systemd RuntimeDirectory under /run): cookie handoff
            // files never reach the disk.
            data_root: std::env::var_os("ROVE_WEB_DATA").map(PathBuf::from).unwrap_or_else(|| "/run/rove-web".into()),
            // Saved profiles: settings, scripts, games and account labels.
            // Never Roblox cookies.
            profile_root: std::env::var_os("ROVE_WEB_PROFILES")
                .map(PathBuf::from)
                .unwrap_or_else(|| "/home/rove/rove-web/profiles".into()),
            log_root: std::env::var_os("ROVE_WEB_LOGS").map(PathBuf::from).unwrap_or_else(|| "/home/rove/rove-web/session-logs".into()),
            idle: Duration::from_secs(env_num("ROVE_IDLE_MINUTES", 10) as u64 * 60),
            max_clients: env_num("ROVE_MAX_CLIENTS", 20),
            max_clients_per_session: env_num("ROVE_MAX_CLIENTS_PER_SESSION", 3),
            max_sessions: env_num("ROVE_MAX_SESSIONS", 300),
            max_sessions_per_ip: env_num("ROVE_MAX_SESSIONS_PER_IP", 4),
            max_accounts_per_session: env_num("ROVE_MAX_ACCOUNTS_PER_SESSION", 20),
            keep_accounts: std::env::var_os("ROVE_WEB_KEEP_ACCOUNTS").filter(|v| !v.is_empty()).map(PathBuf::from),
            origins: std::env::var("ROVE_ORIGINS")
                .unwrap_or_else(|_| "https://rovesource.vercel.app".into())
                .split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect(),
            peers: std::env::var("ROVE_PEER")
                .unwrap_or_default()
                .split(',')
                .map(|p| p.trim().trim_end_matches('/').to_owned())
                .filter(|p| p.starts_with("http://127.0.0.1:"))
                .collect(),
            owner_vault: std::env::var_os("ROVE_WEB_OWNER_VAULT").filter(|v| !v.is_empty()).map(PathBuf::from),
        }
    }
}

// ---------- sessions ----------

struct Session {
    id: String,
    ip: IpAddr,
    dir: PathBuf,
    profile: PathBuf,
    vault: Mutex<Vault>,
    library: Mutex<Library>,
    /// Rove-User-Identifier for this visitor's clients.
    user_identifier: String,
    manager: Arc<Manager>,
    batches: Mutex<HashMap<String, Arc<AtomicBool>>>,
    events: broadcast::Sender<(String, Value)>,
    last_seen: Mutex<Instant>,
    sockets: Mutex<usize>,
    bucket: Mutex<(f64, Instant)>,
    /// UI preview polls and input have their own limits (see `allow_ui`).
    ui_limits: Mutex<UiLimits>,
    /// The profile's workspace (writefile/readfile), shared by its clients.
    workspace: files::Workspace,
    seen_saved: Mutex<Instant>,
    /// The clients' full output (logbook.rs); erased when the session ends.
    log_dir: PathBuf,
    /// Owner mode: the on-disk vault replaces `vault`.
    owner: Option<Arc<owner::OwnerVault>>,
}

impl Session {
    fn touch(&self) {
        *self.last_seen.lock().unwrap() = Instant::now();
        // The profile (and its workspace) is kept while it is used: note the
        // visit, at most every ten minutes.
        let mut saved = self.seen_saved.lock().unwrap();
        if saved.elapsed() > Duration::from_secs(600) {
            *saved = Instant::now();
            let _ = std::fs::write(self.profile.join(".seen"), util::now_ms().to_string());
        }
    }

    fn emit(&self, event: &str, payload: Value) {
        let _ = self.events.send((event.to_owned(), payload));
    }

    fn sync_autoexec(&self) {
        let library = self.library.lock().unwrap();
        let enabled = library.setting_bool("execution", "autoexec");
        self.manager.set_autoexec(library.autoexec_sources(), enabled);
    }

    /// Clients started from now on send this visitor's identity headers.
    fn sync_identity(&self) {
        let hwid = self.library.lock().unwrap().hwid();
        self.manager.set_identity(Some(self.user_identifier.clone()), hwid);
    }

    /// 30 requests per second sustained, bursts of 60.
    fn allow_request(&self) -> bool {
        let mut b = self.bucket.lock().unwrap();
        let now = Instant::now();
        b.0 = (b.0 + now.duration_since(b.1).as_secs_f64() * 30.0).min(60.0);
        b.1 = now;
        if b.0 >= 1.0 {
            b.0 -= 1.0;
            true
        } else {
            false
        }
    }

    /// UI preview commands, instead of the general limit: renders 30 a
    /// second, assets 30 a second (bursts of 60, a page full of images),
    /// GUI actions and display changes 60 a second (bursts of 120).
    fn allow_ui(&self, cmd: &str, now: Instant) -> bool {
        let mut limits = self.ui_limits.lock().unwrap();
        match cmd {
            "ui_render" => limits.render.take(now),
            "ui_asset" => limits.asset.take(now),
            _ => limits.action.take(now),
        }
    }

    fn active_clients(&self) -> usize {
        active(&self.manager.views())
    }

    fn end(&self) {
        self.manager.kill_all();
        for flag in self.batches.lock().unwrap().values() {
            flag.store(true, Ordering::Relaxed);
        }
        // Erase cookies from memory and the session's RAM files. The saved
        // profile (no cookies in it) stays for the visitor's next visit.
        let mut vault = self.vault.lock().unwrap();
        for account in vault.accounts.iter_mut() {
            account.cookie.clear();
        }
        vault.accounts.clear();
        let _ = std::fs::remove_dir_all(&self.dir);
        self.manager.set_log_dir(None);
        let _ = std::fs::remove_dir_all(&self.log_dir);
    }
}

/// A token bucket: `rate` requests a second sustained, bursts of `burst`.
struct Bucket {
    tokens: f64,
    at: Instant,
    rate: f64,
    burst: f64,
}

impl Bucket {
    fn new(rate: f64, burst: f64) -> Self {
        Self { tokens: burst, at: Instant::now(), rate, burst }
    }

    fn take(&mut self, now: Instant) -> bool {
        self.tokens = (self.tokens + now.saturating_duration_since(self.at).as_secs_f64() * self.rate).min(self.burst);
        self.at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

struct UiLimits {
    render: Bucket,
    asset: Bucket,
    action: Bucket,
}

impl Default for UiLimits {
    fn default() -> Self {
        Self { render: Bucket::new(30.0, 30.0), asset: Bucket::new(30.0, 60.0), action: Bucket::new(60.0, 120.0) }
    }
}

fn is_ui_command(cmd: &str) -> bool {
    matches!(cmd, "ui_render" | "ui_gui" | "ui_asset" | "ui_display")
}

/// Upper-case hex SHA-256 of `domain:key` (same form as the client's own).
fn identity_hash(domain: &str, key: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(format!("{domain}:{key}").as_bytes()).iter().map(|b| format!("{b:02X}")).collect()
}

fn profile_hash(key: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("rove-web-profile:{key}").as_bytes());
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

fn valid_key(key: Option<String>) -> Option<String> {
    key.filter(|k| k.len() == 64 && k.chars().all(|c| c.is_ascii_hexdigit())).map(|k| k.to_ascii_lowercase())
}

fn random_key() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

/// Copies a profile folder (files and subfolders; links are skipped).
fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    util::private_dir(to).map_err(std::io::Error::other)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let kind = e.file_type()?;
        let dest = to.join(e.file_name());
        if kind.is_dir() {
            copy_tree(&e.path(), &dest)?;
        } else if kind.is_file() {
            std::fs::copy(e.path(), &dest)?;
        }
    }
    Ok(())
}

/// Account labels the visitor set (alias, note, group, colour, favourite,
/// order), saved in their profile by Roblox user id. Never the cookie.
fn save_labels(s: &Session) {
    let vault = s.vault.lock().unwrap();
    let labels: Map<String, Value> = vault
        .accounts
        .iter()
        .map(|a| {
            (
                a.user_id.to_string(),
                json!({"alias": a.alias, "note": a.note, "group": a.group, "color": a.color,
                    "favorite": a.favorite, "order": a.order}),
            )
        })
        .collect();
    drop(vault);
    let _ = util::write_json(&s.profile.join("accounts.json"), &Value::Object(labels));
}

fn apply_labels(s: &Session, account: &mut Account) {
    let Some(labels) = util::read_json(&s.profile.join("accounts.json")) else { return };
    let Some(l) = labels.get(account.user_id.to_string()) else { return };
    let text = |k: &str| l.get(k).and_then(Value::as_str).map(str::to_owned);
    if let Some(v) = text("alias") { account.alias = v; }
    if let Some(v) = text("note") { account.note = v; }
    if let Some(v) = text("group") { if !v.is_empty() { account.group = v; } }
    if let Some(v) = text("color") { account.color = v; }
    if let Some(v) = l.get("favorite").and_then(Value::as_bool) { account.favorite = v; }
    if let Some(v) = l.get("order").and_then(Value::as_i64) { account.order = v; }
}

fn active(views: &[InstanceView]) -> usize {
    views.iter().filter(|v| v.status != "ended" && v.status != "error").count()
}

struct App {
    cfg: Config,
    rbx: Arc<Rbx>,
    /// Public Roblox lookups shared by every visitor: (when, ttl, answer).
    cache: Mutex<HashMap<String, (Instant, Duration, Value)>>,
    /// Identical lookups already on their way to Roblox; later callers wait
    /// for the first one instead of asking again.
    pending: tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::OnceCell<Res<Value>>>>>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    created: Mutex<HashMap<IpAddr, Vec<Instant>>>,
    reports: reports::Reports,
    /// The Discord bot's own state (bot.rs), beside the reports.
    bot: bot::Bot,
    /// Per-client-IP limit on /api/roblox/public (cache hits are free).
    public_limit: PublicLimit,
    /// Owner mode: the vault, and the one session every tab shares.
    owner: Option<Arc<owner::OwnerVault>>,
    owner_session: Mutex<Option<Arc<Session>>>,
    /// The public API's keys, limits, runs and webhooks (api.rs).
    api: api::Api,
}

impl App {
    fn session(&self, headers: &HeaderMap) -> Res<Arc<Session>> {
        let id = headers
            .get("x-rove-session")
            .and_then(|v| v.to_str().ok())
            .ok_or("no session")?;
        self.sessions.lock().unwrap().get(id).cloned().ok_or_else(|| "session-expired".into())
    }

    fn total_clients(&self) -> usize {
        self.sessions.lock().unwrap().values().map(|s| s.active_clients()).sum()
    }

    /// `hwid_hint`: a HWID this visitor's browser kept, used only when the
    /// profile has none yet (a new profile key, but the same browser).
    fn create_session(self: &Arc<Self>, ip: IpAddr, key: Option<String>, hwid_hint: Option<String>) -> Res<(Arc<Session>, String)> {
        if self.owner.is_some() {
            return self.owner_session(ip, key, hwid_hint);
        }
        {
            // At most 20 new sessions per address per 10 minutes.
            let mut created = self.created.lock().unwrap();
            let list = created.entry(ip).or_default();
            list.retain(|t| t.elapsed() < Duration::from_secs(600));
            if list.len() >= 20 {
                return Err("Slow down: too many new sessions from your network.".into());
            }
            list.push(Instant::now());
        }
        let evicted = {
            let mut sessions = self.sessions.lock().unwrap();
            if sessions.len() >= self.cfg.max_sessions {
                return Err("Rove is full right now. Try again in a few minutes.".into());
            }
            let mut evicted = None;
            if sessions.values().filter(|s| s.ip == ip).count() >= self.cfg.max_sessions_per_ip {
                // Every Rove page (the site, the docs, the web app, each on its
                // own address) keeps its own session, and an unused one lives
                // for the idle time. Rather than refuse the visitor, end this
                // network's least recently used session that runs no client
                // and has no page connected, or that runs no client and has
                // been quiet for two minutes.
                let spare = sessions
                    .values()
                    .filter(|s| s.ip == ip && s.owner.is_none() && s.active_clients() == 0)
                    .filter(|s| *s.sockets.lock().unwrap() == 0 || s.last_seen.lock().unwrap().elapsed() > Duration::from_secs(120))
                    .max_by_key(|s| s.last_seen.lock().unwrap().elapsed())
                    .map(|s| s.id.clone());
                match spare {
                    Some(id) => evicted = sessions.remove(&id),
                    None => return Err("Too many open Rove tabs from your network. Close one and try again.".into()),
                }
            }
            evicted
        };
        if let Some(old) = evicted {
            old.end();
        }
        // The visitor's saved profile: keyed by a hash of their secret key, so
        // the key itself is never stored here.
        let key = valid_key(key).unwrap_or_else(random_key);
        let profile = util::private_dir(&self.cfg.profile_root.join(profile_hash(&key)))?;
        let session = self.build_session(ip, profile, &key, hwid_hint, None)?;
        Ok((session, key))
    }

    /// Owner mode: every tab (and every device signed in to rovesource)
    /// shares one session and one profile, kept beside the vault. It never
    /// expires, so clients keep running with no tab open.
    fn owner_session(self: &Arc<Self>, ip: IpAddr, key: Option<String>, hwid_hint: Option<String>) -> Res<(Arc<Session>, String)> {
        let vault = self.owner.clone().ok_or("no owner vault")?;
        let mut slot = self.owner_session.lock().unwrap();
        if let Some(s) = slot.as_ref() {
            return Ok((s.clone(), String::new()));
        }
        let profile = vault.dir().join("profile");
        let id_file = vault.dir().join("owner.id");
        let browser_key = valid_key(key);
        let owner_key = match std::fs::read_to_string(&id_file).ok().and_then(|k| valid_key(Some(k.trim().to_owned()))) {
            Some(k) => k,
            None => {
                // First run: bring along the profile this browser already had
                // (settings, scripts, workspace files, saved games, account
                // labels) and keep its identity, so nothing changes for the
                // owner's clients.
                let k = browser_key.clone().unwrap_or_else(random_key);
                let old = self.cfg.profile_root.join(profile_hash(&k));
                if browser_key.is_some() && old.is_dir() && !profile.exists() {
                    copy_tree(&old, &profile).map_err(|e| format!("Could not copy your profile: {e}"))?;
                }
                util::write_private_atomic(&id_file, k.as_bytes())?;
                k
            }
        };
        let profile = util::private_dir(&profile)?;
        let session = self.build_session(ip, profile, &owner_key, hwid_hint, Some(vault))?;
        *slot = Some(session.clone());
        Ok((session, String::new()))
    }

    fn build_session(
        self: &Arc<Self>,
        ip: IpAddr,
        profile: PathBuf,
        key: &str,
        hwid_hint: Option<String>,
        owner: Option<Arc<owner::OwnerVault>>,
    ) -> Res<Arc<Session>> {
        let id = random_key();
        let dir = self.cfg.data_root.join(&id[..16]);
        let dir = util::private_dir(&dir)?;
        let _ = std::fs::write(profile.join(".seen"), util::now_ms().to_string());
        let library = Library::open(profile.clone())?;
        // Bounded: about 25 s of events (log batches every 100 ms, client
        // cards twice a second). A socket that falls further behind skips
        // ahead and is told so (see event_stream), instead of the server
        // keeping everything for it.
        let (tx, _) = broadcast::channel(EVENT_BACKLOG);
        let events = tx.clone();
        let emit: instances::Emit = Arc::new(move |event, payload| {
            let _ = events.send((event.to_owned(), payload));
        });
        let manager = Manager::new(emit, self.cfg.worker.clone(), dir.join("handoff"));
        // This session's full client output, for search; erased with the session.
        let log_dir = session_log_dir(&self.cfg.log_root, &id);
        manager.set_log_dir(Some(log_dir.clone()));
        let workspace = files::Workspace::open(profile.join("workspace"))?;
        manager.set_workspace(Some(workspace.root().to_path_buf()));
        // The visitor's in-game chat history lives in their own profile.
        manager.set_chat_history(Some(profile.join("chat")));
        // Clients run here; the visitor's browser copies what scripts copy.
        manager.set_clipboard_to_app(true);
        // UNC request headers. Every visitor shares this machine's hardware,
        // so the user identifier comes from the profile key (same visitor,
        // same value on any computer, key not revealed) and the HWID is the
        // profile's saved one: picked once (from the browser's kept copy if
        // the profile is new) and changed only by the visitor in Settings.
        let user_identifier = identity_hash("rove-user-identifier", key);
        let mut library = library;
        library.ensure_hwid(hwid_hint.as_deref(), || identity_hash("rove-fingerprint", key))?;
        let session = Arc::new(Session {
            id: id.clone(),
            ip,
            dir,
            profile,
            vault: Mutex::new(match (&self.cfg.keep_accounts, &owner) {
                (Some(dir), None) => {
                    let dir = util::private_dir(dir)?;
                    if !dir.join("vault.key").exists() {
                        let mut key = [0u8; 32];
                        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut key);
                        util::write_private_atomic(&dir.join("vault.key"), base64::Engine::encode(&base64::engine::general_purpose::STANDARD, key).as_bytes())?;
                    }
                    Vault::open(&dir)?
                }
                _ => Vault::memory(),
            }),
            library: Mutex::new(library),
            user_identifier,
            manager,
            batches: Mutex::new(HashMap::new()),
            events: tx,
            last_seen: Mutex::new(Instant::now()),
            sockets: Mutex::new(0),
            bucket: Mutex::new((60.0, Instant::now())),
            ui_limits: Mutex::new(UiLimits::default()),
            workspace,
            seen_saved: Mutex::new(Instant::now()),
            log_dir,
            owner,
        });
        // "Stay until I leave" still ends with the session: when the visitor
        // has been gone for the idle window, their clients are stopped.
        session.sync_autoexec();
        session.sync_identity();
        self.sessions.lock().unwrap().insert(id, session.clone());
        Ok(session)
    }

    /// Profiles nobody has opened for 60 days are deleted, and their
    /// workspace files after 7 days. Profiles in use are never touched.
    fn prune_profiles(&self) {
        let Ok(entries) = std::fs::read_dir(&self.cfg.profile_root) else { return };
        let now = util::now_ms();
        let live: HashSet<PathBuf> = self.sessions.lock().unwrap().values().map(|s| s.profile.clone()).collect();
        for e in entries.flatten() {
            if live.contains(&e.path()) {
                continue;
            }
            let seen = std::fs::read_to_string(e.path().join(".seen")).ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(now);
            let away = now.saturating_sub(seen);
            if away > 60 * 86_400_000 {
                let _ = std::fs::remove_dir_all(e.path());
            } else if away > files::WORKSPACE_KEEP_DAYS * 86_400_000 {
                let _ = std::fs::remove_dir_all(e.path().join("workspace"));
            }
        }
    }

    fn reap(&self) {
        let expired: Vec<Arc<Session>> = {
            let mut sessions = self.sessions.lock().unwrap();
            let ids: Vec<String> = sessions
                .values()
                .filter(|s| s.owner.is_none() && *s.sockets.lock().unwrap() == 0 && s.last_seen.lock().unwrap().elapsed() > self.cfg.idle)
                .map(|s| s.id.clone())
                .collect();
            ids.iter().filter_map(|id| sessions.remove(id)).collect()
        };
        for session in expired {
            session.end();
        }
    }
}

// ---------- http ----------

fn ok(value: Value) -> Response {
    Json(json!({"ok": true, "data": value})).into_response()
}

fn fail(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"ok": false, "error": message.into()}))).into_response()
}

fn client_ip(headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
    // Behind Caddy on this machine: trust its X-Forwarded-For.
    if peer.ip().is_loopback() {
        if let Some(ip) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .and_then(|v| v.trim().parse().ok())
        {
            return ip;
        }
    }
    peer.ip()
}

async fn new_session(
    AxState(app): AxState<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    let body = body.map(|b| b.0).unwrap_or(Value::Null);
    let key = body.get("profile").and_then(Value::as_str).map(str::to_owned);
    let hwid_hint = body.get("hwid").and_then(Value::as_str).map(str::to_owned);
    match app.create_session(client_ip(&headers, peer), key, hwid_hint) {
        Ok((s, key)) => {
            let hwid = s.library.lock().unwrap().hwid();
            ok(json!({"session": s.id, "profile": key, "hwid": hwid, "idle_minutes": app.cfg.idle.as_secs() / 60,
                "max_clients": app.cfg.max_clients_per_session, "owner": s.owner.is_some()}))
        }
        Err(e) => fail(StatusCode::TOO_MANY_REQUESTS, e),
    }
}

#[derive(Deserialize)]
struct FileQuery {
    path: String,
}

/// Raw file bytes for the browser to save.
async fn file_download(AxState(app): AxState<Arc<App>>, headers: HeaderMap, Query(q): Query<FileQuery>) -> Response {
    let session = match app.session(&headers) {
        Ok(s) => s,
        Err(e) => return fail(StatusCode::UNAUTHORIZED, e),
    };
    if !session.allow_request() {
        return fail(StatusCode::TOO_MANY_REQUESTS, "Slow down a little");
    }
    session.touch();
    match session.workspace.bytes(&q.path) {
        Ok((path, bytes)) => {
            let name = path.rsplit('/').next().unwrap_or("file").replace(['"', '\\', '\r', '\n'], "_");
            (
                [
                    (axum::http::header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                    (axum::http::header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
                ],
                bytes,
            )
                .into_response()
        }
        Err(e) => fail(StatusCode::NOT_FOUND, e),
    }
}

/// Raw file bytes from the browser (uploads up to the 100 MB file limit).
async fn file_upload(AxState(app): AxState<Arc<App>>, headers: HeaderMap, Query(q): Query<FileQuery>, body: axum::body::Bytes) -> Response {
    let session = match app.session(&headers) {
        Ok(s) => s,
        Err(e) => return fail(StatusCode::UNAUTHORIZED, e),
    };
    if !session.allow_request() {
        return fail(StatusCode::TOO_MANY_REQUESTS, "Slow down a little");
    }
    session.touch();
    match session.workspace.write(&q.path, &body) {
        Ok(v) => ok(v),
        Err(e) => fail(StatusCode::OK, e),
    }
}

/// POST /api/tickets {tickets: [{id, key}]}: the sender's view of their own reports.
async fn tickets_get(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    match app.reports.tickets(client_ip(&headers, peer), &body["tickets"], body["discord"].as_str().unwrap_or("")) {
        Ok(v) => ok(v),
        Err(e) => fail(StatusCode::TOO_MANY_REQUESTS, e),
    }
}

/// POST /api/ticket/message {id, key, text}: the sender adds a message.
async fn ticket_message(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    match app.reports.ticket_message(client_ip(&headers, peer), body["id"].as_str().unwrap_or(""), body["key"].as_str().unwrap_or(""), body["discord"].as_str().unwrap_or(""), body["text"].as_str().unwrap_or("")) {
        Ok(v) => ok(v),
        Err(e) => fail(StatusCode::OK, e),
    }
}

/// POST /api/ticket/priority {id, key, priority}: the sender says how urgent it is.
async fn ticket_priority(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    match app.reports.ticket_priority(client_ip(&headers, peer), body["id"].as_str().unwrap_or(""), body["key"].as_str().unwrap_or(""), body["discord"].as_str().unwrap_or(""), &body["priority"]) {
        Ok(v) => ok(v),
        Err(e) => fail(StatusCode::OK, e),
    }
}

// ---------- Discord sign-in for reports ----------

/// This server's address as browsers reach it: ROVE_PUBLIC_URL, or the host
/// the request came to. Discord only accepts the callback address registered
/// on the application, so a made-up host gets nowhere.
fn public_base(headers: &HeaderMap) -> String {
    if let Some(url) = std::env::var("ROVE_PUBLIC_URL").ok().filter(|v| !v.is_empty()) {
        return url.trim_end_matches('/').to_owned();
    }
    let host = ["x-forwarded-host", "host"]
        .iter()
        .find_map(|name| headers.get(*name).and_then(|v| v.to_str().ok()))
        .filter(|host| !host.is_empty() && host.len() <= 255 && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']')))
        .unwrap_or("localhost");
    let local = host.starts_with("127.0.0.1") || host.starts_with("localhost") || host.starts_with("[::1]");
    format!("{}://{host}", if local { "http" } else { "https" })
}

fn discord_callback(headers: &HeaderMap) -> String {
    format!("{}/api/discord/callback", public_base(headers))
}

/// A page for the browser tab that went to Discord. Never framed or cached.
fn discord_page(status: StatusCode, title: &str, body: &str) -> Response {
    (
        status,
        [
            ("content-type", "text/html; charset=utf-8"),
            ("cache-control", "no-store"),
            ("x-frame-options", "DENY"),
            ("referrer-policy", "no-referrer"),
            ("content-security-policy", "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'"),
        ],
        reports::discord::page(title, body),
    )
        .into_response()
}

fn discord_redirect(to: &str) -> Response {
    match HeaderValue::from_str(to) {
        Ok(location) => (StatusCode::FOUND, [(axum::http::header::LOCATION, location), (axum::http::header::CACHE_CONTROL, HeaderValue::from_static("no-store"))]).into_response(),
        Err(_) => discord_page(StatusCode::BAD_REQUEST, "That didn't work", "<p>Go back to Rove and try again.</p>"),
    }
}

/// GET /api/discord/config: whether Discord sign-in exists and is required.
async fn discord_config(AxState(app): AxState<Arc<App>>) -> Response {
    ok(app.reports.discord_config())
}

/// GET /api/discord/start: sends the browser to Discord.
/// `?return=<page of the web app>&n=<its random value>` (web) or
/// `?poll=<id>&code=<what the app shows>` (desktop app).
async fn discord_start(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let sorry = |why: String| discord_page(StatusCode::BAD_REQUEST, "Discord sign-in", &format!("<p>{why}.</p><p>Go back to Rove and try again.</p>"));
    let after = if let Some(page) = q.get("return") {
        // Only pages of the web app itself, without query or fragment.
        let Some(url) = url::Url::parse(page).ok().filter(|u| app.cfg.origins.iter().any(|o| *o == u.origin().ascii_serialization())) else {
            return sorry("That page isn't part of Rove".into());
        };
        reports::discord::After::Return { url: format!("{}{}", url.origin().ascii_serialization(), url.path()), nonce: q.get("n").cloned().unwrap_or_default() }
    } else {
        reports::discord::After::Poll { id: q.get("poll").cloned().unwrap_or_default(), code: q.get("code").cloned().unwrap_or_default() }
    };
    match app.reports.discord_login_url(client_ip(&headers, peer), &discord_callback(&headers), after) {
        Ok(url) => discord_redirect(&url),
        Err(e) => sorry(e),
    }
}

/// GET /api/discord/callback?code&state: Discord sends the browser back here.
async fn discord_callback_get(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let sorry = |why: &str| discord_page(StatusCode::BAD_REQUEST, "Discord sign-in didn't finish", &format!("<p>{why}</p><p>Go back to Rove and try again.</p>"));
    let Some(state) = q.get("state").and_then(|s| app.reports.discord_state(s)) else {
        return sorry("That sign-in expired.");
    };
    let back = state["r"].as_str().map(str::to_owned);
    let Some(code) = q.get("code").filter(|c| !c.is_empty() && c.len() <= 512) else {
        // The person pressed cancel at Discord: the web app just gets them back.
        return match back {
            Some(page) => discord_redirect(&page),
            None => sorry("Discord didn't sign you in."),
        };
    };
    if let Err(e) = app.reports.discord_attempt(client_ip(&headers, peer)) {
        return sorry(&e);
    }
    let user = match reports::discord::fetch_user(&app.reports.settings(), code, state["cb"].as_str().unwrap_or("")).await {
        Ok(user) => user,
        Err(e) => return sorry(&e),
    };
    match back {
        Some(page) => discord_redirect(&format!("{page}#discord={}&n={}", app.reports.discord_session(&user, "web"), state["n"].as_str().unwrap_or(""))),
        None => discord_page(StatusCode::OK, "Sign in to the Rove app?", &app.reports.discord_confirm_body(&state, &user)),
    }
}

/// POST /api/discord/confirm (the form on the page above): the person agreed
/// that the app showing that code is theirs.
async fn discord_confirm(AxState(app): AxState<Arc<App>>, axum::Form(form): axum::Form<HashMap<String, String>>) -> Response {
    match app.reports.discord_confirm(form.get("ticket").map(String::as_str).unwrap_or("")) {
        Ok(()) => discord_page(StatusCode::OK, "You're signed in", "<p>Go back to the Rove app. You can close this tab.</p>"),
        Err(e) => discord_page(StatusCode::BAD_REQUEST, "Discord sign-in didn't finish", &format!("<p>{e}</p>")),
    }
}

/// POST /api/discord/poll {poll}: the desktop app asks whether its sign-in finished.
async fn discord_poll(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    match app.reports.discord_poll(client_ip(&headers, peer), body["poll"].as_str().unwrap_or("")) {
        Ok(v) => ok(v),
        Err(e) => fail(StatusCode::TOO_MANY_REQUESTS, e),
    }
}

/// POST /api/discord/me {token}: who a sign-in belongs to, if it still stands.
async fn discord_me(AxState(app): AxState<Arc<App>>, Json(body): Json<Value>) -> Response {
    match app.reports.discord_me(body["token"].as_str().unwrap_or("")) {
        Ok(v) => ok(v),
        Err(e) => fail(StatusCode::OK, e),
    }
}

/// POST /api/reports/login-discord {token}: the reports page, for Discord
/// accounts listed as admins.
async fn reports_login_discord(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(e) = app.reports.discord_attempt(client_ip(&headers, peer)) {
        return fail(StatusCode::TOO_MANY_REQUESTS, e);
    }
    match app.reports.login_discord(body["token"].as_str().unwrap_or("")) {
        Ok(v) => ok(v),
        Err(e) => fail(StatusCode::UNAUTHORIZED, e),
    }
}

/// GET /api/reports/settings (signed in): the Discord settings, without the secret.
async fn reports_settings_get(AxState(app): AxState<Arc<App>>, headers: HeaderMap) -> Response {
    if !app.reports.token_ok(reports_token(&headers)) {
        return fail(StatusCode::UNAUTHORIZED, "signed-out");
    }
    let mut view = app.reports.settings_view(&discord_callback(&headers));
    view["can_edit"] = json!(app.reports.password_token_ok(reports_token(&headers)));
    bot_view(&app, &mut view);
    ok(view)
}

/// POST /api/reports/settings (signed in with the password): saves them.
async fn reports_settings_post(AxState(app): AxState<Arc<App>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !app.reports.token_ok(reports_token(&headers)) {
        return fail(StatusCode::UNAUTHORIZED, "signed-out");
    }
    if !app.reports.password_token_ok(reports_token(&headers)) {
        return fail(StatusCode::OK, "Sign in with the password to change these settings");
    }
    match app.reports.settings_save(&body) {
        Ok(()) => {
            let mut view = app.reports.settings_view(&discord_callback(&headers));
            view["can_edit"] = json!(true);
            ok(view)
        }
        Err(e) => fail(StatusCode::OK, e),
    }
}

/// POST /api/reports/bot (signed in with the password): saves the bot's token
/// and channel and sets the bot up at Discord. `{bot_token?, feed_channel?,
/// again?, bot_clear?}`; the reply is the settings plus `notes`, things left
/// to do by hand.
async fn reports_bot(AxState(app): AxState<Arc<App>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !app.reports.token_ok(reports_token(&headers)) {
        return fail(StatusCode::UNAUTHORIZED, "signed-out");
    }
    if !app.reports.password_token_ok(reports_token(&headers)) {
        return fail(StatusCode::OK, "Sign in with the password to change these settings");
    }
    match app.reports.bot_save(&body, &public_base(&headers)).await {
        Ok(notes) => {
            let mut view = app.reports.settings_view(&discord_callback(&headers));
            view["can_edit"] = json!(true);
            view["notes"] = json!(notes);
            bot_view(&app, &mut view);
            ok(view)
        }
        Err(e) => fail(StatusCode::OK, e),
    }
}

/// What the reports page shows about the bot beyond its token: the features
/// and their switches, the gateway, and counts (never who).
fn bot_view(app: &App, view: &mut Value) {
    view["bot"]["features"] = app.bot.features().json();
    view["bot"]["feature_names"] = json!(bot::FEATURE_NAMES.iter().map(|(k, l)| json!({"key": k, "label": l})).collect::<Vec<_>>());
    view["bot"]["gateway"] = app.bot.gateway.lock().unwrap()["state"].clone();
    view["bot"]["linked"] = json!(app.bot.all("links").len());
    view["bot"]["schedules"] = json!(app.bot.all("schedules").len());
}

/// POST /api/reports/bot/features {name, on} (signed in: the password or a
/// Discord admin): switches one of the bot's features for everyone.
async fn reports_bot_features(AxState(app): AxState<Arc<App>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !app.reports.token_ok(reports_token(&headers)) {
        return fail(StatusCode::UNAUTHORIZED, "signed-out");
    }
    match app.bot.set_feature(body["name"].as_str().unwrap_or(""), body["on"] == true) {
        Ok(f) => ok(f.json()),
        Err(e) => fail(StatusCode::OK, e),
    }
}

/// POST /api/discord/interactions: Discord calls this for every slash
/// command, button and form of the bot. The body is checked against the
/// application's public key before it is read; anything else gets 401.
async fn discord_interactions(AxState(app): AxState<Arc<App>>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("");
    match app.reports.interaction(header("x-signature-ed25519"), header("x-signature-timestamp"), &body) {
        None => (StatusCode::UNAUTHORIZED, "invalid request signature").into_response(),
        Some(reports::bot::Outcome::Reply(value)) => Json(value).into_response(),
        Some(reports::bot::Outcome::Bot(i, user)) => Json(bot::commands::handle(&app, i, user).await).into_response(),
        Some(reports::bot::Outcome::Run(run)) => {
            // Like the examples on the site: sandboxes for show never take the
            // last slots, which are kept for people running real clients.
            if app.total_clients() + BOT_RESERVED_SLOTS >= app.cfg.max_clients || BOT_WAITING.load(Ordering::Relaxed) >= 4 {
                return Json(reports::bot::busy_reply()).into_response();
            }
            let ack = run.ack();
            BOT_WAITING.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(async move {
                let started = Instant::now();
                let result = bot_run(&app, &run.code).await;
                BOT_WAITING.fetch_sub(1, Ordering::Relaxed);
                let message = match &result {
                    Ok(lines) => reports::bot::run_card(&run, lines, None, started.elapsed()),
                    Err(why) => reports::bot::run_card(&run, &[], Some(why), started.elapsed()),
                };
                reports::bot::run_finish(&run, &message).await;
            });
            Json(ack).into_response()
        }
    }
}

const BOT_RESERVED_SLOTS: usize = 6;
/// Runs asked for through the bot that have not finished.
static BOT_WAITING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// One run at a time.
static BOT_TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// The session the bot's sandboxes run in (made when first needed, and again
/// after it was idle long enough to be closed).
static BOT_SESSION: Mutex<Option<String>> = Mutex::new(None);

fn bot_session(app: &Arc<App>) -> Res<Arc<Session>> {
    let mut id = BOT_SESSION.lock().unwrap();
    if let Some(session) = id.as_ref().and_then(|id| app.sessions.lock().unwrap().get(id).cloned()) {
        return Ok(session);
    }
    // An address of its own, so the bot never counts against a visitor's network.
    let (session, _) = app.create_session("fd00::b07".parse().unwrap(), None, None)?;
    *id = Some(session.id.clone());
    Ok(session)
}

/// Runs `code` in a sandbox client started for it and stopped afterwards:
/// nothing one person runs is left for the next. Returns what it printed,
/// `(level, text)`, from the first few seconds.
async fn bot_run(app: &Arc<App>, code: &str) -> Result<Vec<(String, String)>, String> {
    let _turn = BOT_TURN.lock().await;
    let session = bot_session(app)?;
    session.touch();
    let sandboxes = |s: &Session| s.manager.views().into_iter().filter(|v| v.sandbox).collect::<Vec<_>>();
    let tidy = |s: &Session| {
        let ids: Vec<u32> = sandboxes(s).iter().map(|v| v.id).collect();
        s.manager.stop(&ids);
        s.manager.clear(&ids);
    };
    tidy(&session);
    // A sandbox still stopping from the run before is not this run's.
    let before: Vec<u32> = sandboxes(&session).iter().map(|v| v.id).collect();
    let request = json!({
        "accounts": [], "sandbox": 1, "target": {}, "server_mode": "any", "stagger_seconds": 0,
        "options": {"lightweight": true, "physics": false, "lua_memory_mib": 64, "minutes": 2, "auto_rejoin": false, "endless": false},
    });
    dispatch(app, &session, "launch", json!({"request": request})).await?;
    let deadline = Instant::now() + Duration::from_secs(12);
    let id = loop {
        let list: Vec<_> = sandboxes(&session).into_iter().filter(|v| !before.contains(&v.id)).collect();
        match list.iter().find(|v| v.status != "ended" && v.status != "error") {
            Some(view) if view.luau_ready => break view.id,
            Some(_) => {}
            None => {
                if let Some(failed) = list.iter().find(|v| v.status == "error") {
                    let why = failed.end_reason.clone().unwrap_or_else(|| "The sandbox couldn't start.".into());
                    tidy(&session);
                    return Err(why);
                }
            }
        }
        if Instant::now() > deadline {
            tidy(&session);
            return Err("The sandbox didn't start in time. Try again.".into());
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    };
    let mut seen = session.manager.logs(Some(id), 5000).last().map(|l| l.seq).unwrap_or(0);
    session.manager.execute(&[id], code);
    // Output is taken until it has been quiet for a second, for at most
    // eight seconds; a script that prints nothing gets four.
    let started = Instant::now();
    let mut last = Instant::now();
    let mut lines: Vec<(String, String)> = Vec::new();
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        for line in session.manager.logs(Some(id), 5000).into_iter().filter(|l| l.seq > seen).collect::<Vec<_>>() {
            seen = line.seq;
            if matches!(line.level.as_str(), "input" | "debug") {
                continue;
            }
            last = Instant::now();
            let entry = (line.level, line.text);
            // An error is logged by the script and again by the client.
            if lines.last() != Some(&entry) && lines.len() < 400 {
                lines.push(entry);
            }
        }
        let waited = started.elapsed();
        let over = if lines.is_empty() { waited > Duration::from_secs(4) } else { last.elapsed() > Duration::from_secs(1) || waited > Duration::from_secs(8) };
        if over {
            break;
        }
    }
    tidy(&session);
    Ok(lines)
}

/// POST /api/reports/reply {id, text} (signed in): the owner answers a ticket.
async fn reports_reply(AxState(app): AxState<Arc<App>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !app.reports.token_ok(reports_token(&headers)) {
        return fail(StatusCode::UNAUTHORIZED, "signed-out");
    }
    match app.reports.reply(body["id"].as_str().unwrap_or(""), body["text"].as_str().unwrap_or("")) {
        Ok(v) => ok(v),
        Err(e) => fail(StatusCode::OK, e),
    }
}

/// POST /api/report: a problem report from anyone; the reply is their ticket (id and key).
async fn report_send(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    match app.reports.submit(client_ip(&headers, peer), false, &body) {
        Ok(v) => ok(v),
        Err(e) => fail(StatusCode::TOO_MANY_REQUESTS, e),
    }
}

/// POST /api/reports/login {password} -> {token}
async fn reports_login(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    match app.reports.login(client_ip(&headers, peer), body["password"].as_str().unwrap_or("")) {
        Ok(v) => ok(v),
        Err(e) => fail(StatusCode::UNAUTHORIZED, e),
    }
}

fn reports_token(headers: &HeaderMap) -> &str {
    headers.get("x-rove-reports").and_then(|v| v.to_str().ok()).unwrap_or("")
}

/// POST /api/reports/send: a high-priority report (signed in).
async fn reports_send(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !app.reports.token_ok(reports_token(&headers)) {
        return fail(StatusCode::UNAUTHORIZED, "signed-out");
    }
    match app.reports.submit(client_ip(&headers, peer), true, &body) {
        Ok(v) => ok(v),
        Err(e) => fail(StatusCode::BAD_REQUEST, e),
    }
}

/// POST /api/reports/priority {id, priority: "high"|"medium"|"low"} (signed in).
async fn reports_priority(AxState(app): AxState<Arc<App>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !app.reports.token_ok(reports_token(&headers)) {
        return fail(StatusCode::UNAUTHORIZED, "signed-out");
    }
    match app.reports.set_priority(body["id"].as_str().unwrap_or(""), &body["priority"]) {
        Ok(v) => ok(v),
        Err(e) => fail(StatusCode::BAD_REQUEST, e),
    }
}

/// POST /api/reports/delete {id} (signed in).
async fn reports_delete(AxState(app): AxState<Arc<App>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !app.reports.token_ok(reports_token(&headers)) {
        return fail(StatusCode::UNAUTHORIZED, "signed-out");
    }
    match app.reports.delete(body["id"].as_str().unwrap_or("")) {
        Ok(v) => ok(v),
        Err(e) => fail(StatusCode::BAD_REQUEST, e),
    }
}

/// POST /api/reports/status {id, state} (signed in): seen, working, fixed,
/// wontfix, question or new. The sender sees it; Claude's note stays.
async fn reports_status(AxState(app): AxState<Arc<App>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !app.reports.token_ok(reports_token(&headers)) {
        return fail(StatusCode::UNAUTHORIZED, "signed-out");
    }
    match app.reports.set_state(body["id"].as_str().unwrap_or(""), body["state"].as_str().unwrap_or("")) {
        Ok(v) => ok(v),
        Err(e) => fail(StatusCode::BAD_REQUEST, e),
    }
}

/// GET /api/reports/list: every report and its status (signed in).
async fn reports_list(AxState(app): AxState<Arc<App>>, headers: HeaderMap) -> Response {
    if !app.reports.token_ok(reports_token(&headers)) {
        return fail(StatusCode::UNAUTHORIZED, "signed-out");
    }
    ok(app.reports.list())
}

async fn status(AxState(app): AxState<Arc<App>>, Query(q): Query<HashMap<String, String>>) -> Response {
    // How many visitors (networks) have clients running and the most one has:
    // counts only, never who they are, where from or what they play.
    let (sessions, mut people, mut most) = {
        let all = app.sessions.lock().unwrap();
        let mut per: HashMap<IpAddr, usize> = HashMap::new();
        for s in all.values() {
            let n = s.active_clients();
            if n > 0 { *per.entry(s.ip).or_default() += n; }
        }
        (all.len(), per.len(), per.values().copied().max().unwrap_or(0))
    };
    let (mut clients, mut sessions) = (app.total_clients(), sessions);
    // During a rolling deploy, count the older versions' visitors too
    // (only theirs: `own` keeps them from adding their own peers again).
    for peer in app.cfg.peers.iter().filter(|_| !q.contains_key("own")) {
        if let Ok(r) = reqwest::Client::new().get(format!("{peer}/api/status?own=1")).timeout(Duration::from_secs(2)).send().await {
            if let Ok(v) = r.json::<Value>().await {
                clients += v["data"]["clients"].as_u64().unwrap_or(0) as usize;
                sessions += v["data"]["sessions"].as_u64().unwrap_or(0) as usize;
                people += v["data"]["people"].as_u64().unwrap_or(0) as usize;
                most = most.max(v["data"]["most_clients_one_person"].as_u64().unwrap_or(0) as usize);
            }
        }
    }
    ok(json!({"clients": clients, "max_clients": app.cfg.max_clients, "sessions": sessions,
        "people": people, "most_clients_one_person": most}))
}

const MAX_HOPS: u32 = 2;

fn hop_count(headers: &HeaderMap) -> u32 {
    headers.get("x-rove-forwarded").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()).unwrap_or(0)
}

/// Rolling deploys: a request for a session this rove-web doesn't have goes
/// to the previous one, which may still hold it (and its running clients).
async fn forward_to_peer(
    AxState(app): AxState<Arc<App>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if app.cfg.peers.is_empty() {
        return next.run(request).await;
    }
    let path = request.uri().path().to_owned();
    let sid = request.headers().get("x-rove-session").and_then(|v| v.to_str().ok()).map(str::to_owned);
    // The hop count stops a reused slot bouncing a request between slots
    // (A -> B -> A ...); older builds forwarded down a chain (C -> B -> A).
    let hops = hop_count(request.headers());
    let forward = hops < MAX_HOPS && !app.cfg.peers.is_empty()
        && (path.starts_with("/api/rpc/") || path.starts_with("/api/files/"))
        && sid.is_some_and(|id| !app.sessions.lock().unwrap().contains_key(&id));
    if !forward {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let Ok(body) = axum::body::to_bytes(body, files::MAX_FILE as usize + 1024).await else {
        return fail(StatusCode::PAYLOAD_TOO_LARGE, "Request too large");
    };
    let path_query = parts.uri.path_and_query().map(|p| p.as_str().to_owned()).unwrap_or(path.clone());
    // The first older rove-web that has this session answers; the others
    // say it expired.
    for peer in &app.cfg.peers {
        let mut out = reqwest::Client::new()
            .request(parts.method.clone(), format!("{peer}{path_query}"))
            .body(body.to_vec())
            .header("x-rove-forwarded", (hops + 1).to_string());
        for (name, value) in parts.headers.iter() {
            if !matches!(name.as_str(), "host" | "content-length" | "connection" | "transfer-encoding" | "x-rove-forwarded") {
                out = out.header(name, value);
            }
        }
        let Ok(reply) = out.send().await else { continue };
        if reply.status() == StatusCode::UNAUTHORIZED {
            continue;
        }
        let mut builder = Response::builder().status(reply.status());
        for (name, value) in reply.headers().iter() {
            if !matches!(name.as_str(), "content-length" | "connection" | "transfer-encoding") {
                builder = builder.header(name, value);
            }
        }
        return match reply.bytes().await {
            Ok(bytes) => builder.body(axum::body::Body::from(bytes)).unwrap_or_else(|_| fail(StatusCode::UNAUTHORIZED, "session-expired")),
            Err(_) => fail(StatusCode::UNAUTHORIZED, "session-expired"),
        };
    }
    // No older version has it: the session ended.
    fail(StatusCode::UNAUTHORIZED, "session-expired")
}

async fn rpc(
    AxState(app): AxState<Arc<App>>,
    UrlPath(cmd): UrlPath<String>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    let session = match app.session(&headers) {
        Ok(s) => s,
        Err(e) => return fail(StatusCode::UNAUTHORIZED, e),
    };
    // The owner's own server: its virtual lists page quickly, no limit.
    // UI preview polls ~15 frames a second, so it has its own limits
    // instead of the general 30 a second shared by everything else.
    let allowed = if is_ui_command(&cmd) { session.allow_ui(&cmd, Instant::now()) } else { session.allow_request() };
    if session.owner.is_none() && !allowed {
        return fail(StatusCode::TOO_MANY_REQUESTS, "Slow down a little");
    }
    // The bot's alerts watcher reads the client list without counting as a
    // visit, so watching never keeps an abandoned session alive.
    let quiet = cmd == "instances_list" && headers.get("x-rove-quiet").is_some();
    if !quiet {
        session.touch();
    }
    let _ = util::private_dir(&session.dir);
    let args = snake_keys(body.map(|b| b.0).unwrap_or(Value::Null));
    let result = dispatch(&app, &session, &cmd, args).await;
    if session.owner.is_none() && result.is_ok() && matches!(cmd.as_str(), "accounts_add" | "accounts_update" | "accounts_reorder" | "accounts_remove") {
        save_labels(&session);
    }
    match result {
        Ok(v) => ok(v),
        Err(e) => fail(StatusCode::OK, e),
    }
}

/// Tauri hands commands camelCase top-level argument names; match that.
fn snake_keys(v: Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| {
                    let mut out = String::with_capacity(k.len() + 4);
                    for c in k.chars() {
                        if c.is_ascii_uppercase() {
                            out.push('_');
                            out.push(c.to_ascii_lowercase());
                        } else {
                            out.push(c);
                        }
                    }
                    (out, v)
                })
                .collect::<Map<_, _>>(),
        ),
        _ => Value::Object(Map::new()),
    }
}

fn arg<T: serde::de::DeserializeOwned>(args: &Value, key: &str) -> Res<T> {
    serde_json::from_value(args.get(key).cloned().unwrap_or(Value::Null)).map_err(|e| format!("bad argument {key}: {e}"))
}

/// A session's history folder: `<log root>/pid-<this process>/<session>`.
fn session_log_dir(root: &std::path::Path, session: &str) -> PathBuf {
    root.join(format!("pid-{}", std::process::id())).join(&session[..16])
}

/// At startup: drop the history folders of rove-web processes that are gone
/// (an older one still running during a rolling deploy keeps its own).
fn prune_log_root(root: &std::path::Path) {
    let _ = util::private_dir(root);
    let Ok(entries) = std::fs::read_dir(root) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let pid = name.strip_prefix("pid-").and_then(|p| p.parse::<u32>().ok());
        let alive = pid.is_some_and(|p| p != std::process::id() && std::path::Path::new(&format!("/proc/{p}")).exists());
        if !alive {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// A log search, off the async runtime (it reads the history files).
async fn search_logs(manager: &Arc<Manager>, q: logbook::SearchQuery) -> Res<logbook::SearchPage> {
    let manager = manager.clone();
    tokio::task::spawn_blocking(move || manager.search_logs(&q)).await.map_err(|e| e.to_string())?
}

fn to_value<T: serde::Serialize>(v: T) -> Res<Value> {
    serde_json::to_value(v).map_err(|e| e.to_string())
}

/// How long a public lookup stays fresh in the shared cache.
fn cache_ttl(cmd: &str) -> Option<Duration> {
    match cmd {
        // Searches and game pages are answered from the cache for a day and
        // refreshed in the background whenever they're asked for again (see
        // `keeps_stale`), so a repeat search is instant and still current.
        "games_search" => Some(Duration::from_secs(60)),
        "game_details" => Some(Duration::from_secs(60)),
        "user_lookup" => Some(Duration::from_secs(3600)),
        "servers_list" => Some(Duration::from_secs(20)),
        _ => None,
    }
}

/// How long past its fresh time an entry may still be served while a
/// background refresh runs. Only for lookups that are slow and change slowly.
fn keeps_stale(cmd: &str) -> Option<Duration> {
    match cmd {
        "games_search" | "game_details" => Some(Duration::from_secs(24 * 3600)),
        _ => None,
    }
}

/// The search results whose game pages are fetched ahead of time.
const PREFETCH_RESULTS: usize = 12;

fn cache_key(cmd: &str, args: &Value) -> String {
    let mut norm = args.clone();
    if let Some(q) = norm.get_mut("query") {
        if let Some(text) = q.as_str() {
            *q = Value::String(text.trim().to_lowercase());
        }
    }
    format!("{cmd}:{norm}")
}

fn cache_put(app: &App, key: String, ttl: Duration, value: Value) {
    let mut cache = app.cache.lock().unwrap();
    if cache.len() >= 20_000 {
        cache.retain(|k, (at, ttl, _)| {
            let keep = k.split(':').next().and_then(keeps_stale).unwrap_or_default();
            at.elapsed() < *ttl + keep
        });
        if cache.len() >= 20_000 {
            cache.clear();
        }
    }
    cache.insert(key, (Instant::now(), ttl, value));
}

/// Public lookups that need no visitor session, so they can be refreshed or
/// prefetched in the background.
async fn run_public(app: &Arc<App>, cmd: &str, args: &Value) -> Res<Value> {
    match cmd {
        "games_search" => to_value(app.rbx.search(&arg::<String>(args, "query")?).await?),
        "game_details" => to_value(app.rbx.game_details(arg(args, "place_id")?).await?),
        _ => Err("not a public lookup".into()),
    }
}

/// Refresh one public lookup in the background (deduplicated with any
/// in-flight request for the same key), then prefetch search results' pages.
fn refresh_in_background(app: &Arc<App>, cmd: &'static str, args: Value) {
    let app = app.clone();
    tokio::spawn(async move {
        let key = cache_key(cmd, &args);
        let cell = app.pending.lock().await.entry(key.clone()).or_default().clone();
        let result = cell.get_or_init(|| run_public(&app, cmd, &args)).await.clone();
        app.pending.lock().await.remove(&key);
        if let (Ok(value), Some(ttl)) = (&result, cache_ttl(cmd)) {
            cache_put(&app, key, ttl, value.clone());
            if cmd == "games_search" {
                prefetch_game_pages(&app, value);
            }
        }
    });
}

/// Fetch the top search results' game pages (details, icon, thumbnail,
/// rating) ahead of time, so opening one is instant. Pages fetched in the
/// last minute are skipped.
fn prefetch_game_pages(app: &Arc<App>, results: &Value) {
    let ids: Vec<u64> = results
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|g| g.get("place_id").and_then(Value::as_u64))
        .take(PREFETCH_RESULTS)
        .collect();
    for place_id in ids {
        let args = json!({"place_id": place_id});
        let fresh = app
            .cache
            .lock()
            .unwrap()
            .get(&cache_key("game_details", &args))
            .is_some_and(|(at, ttl, _)| at.elapsed() < *ttl);
        if !fresh {
            refresh_in_background(app, "game_details", args);
        }
    }
}

async fn dispatch(app: &Arc<App>, s: &Arc<Session>, cmd: &str, args: Value) -> Res<Value> {
    if cmd.starts_with("accounts_") && app.cfg.keep_accounts.is_some() {
        let result = run(app, s, cmd, args).await;
        // Kept accounts: write the vault after every change. (A session
        // that ended has an emptied vault in memory; never save that.)
        let vault = s.vault.lock().unwrap();
        if !vault.accounts.is_empty() || cmd == "accounts_remove" {
            if let Err(e) = vault.save() {
                eprintln!("could not save kept accounts: {e}");
            }
        }
        return result;
    }
    let Some(ttl) = cache_ttl(cmd) else { return run(app, s, cmd, args).await };
    let key = cache_key(cmd, &args);
    if let Some((at, ttl, value)) = app.cache.lock().unwrap().get(&key).cloned() {
        if at.elapsed() < ttl {
            return Ok(value);
        }
        // Stale but within a day: answer now and refresh behind the scenes.
        if let (Some(keep), Some(cmd)) = (keeps_stale(cmd), ["games_search", "game_details"].into_iter().find(|c| *c == cmd)) {
            if at.elapsed() < ttl + keep {
                refresh_in_background(app, cmd, args);
                return Ok(value);
            }
        }
    }
    let cell = app.pending.lock().await.entry(key.clone()).or_default().clone();
    let result = cell.get_or_init(|| run(app, s, cmd, args)).await.clone();
    app.pending.lock().await.remove(&key);
    if let Ok(value) = &result {
        cache_put(app, key, ttl, value.clone());
        if cmd == "games_search" {
            prefetch_game_pages(app, value);
        }
    }
    result
}

/// An account's user id and cookie, for calls made as that account.
fn account_cookie(s: &Session, account_id: &str) -> Res<(u64, String)> {
    if let Some(v) = &s.owner {
        let (user_id, display, status, cookie) = v.cookie_of(account_id)?;
        if status == "expired" {
            return Err(format!("{display}'s sign-in has expired; add it again"));
        }
        if user_id == 0 {
            return Err("Check this account's sign-in first (Rove doesn't know its user id yet)".into());
        }
        return Ok((user_id, cookie));
    }
    let vault = s.vault.lock().unwrap();
    let a = vault.get(account_id).ok_or("That account is gone")?;
    if a.status == "expired" {
        return Err(format!("{}'s sign-in has expired; add it again", a.display_name));
    }
    Ok((a.user_id, a.cookie.clone()))
}

async fn run(app: &Arc<App>, s: &Arc<Session>, cmd: &str, args: Value) -> Res<Value> {
    if let Some(vault) = s.owner.clone() {
        if let Some(result) = owner_rpc::run(app, s, &vault, cmd, &args).await {
            return result;
        }
    }
    match cmd {
        "app_info" => Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "worker": "Rove cloud",
            "worker_found": s.manager.worker_path().is_file(),
            "data_dir": "",
            "vault_error": null,
            "platform": "web",
            "arch": std::env::consts::ARCH,
            "web": {"idle_minutes": app.cfg.idle.as_secs() / 60, "max_clients": app.cfg.max_clients_per_session,
                "owner": s.owner.is_some()},
        })),
        "open_data_dir" | "read_text_file" => Err("That isn't available in Rove on the web".into()),
        "vault_retry" => Ok(Value::Null),
        "selftest_enabled" => Ok(json!(false)),
        "demo_mode" => Ok(json!("off")),
        "demo_report" | "demo_record" | "selftest_report" => Err("Not available on the web".into()),

        "settings_get" => Ok(s.library.lock().unwrap().settings.clone()),
        "settings_set" => {
            let patch: Value = arg(&args, "patch")?;
            library::check_settings_patch(&patch)?;
            let settings = {
                let mut library = s.library.lock().unwrap();
                util::merge(&mut library.settings, &patch);
                library.save_settings()?;
                library.settings.clone()
            };
            s.sync_autoexec();
            s.sync_identity();
            Ok(settings)
        }

        // ----- accounts -----
        "accounts_list" => to_value(s.vault.lock().unwrap().views()),
        "accounts_add" => accounts_add(app, s, arg(&args, "cookies")?, arg(&args, "group")?).await,
        "accounts_update" => {
            let ids: Vec<String> = arg(&args, "ids")?;
            let patch: AccountPatch = arg(&args, "patch")?;
            let mut vault = s.vault.lock().unwrap();
            for id in &ids {
                let a = vault.get_mut(id).ok_or("That account is gone")?;
                if let Some(v) = &patch.alias {
                    a.alias = v.chars().take(40).collect();
                }
                if let Some(v) = &patch.note {
                    a.note = v.chars().take(500).collect();
                }
                if let Some(v) = &patch.group {
                    a.group = v.trim().chars().take(32).collect();
                }
                if let Some(v) = &patch.color {
                    a.color = v.chars().take(16).collect();
                }
                if let Some(v) = patch.favorite {
                    a.favorite = v;
                }
            }
            to_value(vault.views())
        }
        "accounts_reorder" => {
            let ids: Vec<String> = arg(&args, "ids")?;
            let mut vault = s.vault.lock().unwrap();
            for (order, id) in ids.iter().enumerate() {
                if let Some(a) = vault.get_mut(id) {
                    a.order = order as i64;
                }
            }
            to_value(vault.views())
        }
        "accounts_remove" => {
            let ids: Vec<String> = arg(&args, "ids")?;
            let mut vault = s.vault.lock().unwrap();
            vault.accounts.retain(|a| !ids.contains(&a.id));
            to_value(vault.views())
        }
        "accounts_check" => accounts_check(app, s, arg(&args, "ids")?).await,
        "accounts_info" => accounts_info(app, s).await,

        // ----- games -----
        "games_search" => to_value(app.rbx.search(&arg::<String>(&args, "query")?).await?),
        "game_details" => to_value(app.rbx.game_details(arg(&args, "place_id")?).await?),
        "servers_list" => {
            let cursor: Option<String> = arg(&args, "cursor")?;
            let emptiest: Option<bool> = arg(&args, "emptiest")?;
            let (servers, next) = app.rbx.servers_sorted(arg(&args, "place_id")?, cursor.as_deref(), emptiest.unwrap_or(false)).await?;
            Ok(json!({"servers": servers, "next": next}))
        }
        "user_lookup" => {
            let (id, name, display) = app.rbx.user_by_name(&arg::<String>(&args, "name")?).await?;
            let avatar = app.rbx.headshots(&[id]).await.remove(&id);
            Ok(json!({"user_id": id, "name": name, "display_name": display, "avatar": avatar}))
        }
        "user_follow" => {
            let (id, name, display) = app.rbx.user_by_name(&arg::<String>(&args, "name")?).await?;
            let cookie = match &s.owner {
                Some(v) => v.any_valid_cookie(None),
                None => s.vault.lock().unwrap().accounts.iter().find(|a| a.status != "expired").map(|a| a.cookie.clone()),
            };
            let presence = match cookie {
                Some(cookie) => app.rbx.presence(&cookie, &[id]).await.into_iter().next(),
                None => None,
            };
            let avatar = app.rbx.headshots(&[id]).await.remove(&id);
            Ok(json!({"user_id": id, "name": name, "display_name": display, "avatar": avatar, "presence": presence}))
        }
        "friends_list" => {
            let (user_id, cookie) = account_cookie(s, &arg::<String>(&args, "account_id")?)?;
            let offset: Option<usize> = arg(&args, "offset")?;
            to_value(app.rbx.friends_page(&cookie, user_id, offset.unwrap_or(0)).await?)
        }
        "private_server_info" => {
            let (user_id, cookie) = account_cookie(s, &arg::<String>(&args, "account_id")?)?;
            to_value(app.rbx.private_server_info(&cookie, user_id, arg(&args, "universe_id")?).await?)
        }
        "private_server_link" => {
            let (_, cookie) = account_cookie(s, &arg::<String>(&args, "account_id")?)?;
            to_value(app.rbx.private_server_link(&cookie, arg(&args, "server_id")?).await?)
        }
        "private_server_create" => {
            let (user_id, cookie) = account_cookie(s, &arg::<String>(&args, "account_id")?)?;
            let name: String = arg(&args, "name")?;
            let expected_price: u64 = arg(&args, "expected_price")?;
            to_value(app.rbx.private_server_create(&cookie, user_id, arg(&args, "universe_id")?, &name, expected_price).await?)
        }
        "games_saved" => {
            let library = s.library.lock().unwrap();
            Ok(json!({"favorites": library.favorites, "recents": library.recents}))
        }
        "game_favorite" => to_value(s.library.lock().unwrap().toggle_favorite(arg::<GameRef>(&args, "game")?)?),

        // ----- launching & clients -----
        "launch" => launch(app, s, arg(&args, "request")?),
        "batch_cancel" => {
            let id: String = arg(&args, "id")?;
            if let Some(flag) = s.batches.lock().unwrap().get(&id) {
                flag.store(true, Ordering::Relaxed);
            }
            Ok(Value::Null)
        }
        "instances_list" => to_value(s.manager.views()),
        "instances_stop" => {
            s.manager.stop(&arg::<Vec<u32>>(&args, "ids")?);
            Ok(Value::Null)
        }
        "instances_stop_all" => {
            s.manager.stop_all();
            Ok(Value::Null)
        }
        "instances_clear" => {
            s.manager.clear(&arg::<Vec<u32>>(&args, "ids")?);
            Ok(Value::Null)
        }
        "instance_history" => to_value(s.manager.history(arg(&args, "id")?)),
        "logs_get" => {
            let instance: Option<u32> = arg(&args, "instance")?;
            let limit = arg::<Option<usize>>(&args, "limit")?.unwrap_or(1500).min(5000);
            // With a query: the newest matching lines from the whole history, oldest first.
            match arg::<Option<String>>(&args, "query")?.filter(|q| !q.is_empty()) {
                Some(query) => {
                    let q = logbook::SearchQuery { query, instance, limit: Some(limit), ..Default::default() };
                    let page = search_logs(&s.manager, q).await?;
                    to_value(page.hits.into_iter().rev().map(|h| {
                        let mut line = instances::LogLine::new(h.seq, h.instance, h.ts, &h.level, h.text);
                        line.repeat = h.repeat;
                        line
                    }).collect::<Vec<_>>())
                }
                None => to_value(s.manager.logs(instance, limit)),
            }
        }
        // Every line this session's clients printed (the history on disk).
        "logs_search" => {
            let q: logbook::SearchQuery = serde_json::from_value(args.clone()).map_err(|_| "Invalid search".to_owned())?;
            to_value(search_logs(&s.manager, q).await?)
        }
        "logs_around" => {
            let (instance, seq): (u32, u64) = (arg(&args, "instance")?, arg(&args, "seq")?);
            let before = arg::<Option<usize>>(&args, "before")?.unwrap_or(40);
            let after = arg::<Option<usize>>(&args, "after")?.unwrap_or(40);
            let manager = s.manager.clone();
            to_value(tokio::task::spawn_blocking(move || manager.logs_around(instance, seq, before, after)).await.map_err(|e| e.to_string())?)
        }
        // UI preview. `s.manager` holds only this visitor's clients, so an
        // instance number from anyone else's session is simply not found.
        "ui_render" => s.manager.ui_request(arg(&args, "instance")?, UiRequest::Render { after: arg(&args, "after")?, parts: arg::<Option<bool>>(&args, "parts")?.unwrap_or(false) }).await,
        "ui_gui" => s.manager.ui_request(arg(&args, "instance")?, UiRequest::Gui(arg(&args, "action")?)).await,
        "ui_asset" => s.manager.ui_request(arg(&args, "instance")?, UiRequest::Asset(arg(&args, "request")?)).await,
        "ui_display" => s.manager.ui_request(arg(&args, "instance")?, UiRequest::Display(arg(&args, "display")?)).await,
        // Network inspector, remote spy and packet controls. Like the UI
        // preview, only this visitor's own clients are found.
        "net_stats" | "net_log" | "net_spy" | "net_set" | "net_clear" | "net_control" => {
            let instance: u32 = arg(&args, "instance")?;
            let mut fields = match args {
                Value::Object(map) => map,
                _ => Default::default(),
            };
            fields.remove("instance");
            s.manager.net_request(instance, &cmd[4..], Value::Object(fields)).await
        }
        "execute" => {
            let ids: Vec<u32> = arg(&args, "ids")?;
            let source: String = arg(&args, "source")?;
            if source.trim().is_empty() {
                return Err("The script is empty".into());
            }
            if source.len() > 1024 * 1024 {
                return Err("Scripts are limited to 1 MiB".into());
            }
            if ids.is_empty() {
                return Err("Pick at least one client".into());
            }
            to_value(s.manager.execute(&ids, &source))
        }

        // ----- scripts -----
        "scripts_list" => to_value(s.library.lock().unwrap().scripts.clone()),
        "script_read" => to_value(s.library.lock().unwrap().read(&arg::<String>(&args, "id")?)?),
        "script_create" => {
            let name: String = arg(&args, "name")?;
            let source: Option<String> = arg(&args, "source")?;
            let mut library = s.library.lock().unwrap();
            if library.scripts.len() >= 200 {
                return Err("You have too many scripts here; delete some first".into());
            }
            if source.as_deref().map_or(0, str::len) > 1024 * 1024 {
                return Err("Scripts are limited to 1 MiB".into());
            }
            to_value(library.new_script(&name, source.as_deref().unwrap_or(""))?)
        }
        "script_save" => {
            let source: String = arg(&args, "source")?;
            if source.len() > 1024 * 1024 {
                return Err("Scripts are limited to 1 MiB".into());
            }
            s.library.lock().unwrap().save(&arg::<String>(&args, "id")?, &source)?;
            s.sync_autoexec();
            Ok(Value::Null)
        }
        "script_rename" => {
            s.library.lock().unwrap().rename(&arg::<String>(&args, "id")?, &arg::<String>(&args, "name")?)?;
            s.sync_autoexec();
            Ok(Value::Null)
        }
        "script_autoexec" => {
            s.library.lock().unwrap().set_autoexec(&arg::<String>(&args, "id")?, arg(&args, "on")?)?;
            s.sync_autoexec();
            Ok(Value::Null)
        }
        "script_delete" => {
            s.library.lock().unwrap().delete(&arg::<String>(&args, "id")?)?;
            s.sync_autoexec();
            Ok(Value::Null)
        }
        // ----- workspace files -----
        "chat_history" => Ok(chat_history::read(
            &s.profile.join("chat"),
            arg(&args, "user_id")?,
            arg(&args, "place_id")?,
            arg(&args, "since")?,
            arg::<Option<usize>>(&args, "limit")?.unwrap_or(500),
        )),
        "files_list" => Ok(s.workspace.list()),
        "file_read" => s.workspace.read(&arg::<String>(&args, "path")?),
        "file_write" => {
            let path: String = arg(&args, "path")?;
            let bytes = match (args.get("text").and_then(Value::as_str), args.get("base64").and_then(Value::as_str)) {
                (Some(text), _) => text.as_bytes().to_vec(),
                (None, Some(b64)) => {
                    use base64::Engine as _;
                    base64::engine::general_purpose::STANDARD.decode(b64).map_err(|_| "That file data is damaged")?
                }
                (None, None) => Vec::new(),
            };
            s.workspace.write(&path, &bytes)
        }
        // The web app, signed in with Discord, lets that account control
        // this session from Discord (bot.rs).
        "discord_link" => bot::link_rpc(app, s, &args),
        "folder_make" => s.workspace.mkdir(&arg::<String>(&args, "path")?),
        "file_rename" => s.workspace.rename(&arg::<String>(&args, "from")?, &arg::<String>(&args, "to")?),
        "file_delete" => s.workspace.delete(&arg::<String>(&args, "path")?),
        // Load testing is switched off for everyone (the code stays for later).
        c if c.starts_with("loadtest_") => Err("Load testing has been turned off.".to_string()),
        _ => Err(format!("Unknown command {cmd}")),
    }
}

#[derive(Deserialize)]
struct AccountPatch {
    alias: Option<String>,
    note: Option<String>,
    group: Option<String>,
    color: Option<String>,
    favorite: Option<bool>,
}

async fn accounts_add(app: &Arc<App>, s: &Arc<Session>, cookies: Vec<String>, group: Option<String>) -> Res<Value> {
    let mut results = Vec::new();
    let mut seen = HashSet::new();
    for (index, raw) in cookies.iter().enumerate().take(app.cfg.max_accounts_per_session) {
        let Some(cookie) = vault::clean_cookie(raw) else {
            results.push(json!({"index": index, "ok": false, "error": "That doesn't look like a .ROBLOSECURITY cookie"}));
            continue;
        };
        if !seen.insert(cookie.clone()) {
            continue;
        }
        match app.rbx.authenticated(&cookie).await {
            Ok((user_id, name, display_name)) => {
                let robux = app.rbx.robux(&cookie, user_id).await;
                let mut vault = s.vault.lock().unwrap();
                let now = util::now_ms();
                let existed = if let Some(a) = vault.accounts.iter_mut().find(|a| a.user_id == user_id) {
                    a.cookie = cookie.clone();
                    a.name = name.clone();
                    a.display_name = display_name.clone();
                    a.status = "valid".into();
                    a.checked_at = now;
                    a.robux = robux;
                    true
                } else {
                    if vault.accounts.len() >= app.cfg.max_accounts_per_session {
                        results.push(json!({"index": index, "ok": false,
                            "error": format!("Rove on the web holds up to {} accounts", app.cfg.max_accounts_per_session)}));
                        continue;
                    }
                    let order = vault.next_order();
                    let mut account = Account {
                        id: uuid::Uuid::new_v4().simple().to_string(),
                        user_id,
                        name: name.clone(),
                        display_name: display_name.clone(),
                        group: group.clone().unwrap_or_default(),
                        order,
                        added_at: now,
                        checked_at: now,
                        status: "valid".into(),
                        robux,
                        cookie: cookie.clone(),
                        ..Default::default()
                    };
                    apply_labels(s, &mut account);
                    vault.accounts.push(account);
                    false
                };
                results.push(json!({"index": index, "ok": true, "user_id": user_id, "name": name,
                    "display_name": display_name, "updated": existed}));
            }
            Err(e) if e == "signed-out" => {
                results.push(json!({"index": index, "ok": false, "error": "Roblox says this sign-in has expired"}))
            }
            Err(e) => results.push(json!({"index": index, "ok": false, "error": e})),
        }
    }
    Ok(Value::Array(results))
}

async fn accounts_check(app: &Arc<App>, s: &Arc<Session>, ids: Vec<String>) -> Res<Value> {
    let targets: Vec<(String, String)> = s
        .vault
        .lock()
        .unwrap()
        .accounts
        .iter()
        .filter(|a| ids.is_empty() || ids.contains(&a.id))
        .map(|a| (a.id.clone(), a.cookie.clone()))
        .collect();
    let rbx = app.rbx.clone();
    let checks = futures::future::join_all(targets.into_iter().map(|(id, cookie)| {
        let rbx = rbx.clone();
        async move {
            let auth = rbx.authenticated(&cookie).await;
            let robux = match &auth {
                Ok((user_id, _, _)) => rbx.robux(&cookie, *user_id).await,
                Err(_) => None,
            };
            (id, auth, robux)
        }
    }))
    .await;
    let mut vault = s.vault.lock().unwrap();
    let now = util::now_ms();
    for (id, auth, robux) in checks {
        if let Some(a) = vault.get_mut(&id) {
            match auth {
                Ok((_, name, display)) => {
                    a.status = "valid".into();
                    a.name = name;
                    a.display_name = display;
                    a.robux = robux.or(a.robux);
                    a.checked_at = now;
                }
                Err(e) if e == "signed-out" => {
                    a.status = "expired".into();
                    a.checked_at = now;
                }
                Err(_) => {}
            }
        }
    }
    to_value(vault.views())
}

async fn accounts_info(app: &Arc<App>, s: &Arc<Session>) -> Res<Value> {
    let targets: Vec<(u64, String)> = s
        .vault
        .lock()
        .unwrap()
        .accounts
        .iter()
        .filter(|a| a.status != "expired")
        .map(|a| (a.user_id, a.cookie.clone()))
        .collect();
    let ids: Vec<u64> = targets.iter().map(|(id, _)| *id).collect();
    let rbx = app.rbx.clone();
    let (avatars, presences) = tokio::join!(
        rbx.headshots(&ids),
        futures::future::join_all(targets.iter().map(|(id, cookie)| {
            let rbx = rbx.clone();
            let cookie = cookie.clone();
            let id = *id;
            async move { rbx.presence(&cookie, &[id]).await }
        }))
    );
    let presence: HashMap<String, Value> =
        presences.into_iter().flatten().map(|p| (p.user_id.to_string(), json!(p))).collect();
    let avatars: HashMap<String, String> = avatars.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    Ok(json!({"avatars": avatars, "presence": presence}))
}

#[derive(Deserialize, Clone)]
struct LaunchTarget {
    place_id: Option<u64>,
    universe_id: Option<u64>,
    job_id: Option<String>,
    private_link: Option<String>,
    game_name: Option<String>,
    creator: Option<String>,
    icon: Option<String>,
}

#[derive(Deserialize)]
struct LaunchRequest {
    #[serde(default)]
    accounts: Vec<String>,
    /// Owner mode: launch by filter or "first N" instead of listing ids.
    #[serde(default)]
    selection: Option<owner::Selection>,
    sandbox: u32,
    target: LaunchTarget,
    server_mode: String,
    options: LaunchOptions,
    stagger_seconds: u64,
}

fn valid_job(job: &str) -> bool {
    job.len() == 36
        && job.chars().enumerate().all(|(i, c)| if matches!(i, 8 | 13 | 18 | 23) { c == '-' } else { c.is_ascii_hexdigit() })
}

fn launch(app: &Arc<App>, s: &Arc<Session>, request: LaunchRequest) -> Res<Value> {
    let target = request.target.clone();
    if let Some(job) = &target.job_id {
        if !valid_job(job) {
            return Err("A server ID looks like 8-4-4-4-12 hexadecimal digits".into());
        }
    }
    // Capacity: per visitor and for the whole server.
    let mine = s.active_clients();
    // Owner mode: accounts come from the on-disk vault, by id or selection,
    // as many as there is room for.
    let picked: Option<Vec<owner::Picked>> = match (&s.owner, request.sandbox) {
        (Some(v), 0) => {
            let sel = if request.accounts.is_empty() {
                request.selection.clone().ok_or("Pick at least one account")?
            } else {
                owner::Selection { ids: Some(request.accounts.clone()), ..Default::default() }
            };
            let room = app.cfg.max_clients_per_session.saturating_sub(mine).min(app.cfg.max_clients.saturating_sub(app.total_clients()));
            let list = v.pick_for_launch(&sel, room.max(1) + 1)?;
            if list.is_empty() {
                return Err("None of those accounts can sign in (expired, or none match)".into());
            }
            Some(list)
        }
        _ => None,
    };
    let wanted = if request.sandbox > 0 {
        request.sandbox as usize
    } else if let Some(list) = &picked {
        list.len()
    } else {
        request.accounts.len()
    };
    if mine + wanted > app.cfg.max_clients_per_session {
        return Err(format!(
            "Rove on the web runs up to {} clients per visitor; you have {mine} running",
            app.cfg.max_clients_per_session
        ));
    }
    let total = app.total_clients();
    if total + wanted > app.cfg.max_clients {
        let free = app.cfg.max_clients.saturating_sub(total);
        return Err(if free == 0 {
            "Every Rove server slot is busy right now. Try again in a few minutes.".into()
        } else {
            format!("Only {free} server slot(s) are free right now")
        });
    }
    let mut specs: Vec<(LaunchSpec, Option<String>)> = Vec::new();
    if request.sandbox > 0 {
        for n in 0..request.sandbox.min(app.cfg.max_clients_per_session as u32) {
            specs.push((
                LaunchSpec {
                    account_id: None,
                    label: if request.sandbox > 1 { format!("sandbox {}", n + 1) } else { "sandbox".into() },
                    sandbox: true,
                    place_id: None,
                    job_id: None,
                    private_link: None,
                    game_name: Some("Local sandbox".into()),
                    options: request.options.clone(),
                },
                None,
            ));
        }
    } else {
        if target.place_id.is_none() && target.private_link.is_none() {
            return Err("Pick a game first".into());
        }
        if let Some(list) = picked {
            for a in list {
                specs.push((
                    LaunchSpec {
                        account_id: Some(a.id.clone()),
                        label: a.label.clone(),
                        sandbox: false,
                        place_id: target.place_id,
                        job_id: target.job_id.clone(),
                        private_link: target.private_link.clone(),
                        game_name: target.game_name.clone(),
                        options: request.options.clone(),
                    },
                    Some(a.cookie),
                ));
            }
        } else if request.accounts.is_empty() {
            return Err("Pick at least one account".into());
        }
        let vault = s.vault.lock().unwrap();
        for id in request.accounts.iter().filter(|_| s.owner.is_none()) {
            let a = vault.get(id).ok_or("An account in this launch was removed")?;
            if a.status == "expired" {
                return Err(format!("{}'s sign-in has expired; add it again", a.display_name));
            }
            specs.push((
                LaunchSpec {
                    account_id: Some(a.id.clone()),
                    label: if a.alias.is_empty() { a.display_name.clone() } else { a.alias.clone() },
                    sandbox: false,
                    place_id: target.place_id,
                    job_id: target.job_id.clone(),
                    private_link: target.private_link.clone(),
                    game_name: target.game_name.clone(),
                    options: request.options.clone(),
                },
                Some(a.cookie.clone()),
            ));
        }
        drop(vault);
        if let Some(place_id) = target.place_id {
            let _ = s.library.lock().unwrap().played(GameRef {
                place_id,
                universe_id: target.universe_id,
                name: target.game_name.clone().unwrap_or_else(|| format!("Place {place_id}")),
                creator: target.creator.clone().unwrap_or_default(),
                icon: target.icon.clone(),
                last_played: 0,
            });
        }
    }
    let batch = uuid::Uuid::new_v4().simple().to_string()[..10].to_owned();
    let cancel = Arc::new(AtomicBool::new(false));
    s.batches.lock().unwrap().insert(batch.clone(), cancel.clone());
    let session = s.clone();
    let manager = s.manager.clone();
    let rbx = app.rbx.clone();
    let runtime = tokio::runtime::Handle::current();
    let mode = request.server_mode.clone();
    let stagger = Duration::from_millis(request.stagger_seconds.min(120) * 1000);
    let batch_id = batch.clone();
    std::thread::spawn(move || {
        let total = specs.len();
        let emit = |launched: usize, failed: usize, done: bool, current: &str, note: &str| {
            session.emit(
                "rove://batch",
                json!({"id": batch_id, "total": total, "launched": launched, "failed": failed,
                    "done": done, "cancelled": cancel.load(Ordering::Relaxed), "current": current, "note": note}),
            );
        };
        let mut jobs: Vec<Option<String>> = specs.iter().map(|(s, _)| s.job_id.clone()).collect();
        let mut follow_first = false;
        let place = specs.first().and_then(|(s, _)| s.place_id);
        if let (Some(place), false) = (place, specs.iter().any(|(s, _)| s.sandbox || s.private_link.is_some())) {
            if mode == "same" && total > 1 && jobs.iter().all(Option::is_none) {
                emit(0, 0, false, "", "Finding a server with room for everyone…");
                let picked = runtime.block_on(rbx.servers(place, None)).ok().and_then(|(servers, _)| {
                    servers
                        .into_iter()
                        .filter(|s| s.max_players.saturating_sub(s.playing) as usize >= total)
                        .max_by_key(|s| s.playing)
                });
                match picked {
                    Some(server) => jobs.iter_mut().for_each(|j| *j = Some(server.id.clone())),
                    None => follow_first = true,
                }
            } else if mode == "spread" && jobs.iter().all(Option::is_none) {
                emit(0, 0, false, "", "Picking a different server for each account…");
                // Roblox's own emptiest-first list, not the busiest 100 re-sorted.
                if let Ok((mut servers, _)) = runtime.block_on(rbx.servers_sorted(place, None, true)) {
                    servers.retain(|s| s.playing < s.max_players);
                    servers.sort_by_key(|s| s.playing);
                    for (slot, server) in jobs.iter_mut().zip(servers.into_iter()) {
                        *slot = Some(server.id);
                    }
                }
            }
        }
        let mut launched = 0;
        let mut failed = 0;
        let mut first_id: Option<u32> = None;
        for (index, (mut spec, cookie)) in specs.into_iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if follow_first && index > 0 && jobs[index].is_none() {
                if let Some(first) = first_id {
                    emit(launched, failed, false, &spec.label, "Waiting for the first account to land…");
                    for _ in 0..450 {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        match manager.job_of(first) {
                            Some((job, _)) if !job.is_empty() => {
                                jobs.iter_mut().skip(index).for_each(|j| *j = Some(job.clone()));
                                break;
                            }
                            Some((_, true)) | None => break,
                            _ => std::thread::sleep(Duration::from_millis(100)),
                        }
                    }
                }
            }
            spec.job_id = jobs[index].clone();
            let label = spec.label.clone();
            emit(launched, failed, false, &label, "");
            match manager.spawn(spec, cookie) {
                Ok(id) => {
                    launched += 1;
                    first_id.get_or_insert(id);
                }
                Err(_) => failed += 1,
            }
            emit(launched, failed, false, &label, "");
            if index + 1 < total {
                let mut waited = Duration::ZERO;
                while waited < stagger && !cancel.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                    waited += Duration::from_millis(100);
                }
            }
        }
        emit(launched, failed, true, "", "");
    });
    Ok(json!(batch))
}

// ---------- events (WebSocket) ----------

/// Relays a browser's event socket to the previous rove-web. False when that
/// rove-web is gone, so the caller reports the session as expired.
async fn relay_to_peer(peer: &str, first: &str, socket: &mut WebSocket, hops: u32) -> bool {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as Up};
    let url = format!("{}/api/events", peer.replacen("http://", "ws://", 1));
    let Ok(mut request) = url.into_client_request() else { return false };
    // The previous rove-web checks the Origin like any browser socket.
    request.headers_mut().insert("origin", "https://play.rove.wtf".parse().unwrap());
    request.headers_mut().insert("x-rove-forwarded", hops.to_string().parse().unwrap());
    let Ok((upstream, _)) = tokio_tungstenite::connect_async(request).await else { return false };
    let (mut up_tx, mut up_rx) = upstream.split();
    if up_tx.send(Up::Text(first.to_owned())).await.is_err() {
        return false;
    }
    loop {
        tokio::select! {
            from_peer = up_rx.next() => match from_peer {
                Some(Ok(Up::Text(text))) => if socket.send(Message::Text(text)).await.is_err() { break },
                Some(Ok(Up::Ping(_) | Up::Pong(_) | Up::Binary(_) | Up::Frame(_))) => {}
                // The older rove-web closed the socket or stopped: close this
                // one too and let the page reconnect. If the session really
                // ended, that rove-web already sent rove://session-expired;
                // otherwise the reconnect finds it through another slot.
                _ => break,
            },
            from_browser = socket.recv() => match from_browser {
                Some(Ok(Message::Text(text))) => if up_tx.send(Up::Text(text)).await.is_err() { break },
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            },
        }
    }
    let _ = up_tx.close().await;
    true
}

async fn events(AxState(app): AxState<Arc<App>>, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    let hops = hop_count(&headers);
    ws.max_message_size(64 * 1024).on_upgrade(move |socket| event_stream(app, socket, hops))
}

/// Events a session keeps for sockets that fall behind (see `Session::events`).
const EVENT_BACKLOG: usize = 256;
/// Longest one event may take to reach a browser before its socket is dropped.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// First message: {"session": id}. Then server -> browser: {"event", "payload"}.
/// While a tab holds this socket open, its session never expires.
async fn event_stream(app: Arc<App>, mut socket: WebSocket, hops: u32) {
    let first = tokio::time::timeout(Duration::from_secs(10), socket.recv()).await;
    let session = match first {
        Ok(Some(Ok(Message::Text(ref text)))) => serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("session").and_then(Value::as_str).map(str::to_owned))
            .and_then(|id| app.sessions.lock().unwrap().get(&id).cloned()),
        _ => None,
    };
    let Some(session) = session else {
        // Rolling deploys: the previous rove-web may still hold this session.
        if let (true, Ok(Some(Ok(Message::Text(text))))) = (hops < MAX_HOPS, first) {
            let sid = serde_json::from_str::<Value>(&text).ok().and_then(|v| v["session"].as_str().map(str::to_owned)).unwrap_or_default();
            // Find which older rove-web holds this session (a cheap call),
            // then relay the socket to it.
            for peer in &app.cfg.peers {
                let owns = reqwest::Client::new()
                    .post(format!("{peer}/api/rpc/selftest_enabled"))
                    .header("x-rove-session", &sid)
                    .header("x-rove-forwarded", (hops + 1).to_string())
                    .header("content-type", "application/json")
                    .body("{}")
                    .timeout(Duration::from_secs(3))
                    .send()
                    .await
                    .is_ok_and(|r| r.status().is_success());
                if owns && relay_to_peer(peer, &text, &mut socket, hops + 1).await {
                    return;
                }
            }
        }
        let _ = socket.send(Message::Text(json!({"event": "rove://session-expired"}).to_string())).await;
        return;
    };
    *session.sockets.lock().unwrap() += 1;
    session.touch();
    let mut rx = session.events.subscribe();
    let mut ping = tokio::time::interval(Duration::from_secs(20));
    loop {
        tokio::select! {
            event = rx.recv() => {
                let text = match event {
                    Ok((name, payload)) => json!({"event": name, "payload": payload}).to_string(),
                    // This browser fell behind: what it missed is gone. Tell
                    // it (the console shows a marker) and carry on from now.
                    Err(broadcast::error::RecvError::Lagged(missed)) => json!({"event": "rove://logs-gap", "payload": {"events": missed}}).to_string(),
                    Err(_) => break,
                };
                // A connection that takes this long for one message is stuck:
                // drop it (the page reconnects) rather than hold the relay.
                match tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Text(text))).await {
                    Ok(Ok(())) => {}
                    _ => break,
                }
            }
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => session.touch(),
            },
            _ = ping.tick() => {
                if !matches!(tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Ping(Vec::new()))).await, Ok(Ok(()))) { break; }
                session.touch();
            }
        }
    }
    *session.sockets.lock().unwrap() -= 1;
    session.touch();
}


// ---------- Rove API for public Roblox lookups ----------

/// Per-client-IP token bucket for /api/roblox/public: bursts of up to
/// `per_min` requests, refilling at `per_min` a minute. IPv6 clients are
/// grouped by /64 (one home or VPS gets a whole /64).
struct PublicLimit {
    per_min: f64,
    buckets: Mutex<HashMap<IpAddr, (f64, Instant)>>,
}

impl PublicLimit {
    fn new(per_min: usize) -> Self {
        Self { per_min: per_min.max(1) as f64, buckets: Mutex::new(HashMap::new()) }
    }

    fn key(ip: IpAddr) -> IpAddr {
        match ip {
            IpAddr::V6(v6) if v6.to_ipv4_mapped().is_none() => {
                let s = v6.segments();
                IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
            IpAddr::V6(v6) => IpAddr::V4(v6.to_ipv4_mapped().unwrap()),
            v4 => v4,
        }
    }

    /// Takes one request, or says how many seconds until one is allowed.
    fn take(&self, ip: IpAddr, now: Instant) -> Result<(), u64> {
        let cap = self.per_min;
        let mut buckets = self.buckets.lock().unwrap();
        let b = buckets.entry(Self::key(ip)).or_insert((cap, now));
        b.0 = (b.0 + now.saturating_duration_since(b.1).as_secs_f64() * cap / 60.0).min(cap);
        b.1 = now;
        if b.0 >= 1.0 {
            b.0 -= 1.0;
            Ok(())
        } else {
            Err((((1.0 - b.0) * 60.0 / cap).ceil() as u64).max(1))
        }
    }

    /// Forgets clients whose bucket has refilled.
    fn prune(&self, now: Instant) {
        let cap = self.per_min;
        self.buckets
            .lock()
            .unwrap()
            .retain(|_, (tokens, at)| *tokens + now.saturating_duration_since(*at).as_secs_f64() * cap / 60.0 < cap);
    }
}

/// Headers that mean a caller tried to send credentials along.
const CREDENTIAL_HEADERS: &[&str] = &["cookie", "authorization", "proxy-authorization", "x-csrf-token"];

/// GET /api/roblox/public?url=<https URL>: a public, cookie-less Roblox GET
/// through Rove (residential proxy, shared cache, 429 retries). Allowlisted
/// hosts and paths only; Roblox's status and JSON body come back as is, with
/// x-rove-roblox-status set (absent on Rove's own refusals) and x-rove-via
/// saying how it was answered (proxy, direct or cache).
async fn roblox_public(
    AxState(app): AxState<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if CREDENTIAL_HEADERS.iter().any(|h| headers.contains_key(*h)) {
        return fail(StatusCode::BAD_REQUEST, "Public Roblox calls can't carry cookies or credentials");
    }
    let Some(url) = q.get("url").filter(|u| !u.is_empty()) else {
        return fail(StatusCode::BAD_REQUEST, "Pass ?url=<https Roblox API URL>");
    };
    if !roblox::may_use_public_route(&reqwest::Method::GET, url, false, false) {
        return fail(StatusCode::FORBIDDEN, "Only public Roblox endpoints are allowed");
    }
    let reply = match app.rbx.public_cached(url) {
        Some(hit) => hit,
        None => {
            if let Err(wait) = app.public_limit.take(client_ip(&headers, peer), Instant::now()) {
                let mut r = fail(StatusCode::TOO_MANY_REQUESTS, "Too many Roblox lookups; slow down");
                r.headers_mut().insert("retry-after", HeaderValue::from(wait));
                return r;
            }
            match app.rbx.public_get(url).await {
                Ok(reply) => reply,
                Err(e) => return fail(StatusCode::BAD_GATEWAY, e),
            }
        }
    };
    if reply.body.len() > roblox::PUBLIC_MAX_BODY {
        return fail(StatusCode::BAD_GATEWAY, "Roblox's reply was too large");
    }
    if serde_json::from_slice::<serde::de::IgnoredAny>(&reply.body).is_err() {
        return fail(StatusCode::BAD_GATEWAY, format!("Roblox sent a non-JSON reply (HTTP {})", reply.status));
    }
    let status = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::BAD_GATEWAY);
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header("x-rove-roblox-status", reply.status.to_string())
        .header("x-rove-via", reply.via.as_str())
        .header("cache-control", "no-store")
        .body(axum::body::Body::from(reply.body.as_ref().clone()))
        .unwrap_or_else(|_| fail(StatusCode::BAD_GATEWAY, "bad reply"))
}

#[cfg(test)]
mod public_api_tests {
    use super::*;

    #[test]
    fn ui_preview_limits() {
        let t0 = Instant::now();
        let mut limits = UiLimits::default();
        // Renders: 30 at once, then 30 a second.
        assert!((0..30).all(|_| limits.render.take(t0)));
        assert!(!limits.render.take(t0));
        assert!(limits.render.take(t0 + Duration::from_millis(40)));
        assert!(!limits.render.take(t0 + Duration::from_millis(40)));
        // Actions: bursts of 120, 60 a second; separate from renders.
        assert!((0..120).all(|_| limits.action.take(t0)));
        assert!(!limits.action.take(t0));
        assert!((0..60).all(|_| limits.action.take(t0 + Duration::from_secs(1))));
        assert!(!limits.action.take(t0 + Duration::from_secs(1)));
        assert!((0..60).all(|_| limits.asset.take(t0)));
        assert!(!limits.asset.take(t0));
        assert!(is_ui_command("ui_render") && is_ui_command("ui_gui") && is_ui_command("ui_asset") && is_ui_command("ui_display"));
        assert!(!is_ui_command("execute"));
    }

    #[test]
    fn limit_is_100_a_minute_per_ip() {
        let limit = PublicLimit::new(100);
        let t0 = Instant::now();
        let a: IpAddr = "203.0.113.7".parse().unwrap();
        let b: IpAddr = "203.0.113.8".parse().unwrap();
        for i in 0..100 {
            assert!(limit.take(a, t0).is_ok(), "request {i} of the burst");
        }
        // The 101st in the same minute waits; Retry-After is 60/100 s, rounded up.
        assert_eq!(limit.take(a, t0), Err(1));
        // Another client is unaffected.
        assert!(limit.take(b, t0).is_ok());
        // Refills at 100/min: one more after 0.6 s, not before.
        assert!(limit.take(a, t0 + Duration::from_millis(500)).is_err());
        assert!(limit.take(a, t0 + Duration::from_millis(1200)).is_ok());
        // A full minute later the whole burst is back, and no more than that.
        let t1 = t0 + Duration::from_secs(120);
        for _ in 0..100 {
            assert!(limit.take(a, t1).is_ok());
        }
        assert!(limit.take(a, t1).is_err());
        // Sustained: 100 spread over a minute all pass after the burst is used.
        let t2 = t1 + Duration::from_millis(600);
        assert!(limit.take(a, t2).is_ok());
        // IPv6 clients share a /64.
        let v6a: IpAddr = "2001:db8::1".parse().unwrap();
        let v6b: IpAddr = "2001:db8::ffff".parse().unwrap();
        let small = PublicLimit::new(2);
        assert!(small.take(v6a, t0).is_ok() && small.take(v6b, t0).is_ok());
        assert!(small.take(v6a, t0).is_err());
        // Prune forgets refilled clients only.
        limit.prune(t2 + Duration::from_secs(61));
        assert!(limit.buckets.lock().unwrap().is_empty());
    }
}

// ---------- main ----------

/// Largest piece of an account file the browser sends at once.
const OWNER_IMPORT_CHUNK: usize = 16 * 1024 * 1024 + 1024;

#[tokio::main]
async fn main() {
    let cfg = Config::from_env();
    let _ = std::fs::remove_dir_all(&cfg.data_root);
    util::private_dir(&cfg.data_root).expect("data directory");
    prune_log_root(&cfg.log_root);
    util::private_dir(&cfg.profile_root).expect("profile directory");
    let port: u16 = std::env::var("PORT").ok().and_then(|v| v.parse().ok()).unwrap_or(8790);
    let origins: Vec<HeaderValue> = cfg.origins.iter().filter_map(|o| o.parse().ok()).collect();
    println!(
        "rove-web on 127.0.0.1:{port}; worker {}; up to {} clients ({} per visitor); sessions end after {} idle minutes",
        cfg.worker.display(),
        cfg.max_clients,
        cfg.max_clients_per_session,
        cfg.idle.as_secs() / 60
    );
    // Owner mode (private server only): the account vault on disk.
    let owner = cfg.owner_vault.as_ref().map(|dir| {
        let started = Instant::now();
        let v = owner::OwnerVault::open(dir).unwrap_or_else(|e| panic!("owner vault: {e}"));
        println!(
            "owner vault: {} accounts in {} ({} ms); one shared owner session, never idles out",
            v.total().unwrap_or(0),
            dir.display(),
            started.elapsed().as_millis()
        );
        Arc::new(v)
    });
    let reports = reports::Reports::from_env();
    let bot = bot::Bot::new(reports.dir());
    let api = api::Api::new(reports.dir());
    let app = Arc::new(App {
        owner,
        owner_session: Mutex::new(None),
        cfg,
        rbx: Arc::new(Rbx::for_server()),
        sessions: Mutex::new(HashMap::new()),
        created: Mutex::new(HashMap::new()),
        reports,
        bot,
        cache: Mutex::new(HashMap::new()),
        pending: tokio::sync::Mutex::new(HashMap::new()),
        public_limit: PublicLimit::new(env_num("ROVE_ROBLOX_PUBLIC_RPM", 100)),
        api,
    });

    // The bot's own messages (new reports to the admins' channel, replies to
    // their senders). Does nothing until the owner has set a bot up.
    let bot = app.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(15));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            bot.reports.bot_tick().await;
        }
    });

    // Alerts, scheduled tasks and server status cards (leader only), and the
    // gateway connection that brings mentions and DMs (leader only).
    let watcher = app.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(15));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            bot::watch::tick(&watcher).await;
        }
    });
    tokio::spawn(bot::gateway::run(app.clone()));
    tokio::spawn(api::background(app.clone()));

    let reaper = app.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        let mut n = 0u64;
        loop {
            tick.tick().await;
            reaper.reap();
            reaper.public_limit.prune(Instant::now());
            n += 1;
            if n % 120 == 1 {
                reaper.prune_profiles();
            }
        }
    });

    let cors = CorsLayer::new()
        .allow_origin(origins)
        .allow_methods([Method::GET, Method::POST])
        .allow_headers([axum::http::header::CONTENT_TYPE, "x-rove-session".parse().unwrap(), "x-rove-reports".parse().unwrap()])
        .max_age(Duration::from_secs(600));
    let router = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/api/status", get(status))
        .route("/api/session", post(new_session))
        .route("/api/rpc/:cmd", post(rpc))
        .route("/api/roblox/public", get(roblox_public))
        .route("/api/events", get(events))
        .route("/api/files/download", get(file_download))
        .route("/api/report", post(report_send))
        .route("/api/reports/login", post(reports_login))
        .route("/api/reports/send", post(reports_send))
        .route("/api/reports/list", get(reports_list))
        .route("/api/reports/priority", post(reports_priority))
        .route("/api/reports/delete", post(reports_delete))
        .route("/api/reports/reply", post(reports_reply))
        .route("/api/reports/status", post(reports_status))
        .route("/api/reports/login-discord", post(reports_login_discord))
        .route("/api/reports/settings", get(reports_settings_get).post(reports_settings_post))
        .route("/api/discord/config", get(discord_config).post(discord_config))
        .route("/api/discord/start", get(discord_start))
        .route("/api/discord/callback", get(discord_callback_get))
        .route("/api/discord/confirm", post(discord_confirm))
        .route("/api/discord/poll", post(discord_poll))
        .route("/api/discord/me", post(discord_me))
        .route("/api/discord/interactions", post(discord_interactions))
        .route("/api/reports/bot", post(reports_bot))
        .route("/api/reports/bot/features", post(reports_bot_features))
        .route("/api/tickets", post(tickets_get))
        .route("/api/ticket/message", post(ticket_message))
        .route("/api/ticket/priority", post(ticket_priority))
        .merge(api::routes())
        .layer(RequestBodyLimitLayer::new(2 * 1024 * 1024))
        .route("/api/vault/export", get(owner_rpc::export))
        .merge(
            Router::new()
                .route("/api/vault/import", post(owner_rpc::import))
                .layer(axum::extract::DefaultBodyLimit::max(OWNER_IMPORT_CHUNK))
                .layer(RequestBodyLimitLayer::new(OWNER_IMPORT_CHUNK)),
        )
        .merge(
            Router::new()
                .route("/api/files/upload", post(file_upload))
                .layer(axum::extract::DefaultBodyLimit::max(files::MAX_FILE as usize + 1024))
                .layer(RequestBodyLimitLayer::new(files::MAX_FILE as usize + 1024)),
        )
        .layer(axum::middleware::from_fn_with_state(app.clone(), forward_to_peer))
        .layer(cors)
        .with_state(app.clone());

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.expect("bind");
    let shutdown = app.clone();
    axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            for s in shutdown.sessions.lock().unwrap().values() {
                s.end();
            }
        })
        .await
        .expect("server");
}
