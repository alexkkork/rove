//! Rove's public API: personal API keys that let people's own code and bots
//! control their Rove on the web (`/api/v1/...`).
//!
//! Whose Rove: a key belongs to a Discord account, and acts on the Rove
//! session that account linked by signing in with Discord on play.rove.wtf;
//! the same link the Discord bot uses (bot.rs). A key never reaches another
//! person's session, and nothing here ever returns a Roblox cookie: accounts
//! are listed through a whitelist of fields, and every piece of text that
//! leaves (client output, end reasons, errors) goes through the bot's
//! redaction (`bot::scrub`) plus the session's own cookies.
//!
//! Keys: `rove_<id>_<secret>`. Only an HMAC-SHA256 of the whole key under a
//! pepper is kept, in `<reports dir>/api/keys/<id>.json` (0700 folder, 0600
//! files), shared by every running copy during a rolling deploy like the
//! bot's state. The pepper is ROVE_API_PEPPER when set, else 32 random bytes
//! in `api/pepper.key`. Revoking deletes the file: every copy refuses the key
//! from its next request.
//!
//! Limits: per key and per person (token buckets, 429 + Retry-After), the
//! existing client limits for launches, five keys and five webhooks per
//! person. Every authenticated request is written to the key's audit log
//! (time, endpoint, status; never a body), kept seven days.
//!
//! CORS: off. /api/v1 answers no browser preflight that carries a key, so a
//! key is meant for servers and bots, never a web page.
//!
//! Files: api_keys.rs (keys, audit), api_jobs.rs (running Luau and its
//! results), api_events.rs (the event WebSocket and the session feed),
//! api_hooks.rs (webhooks).
use super::*;
use axum::body::Bytes;
use bot::RoveApi as _;
use axum::routing::delete;
use std::future::Future;
use std::sync::OnceLock;

#[path = "api_keys.rs"]
pub mod keys;
#[path = "api_jobs.rs"]
pub mod jobs;
#[path = "api_events.rs"]
pub mod events;
#[path = "api_hooks.rs"]
pub mod hooks;
#[path = "api_loadtest.rs"]
pub mod loadtests;
#[cfg(test)]
#[path = "api_tests.rs"]
mod tests;

pub use keys::Key;

/// What a key may do.
pub const SCOPES: [(&str, &str); 4] = [
    ("read", "See clients, their output and status, and get events"),
    ("control", "Launch, rejoin and stop clients"),
    ("execute", "Run Luau in clients"),
    ("accounts", "List accounts (names only, never sign-ins)"),
];

// ---------- state ----------

pub struct Api {
    /// `<reports dir>/api`.
    pub dir: PathBuf,
    pepper: OnceLock<[u8; 32]>,
    /// Token buckets: "key:<id>", "who:<discord id>", "exec:<id>", ...
    limits: Mutex<HashMap<String, Bucket>>,
    /// Failed sign-ins (bad or revoked keys), per address.
    failures: Mutex<HashMap<IpAddr, Vec<Instant>>>,
    /// When each key's "last used" was last written (at most once a minute).
    used_saved: Mutex<HashMap<String, Instant>>,
    pub jobs: jobs::Jobs,
    /// Results of runs, for the event sockets of the person they belong to:
    /// (discord id, event).
    pub feed: broadcast::Sender<(String, Value)>,
    /// Open event sockets per person.
    sockets: Mutex<HashMap<String, usize>>,
    pub hooks: hooks::Hooks,
}

impl Api {
    pub fn new(reports_dir: &std::path::Path) -> Self {
        let dir = reports_dir.join("api");
        let _ = util::private_dir(&dir);
        Self {
            dir,
            pepper: OnceLock::new(),
            limits: Mutex::default(),
            failures: Mutex::default(),
            used_saved: Mutex::default(),
            jobs: jobs::Jobs::default(),
            feed: broadcast::channel(256).0,
            sockets: Mutex::default(),
            hooks: hooks::Hooks::default(),
        }
    }

    pub fn enabled() -> bool {
        !matches!(std::env::var("ROVE_API").as_deref(), Ok("off" | "0" | "false"))
    }

    /// Takes one from bucket `name` (`rate` a second, bursts of `burst`), or
    /// says how many seconds until one is free.
    pub fn take(&self, name: &str, rate: f64, burst: f64) -> Result<(), u64> {
        let now = Instant::now();
        let mut limits = self.limits.lock().unwrap();
        if limits.len() > 50_000 {
            limits.retain(|_, b| b.tokens + now.saturating_duration_since(b.at).as_secs_f64() * b.rate < b.burst);
        }
        let b = limits.entry(name.to_owned()).or_insert_with(|| Bucket::new(rate, burst));
        if b.take(now) {
            Ok(())
        } else {
            Err((((1.0 - b.tokens) / b.rate).ceil() as u64).max(1))
        }
    }

    /// 20 failed sign-ins per address per 5 minutes, then 429 for a while.
    fn failed_recently(&self, ip: IpAddr) -> Option<u64> {
        let mut map = self.failures.lock().unwrap();
        if map.len() > 20_000 {
            map.retain(|_, list| list.iter().any(|t| t.elapsed() < Duration::from_secs(300)));
        }
        let list = map.entry(PublicLimit::key(ip)).or_default();
        list.retain(|t| t.elapsed() < Duration::from_secs(300));
        (list.len() >= 20).then(|| 300u64.saturating_sub(list.first().map(|t| t.elapsed().as_secs()).unwrap_or(0)).max(1))
    }

    fn note_failure(&self, ip: IpAddr) {
        self.failures.lock().unwrap().entry(PublicLimit::key(ip)).or_default().push(Instant::now());
    }

    /// The key in a request, checked: from `Authorization: Bearer`, or the
    /// `token` query value (WebSockets can't always set headers).
    pub fn authenticate(&self, headers: &HeaderMap, query_token: Option<&str>, ip: IpAddr) -> Result<Key, ApiError> {
        if let Some(wait) = self.failed_recently(ip) {
            return Err(ApiError::limited(wait, "Too many requests with a wrong or revoked key"));
        }
        let header = headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok());
        let token = match header {
            Some(h) => h.strip_prefix("Bearer ").or(h.strip_prefix("bearer ")).map(str::trim),
            None => query_token,
        };
        let Some(token) = token.filter(|t| !t.is_empty()) else {
            return Err(ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized", "Send your API key as: Authorization: Bearer rove_..."));
        };
        match self.lookup(token) {
            Some(key) => Ok(key),
            None => {
                self.note_failure(ip);
                Err(ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized", "That API key isn't valid (revoked, or mistyped)"))
            }
        }
    }

    /// Per-key and per-person request limits.
    fn admit(&self, key: &Key) -> Result<(), ApiError> {
        self.take(&format!("key:{}", key.id), 10.0, 30.0).map_err(|w| ApiError::limited(w, "This key is making requests too fast"))?;
        self.take(&format!("who:{}", key.owner), 20.0, 60.0).map_err(|w| ApiError::limited(w, "Your keys together are making requests too fast"))
    }

    fn socket_open(&self, owner: &str) -> bool {
        let mut map = self.sockets.lock().unwrap();
        let n = map.entry(owner.to_owned()).or_default();
        if *n >= MAX_SOCKETS {
            return false;
        }
        *n += 1;
        true
    }

    fn socket_closed(&self, owner: &str) {
        let mut map = self.sockets.lock().unwrap();
        if let Some(n) = map.get_mut(owner) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                map.remove(owner);
            }
        }
    }
}

/// Event sockets one person may have open at once.
pub const MAX_SOCKETS: usize = 3;

// ---------- errors ----------

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub retry_after: Option<u64>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code, message: message.into(), retry_after: None }
    }
    pub fn bad(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }
    pub fn not_found(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, code, message)
    }
    pub fn limited(wait: u64, message: impl Into<String>) -> Self {
        Self { retry_after: Some(wait), ..Self::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", message) }
    }
    /// Rove itself said no (a limit, an expired account, a bad game...).
    pub fn rejected(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "rejected", message)
    }
    pub fn not_linked() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "not_linked",
            "Your Discord account isn't linked to a Rove session. Open play.rove.wtf and sign in with Discord; API calls then act on that session.",
        )
    }
    pub fn session_ended() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "session_ended",
            "Your Rove session ended (no tab open and no API use for a while). Open play.rove.wtf signed in with Discord to start a new one.",
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = json!({"error": {"code": self.code, "message": self.message}});
        if let Some(wait) = self.retry_after {
            body["error"]["retry_after"] = json!(wait);
        }
        let mut r = (self.status, Json(body)).into_response();
        if let Some(wait) = self.retry_after {
            r.headers_mut().insert("retry-after", HeaderValue::from(wait));
        }
        r
    }
}

pub type ApiResult = Result<Response, ApiError>;

pub fn reply(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

/// A request body as JSON (an empty body is `{}`), with our error shape.
pub fn body_json(body: &Bytes) -> Result<Value, ApiError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(v) if v.is_object() => Ok(v),
        Ok(_) => Err(ApiError::bad("The body must be a JSON object")),
        Err(e) => Err(ApiError::bad(format!("The body isn't valid JSON: {e}"))),
    }
}

// ---------- the caller ----------

/// An authenticated request: its key and the app.
pub struct Ctx {
    pub app: Arc<App>,
    pub key: Key,
}

impl Ctx {
    /// The session this person linked, if any.
    pub fn sid(&self) -> Result<String, ApiError> {
        self.app.bot.linked(&self.key.owner).map(|l| l.session).ok_or_else(ApiError::not_linked)
    }

    /// One call of the web app's API on this person's session (here, or in
    /// an older rove-web during a rolling deploy). Like the bot's commands,
    /// it counts as a visit: a session in use through the API stays alive.
    pub async fn call(&self, cmd: &str, args: Value) -> Result<Value, ApiError> {
        let sid = self.sid()?;
        let rove = bot::SessionRove { app: self.app.clone(), sid: sid.clone(), quiet: false };
        rove.call(cmd, args).await.map_err(|e| {
            if e == bot::EXPIRED {
                // The link pointed at a session that has ended: forget it (the
                // web app links its next session by itself).
                if self.app.bot.linked(&self.key.owner).is_some_and(|l| l.session == sid) {
                    self.app.bot.unlink(&self.key.owner);
                }
                ApiError::session_ended()
            } else {
                ApiError::rejected(self.scrub(&e))
            }
        })
    }

    /// Text leaving through the API: the bot's redaction, plus this
    /// session's own cookies wherever they appear.
    pub fn scrub(&self, text: &str) -> String {
        scrub_for(&self.app, self.sid().ok().as_deref(), text)
    }

    pub async fn instances(&self) -> Result<Vec<Value>, ApiError> {
        Ok(self.call("instances_list", json!({})).await?.as_array().cloned().unwrap_or_default())
    }

    pub fn limit(&self, kind: &str, rate: f64, burst: f64, what: &str) -> Result<(), ApiError> {
        self.app.api.take(&format!("{kind}:{}", self.key.owner), rate, burst).map_err(|w| ApiError::limited(w, what))
    }
}

/// The cookies of a session held here (never written anywhere; only used to
/// take them out of text).
pub fn cookies_of(app: &App, sid: Option<&str>) -> Vec<String> {
    let Some(s) = sid.and_then(|sid| app.sessions.lock().unwrap().get(sid).cloned()) else { return vec![] };
    let vault = s.vault.lock().unwrap();
    vault.accounts.iter().map(|a| a.cookie.clone()).filter(|c| c.len() >= 16).collect()
}

pub fn scrub_for(app: &App, sid: Option<&str>, text: &str) -> String {
    let cookies = cookies_of(app, sid);
    let secrets: Vec<&str> = cookies.iter().map(String::as_str).collect();
    bot::scrub(text, &secrets)
}

/// Runs an authenticated, scoped request: checks the key, its limits and
/// scope, runs `f`, and writes the audit line.
pub async fn guarded<F, Fut>(app: Arc<App>, headers: &HeaderMap, peer: SocketAddr, route: &'static str, scope: &'static str, f: F) -> Response
where
    F: FnOnce(Ctx) -> Fut,
    Fut: Future<Output = ApiResult>,
{
    let mut response = guarded_inner(app, headers, peer, route, scope, f).await;
    let h = response.headers_mut();
    h.insert("cache-control", HeaderValue::from_static("no-store"));
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    response
}

async fn guarded_inner<F, Fut>(app: Arc<App>, headers: &HeaderMap, peer: SocketAddr, route: &'static str, scope: &'static str, f: F) -> Response
where
    F: FnOnce(Ctx) -> Fut,
    Fut: Future<Output = ApiResult>,
{
    if !Api::enabled() {
        return ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "disabled", "Rove's API is switched off right now").into_response();
    }
    let ip = client_ip(headers, peer);
    let key = match app.api.authenticate(headers, None, ip) {
        Ok(k) => k,
        Err(e) => return e.into_response(),
    };
    let response = match app.api.admit(&key) {
        Err(e) => e.into_response(),
        Ok(()) if !key.has(scope) => ApiError::new(
            StatusCode::FORBIDDEN,
            "missing_scope",
            format!("This key doesn't have the \"{scope}\" scope. Make a key with it in Settings → API keys on play.rove.wtf."),
        )
        .into_response(),
        Ok(()) => {
            let ctx = Ctx { app: app.clone(), key: key.clone() };
            f(ctx).await.unwrap_or_else(IntoResponse::into_response)
        }
    };
    app.api.record_use(&key, route, response.status().as_u16());
    response
}

// ---------- what goes out ----------

/// A client as the API shows it: a fixed set of fields.
pub fn public_client(app: &App, sid: Option<&str>, v: &Value) -> Value {
    let ended = !v["ended_at"].is_null();
    let state = match (ended, !v["rejoin_at"].is_null(), v["failed"] == true, v["luau_ready"] == true) {
        (true, true, _, _) => "rejoining",
        (true, false, true, _) => "failed",
        (true, false, false, _) => "ended",
        (false, _, _, true) => "ready",
        (false, _, _, false) => "starting",
    };
    let text = |k: &str| v[k].as_str().map(|t| scrub_for(app, sid, t));
    json!({
        "id": v["id"],
        "label": text("label"),
        "sandbox": v["sandbox"] == true,
        "state": state,
        "status": v["status"],
        "phase": v["phase"],
        "luau_ready": v["luau_ready"] == true && !ended,
        "account": if v["sandbox"] == true { Value::Null } else {
            json!({"id": v["account_id"], "user_id": v["user_id"], "user_name": v["user_name"], "display_name": v["display_name"]})
        },
        "game": {"place_id": v["place_id"], "job_id": v["job_id"], "name": v["game_name"], "private": v["private"] == true},
        "started_at": v["started_at"],
        "connected_at": v["connected_at"],
        "ended_at": v["ended_at"],
        "end_reason": text("end_reason"),
        "rejoin_at": v["rejoin_at"],
        "memory_bytes": v["rss"],
        "cpu_percent": v["cpu"],
        "ping_ms": v["rtt_ms"],
    })
}

/// An account as the API shows it. Never the cookie (or the note).
pub fn public_account(a: &Value) -> Value {
    let label = [&a["alias"], &a["display_name"], &a["name"]].iter().find_map(|v| v.as_str().filter(|s| !s.is_empty())).unwrap_or("").to_owned();
    json!({
        "id": a["id"],
        "label": label,
        "user_id": a["user_id"],
        "user_name": a["name"],
        "display_name": a["display_name"],
        "alias": a["alias"],
        "group": a["group"],
        "favorite": a["favorite"] == true,
        "status": a["status"],
    })
}

/// A line of client output as the API shows it, or None for lines that are
/// Rove's own (inputs, worker diagnostics, API result lines).
pub fn public_line(app: &App, sid: Option<&str>, l: &Value) -> Option<Value> {
    let level = l["level"].as_str().unwrap_or("");
    let text = l["text"].as_str().unwrap_or("");
    if matches!(level, "debug") || text.starts_with(instances::API_MARK) {
        return None;
    }
    let mut out = json!({"seq": l["seq"], "client": l["instance"], "ts": l["ts"], "level": level, "text": scrub_for(app, sid, text)});
    if let Some(n) = l["repeat"].as_u64().filter(|n| *n > 1) {
        out["repeat"] = json!(n);
    }
    Some(out)
}

// ---------- routes ----------

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/api/v1", get(index))
        .route("/api/v1/status", get(status))
        .route("/api/v1/clients", get(clients_list).post(clients_launch))
        .route("/api/v1/clients/stop", post(clients_stop))
        .route("/api/v1/clients/:id", get(client_get).delete(client_remove))
        .route("/api/v1/clients/:id/stop", post(client_stop))
        .route("/api/v1/clients/:id/rejoin", post(client_rejoin))
        .route("/api/v1/execute", post(execute))
        .route("/api/v1/jobs/:id", get(job_get))
        .route("/api/v1/logs", get(logs))
        .route("/api/v1/accounts", get(accounts))
        .route("/api/v1/events", get(events::socket))
        .route("/api/v1/webhooks", get(hooks::list).post(hooks::create))
        .route("/api/v1/webhooks/:id", delete(hooks::remove))
        .route("/api/v1/webhooks/:id/test", post(hooks::test))
        .merge(loadtests::routes())
        .route("/api/v1/*rest", axum::routing::any(unknown))
        // The web app's Settings (signed in with Discord, not a key).
        .route("/api/keys/:action", post(keys::settings_rpc))
}

async fn index() -> Response {
    reply(StatusCode::OK, json!({"name": "Rove API", "version": 1, "docs": "https://docs.rove.wtf/rove-api"}))
}

async fn unknown() -> Response {
    ApiError::not_found("not_found", "There's no such API endpoint. See https://docs.rove.wtf/rove-api").into_response()
}

type Peer = ConnectInfo<SocketAddr>;

async fn status(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): Peer, headers: HeaderMap) -> Response {
    guarded(app, &headers, peer, "GET /status", "read", |c| async move {
        let linked = c.sid().is_ok();
        let session = match c.call("app_info", json!({})).await {
            Ok(_) => {
                let list = c.instances().await.unwrap_or_default();
                let running = list.iter().filter(|v| v["ended_at"].is_null()).count();
                json!({"linked": true, "active": true, "clients": list.len(), "running": running,
                    "max_clients": c.app.cfg.max_clients_per_session, "idle_minutes": c.app.cfg.idle.as_secs() / 60})
            }
            Err(_) => json!({"linked": linked && c.sid().is_ok(), "active": false}),
        };
        Ok(reply(StatusCode::OK, json!({
            "key": c.key.public(),
            "user": {"discord_id": c.key.owner, "name": c.key.owner_name},
            "session": session,
            "server": {"clients": c.app.total_clients(), "max_clients": c.app.cfg.max_clients},
        })))
    })
    .await
}

async fn clients_list(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): Peer, headers: HeaderMap) -> Response {
    guarded(app, &headers, peer, "GET /clients", "read", |c| async move {
        let sid = c.sid().ok();
        let list: Vec<Value> = c.instances().await?.iter().map(|v| public_client(&c.app, sid.as_deref(), v)).collect();
        Ok(reply(StatusCode::OK, json!({"clients": list})))
    })
    .await
}

fn client_id(raw: &str) -> Result<u32, ApiError> {
    raw.parse::<u32>().map_err(|_| ApiError::bad("A client id is a number, like 3"))
}

async fn find_client(c: &Ctx, id: u32) -> Result<Value, ApiError> {
    c.instances()
        .await?
        .into_iter()
        .find(|v| v["id"].as_u64() == Some(id as u64))
        .ok_or_else(|| ApiError::not_found("client_not_found", format!("You have no client {id}")))
}

async fn client_get(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): Peer, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Response {
    guarded(app, &headers, peer, "GET /clients/:id", "read", |c| async move {
        let v = find_client(&c, client_id(&id)?).await?;
        Ok(reply(StatusCode::OK, json!({"client": public_client(&c.app, c.sid().ok().as_deref(), &v)})))
    })
    .await
}

/// Which accounts a launch names: by label (alias, display name or user
/// name, any case), Roblox user id, or Rove's account id. Never the list
/// itself (that needs the accounts scope).
pub fn pick_accounts(accounts: &[Value], wanted: &[String]) -> Result<Vec<String>, ApiError> {
    let mut ids = Vec::new();
    for w in wanted {
        let want = w.trim().trim_start_matches('@').to_lowercase();
        let hits: Vec<&Value> = accounts
            .iter()
            .filter(|a| {
                ["alias", "display_name", "name", "id"].iter().any(|k| a[*k].as_str().is_some_and(|s| !s.is_empty() && s.to_lowercase() == want))
                    || a["user_id"].as_u64().is_some_and(|u| u.to_string() == want)
            })
            .collect();
        match hits.as_slice() {
            [one] => {
                if one["status"] == "expired" {
                    return Err(ApiError::rejected(format!("The account \"{w}\" needs signing in again (on play.rove.wtf)")));
                }
                let id = one["id"].as_str().unwrap_or("").to_owned();
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            [] => return Err(ApiError::not_found("account_not_found", format!("You have no account called \"{w}\""))),
            _ => return Err(ApiError::bad(format!("More than one account matches \"{w}\"; use its user id"))),
        }
    }
    Ok(ids)
}

/// Launch options: the person's saved launch settings, then what the request says.
fn launch_options(saved: &Value, asked: &Value, sandbox: bool) -> Result<Value, ApiError> {
    let flag = |k: &str, default: bool| asked[k].as_bool().or(saved[k].as_bool()).unwrap_or(default);
    let minutes = asked["minutes"].as_u64().or(saved["minutes"].as_u64()).unwrap_or(60);
    if !(1..=60).contains(&minutes) {
        return Err(ApiError::bad("options.minutes is 1 to 60 (or set options.endless)"));
    }
    let memory = asked["lua_memory_mib"].as_u64().or(saved["lua_memory_mib"].as_u64()).unwrap_or(64);
    if !(8..=512).contains(&memory) {
        return Err(ApiError::bad("options.lua_memory_mib is 8 to 512"));
    }
    Ok(json!({
        "lightweight": flag("lightweight", false),
        "physics": flag("physics", !sandbox),
        "lua_memory_mib": memory,
        "minutes": minutes,
        "auto_rejoin": !sandbox && flag("auto_rejoin", true),
        "endless": flag("endless", !sandbox),
    }))
}

/// Waits a few seconds for the clients a launch started to show up.
async fn new_clients(c: &Ctx, before: &HashSet<u64>, expected: usize) -> Result<Vec<Value>, ApiError> {
    let sid = c.sid().ok();
    let mut found = vec![];
    for _ in 0..16 {
        let list = c.instances().await?;
        found = list.iter().filter(|v| v["id"].as_u64().is_some_and(|id| !before.contains(&id))).map(|v| public_client(&c.app, sid.as_deref(), v)).collect();
        if found.len() >= expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Ok(found)
}

async fn clients_launch(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): Peer, headers: HeaderMap, body: Bytes) -> Response {
    guarded(app, &headers, peer, "POST /clients", "control", |c| async move {
        let b = body_json(&body)?;
        c.limit("launch", 0.2, 5.0, "Too many launches; wait a little")?;
        let sandbox = match &b["sandbox"] {
            Value::Bool(true) => 1,
            Value::Number(n) => n.as_u64().filter(|n| (1..=8).contains(n)).ok_or_else(|| ApiError::bad("sandbox is true or a count from 1 to 8"))?,
            Value::Null | Value::Bool(false) => 0,
            _ => return Err(ApiError::bad("sandbox is true or a count")),
        };
        let mut wanted: Vec<String> = match (&b["account"], &b["accounts"]) {
            (Value::String(a), Value::Null) => vec![a.clone()],
            (Value::Number(n), Value::Null) => vec![n.to_string()],
            (Value::Null, Value::Array(list)) => list.iter().map(|x| x.as_str().map(str::to_owned).unwrap_or_else(|| x.to_string())).collect(),
            (Value::Null, Value::Null) => vec![],
            _ => return Err(ApiError::bad("Name the account with \"account\" (one) or \"accounts\" (a list), not both")),
        };
        wanted.retain(|w| !w.trim().is_empty());
        if wanted.len() > 20 {
            return Err(ApiError::bad("At most 20 accounts in one launch"));
        }
        let place = b["place_id"].as_u64();
        let job = b["job_id"].as_str().map(str::to_owned);
        if let Some(j) = &job {
            if !valid_job(j) {
                return Err(ApiError::bad("job_id is a server id: 8-4-4-4-12 hexadecimal digits"));
            }
        }
        let mode = b["server_mode"].as_str().unwrap_or("any");
        if !matches!(mode, "any" | "same" | "spread") {
            return Err(ApiError::bad("server_mode is any, same or spread"));
        }
        let saved = c.call("settings_get", json!({})).await.map(|s| s["launch"].clone()).unwrap_or(Value::Null);
        let options = launch_options(&saved, &b["options"], sandbox > 0)?;
        let request = if sandbox > 0 {
            if !wanted.is_empty() || place.is_some() {
                return Err(ApiError::bad("A sandbox runs no game and no account; leave out place_id and account"));
            }
            json!({"accounts": [], "sandbox": sandbox, "target": {}, "server_mode": "any", "options": options, "stagger_seconds": 0})
        } else {
            let place = place.ok_or_else(|| ApiError::bad("Say which game: place_id (or sandbox: true)"))?;
            if wanted.is_empty() {
                return Err(ApiError::bad("Say which account: \"account\": \"<label or user id>\""));
            }
            let accounts = c.call("accounts_list", json!({})).await?.as_array().cloned().unwrap_or_default();
            let ids = pick_accounts(&accounts, &wanted)?;
            let mode = if job.is_some() { "job" } else { mode };
            let stagger = b["stagger_seconds"].as_u64().or(saved["stagger_seconds"].as_u64()).unwrap_or(6).min(60);
            json!({"accounts": ids, "sandbox": 0, "target": {"place_id": place, "job_id": job}, "server_mode": mode, "options": options, "stagger_seconds": stagger})
        };
        let expected = if sandbox > 0 { sandbox as usize } else { request["accounts"].as_array().map_or(0, Vec::len) };
        let before: HashSet<u64> = c.instances().await?.iter().filter_map(|v| v["id"].as_u64()).collect();
        let batch = c.call("launch", json!({"request": request})).await?;
        let found = new_clients(&c, &before, expected.min(1)).await?;
        Ok(reply(StatusCode::ACCEPTED, json!({"batch": batch, "expected": expected, "clients": found,
            "note": "Clients take 10-60 seconds to join. Watch GET /clients or the event stream."})))
    })
    .await
}

async fn stop_ids(c: &Ctx, ids: Vec<u32>) -> ApiResult {
    c.call("instances_stop", json!({"ids": ids})).await?;
    Ok(reply(StatusCode::OK, json!({"stopping": ids})))
}

async fn client_stop(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): Peer, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Response {
    guarded(app, &headers, peer, "POST /clients/:id/stop", "control", |c| async move {
        let v = find_client(&c, client_id(&id)?).await?;
        stop_ids(&c, vec![v["id"].as_u64().unwrap_or(0) as u32]).await
    })
    .await
}

/// Which clients a request names: `"all"`, one id or a list of ids.
/// `alive`: "all" means the clients still running.
pub async fn targets(c: &Ctx, which: &Value) -> Result<Vec<u32>, ApiError> {
    let list = c.instances().await?;
    let alive = |v: &&Value| v["ended_at"].is_null();
    let ids: Vec<u32> = match which {
        Value::String(s) if s == "all" => list.iter().filter(alive).filter_map(|v| v["id"].as_u64()).map(|i| i as u32).collect(),
        Value::Number(n) => vec![n.as_u64().ok_or_else(|| ApiError::bad("A client id is a number"))? as u32],
        Value::Array(a) if !a.is_empty() && a.len() <= 50 => {
            a.iter().map(|x| x.as_u64().map(|i| i as u32).ok_or_else(|| ApiError::bad("clients is a list of client ids, or \"all\""))).collect::<Result<_, _>>()?
        }
        _ => return Err(ApiError::bad("Say which clients: \"clients\": [1, 2] or \"all\"")),
    };
    if let Some(missing) = ids.iter().find(|id| !list.iter().any(|v| v["id"].as_u64() == Some(**id as u64))) {
        return Err(ApiError::not_found("client_not_found", format!("You have no client {missing}")));
    }
    if ids.is_empty() {
        return Err(ApiError::new(StatusCode::CONFLICT, "no_clients", "None of your clients is running"));
    }
    let mut ids = ids;
    ids.dedup();
    Ok(ids)
}

async fn clients_stop(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): Peer, headers: HeaderMap, body: Bytes) -> Response {
    guarded(app, &headers, peer, "POST /clients/stop", "control", |c| async move {
        let b = body_json(&body)?;
        let ids = targets(&c, &b["clients"]).await?;
        stop_ids(&c, ids).await
    })
    .await
}

async fn client_remove(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): Peer, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Response {
    guarded(app, &headers, peer, "DELETE /clients/:id", "control", |c| async move {
        let v = find_client(&c, client_id(&id)?).await?;
        if v["ended_at"].is_null() || !v["rejoin_at"].is_null() {
            return Err(ApiError::new(StatusCode::CONFLICT, "client_running", "That client is still running; stop it first"));
        }
        c.call("instances_clear", json!({"ids": [v["id"]]})).await?;
        Ok(StatusCode::NO_CONTENT.into_response())
    })
    .await
}

async fn client_rejoin(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): Peer, headers: HeaderMap, UrlPath(id): UrlPath<String>, body: Bytes) -> Response {
    guarded(app, &headers, peer, "POST /clients/:id/rejoin", "control", |c| async move {
        let b = body_json(&body)?;
        let v = find_client(&c, client_id(&id)?).await?;
        c.limit("launch", 0.2, 5.0, "Too many launches; wait a little")?;
        if v["sandbox"] == true || v["account_id"].is_null() {
            return Err(ApiError::rejected("A sandbox doesn't join servers; launch a new one"));
        }
        if v["private"] == true {
            return Err(ApiError::rejected("That client was on a private server; launch it again with its link from the app"));
        }
        let place = v["place_id"].as_u64().ok_or_else(|| ApiError::rejected("Rove doesn't know which game that client was in"))?;
        let same = b["same_server"].as_bool().unwrap_or(true);
        let job = v["job_id"].as_str().filter(|j| same && valid_job(j)).map(str::to_owned);
        if v["ended_at"].is_null() {
            c.call("instances_stop", json!({"ids": [v["id"]]})).await?;
            for _ in 0..25 {
                tokio::time::sleep(Duration::from_millis(400)).await;
                if c.instances().await?.iter().find(|x| x["id"] == v["id"]).is_none_or(|x| !x["ended_at"].is_null()) {
                    break;
                }
            }
        }
        let saved = c.call("settings_get", json!({})).await.map(|s| s["launch"].clone()).unwrap_or(Value::Null);
        let options = launch_options(&saved, &json!({}), false)?;
        let request = json!({"accounts": [v["account_id"]], "sandbox": 0,
            "target": {"place_id": place, "job_id": job, "game_name": v["game_name"]},
            "server_mode": if job.is_some() { "job" } else { "any" }, "options": options, "stagger_seconds": 0});
        let before: HashSet<u64> = c.instances().await?.iter().filter_map(|x| x["id"].as_u64()).collect();
        let batch = c.call("launch", json!({"request": request})).await?;
        let found = new_clients(&c, &before, 1).await?;
        Ok(reply(StatusCode::ACCEPTED, json!({"batch": batch, "replaces": v["id"], "same_server": job.is_some(), "clients": found})))
    })
    .await
}

async fn execute(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): Peer, headers: HeaderMap, body: Bytes) -> Response {
    guarded(app, &headers, peer, "POST /execute", "execute", |c| async move {
        let b = body_json(&body)?;
        jobs::execute(&c, &b).await
    })
    .await
}

async fn job_get(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): Peer, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Response {
    guarded(app, &headers, peer, "GET /jobs/:id", "execute", |c| async move {
        let job = c.app.api.jobs.get(&id, &c.key.owner).ok_or_else(|| {
            ApiError::not_found("job_not_found", "No such job (job results are kept for 15 minutes, on the server that ran them)")
        })?;
        let view = job.view();
        let status = if view["state"] == "done" { StatusCode::OK } else { StatusCode::ACCEPTED };
        Ok(reply(status, view))
    })
    .await
}

async fn logs(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): Peer, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    guarded(app, &headers, peer, "GET /logs", "read", |c| async move {
        let client = match q.get("client").filter(|s| !s.is_empty()) {
            Some(raw) => Some(client_id(raw)?),
            None => None,
        };
        let after: u64 = match q.get("after") {
            Some(raw) => raw.parse().map_err(|_| ApiError::bad("after is a line's seq number"))?,
            None => 0,
        };
        let limit: usize = match q.get("limit") {
            Some(raw) => raw.parse::<usize>().ok().filter(|n| (1..=1000).contains(n)).ok_or_else(|| ApiError::bad("limit is 1 to 1000"))?,
            None => 200,
        };
        let sid = c.sid().ok();
        // A search, when this server has the console's log search.
        if let Some(query) = q.get("q").filter(|s| !s.is_empty()) {
            let page = c.call("logs_search", json!({"query": query, "instance": client, "limit": limit,
                "before_seq": q.get("before").and_then(|b| b.parse::<u64>().ok())})).await;
            let page = match page {
                Err(e) if e.message.starts_with("Unknown command") => return Err(ApiError::new(StatusCode::NOT_IMPLEMENTED, "not_available", "Log search isn't available on this server yet")),
                other => other?,
            };
            let hits: Vec<Value> = page["hits"].as_array().into_iter().flatten().filter_map(|h| public_line(&c.app, sid.as_deref(), h)).collect();
            return Ok(reply(StatusCode::OK, json!({"lines": hits, "more": page["more"], "search": true})));
        }
        let all = c.call("logs_get", json!({"instance": client, "limit": 5000})).await?;
        let lines: Vec<&Value> = all.as_array().into_iter().flatten().filter(|l| l["seq"].as_u64().unwrap_or(0) > after).collect();
        let more = lines.len() > limit;
        let out: Vec<Value> = lines.into_iter().take(limit).filter_map(|l| public_line(&c.app, sid.as_deref(), l)).collect();
        let next = all.as_array().into_iter().flatten().filter(|l| l["seq"].as_u64().unwrap_or(0) > after).take(limit).filter_map(|l| l["seq"].as_u64()).max().unwrap_or(after);
        Ok(reply(StatusCode::OK, json!({"lines": out, "next": next, "more": more})))
    })
    .await
}

async fn accounts(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): Peer, headers: HeaderMap) -> Response {
    guarded(app, &headers, peer, "GET /accounts", "accounts", |c| async move {
        let list = c.call("accounts_list", json!({})).await?;
        let out: Vec<Value> = list.as_array().into_iter().flatten().map(public_account).collect();
        Ok(reply(StatusCode::OK, json!({"accounts": out})))
    })
    .await
}

/// Background work: webhooks for client changes (leader only), and tidying
/// jobs and audit logs. Started once from main.
pub async fn background(app: Arc<App>) {
    let mut tick = tokio::time::interval(Duration::from_secs(3));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut n: u64 = 0;
    loop {
        tick.tick().await;
        n += 1;
        if !Api::enabled() {
            continue;
        }
        hooks::watch(&app).await;
        if n % 20 == 0 {
            app.api.jobs.tidy();
        }
        if n % 1200 == 1 {
            app.api.prune_audit();
        }
    }
}
