//! Roblox web API calls. Public endpoints are called without a cookie; account
//! endpoints send only that account's own cookie, only to *.roblox.com.
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const MAX_BODY: usize = 4 * 1024 * 1024;
const MAX_SAFE_ID: u64 = 9_007_199_254_740_991;
/// Users per presence.roblox.com and users.roblox.com batch call.
const PRESENCE_BATCH: usize = 100;
/// Friends shown per page of the friends panel.
pub const FRIENDS_PAGE: usize = 50;
/// Most friends one listing reads (Roblox's own friend cap is 1000).
const FRIENDS_MAX: usize = 1000;

pub struct Rbx {
    /// Direct to Roblox. Every call that carries a cookie or a CSRF token
    /// uses only this client.
    http: reqwest::Client,
    /// Where cookie-less public calls go (see `may_use_public_route`).
    public: PublicVia,
    /// Shared cache for public GETs (rove-web; off in the desktop app, whose
    /// public calls are cached by rove-web instead).
    cache: Option<PublicCache>,
}

#[derive(Serialize, Clone)]
pub struct GameCard {
    pub place_id: u64,
    pub universe_id: Option<u64>,
    pub name: String,
    pub creator: String,
    pub verified: bool,
    pub players: Option<u64>,
    pub approval: Option<f64>,
    pub icon: Option<String>,
}

#[derive(Serialize, Clone)]
pub struct GameDetails {
    pub place_id: u64,
    pub universe_id: u64,
    pub name: String,
    pub description: String,
    pub creator: String,
    pub verified: bool,
    pub playing: u64,
    pub visits: u64,
    pub max_players: u64,
    pub favorites: u64,
    pub approval: Option<f64>,
    pub genre: String,
    pub updated: String,
    pub icon: Option<String>,
    pub thumbnail: Option<String>,
}

#[derive(Serialize, Clone)]
pub struct Server {
    pub id: String,
    pub playing: u64,
    pub max_players: u64,
    pub fps: Option<f64>,
    pub ping: Option<f64>,
}

#[derive(Serialize, Clone)]
pub struct Presence {
    pub user_id: u64,
    /// 0 offline, 1 online, 2 in game, 3 in Studio, 4 invisible.
    pub kind: u64,
    pub location: String,
    pub place_id: Option<u64>,
    pub job_id: Option<String>,
    pub universe_id: Option<u64>,
}

/// Why a request didn't reach Roblox, specific enough to act on (a DNS
/// failure, a refused or reset connection, a TLS/certificate problem, often a
/// proxy, VPN or filtered network). No cookies or query strings are included.
fn unreachable_reason(url: &str, e: &reqwest::Error) -> String {
    if e.is_timeout() {
        return "Roblox did not answer in time".to_owned();
    }
    let host = url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| "roblox.com".into());
    let mut chain = Vec::new();
    let mut source: Option<&dyn std::error::Error> = std::error::Error::source(e);
    while let Some(err) = source {
        chain.push(err.to_string());
        source = err.source();
    }
    let detail = chain.join(": ").to_lowercase();
    let why = if detail.contains("dns") || detail.contains("lookup") || detail.contains("resolve") || detail.contains("nodename") {
        "its address couldn't be looked up (DNS); a VPN, proxy or network filter may be blocking Roblox"
    } else if detail.contains("certificate") || detail.contains("tls") || detail.contains("ssl") || detail.contains("handshake") {
        "the secure connection failed (TLS/certificate); a proxy, antivirus or network filter may be intercepting it, or the computer's clock is wrong"
    } else if detail.contains("refused") {
        "the connection was refused; a firewall or network filter may be blocking Roblox"
    } else if detail.contains("reset") || detail.contains("broken pipe") || detail.contains("closed") {
        "the connection was cut off; a VPN, proxy or network filter may be interfering"
    } else {
        "the connection failed"
    };
    let raw: String = chain.last().cloned().unwrap_or_default().chars().take(160).collect();
    if raw.is_empty() {
        format!("Could not reach Roblox ({host}): {why}")
    } else {
        format!("Could not reach Roblox ({host}): {why} [{raw}]")
    }
}

// ---------- public (cookie-less) calls: proxy, Rove API, cache ----------
//
// Invariant: a request goes through the residential proxy or the Rove API only
// when `may_use_public_route` says so, and that is never true for a request
// with a cookie, a CSRF token or other credentials. Roblox ties sessions to
// IPs; an authenticated call from a rotating IP could get the account signed
// out. Those calls always use `Rbx::http`, straight to Roblox.

/// Largest public reply passed on (servers lists are ~100 KB).
pub const PUBLIC_MAX_BODY: usize = 2 * 1024 * 1024;
/// Default Rove API (rove-web) the desktop app asks for public lookups.
const DEFAULT_ROVE_API: &str = "https://149-28-67-232.sslip.io";
/// Proxy clients kept warm; each holds its own connections (exit IPs).
const PROXY_SLOTS: usize = 16;
/// Tries per public call through the proxy: the first, then fresh
/// connections (new IPs) after a 429 or a proxy failure.
const PROXY_TRIES: usize = 4;
/// Proxied requests in flight at once.
const PROXY_CONCURRENCY: usize = 64;

fn direct_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent("Rove-Desktop/0.1")
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(8))
        .build()
        .expect("HTTP client")
}

fn is_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit())
}

/// The allowlist of public Roblox GETs, with how long each stays fresh.
/// `None` means the URL is not a public endpoint we pass on: other hosts,
/// presence, friends, economy balances, anything account-specific, any URL
/// with credentials, a port, a fragment or plain http.
pub fn public_get_ttl(url: &str) -> Option<Duration> {
    let u = url::Url::parse(url).ok()?;
    if u.scheme() != "https" || !u.username().is_empty() || u.password().is_some() || u.port().is_some() || u.fragment().is_some() {
        return None;
    }
    if url.len() > 4096 {
        return None;
    }
    let host = u.host_str()?;
    let path = u.path();
    if path.contains("//") || path.contains("..") || path.contains('%') {
        return None;
    }
    let segs: Vec<&str> = path.trim_end_matches('/').split('/').skip(1).collect();
    let secs: u64 = match (host, segs.as_slice()) {
        // Game details, votes, public server lists, a user's/group's games.
        ("games.roblox.com", ["v1", "games"]) => 60,
        ("games.roblox.com", ["v1", "games", "votes"]) => 300,
        ("games.roblox.com", ["v1", "games", id, "servers", "Public"]) if is_id(id) => 15,
        ("games.roblox.com", ["v1", "games", "recommendations", "game", id]) if is_id(id) => 600,
        ("games.roblox.com", ["v2", "users" | "groups", id, "games"]) if is_id(id) => 600,
        // Thumbnails are all public.
        ("thumbnails.roblox.com", ["v1", rest @ ..]) if !rest.is_empty() => 3600,
        // Public user lookups (not /v1/users/authenticated: that needs a cookie).
        ("users.roblox.com", ["v1", "users", id]) if is_id(id) => 3600,
        ("users.roblox.com", ["v1", "users", "search"]) => 600,
        // Public universe lookups and search.
        ("apis.roblox.com", ["universes", "v1", "places", id, "universe"]) if is_id(id) => 24 * 3600,
        ("apis.roblox.com", ["search-api", "omni-search"]) => 300,
        ("apis.roblox.com", ["explore-api", "v1", "get-sorts" | "get-sort-content"]) => 300,
        // Catalog search and public item details.
        ("catalog.roblox.com", ["v1" | "v2", "search", rest @ ..]) if !rest.is_empty() => 300,
        ("catalog.roblox.com", ["v1", "assets", id, "bundles"]) if is_id(id) => 600,
        ("catalog.roblox.com", ["v1", "bundles", id, "details"]) if is_id(id) => 600,
        ("economy.roblox.com", ["v2", "assets", id, "details"]) if is_id(id) => 600,
        // Public asset locations (JSON, not the asset bytes).
        ("assetdelivery.roblox.com", ["v1" | "v2", "assetId", id]) if is_id(id) => 3600,
        _ => return None,
    };
    Some(Duration::from_secs(secs))
}

/// Cookie-less POSTs that are public lookups (user names by id or name).
/// Only rove-web's proxy takes these; the Rove API endpoint is GET-only.
fn public_post(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else { return false };
    u.scheme() == "https"
        && u.username().is_empty()
        && u.password().is_none()
        && u.port().is_none()
        && u.query().is_none()
        && u.host_str() == Some("users.roblox.com")
        && matches!(u.path(), "/v1/users" | "/v1/usernames/users")
}

/// THE gate between a request and the proxy / Rove API. False for anything
/// carrying a cookie or other credentials (CSRF token, auth header), whatever
/// the URL; otherwise true only for allowlisted public endpoints.
pub fn may_use_public_route(method: &reqwest::Method, url: &str, has_cookie: bool, has_credentials: bool) -> bool {
    if has_cookie || has_credentials {
        return false;
    }
    if *method == reqwest::Method::GET {
        public_get_ttl(url).is_some()
    } else if *method == reqwest::Method::POST {
        public_post(url)
    } else {
        false
    }
}

/// Cache key: the URL without per-call noise (omni-search's random sessionId).
pub fn cache_key(url: &str) -> String {
    let Ok(mut u) = url::Url::parse(url) else { return url.to_owned() };
    let pairs: Vec<(String, String)> = u
        .query_pairs()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("sessionId"))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if pairs.is_empty() {
        u.set_query(None);
    } else {
        u.query_pairs_mut().clear().extend_pairs(pairs);
    }
    u.to_string()
}

/// Which way a public reply came.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Via {
    Direct,
    Proxy,
    RoveApi,
    Cache,
}

impl Via {
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Via::Direct => "direct",
            Via::Proxy => "proxy",
            Via::RoveApi => "rove-api",
            Via::Cache => "cache",
        }
    }
}

/// Roblox's answer to a public call: status and raw body.
#[derive(Clone, Debug)]
pub struct PublicReply {
    pub status: u16,
    pub body: Arc<Vec<u8>>,
    #[allow(dead_code)]
    pub via: Via,
    /// Roblox sent an x-csrf-token (a 403 asking for one).
    pub csrf: bool,
}

async fn read_reply(response: reqwest::Response, via: Via) -> Option<PublicReply> {
    let status = response.status().as_u16();
    let csrf = response.headers().contains_key("x-csrf-token");
    if response.content_length().is_some_and(|n| n as usize > MAX_BODY) {
        return Some(PublicReply { status: 502, body: Arc::new(br#"{"errors":[{"message":"reply too large"}]}"#.to_vec()), via, csrf: false });
    }
    let bytes = response.bytes().await.ok()?;
    Some(PublicReply { status, body: Arc::new(bytes.to_vec()), via, csrf })
}

/// A Roblox reply as the app's result.
fn interpret(status: u16, bytes: &[u8]) -> Result<Value, String> {
    if bytes.len() > MAX_BODY {
        return Err("Roblox's reply was too large".into());
    }
    if status == 401 {
        return Err("signed-out".into());
    }
    if status == 429 {
        return Err("Roblox is rate limiting; try again in a moment".into());
    }
    if !(200..300).contains(&status) {
        return Err(roblox_error(bytes).unwrap_or_else(|| format!("Roblox returned HTTP {status}")));
    }
    serde_json::from_slice(bytes).map_err(|_| "Roblox sent an unreadable reply".into())
}

enum PublicVia {
    Direct,
    Proxy(ProxyPool),
    RoveApi(RoveApi),
}

// ----- shared cache -----

type Pending = tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::OnceCell<Result<PublicReply, String>>>>>;

/// Public GET replies shared by every caller, plus coalescing: identical
/// requests in flight wait for the first instead of asking Roblox again.
#[derive(Default)]
pub struct PublicCache {
    map: Mutex<(HashMap<String, (Instant, Duration, PublicReply)>, usize)>,
    pending: Pending,
}

const CACHE_MAX_ENTRIES: usize = 20_000;
const CACHE_MAX_BYTES: usize = 256 * 1024 * 1024;

impl PublicCache {
    pub fn peek(&self, key: &str) -> Option<PublicReply> {
        let map = self.map.lock().unwrap();
        let (at, ttl, reply) = map.0.get(key)?;
        (at.elapsed() < *ttl).then(|| PublicReply { via: Via::Cache, ..reply.clone() })
    }

    fn insert(&self, key: String, ttl: Duration, reply: PublicReply) {
        let mut guard = self.map.lock().unwrap();
        let (map, bytes) = &mut *guard;
        if map.len() >= CACHE_MAX_ENTRIES || *bytes + reply.body.len() > CACHE_MAX_BYTES {
            map.retain(|_, (at, ttl, _)| at.elapsed() < *ttl);
            *bytes = map.values().map(|(_, _, r)| r.body.len()).sum();
            if map.len() >= CACHE_MAX_ENTRIES || *bytes + reply.body.len() > CACHE_MAX_BYTES {
                map.clear();
                *bytes = 0;
            }
        }
        *bytes += reply.body.len();
        if let Some((_, _, old)) = map.insert(key, (Instant::now(), ttl, reply)) {
            *bytes -= old.body.len();
        }
    }

    pub async fn get_or_fetch<F, Fut>(&self, key: String, ttl: Duration, fetch: F) -> Result<PublicReply, String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<PublicReply, String>>,
    {
        if let Some(hit) = self.peek(&key) {
            return Ok(hit);
        }
        let cell = self.pending.lock().await.entry(key.clone()).or_default().clone();
        let mut fetched = false;
        let result = cell
            .get_or_init(|| {
                fetched = true;
                fetch()
            })
            .await
            .clone();
        if !fetched {
            // Someone else's request answered this one.
            return result.map(|r| PublicReply { via: Via::Cache, ..r });
        }
        self.pending.lock().await.remove(&key);
        if let Ok(reply) = &result {
            // Only successes; errors and rate limits are asked again.
            if reply.status == 200 && reply.body.len() <= PUBLIC_MAX_BODY {
                self.insert(key, ttl, reply.clone());
            }
        }
        result
    }
}

// ----- retry policy -----

/// One try at a public call.
pub enum Attempt {
    Reply(PublicReply),
    /// The proxy or the connection failed; Roblox never answered.
    Failed,
}

fn backoff(try_index: usize) -> Duration {
    Duration::from_millis(150u64 << try_index.min(4))
}

/// Runs `attempt(0)`, then on a 429 or a failure tries again (the caller
/// uses a fresh connection, so a new IP, for every try after the first) with
/// a small backoff, up to `tries` times. Returns the first non-429 reply,
/// else the last 429, else None (every try failed).
pub async fn retry_fresh<F, Fut>(tries: usize, mut attempt: F) -> Option<PublicReply>
where
    F: FnMut(usize) -> Fut,
    Fut: std::future::Future<Output = Attempt>,
{
    let mut limited = None;
    for i in 0..tries {
        if i > 0 {
            tokio::time::sleep(backoff(i - 1)).await;
        }
        match attempt(i).await {
            Attempt::Reply(r) if r.status == 429 => limited = Some(r),
            Attempt::Reply(r) => return Some(r),
            Attempt::Failed => {}
        }
    }
    limited
}

// ----- the residential proxy -----

/// Replaces the proxy URL, its credentials and its password in `text`.
pub fn redact(text: &str, secret: &str) -> String {
    let mut out = text.to_owned();
    let mut needles = vec![secret.to_owned()];
    if let Ok(u) = url::Url::parse(secret) {
        if let Some(pass) = u.password() {
            needles.push(format!("{}:{}", u.username(), pass));
            needles.push(pass.to_owned());
        }
        if !u.username().is_empty() {
            needles.push(u.username().to_owned());
        }
    }
    for n in needles.into_iter().filter(|n| n.len() >= 3) {
        out = out.replace(&n, "[proxy]");
    }
    out
}

/// A rotating residential HTTP proxy: every new connection exits from a
/// different IP. Clients are kept in slots and replaced (new connection, new
/// IP) whenever one is rate limited or fails. Never Debug, never printed.
pub struct ProxyPool {
    url: String,
    slots: Vec<Mutex<reqwest::Client>>,
    next: AtomicUsize,
    down_until: Mutex<Option<Instant>>,
    gate: tokio::sync::Semaphore,
}

impl ProxyPool {
    /// From ROVE_ROBLOX_PROXY, or the file named by ROVE_ROBLOX_PROXY_FILE.
    pub fn from_env() -> Option<Result<Self, String>> {
        let raw = match std::env::var("ROVE_ROBLOX_PROXY") {
            Ok(v) if !v.trim().is_empty() => v,
            _ => {
                let path = std::env::var_os("ROVE_ROBLOX_PROXY_FILE").filter(|p| !p.is_empty())?;
                match std::fs::read_to_string(&path) {
                    Ok(v) => v,
                    Err(_) => return Some(Err("ROVE_ROBLOX_PROXY_FILE can't be read".into())),
                }
            }
        };
        Some(Self::new(raw.trim()))
    }

    /// Errors never include the URL.
    pub fn new(url: &str) -> Result<Self, String> {
        let parsed = url::Url::parse(url).map_err(|_| "the Roblox proxy setting is not a URL".to_owned())?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err("the Roblox proxy must be an http:// proxy URL".into());
        }
        let first = Self::client(url)?;
        let slots = (0..PROXY_SLOTS)
            .map(|i| Ok(Mutex::new(if i == 0 { first.clone() } else { Self::client(url)? })))
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Self {
            url: url.to_owned(),
            slots,
            next: AtomicUsize::new(0),
            down_until: Mutex::new(None),
            gate: tokio::sync::Semaphore::new(PROXY_CONCURRENCY),
        })
    }

    fn client(url: &str) -> Result<reqwest::Client, String> {
        let proxy = reqwest::Proxy::all(url).map_err(|_| "the Roblox proxy setting is invalid".to_owned())?;
        reqwest::Client::builder()
            .proxy(proxy)
            .user_agent("Rove/0.1")
            .timeout(Duration::from_secs(12))
            .connect_timeout(Duration::from_secs(6))
            // An allowlisted URL can't redirect anywhere else.
            .redirect(reqwest::redirect::Policy::none())
            .pool_idle_timeout(Duration::from_secs(20))
            .pool_max_idle_per_host(4)
            .build()
            .map_err(|e| redact(&format!("the Roblox proxy client failed: {e}"), url))
    }

    fn is_down(&self) -> bool {
        self.down_until.lock().unwrap().is_some_and(|t| Instant::now() < t)
    }

    /// The next slot's client; with `fresh`, that slot gets a new client
    /// first (a new connection, so a new exit IP).
    fn pick(&self, fresh: bool) -> reqwest::Client {
        let i = self.next.fetch_add(1, Ordering::Relaxed) % self.slots.len();
        let mut slot = self.slots[i].lock().unwrap();
        if fresh {
            if let Ok(c) = Self::client(&self.url) {
                *slot = c;
            }
        }
        slot.clone()
    }

    /// A public call through the proxy, retrying on fresh IPs. None when the
    /// proxy itself kept failing (the caller then goes direct).
    async fn fetch(&self, method: &reqwest::Method, url: &str, body: Option<&Value>) -> Option<PublicReply> {
        let _permit = self.gate.acquire().await.ok()?;
        let deadline = Instant::now() + Duration::from_secs(20);
        let result = retry_fresh(PROXY_TRIES, |i| async move {
            if Instant::now() > deadline {
                return Attempt::Failed;
            }
            let mut request = self.pick(i > 0).request(method.clone(), url).header("Accept", "application/json");
            if let Some(body) = body {
                request = request.json(body);
            }
            match request.send().await {
                Ok(response) => read_reply(response, Via::Proxy).await.map(Attempt::Reply).unwrap_or(Attempt::Failed),
                Err(_) => Attempt::Failed,
            }
        })
        .await;
        if result.is_none() {
            *self.down_until.lock().unwrap() = Some(Instant::now() + Duration::from_secs(30));
            eprintln!("roblox: the proxy kept failing; public calls go direct for 30 s");
        }
        result
    }
}

// ----- the Rove API (desktop app) -----

/// rove-web's /api/roblox/public, which forwards public lookups through the
/// proxy and caches them. Used only for allowlisted cookie-less GETs.
pub struct RoveApi {
    base: String,
    http: reqwest::Client,
    down_until: Mutex<Option<Instant>>,
}

impl RoveApi {
    pub fn from_env() -> Option<Self> {
        let base = std::env::var("ROVE_API_BASE").unwrap_or_else(|_| DEFAULT_ROVE_API.into());
        Self::new(&base)
    }

    pub fn new(base: &str) -> Option<Self> {
        let base = base.trim().trim_end_matches('/');
        let u = url::Url::parse(base).ok()?;
        let local = matches!(u.host_str(), Some("127.0.0.1" | "localhost"));
        if !(u.scheme() == "https" || (u.scheme() == "http" && local)) {
            return None;
        }
        let http = reqwest::Client::builder()
            .user_agent("Rove-Desktop/0.1")
            .timeout(Duration::from_secs(25))
            .connect_timeout(Duration::from_secs(4))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .ok()?;
        Some(Self { base: base.to_owned(), http, down_until: Mutex::new(None) })
    }

    fn is_down(&self) -> bool {
        self.down_until.lock().unwrap().is_some_and(|t| Instant::now() < t)
    }

    fn rest(&self, secs: u64) {
        *self.down_until.lock().unwrap() = Some(Instant::now() + Duration::from_secs(secs));
    }

    /// Roblox's reply via rove-web, or None (unreachable, or rove-web refused:
    /// the caller then asks Roblox directly).
    async fn fetch(&self, url: &str) -> Option<PublicReply> {
        let endpoint = url::Url::parse_with_params(&format!("{}/api/roblox/public", self.base), &[("url", url)]).ok()?;
        let response = match self.http.get(endpoint).header("Accept", "application/json").send().await {
            Ok(r) => r,
            Err(_) => {
                self.rest(60);
                return None;
            }
        };
        let Some(status) = response
            .headers()
            .get("x-rove-roblox-status")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u16>().ok())
        else {
            // rove-web's own answer (rate limit, not allowed, Roblox unreachable).
            if response.status().as_u16() == 429 {
                let wait = response
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(30)
                    .clamp(1, 300);
                self.rest(wait);
            }
            return None;
        };
        let mut reply = read_reply(response, Via::RoveApi).await?;
        reply.status = status;
        Some(reply)
    }
}

impl Rbx {
    /// Every call straight to Roblox, nothing cached.
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self { http: direct_client(), public: PublicVia::Direct, cache: None }
    }

    /// rove-web: public calls through the residential proxy when
    /// ROVE_ROBLOX_PROXY / ROVE_ROBLOX_PROXY_FILE is set, with a shared cache.
    #[allow(dead_code)]
    pub fn for_server() -> Self {
        let public = match ProxyPool::from_env() {
            None => {
                println!("roblox: public calls go direct (no ROVE_ROBLOX_PROXY)");
                PublicVia::Direct
            }
            Some(Err(e)) => {
                eprintln!("roblox: {e}; public calls go direct");
                PublicVia::Direct
            }
            Some(Ok(pool)) => {
                println!("roblox: public calls go through the residential proxy ({} slots)", pool.slots.len());
                PublicVia::Proxy(pool)
            }
        };
        Self { http: direct_client(), public, cache: Some(PublicCache::default()) }
    }

    /// Desktop app: public calls through the Rove API (rove-web) when it
    /// answers, straight to Roblox when it doesn't. ROVE_API_BASE overrides
    /// the server; ROVE_API_BASE=off sends everything direct.
    #[allow(dead_code)]
    pub fn for_desktop() -> Self {
        let public = RoveApi::from_env().map(PublicVia::RoveApi).unwrap_or(PublicVia::Direct);
        Self { http: direct_client(), public, cache: None }
    }

    /// Which way public calls go: "proxy", "rove-api" or "direct".
    #[allow(dead_code)]
    pub fn public_route_name(&self) -> &'static str {
        match self.public {
            PublicVia::Direct => "direct",
            PublicVia::Proxy(_) => "proxy",
            PublicVia::RoveApi(_) => "rove-api",
        }
    }

    /// A fresh cached answer for a public GET, if there is one.
    #[allow(dead_code)]
    pub fn public_cached(&self, url: &str) -> Option<PublicReply> {
        public_get_ttl(url)?;
        self.cache.as_ref()?.peek(&cache_key(url))
    }

    /// A public (allowlisted, cookie-less) GET, cached when this Rbx caches.
    pub async fn public_get(&self, url: &str) -> Result<PublicReply, String> {
        let Some(ttl) = public_get_ttl(url) else {
            return Err("Only public Roblox endpoints are allowed".into());
        };
        match &self.cache {
            Some(cache) => cache.get_or_fetch(cache_key(url), ttl, || self.public_fetch(reqwest::Method::GET, url, None)).await,
            None => self.public_fetch(reqwest::Method::GET, url, None).await,
        }
    }

    /// One public request. Deliberately has no cookie or token parameter:
    /// nothing that reaches the proxy or the Rove API can carry one.
    async fn public_fetch(&self, method: reqwest::Method, url: &str, body: Option<&Value>) -> Result<PublicReply, String> {
        debug_assert!(may_use_public_route(&method, url, false, false));
        match &self.public {
            PublicVia::Proxy(pool) if !pool.is_down() => {
                if let Some(reply) = pool.fetch(&method, url, body).await {
                    return Ok(reply);
                }
            }
            PublicVia::RoveApi(api) if method == reqwest::Method::GET && !api.is_down() => {
                if let Some(reply) = api.fetch(url).await {
                    return Ok(reply);
                }
            }
            _ => {}
        }
        // No proxy, or it failed: straight to Roblox, as before.
        let mut request = self.http.request(method, url).header("Accept", "application/json");
        if let Some(body) = body {
            request = request.json(body);
        }
        let retry = request.try_clone();
        let response = match request.send().await {
            Err(e) if e.is_connect() && retry.is_some() => {
                tokio::time::sleep(Duration::from_millis(400)).await;
                retry.unwrap().send().await
            }
            other => other,
        }
        .map_err(|e| unreachable_reason(url, &e))?;
        read_reply(response, Via::Direct).await.ok_or_else(|| "Roblox's reply was interrupted".into())
    }

    async fn call(
        &self,
        method: reqwest::Method,
        url: &str,
        cookie: Option<&str>,
        body: Option<&Value>,
    ) -> Result<Value, String> {
        let host_ok = url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h == "roblox.com" || h.ends_with(".roblox.com")))
            .unwrap_or(false);
        if !host_ok {
            return Err("Refusing a request outside roblox.com".into());
        }
        // Public, cookie-less calls may take the proxy / Rove API. Anything
        // with a cookie never enters this branch.
        if cookie.is_none() && may_use_public_route(&method, url, false, false) {
            let reply = if method == reqwest::Method::GET {
                self.public_get(url).await?
            } else {
                self.public_fetch(method.clone(), url, body).await?
            };
            // Roblox asking for a CSRF token: that exchange stays direct (below).
            if !(reply.status == 403 && reply.csrf) {
                return interpret(reply.status, &reply.body);
            }
        }
        let mut csrf: Option<String> = None;
        for _ in 0..2 {
            let mut request = self
                .http
                .request(method.clone(), url)
                .header("Accept", "application/json");
            if let Some(cookie) = cookie {
                request = request.header("Cookie", format!(".ROBLOSECURITY={cookie}"));
            }
            if let Some(token) = &csrf {
                request = request.header("x-csrf-token", token);
            }
            if let Some(body) = body {
                request = request.json(body);
            }
            // A failed connection never reached Roblox, so one retry is safe
            // for any method; it covers brief network or DNS hiccups.
            let retry = request.try_clone();
            let response = match request.send().await {
                Err(e) if e.is_connect() && retry.is_some() => {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    retry.unwrap().send().await
                }
                other => other,
            }
            .map_err(|e| unreachable_reason(url, &e))?;
            let status = response.status();
            if status.as_u16() == 403 && csrf.is_none() {
                if let Some(token) = response
                    .headers()
                    .get("x-csrf-token")
                    .and_then(|v| v.to_str().ok())
                {
                    csrf = Some(token.to_owned());
                    continue;
                }
            }
            let bytes = response.bytes().await.map_err(|_| "Roblox's reply was interrupted")?;
            return interpret(status.as_u16(), &bytes);
        }
        Err("Roblox refused the request".into())
    }

    async fn get(&self, url: &str, cookie: Option<&str>) -> Result<Value, String> {
        self.call(reqwest::Method::GET, url, cookie, None).await
    }

    async fn post(&self, url: &str, cookie: Option<&str>, body: &Value) -> Result<Value, String> {
        self.call(reqwest::Method::POST, url, cookie, Some(body)).await
    }

    async fn patch(&self, url: &str, cookie: Option<&str>, body: &Value) -> Result<Value, String> {
        self.call(reqwest::Method::PATCH, url, cookie, Some(body)).await
    }

    /// Returns (user id, username, display name), or "signed-out".
    pub async fn authenticated(&self, cookie: &str) -> Result<(u64, String, String), String> {
        let v = self
            .get("https://users.roblox.com/v1/users/authenticated", Some(cookie))
            .await?;
        let id = v["id"].as_u64().filter(|id| *id > 0).ok_or("Roblox did not return an account")?;
        Ok((
            id,
            v["name"].as_str().unwrap_or_default().to_owned(),
            v["displayName"].as_str().unwrap_or_default().to_owned(),
        ))
    }

    pub async fn robux(&self, cookie: &str, user_id: u64) -> Option<i64> {
        self.get(
            &format!("https://economy.roblox.com/v1/users/{user_id}/currency"),
            Some(cookie),
        )
        .await
        .ok()?["robux"]
            .as_i64()
    }

    /// Presence for any number of users, in batches Roblox accepts (it
    /// refuses more than a few hundred ids per call; 100 is well inside).
    pub async fn presence(&self, cookie: &str, user_ids: &[u64]) -> Vec<Presence> {
        let mut out = Vec::new();
        for chunk in user_ids.chunks(PRESENCE_BATCH) {
            let Ok(v) = self
                .post(
                    "https://presence.roblox.com/v1/presence/users",
                    Some(cookie),
                    &json!({ "userIds": chunk }),
                )
                .await
            else {
                continue;
            };
            out.extend(v["userPresences"].as_array().into_iter().flatten().filter_map(parse_presence));
        }
        out
    }

    pub async fn headshots(&self, user_ids: &[u64]) -> HashMap<u64, String> {
        let mut out = HashMap::new();
        for chunk in user_ids.chunks(90) {
            let ids: Vec<String> = chunk.iter().map(u64::to_string).collect();
            let url = format!(
                "https://thumbnails.roblox.com/v1/users/avatar-headshot?userIds={}&size=150x150&format=Png&isCircular=false",
                ids.join(",")
            );
            if let Ok(v) = self.get(&url, None).await {
                for row in v["data"].as_array().into_iter().flatten() {
                    if let (Some(id), Some(img)) = (row["targetId"].as_u64(), row["imageUrl"].as_str()) {
                        out.insert(id, img.to_owned());
                    }
                }
            }
        }
        out
    }

    async fn game_icons(&self, universe_ids: &[u64]) -> HashMap<u64, String> {
        let mut out = HashMap::new();
        for chunk in universe_ids.chunks(90) {
            let ids: Vec<String> = chunk.iter().map(u64::to_string).collect();
            let url = format!(
                "https://thumbnails.roblox.com/v1/games/icons?universeIds={}&size=256x256&format=Png&isCircular=false",
                ids.join(",")
            );
            if let Ok(v) = self.get(&url, None).await {
                for row in v["data"].as_array().into_iter().flatten() {
                    if let (Some(id), Some(img)) = (row["targetId"].as_u64(), row["imageUrl"].as_str()) {
                        out.insert(id, img.to_owned());
                    }
                }
            }
        }
        out
    }

    /// Public game search (never sends a cookie).
    pub async fn search(&self, query: &str) -> Result<Vec<GameCard>, String> {
        let query = query.trim();
        if query.is_empty() || query.len() > 200 {
            return Err("Search needs 1–200 characters".into());
        }
        let session = uuid::Uuid::new_v4().to_string();
        let url = url::Url::parse_with_params(
            "https://apis.roblox.com/search-api/omni-search",
            &[("searchQuery", query), ("sessionId", session.as_str()), ("pageType", "all")],
        )
        .map_err(|e| e.to_string())?;
        let v = self.get(url.as_str(), None).await?;
        let mut seen = std::collections::HashSet::new();
        let mut results = Vec::new();
        for group in v["searchResults"].as_array().into_iter().flatten() {
            if group["contentGroupType"] != "Game" {
                continue;
            }
            for row in group["contents"].as_array().into_iter().flatten() {
                let Some(id) = row["rootPlaceId"].as_u64().filter(|id| *id > 0 && *id <= MAX_SAFE_ID) else {
                    continue;
                };
                if row["isSponsored"] == true || !seen.insert(id) {
                    continue;
                }
                let Some(name) = row["name"].as_str() else { continue };
                results.push(GameCard {
                    place_id: id,
                    universe_id: row["universeId"].as_u64().filter(|id| *id > 0),
                    name: name.trim().to_owned(),
                    creator: row["creatorName"].as_str().unwrap_or_default().to_owned(),
                    verified: row["creatorHasVerifiedBadge"] == true,
                    players: row["playerCount"].as_u64(),
                    approval: row["totalUpVotes"].as_u64().zip(row["totalDownVotes"].as_u64()).and_then(
                        |(up, down)| {
                            let total = up as f64 + down as f64;
                            (total > 0.0).then_some(up as f64 / total * 100.0)
                        },
                    ),
                    icon: None,
                });
                if results.len() == 36 {
                    break;
                }
            }
        }
        let universes: Vec<u64> = results.iter().filter_map(|g| g.universe_id).collect();
        let icons = self.game_icons(&universes).await;
        for game in &mut results {
            game.icon = game.universe_id.and_then(|u| icons.get(&u).cloned());
        }
        Ok(results)
    }

    pub async fn universe_of(&self, place_id: u64) -> Result<u64, String> {
        let v = self
            .get(&format!("https://apis.roblox.com/universes/v1/places/{place_id}/universe"), None)
            .await?;
        v["universeId"].as_u64().filter(|id| *id > 0).ok_or_else(|| "That place does not exist".into())
    }

    pub async fn game_details(&self, place_id: u64) -> Result<GameDetails, String> {
        if place_id == 0 || place_id > MAX_SAFE_ID {
            return Err("Place ID is invalid".into());
        }
        let universe = self.universe_of(place_id).await?;
        let games_url = format!("https://games.roblox.com/v1/games?universeIds={universe}");
        let votes_url = format!("https://games.roblox.com/v1/games/votes?universeIds={universe}");
        let thumbs_url = format!("https://thumbnails.roblox.com/v1/games/multiget/thumbnails?universeIds={universe}&countPerUniverse=1&defaults=true&size=768x432&format=Png&isCircular=false");
        let universes = [universe];
        let (games, votes, icons, thumbs) = tokio::join!(
            self.get(&games_url, None),
            self.get(&votes_url, None),
            self.game_icons(&universes),
            self.get(&thumbs_url, None),
        );
        let games = games?;
        let game = games["data"].get(0).ok_or("Roblox has no details for that place")?;
        let approval = votes.ok().and_then(|v| {
            let row = v["data"].get(0)?.clone();
            let up = row["upVotes"].as_f64()?;
            let down = row["downVotes"].as_f64()?;
            (up + down > 0.0).then_some(up / (up + down) * 100.0)
        });
        let thumbnail = thumbs.ok().and_then(|v| {
            v["data"].get(0)?["thumbnails"].get(0)?["imageUrl"].as_str().map(str::to_owned)
        });
        Ok(GameDetails {
            place_id,
            universe_id: universe,
            name: game["name"].as_str().unwrap_or("Untitled").trim().to_owned(),
            description: game["description"].as_str().unwrap_or_default().to_owned(),
            creator: game["creator"]["name"].as_str().unwrap_or_default().to_owned(),
            verified: game["creator"]["hasVerifiedBadge"] == true,
            playing: game["playing"].as_u64().unwrap_or(0),
            visits: game["visits"].as_u64().unwrap_or(0),
            max_players: game["maxPlayers"].as_u64().unwrap_or(0),
            favorites: game["favoritedCount"].as_u64().unwrap_or(0),
            approval,
            genre: game["genre"].as_str().unwrap_or_default().to_owned(),
            updated: game["updated"].as_str().unwrap_or_default().to_owned(),
            icon: icons.get(&universe).cloned(),
            thumbnail,
        })
    }

    pub async fn servers(&self, place_id: u64, cursor: Option<&str>) -> Result<(Vec<Server>, Option<String>), String> {
        self.servers_sorted(place_id, cursor, false).await
    }

    /// Public servers in Roblox's own order: `emptiest_first` asks Roblox for the
    /// emptiest servers (sortOrder=Asc, full ones left out) instead of the busiest.
    pub async fn servers_sorted(&self, place_id: u64, cursor: Option<&str>, emptiest_first: bool) -> Result<(Vec<Server>, Option<String>), String> {
        let (order, exclude_full) = if emptiest_first { ("Asc", true) } else { ("Desc", false) };
        let mut url = format!(
            "https://games.roblox.com/v1/games/{place_id}/servers/Public?sortOrder={order}&excludeFullGames={exclude_full}&limit=100"
        );
        if let Some(cursor) = cursor.filter(|c| !c.is_empty() && c.len() < 2048) {
            url.push_str("&cursor=");
            url.push_str(&url::form_urlencoded::byte_serialize(cursor.as_bytes()).collect::<String>());
        }
        let v = self.get(&url, None).await?;
        let servers = v["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| {
                Some(Server {
                    id: s["id"].as_str()?.to_owned(),
                    playing: s["playing"].as_u64().unwrap_or(0),
                    max_players: s["maxPlayers"].as_u64().unwrap_or(0),
                    fps: s["fps"].as_f64(),
                    ping: s["ping"].as_f64(),
                })
            })
            .collect();
        Ok((servers, v["nextPageCursor"].as_str().map(str::to_owned)))
    }

    pub async fn user_by_name(&self, name: &str) -> Result<(u64, String, String), String> {
        let v = self
            .post(
                "https://users.roblox.com/v1/usernames/users",
                None,
                &json!({"usernames": [name.trim_start_matches('@')], "excludeBannedUsers": true}),
            )
            .await?;
        let row = v["data"].get(0).ok_or("No Roblox user has that name")?;
        Ok((
            row["id"].as_u64().ok_or("No Roblox user has that name")?,
            row["name"].as_str().unwrap_or_default().to_owned(),
            row["displayName"].as_str().unwrap_or_default().to_owned(),
        ))
    }
}

/// Roblox's own message for a refused request, e.g. "You can not have more
/// free private servers on this experience." Bounded and single-line.
fn roblox_error(body: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let e = v["errors"].get(0)?;
    let text = e["userFacingMessage"]
        .as_str()
        .filter(|t| !t.trim().is_empty() && *t != "Something went wrong")
        .or_else(|| e["message"].as_str())?
        .trim();
    (!text.is_empty()).then(|| text.chars().filter(|c| !c.is_control()).take(200).collect())
}

fn parse_presence(p: &Value) -> Option<Presence> {
    Some(Presence {
        user_id: p["userId"].as_u64()?,
        kind: p["userPresenceType"].as_u64().unwrap_or(0),
        location: p["lastLocation"].as_str().unwrap_or_default().to_owned(),
        place_id: p["placeId"].as_u64().filter(|id| *id > 0 && *id <= MAX_SAFE_ID),
        job_id: p["gameId"].as_str().filter(|j| !j.is_empty()).map(str::to_owned),
        universe_id: p["universeId"].as_u64().filter(|id| *id > 0),
    })
}

// ---------- friends ----------

#[derive(Serialize, Clone)]
pub struct Friend {
    pub user_id: u64,
    pub name: String,
    pub display_name: String,
    pub avatar: Option<String>,
    pub presence: Option<Presence>,
    /// The game they're in, when Roblox shows it.
    pub game: Option<String>,
    /// "joinable" (game and server visible), "game" (game visible, server
    /// hidden), "hidden" (in a game, nothing visible), "online", "studio",
    /// "offline".
    pub status: &'static str,
}

#[derive(Serialize, Clone)]
pub struct FriendsPage {
    pub total: usize,
    pub in_game: usize,
    pub online: usize,
    pub offset: usize,
    pub next: Option<usize>,
    pub friends: Vec<Friend>,
}

/// What Roblox lets this account see about a friend's whereabouts.
pub fn friend_status(p: Option<&Presence>) -> &'static str {
    match p {
        None => "offline",
        Some(p) => match p.kind {
            2 if p.place_id.is_some() && p.job_id.is_some() => "joinable",
            2 if p.place_id.is_some() => "game",
            2 => "hidden",
            1 => "online",
            3 => "studio",
            _ => "offline",
        },
    }
}

fn status_rank(status: &str) -> u8 {
    match status {
        "joinable" => 0,
        "game" => 1,
        "hidden" => 2,
        "online" => 3,
        "studio" => 4,
        _ => 5,
    }
}

/// In-game friends first (joinable ones first of all), then online, Studio,
/// offline. Ties keep Roblox's order (most recent friends first).
pub fn order_by_presence(ids: &[u64], presence: &HashMap<u64, Presence>) -> Vec<u64> {
    let mut ranked: Vec<(u8, usize, u64)> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| (status_rank(friend_status(presence.get(id))), i, *id))
        .collect();
    ranked.sort();
    ranked.into_iter().map(|(_, _, id)| id).collect()
}

// ---------- private servers ----------

#[derive(Serialize, Clone, Debug)]
pub struct OwnedPrivateServer {
    pub id: u64,
    pub name: String,
    pub playing: u64,
    pub max_players: u64,
}

#[derive(Serialize, Clone, Debug)]
pub struct PrivateServerInfo {
    pub universe_id: u64,
    pub root_place_id: u64,
    /// False when the game doesn't allow private servers.
    pub available: bool,
    /// Robux per month; 0 is free.
    pub price: u64,
    /// How many this account may own (free ones are usually limited to 1).
    pub limit: u64,
    /// The account's own, active private servers in this game.
    pub owned: Vec<OwnedPrivateServer>,
    pub robux: Option<i64>,
}

#[derive(Serialize, Clone, Debug)]
pub struct PrivateServerLink {
    pub id: u64,
    pub name: String,
    pub place_id: u64,
    pub link: String,
}

/// The exact share-link shape the join path accepts.
pub fn valid_share_link(link: &str) -> bool {
    let Some(rest) = link.strip_prefix("https://www.roblox.com/share?code=") else { return false };
    let Some(code) = rest.strip_suffix("&type=Server") else { return false };
    code.len() == 32 && code.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Decide whether a create may go ahead, given what Roblox says now and the
/// price the user saw (and, for a paid server, confirmed).
pub fn check_create(info: &PrivateServerInfo, expected_price: u64) -> Result<(), String> {
    if !info.available {
        return Err("This game doesn't allow private servers".into());
    }
    if info.price != expected_price {
        return Err(format!(
            "The price changed to {} Robux; check it and confirm again",
            info.price
        ));
    }
    if info.owned.len() as u64 >= info.limit {
        return Err("This account already has as many private servers here as Roblox allows; use the existing one".into());
    }
    Ok(())
}

impl Rbx {
    /// Friend ids, most recent first. The legacy list returns every id in
    /// one call (names blank); fall back to the paged one if it goes away.
    async fn friend_ids(&self, cookie: &str, user_id: u64) -> Result<Vec<u64>, String> {
        let collect = |v: &Value, key: &str| -> Vec<u64> {
            v[key].as_array().into_iter().flatten().filter_map(|r| r["id"].as_u64()).collect()
        };
        if let Ok(v) = self
            .get(&format!("https://friends.roblox.com/v1/users/{user_id}/friends"), Some(cookie))
            .await
        {
            if v["data"].is_array() {
                let mut ids = collect(&v, "data");
                ids.truncate(FRIENDS_MAX);
                return Ok(ids);
            }
        }
        let mut ids = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..FRIENDS_MAX / 50 {
            let mut url = format!("https://friends.roblox.com/v1/users/{user_id}/friends/find?limit=50");
            if let Some(c) = &cursor {
                url.push_str("&cursor=");
                url.push_str(&url::form_urlencoded::byte_serialize(c.as_bytes()).collect::<String>());
            }
            let v = self.get(&url, Some(cookie)).await?;
            ids.extend(collect(&v, "PageItems"));
            match v["NextCursor"].as_str() {
                Some(next) if !next.is_empty() && next.len() < 1024 && ids.len() < FRIENDS_MAX => cursor = Some(next.to_owned()),
                _ => break,
            }
        }
        Ok(ids)
    }

    /// Names for up to any number of users (public, 100 per call).
    async fn user_names(&self, ids: &[u64]) -> HashMap<u64, (String, String)> {
        let mut out = HashMap::new();
        for chunk in ids.chunks(PRESENCE_BATCH) {
            if let Ok(v) = self
                .post(
                    "https://users.roblox.com/v1/users",
                    None,
                    &json!({"userIds": chunk, "excludeBannedUsers": false}),
                )
                .await
            {
                for row in v["data"].as_array().into_iter().flatten() {
                    if let Some(id) = row["id"].as_u64() {
                        out.insert(
                            id,
                            (
                                row["name"].as_str().unwrap_or_default().to_owned(),
                                row["displayName"].as_str().unwrap_or_default().to_owned(),
                            ),
                        );
                    }
                }
            }
        }
        out
    }

    async fn game_names(&self, universe_ids: &[u64]) -> HashMap<u64, String> {
        let mut out = HashMap::new();
        for chunk in universe_ids.chunks(50) {
            let ids: Vec<String> = chunk.iter().map(u64::to_string).collect();
            if let Ok(v) = self
                .get(&format!("https://games.roblox.com/v1/games?universeIds={}", ids.join(",")), None)
                .await
            {
                for row in v["data"].as_array().into_iter().flatten() {
                    if let (Some(id), Some(name)) = (row["id"].as_u64(), row["name"].as_str()) {
                        out.insert(id, name.trim().to_owned());
                    }
                }
            }
        }
        out
    }

    /// One page of an account's friends, in-game first, read with that
    /// account's own cookie (Roblox only shows a friend's game and server
    /// to their friends, and only if their privacy settings allow it).
    pub async fn friends_page(&self, cookie: &str, user_id: u64, offset: usize) -> Result<FriendsPage, String> {
        let ids = self.friend_ids(cookie, user_id).await?;
        let presence: HashMap<u64, Presence> =
            self.presence(cookie, &ids).await.into_iter().map(|p| (p.user_id, p)).collect();
        let ordered = order_by_presence(&ids, &presence);
        let count = |pred: fn(&str) -> bool| ids.iter().filter(|id| pred(friend_status(presence.get(id)))).count();
        let in_game = count(|s| matches!(s, "joinable" | "game" | "hidden"));
        let online = count(|s| s == "online");
        let offset = offset.min(ordered.len());
        let page: Vec<u64> = ordered.iter().skip(offset).take(FRIENDS_PAGE).copied().collect();
        let universes: Vec<u64> = page
            .iter()
            .filter_map(|id| presence.get(id))
            .filter(|p| p.kind == 2 && p.location.trim().is_empty())
            .filter_map(|p| p.universe_id)
            .collect();
        let (names, avatars, games) =
            tokio::join!(self.user_names(&page), self.headshots(&page), self.game_names(&universes));
        let friends = page
            .iter()
            .map(|id| {
                let p = presence.get(id).cloned();
                let (name, display) = names.get(id).cloned().unwrap_or_default();
                let game = p.as_ref().filter(|p| p.kind == 2).and_then(|p| {
                    let loc = p.location.trim();
                    if !loc.is_empty() && loc != "Website" {
                        Some(loc.to_owned())
                    } else {
                        p.universe_id.and_then(|u| games.get(&u).cloned())
                    }
                });
                Friend {
                    user_id: *id,
                    display_name: if display.is_empty() { name.clone() } else { display },
                    name,
                    avatar: avatars.get(id).cloned(),
                    status: friend_status(p.as_ref()),
                    presence: p,
                    game,
                }
            })
            .collect();
        let next = offset + FRIENDS_PAGE;
        Ok(FriendsPage {
            total: ids.len(),
            in_game,
            online,
            offset,
            next: (next < ordered.len()).then_some(next),
            friends,
        })
    }

    /// Whether the game sells private servers, for how much, and which ones
    /// this account already owns there.
    pub async fn private_server_info(&self, cookie: &str, user_id: u64, universe_id: u64) -> Result<PrivateServerInfo, String> {
        if universe_id == 0 || universe_id > MAX_SAFE_ID {
            return Err("That game is invalid".into());
        }
        let v = self
            .get(
                &format!("https://apis.roblox.com/private-servers-api/Universe-Private-Server-Settings?universeId={universe_id}"),
                Some(cookie),
            )
            .await?;
        let data = &v["privateServerData"];
        let root_place_id = v["rootPlaceId"].as_u64().filter(|id| *id > 0).ok_or("Roblox has no private server settings for that game")?;
        let available = data["isAvailable"] == true;
        let price = data["price"].as_u64().ok_or("Roblox didn't say what a private server costs here")?;
        let limit = data["privateServerLimit"].as_u64().unwrap_or(0);
        let (owned, robux) = tokio::join!(self.owned_private_servers(cookie, user_id, root_place_id), self.robux(cookie, user_id));
        Ok(PrivateServerInfo { universe_id, root_place_id, available, price, limit, owned: owned?, robux })
    }

    async fn owned_private_servers(&self, cookie: &str, user_id: u64, place_id: u64) -> Result<Vec<OwnedPrivateServer>, String> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..5 {
            let mut url = format!("https://games.roblox.com/v1/games/{place_id}/private-servers?limit=100&sortOrder=Asc");
            if let Some(c) = &cursor {
                url.push_str("&cursor=");
                url.push_str(&url::form_urlencoded::byte_serialize(c.as_bytes()).collect::<String>());
            }
            let v = self.get(&url, Some(cookie)).await?;
            for row in v["data"].as_array().into_iter().flatten() {
                if row["owner"]["id"].as_u64() != Some(user_id) {
                    continue;
                }
                let Some(id) = row["vipServerId"].as_u64().filter(|id| *id > 0) else { continue };
                out.push(OwnedPrivateServer {
                    id,
                    name: row["name"].as_str().unwrap_or_default().chars().take(60).collect(),
                    playing: row["playing"].as_u64().unwrap_or(0),
                    max_players: row["maxPlayers"].as_u64().unwrap_or(0),
                });
            }
            match v["nextPageCursor"].as_str() {
                Some(next) if !next.is_empty() && next.len() < 2048 => cursor = Some(next.to_owned()),
                _ => break,
            }
        }
        Ok(out)
    }

    /// A share link for a private server this account owns. Reuses the
    /// current link; only makes one when the server has none, so links
    /// already shared keep working.
    pub async fn private_server_link(&self, cookie: &str, server_id: u64) -> Result<PrivateServerLink, String> {
        if server_id == 0 || server_id > MAX_SAFE_ID {
            return Err("That private server is invalid".into());
        }
        let url = format!("https://games.roblox.com/v1/vip-servers/{server_id}");
        let mut v = self.get(&url, Some(cookie)).await.map_err(|e| {
            if e.starts_with("Roblox returned HTTP 403") { "Only the owner can share this private server".to_owned() } else { e }
        })?;
        if v["active"] != true {
            return Err("That private server isn't active (its subscription ended)".into());
        }
        if !v["link"].as_str().is_some_and(valid_share_link) {
            v = self.patch(&url, Some(cookie), &json!({"newJoinCode": true})).await?;
        }
        let link = v["link"].as_str().filter(|l| valid_share_link(l)).ok_or("Roblox didn't give a share link for that server")?;
        Ok(PrivateServerLink {
            id: server_id,
            name: v["name"].as_str().unwrap_or_default().chars().take(60).collect(),
            place_id: v["game"]["rootPlace"]["id"].as_u64().unwrap_or(0),
            link: link.to_owned(),
        })
    }

    /// Make a private server and return its share link. `expected_price`
    /// is the price the user saw; Roblox refuses the purchase if it differs,
    /// and this checks it first too.
    pub async fn private_server_create(
        &self,
        cookie: &str,
        user_id: u64,
        universe_id: u64,
        name: &str,
        expected_price: u64,
    ) -> Result<PrivateServerLink, String> {
        let info = self.private_server_info(cookie, user_id, universe_id).await?;
        check_create(&info, expected_price)?;
        let name: String = name.trim().chars().filter(|c| !c.is_control()).take(50).collect();
        let name = if name.is_empty() { "rove".to_owned() } else { name };
        let created = self
            .post(
                &format!("https://games.roblox.com/v1/games/vip-servers/{universe_id}"),
                Some(cookie),
                &json!({
                    "name": name,
                    "expectedPrice": expected_price,
                    "idempotencyKey": uuid::Uuid::new_v4().to_string(),
                }),
            )
            .await?;
        let id = created["vipServerId"].as_u64().filter(|id| *id > 0).ok_or("Roblox didn't confirm the new private server")?;
        self.private_server_link(cookie, id).await
    }
}

/// Creator checks for load tests (loadtest_owner.rs). Every call carries the
/// account's own cookie and goes straight to Roblox; the answers are raw
/// JSON, read by the pure checks there so tests can feed them recorded replies.
#[allow(dead_code)]
impl Rbx {
    /// develop.roblox.com/v1/universes/{id}: name, creator type and id, root place, archived.
    pub async fn develop_universe(&self, cookie: &str, universe_id: u64) -> Result<Value, String> {
        self.get(&format!("https://develop.roblox.com/v1/universes/{universe_id}"), Some(cookie)).await
    }

    /// What Roblox lets the signed-in account do with these universes:
    /// `{"data":[{"universeId", "canManage", "canCloudEdit"}]}`.
    pub async fn develop_permissions(&self, cookie: &str, universe_ids: &[u64]) -> Result<Value, String> {
        let ids: Vec<String> = universe_ids.iter().take(100).map(|id| format!("ids={id}")).collect();
        self.get(&format!("https://develop.roblox.com/v1/universes/multiget/permissions?{}", ids.join("&")), Some(cookie)).await
    }

    /// The groups whose experiences this account may manage: `{"data":[{"id","name"}]}`.
    pub async fn develop_manageable_groups(&self, cookie: &str) -> Result<Value, String> {
        self.get("https://develop.roblox.com/v1/user/groups/canmanage", Some(cookie)).await
    }

    /// One page of the account's own universes (or a group's, with `group`).
    pub async fn develop_universes(&self, cookie: &str, group: Option<u64>, cursor: Option<&str>) -> Result<Value, String> {
        let base = match group {
            Some(g) => format!("https://develop.roblox.com/v1/groups/{g}/universes"),
            None => "https://develop.roblox.com/v1/user/universes".to_owned(),
        };
        let mut url = url::Url::parse(&base).map_err(|e| e.to_string())?;
        url.query_pairs_mut().append_pair("isArchived", "false").append_pair("limit", "50").append_pair("sortOrder", "Desc");
        if let Some(c) = cursor.filter(|c| !c.is_empty()) {
            url.query_pairs_mut().append_pair("cursor", c);
        }
        self.get(url.as_str(), Some(cookie)).await
    }

    /// Game icons by universe (public).
    pub async fn universe_icons(&self, universe_ids: &[u64]) -> HashMap<u64, String> {
        self.game_icons(universe_ids).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pres(id: u64, kind: u64, place: Option<u64>, job: Option<&str>) -> Presence {
        Presence { user_id: id, kind, location: String::new(), place_id: place, job_id: job.map(str::to_owned), universe_id: None }
    }

    // ---------- public routing ----------

    const PUBLIC_GETS: &[&str] = &[
        "https://games.roblox.com/v1/games?universeIds=65241",
        "https://games.roblox.com/v1/games/votes?universeIds=65241",
        "https://games.roblox.com/v1/games/189707/servers/Public?sortOrder=Desc&excludeFullGames=false&limit=100",
        "https://thumbnails.roblox.com/v1/games/icons?universeIds=65241&size=256x256&format=Png&isCircular=false",
        "https://thumbnails.roblox.com/v1/users/avatar-headshot?userIds=1&size=150x150&format=Png",
        "https://users.roblox.com/v1/users/1",
        "https://apis.roblox.com/universes/v1/places/189707/universe",
        "https://apis.roblox.com/search-api/omni-search?searchQuery=natural&sessionId=x&pageType=all",
        "https://catalog.roblox.com/v1/search/items?keyword=hat",
        "https://assetdelivery.roblox.com/v2/assetId/1818",
    ];

    #[test]
    fn allowlist_accepts_public_endpoints() {
        for url in PUBLIC_GETS {
            assert!(public_get_ttl(url).is_some(), "{url}");
            assert!(may_use_public_route(&reqwest::Method::GET, url, false, false), "{url}");
        }
        assert_eq!(public_get_ttl(PUBLIC_GETS[2]), Some(Duration::from_secs(15)));
        assert_eq!(public_get_ttl(PUBLIC_GETS[6]), Some(Duration::from_secs(24 * 3600)));
        assert!(may_use_public_route(&reqwest::Method::POST, "https://users.roblox.com/v1/usernames/users", false, false));
    }

    #[test]
    fn allowlist_rejects_everything_else() {
        for url in [
            // Other hosts and look-alikes.
            "https://example.com/v1/games?universeIds=1",
            "https://games.roblox.com.evil.com/v1/games?universeIds=1",
            "https://evilroblox.com/v1/games",
            "https://roblox.com/v1/games?universeIds=1",
            "https://www.roblox.com/games/189707",
            // Account-specific or cookie-only.
            "https://presence.roblox.com/v1/presence/users",
            "https://users.roblox.com/v1/users/authenticated",
            "https://economy.roblox.com/v1/users/1/currency",
            "https://friends.roblox.com/v1/users/1/friends",
            "https://games.roblox.com/v1/games/189707/servers/VIP",
            "https://games.roblox.com/v1/games/189707/servers/Friends",
            "https://games.roblox.com/v1/games/multiget-place-details?placeIds=1",
            "https://games.roblox.com/v1/private-servers/my-private-servers",
            "https://auth.roblox.com/v1/authentication-ticket",
            "https://apis.roblox.com/universes/v1/1/configuration",
            "https://assetdelivery.roblox.com/v1/asset/?id=1",
            // Shapes we never pass on.
            "http://games.roblox.com/v1/games?universeIds=1",
            "https://user:pass@games.roblox.com/v1/games?universeIds=1",
            "https://games.roblox.com:8443/v1/games?universeIds=1",
            "https://games.roblox.com/v1/games#x",
            "https://games.roblox.com/v1/games/../../v1/users/authenticated",
            "https://games.roblox.com/v1/games/%2e%2e/x",
            "https://games.roblox.com/v1/games/abc/servers/Public",
            "not a url",
        ] {
            assert!(public_get_ttl(url).is_none(), "{url}");
            assert!(!may_use_public_route(&reqwest::Method::GET, url, false, false), "{url}");
        }
        // GET-allowlisted URLs with any other method.
        for m in [reqwest::Method::POST, reqwest::Method::PATCH, reqwest::Method::DELETE, reqwest::Method::PUT] {
            assert!(!may_use_public_route(&m, PUBLIC_GETS[0], false, false));
        }
        assert!(!may_use_public_route(&reqwest::Method::POST, "https://presence.roblox.com/v1/presence/users", false, false));
        assert!(!may_use_public_route(&reqwest::Method::POST, "https://users.roblox.com/v1/users?x=1", false, false));
    }

    /// The invariant: a request with a cookie or credentials is never routed
    /// through the proxy or the Rove API, whatever the URL or method.
    #[test]
    fn credentials_never_take_the_public_route() {
        let mut urls: Vec<&str> = PUBLIC_GETS.to_vec();
        urls.extend(["https://users.roblox.com/v1/usernames/users", "https://users.roblox.com/v1/users", "https://presence.roblox.com/v1/presence/users"]);
        for url in urls {
            for m in [reqwest::Method::GET, reqwest::Method::POST, reqwest::Method::PATCH] {
                for (cookie, creds) in [(true, false), (false, true), (true, true)] {
                    assert!(!may_use_public_route(&m, url, cookie, creds), "{m} {url}");
                }
            }
        }
    }

    /// A fake proxy / fake rove-web that counts connections and drops them.
    fn counting_listener() -> (u16, Arc<AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                seen.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
        });
        (port, count)
    }

    /// End to end through `call`: with a proxy configured, cookie-bearing
    /// calls never open a connection to it; cookie-less public ones do (and
    /// fall back direct when it fails). Roblox's own answers don't matter.
    #[tokio::test]
    async fn cookie_calls_never_reach_the_proxy() {
        let (port, proxied) = counting_listener();
        let pool = ProxyPool::new(&format!("http://u:p@127.0.0.1:{port}")).unwrap();
        let rbx = Rbx { http: direct_client(), public: PublicVia::Proxy(pool), cache: Some(PublicCache::default()) };
        let cookie = Some("not-a-real-cookie");
        let _ = rbx.get("https://users.roblox.com/v1/users/authenticated", cookie).await;
        let _ = rbx.get("https://users.roblox.com/v1/users/1", cookie).await;
        let _ = rbx.get("https://games.roblox.com/v1/games?universeIds=65241", cookie).await;
        let _ = rbx.post("https://users.roblox.com/v1/usernames/users", cookie, &json!({"usernames": ["Roblox"]})).await;
        let _ = rbx.post("https://presence.roblox.com/v1/presence/users", cookie, &json!({"userIds": [1]})).await;
        assert_eq!(proxied.load(Ordering::SeqCst), 0, "a cookie-bearing request reached the proxy");
        let _ = rbx.get("https://users.roblox.com/v1/users/1", None).await;
        assert!(proxied.load(Ordering::SeqCst) > 0, "a public request should try the proxy");

        let (port, api) = counting_listener();
        let rove = RoveApi::new(&format!("http://127.0.0.1:{port}")).unwrap();
        let rbx = Rbx { http: direct_client(), public: PublicVia::RoveApi(rove), cache: None };
        let _ = rbx.get("https://users.roblox.com/v1/users/1", cookie).await;
        let _ = rbx.get("https://games.roblox.com/v1/games?universeIds=65241", cookie).await;
        assert_eq!(api.load(Ordering::SeqCst), 0, "a cookie-bearing request reached the Rove API");
        let _ = rbx.get("https://users.roblox.com/v1/users/1", None).await;
        assert_eq!(api.load(Ordering::SeqCst), 1);
    }

    fn reply(status: u16) -> PublicReply {
        PublicReply { status, body: Arc::new(b"{}".to_vec()), via: Via::Proxy, csrf: false }
    }

    #[tokio::test]
    async fn retries_429_on_fresh_connections() {
        let tries = AtomicUsize::new(0);
        let got = retry_fresh(4, |_| {
            let n = tries.fetch_add(1, Ordering::SeqCst);
            async move { if n < 2 { Attempt::Reply(reply(429)) } else { Attempt::Reply(reply(200)) } }
        })
        .await;
        assert_eq!((got.unwrap().status, tries.load(Ordering::SeqCst)), (200, 3));
        // Always limited: the last 429 comes back after every try.
        let tries = AtomicUsize::new(0);
        let got = retry_fresh(4, |_| {
            tries.fetch_add(1, Ordering::SeqCst);
            async { Attempt::Reply(reply(429)) }
        })
        .await;
        assert_eq!((got.unwrap().status, tries.load(Ordering::SeqCst)), (429, 4));
        // Proxy failures then success; all failures gives None (caller goes direct).
        let tries = AtomicUsize::new(0);
        let got = retry_fresh(4, |i| {
            tries.fetch_add(1, Ordering::SeqCst);
            async move { if i == 0 { Attempt::Failed } else { Attempt::Reply(reply(200)) } }
        })
        .await;
        assert_eq!(got.unwrap().status, 200);
        assert!(retry_fresh(3, |_| async { Attempt::Failed }).await.is_none());
        // A 404 is an answer, not retried.
        let tries = AtomicUsize::new(0);
        let got = retry_fresh(4, |_| {
            tries.fetch_add(1, Ordering::SeqCst);
            async { Attempt::Reply(reply(404)) }
        })
        .await;
        assert_eq!((got.unwrap().status, tries.load(Ordering::SeqCst)), (404, 1));
    }

    #[tokio::test]
    async fn cache_hits_and_coalescing() {
        let cache = PublicCache::default();
        let fetches = AtomicUsize::new(0);
        let counter = &fetches;
        let fetch = move || async move {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(30)).await;
            Ok(reply(200))
        };
        let key = cache_key("https://apis.roblox.com/search-api/omni-search?searchQuery=a&sessionId=1");
        assert_eq!(key, cache_key("https://apis.roblox.com/search-api/omni-search?searchQuery=a&sessionId=2"));
        // Ten identical requests at once: one fetch.
        let all = futures_join(&cache, &key, fetch).await;
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        assert_eq!(all.iter().filter(|v| **v == Via::Proxy).count(), 1);
        // Later: a hit, no fetch.
        let again = cache.get_or_fetch(key.clone(), Duration::from_secs(60), fetch).await.unwrap();
        assert_eq!((again.via, fetches.load(Ordering::SeqCst)), (Via::Cache, 1));
        assert!(cache.peek(&key).is_some());
        // Expired entries and non-200 replies are fetched again.
        cache.get_or_fetch("k2".into(), Duration::from_millis(1), fetch).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(cache.peek("k2").is_none());
        cache.get_or_fetch("k3".into(), Duration::from_secs(60), || async { Ok(reply(429)) }).await.unwrap();
        assert!(cache.peek("k3").is_none());
    }

    async fn futures_join<F, Fut>(cache: &PublicCache, key: &str, fetch: F) -> Vec<Via>
    where
        F: Fn() -> Fut + Copy,
        Fut: std::future::Future<Output = Result<PublicReply, String>>,
    {
        let calls = (0..10).map(|_| cache.get_or_fetch(key.to_owned(), Duration::from_secs(60), fetch));
        let mut out = Vec::new();
        for r in join_all(calls).await {
            out.push(r.unwrap().via);
        }
        out
    }

    /// Minimal join_all (src-tauri doesn't depend on `futures`).
    async fn join_all<T, Fut: std::future::Future<Output = T>>(futs: impl Iterator<Item = Fut>) -> Vec<T> {
        let futs: Vec<_> = futs.map(Box::pin).collect();
        let mut done: Vec<Option<T>> = futs.iter().map(|_| None).collect();
        let mut futs: Vec<Option<_>> = futs.into_iter().map(Some).collect();
        std::future::poll_fn(|cx| {
            let mut pending = false;
            for (i, f) in futs.iter_mut().enumerate() {
                if let Some(fut) = f {
                    match fut.as_mut().poll(cx) {
                        std::task::Poll::Ready(v) => {
                            done[i] = Some(v);
                            *f = None;
                        }
                        std::task::Poll::Pending => pending = true,
                    }
                }
            }
            if pending { std::task::Poll::Pending } else { std::task::Poll::Ready(()) }
        })
        .await;
        done.into_iter().map(Option::unwrap).collect()
    }

    /// Live, never run by default: each fresh proxy connection exits from a
    /// different IP. Prints only counts.
    /// ROVE_ROBLOX_PROXY_FILE=<file> cargo test live_proxy -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn live_proxy_exit_ips() {
        let pool = ProxyPool::from_env().expect("ROVE_ROBLOX_PROXY(_FILE)").unwrap();
        let mut ips = std::collections::HashSet::new();
        let mut ok = 0;
        for i in 0..20 {
            if let Ok(r) = pool.pick(i > 0).get("https://api.ipify.org").send().await {
                if let Ok(ip) = r.text().await {
                    ok += 1;
                    ips.insert(ip);
                }
            }
        }
        let direct = direct_client().get("https://api.ipify.org").send().await.unwrap().text().await.unwrap();
        println!("{ok}/20 proxied requests answered from {} distinct IPs; this machine's own IP among them: {}", ips.len(), ips.contains(&direct));
        let rbx = Rbx { http: direct_client(), public: PublicVia::Proxy(pool), cache: None };
        let reply = rbx.public_get("https://games.roblox.com/v1/games?universeIds=65241").await.unwrap();
        println!("games.roblox.com via {:?}: HTTP {}", reply.via, reply.status);
        assert!(ips.len() > 10 && !ips.contains(&direct));
    }

    /// Live, never run by default: the desktop app's public calls through a
    /// rove-web, and straight to Roblox when it is unreachable.
    /// ROVE_API_BASE=http://127.0.0.1:8771 cargo test live_desktop -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn live_desktop_rove_api() {
        let rbx = Rbx::for_desktop();
        assert_eq!(rbx.public_route_name(), "rove-api");
        let reply = rbx.public_get("https://apis.roblox.com/universes/v1/places/189707/universe").await.unwrap();
        println!("universe lookup via {:?}: HTTP {}", reply.via, reply.status);
        assert_eq!(reply.via, Via::RoveApi);
        let d = rbx.game_details(189707).await.unwrap();
        let (servers, _) = rbx.servers(189707, None).await.unwrap();
        println!("game_details: {} playing {}; servers: {}", d.name, d.playing, servers.len());
        // Unreachable Rove API: same answers, direct.
        let dead = Rbx { http: direct_client(), public: PublicVia::RoveApi(RoveApi::new("http://127.0.0.1:9").unwrap()), cache: None };
        let reply = dead.public_get("https://apis.roblox.com/universes/v1/places/189707/universe").await.unwrap();
        println!("with the Rove API down: via {:?}: HTTP {}", reply.via, reply.status);
        assert_eq!(reply.via, Via::Direct);
        assert!(dead.game_details(189707).await.is_ok());
    }

    #[test]
    fn proxy_secret_is_redacted() {
        let secret = "http://someuser:s3cretpw@proxy.example:8080";
        let text = format!("failed via {secret} (someuser:s3cretpw) pw=s3cretpw");
        let out = redact(&text, secret);
        assert!(!out.contains("s3cretpw") && !out.contains("someuser"), "{out}");
        assert!(ProxyPool::new("not a url").err().is_some_and(|e| !e.contains("not a url")));
        assert!(ProxyPool::new("ftp://a:b@h:1").is_err());
    }

    #[test]
    fn status_from_presence() {
        let job = "0b2c5f2e-9a2b-4c8e-9d43-3d3a0f5c6b7a";
        assert_eq!(friend_status(None), "offline");
        assert_eq!(friend_status(Some(&pres(1, 2, Some(5), Some(job)))), "joinable");
        assert_eq!(friend_status(Some(&pres(1, 2, Some(5), None))), "game");
        assert_eq!(friend_status(Some(&pres(1, 2, None, None))), "hidden");
        assert_eq!(friend_status(Some(&pres(1, 1, None, None))), "online");
        assert_eq!(friend_status(Some(&pres(1, 3, None, None))), "studio");
        assert_eq!(friend_status(Some(&pres(1, 0, None, None))), "offline");
        assert_eq!(friend_status(Some(&pres(1, 4, None, None))), "offline");
    }

    #[test]
    fn parses_presence_rows() {
        let row = json!({"userPresenceType":2,"lastLocation":"Nothing","placeId":121259883592610u64,"rootPlaceId":121259883592610u64,"gameId":"0b2c5f2e-9a2b-4c8e-9d43-3d3a0f5c6b7a","universeId":10775804573u64,"userId":7});
        let p = parse_presence(&row).unwrap();
        assert_eq!((p.place_id, p.universe_id, friend_status(Some(&p))), (Some(121259883592610), Some(10775804573), "joinable"));
        // Privacy: Roblox nulls the ids it won't show.
        let hidden = json!({"userPresenceType":2,"lastLocation":"","placeId":null,"rootPlaceId":null,"gameId":null,"universeId":null,"userId":8});
        assert_eq!(friend_status(parse_presence(&hidden).as_ref()), "hidden");
        let empty_job = json!({"userPresenceType":2,"lastLocation":"X","placeId":5,"gameId":"","userId":9});
        assert_eq!(friend_status(parse_presence(&empty_job).as_ref()), "game");
    }

    #[test]
    fn in_game_friends_first() {
        let job = "0b2c5f2e-9a2b-4c8e-9d43-3d3a0f5c6b7a";
        let ids = [1, 2, 3, 4, 5, 6, 7];
        let presence: HashMap<u64, Presence> = [
            pres(1, 0, None, None),
            pres(2, 1, None, None),
            pres(3, 2, None, None),
            pres(4, 2, Some(9), Some(job)),
            pres(6, 2, Some(9), None),
            pres(7, 2, Some(9), Some(job)),
        ]
        .into_iter()
        .map(|p| (p.user_id, p))
        .collect();
        // 5 has no presence row: offline, after 1 (Roblox order kept).
        assert_eq!(order_by_presence(&ids, &presence), vec![4, 7, 6, 3, 2, 1, 5]);
        assert!(order_by_presence(&[], &presence).is_empty());
    }

    #[test]
    fn share_link_shape() {
        assert!(valid_share_link("https://www.roblox.com/share?code=0123456789abcdef0123456789ABCDEF&type=Server"));
        assert!(!valid_share_link(""));
        assert!(!valid_share_link("https://www.roblox.com/share?code=0123&type=Server"));
        assert!(!valid_share_link("https://evil.example/share?code=0123456789abcdef0123456789abcdef&type=Server"));
        assert!(!valid_share_link("https://www.roblox.com/share?code=0123456789abcdef0123456789abcdef&type=ExperienceInvite"));
    }

    fn info(available: bool, price: u64, limit: u64, owned: usize) -> PrivateServerInfo {
        PrivateServerInfo {
            universe_id: 1,
            root_place_id: 2,
            available,
            price,
            limit,
            owned: (0..owned).map(|i| OwnedPrivateServer { id: i as u64 + 1, name: "x".into(), playing: 0, max_players: 10 }).collect(),
            robux: Some(0),
        }
    }

    #[test]
    fn create_money_rules() {
        assert!(check_create(&info(true, 0, 1, 0), 0).is_ok());
        assert!(check_create(&info(true, 200, u32::MAX as u64, 3), 200).is_ok());
        // Disabled, even though Roblox reports price 0 there.
        assert!(check_create(&info(false, 0, 0, 0), 0).unwrap_err().contains("doesn't allow"));
        // Price went up (or the UI showed free for a paid game): refuse.
        assert!(check_create(&info(true, 250, 99, 0), 200).unwrap_err().contains("price changed"));
        assert!(check_create(&info(true, 100, 99, 0), 0).unwrap_err().contains("price changed"));
        // Free limit reached: reuse instead of a duplicate.
        assert!(check_create(&info(true, 0, 1, 1), 0).unwrap_err().contains("existing"));
    }

    #[test]
    fn roblox_error_text() {
        let body = br#"{"errors":[{"code":30,"message":"You can not have more free private servers on this game.","userFacingMessage":"You can not have more free private servers on this experience."}]}"#;
        assert_eq!(roblox_error(body).unwrap(), "You can not have more free private servers on this experience.");
        assert_eq!(roblox_error(br#"{"errors":[{"code":0,"message":"Bad"}]}"#).unwrap(), "Bad");
        assert!(roblox_error(b"<html>").is_none());
    }

    /// Live check against Roblox with a test account, never run by default:
    /// ROVE_LIVE_COOKIE_FILE=<file> ROVE_LIVE_UNIVERSE=<id> cargo test live_ -- --ignored --nocapture
    /// Reads only; it never creates a private server. Prints no secrets.
    #[tokio::test]
    #[ignore]
    async fn live_friends_and_private_servers() {
        let path = std::env::var("ROVE_LIVE_COOKIE_FILE").expect("ROVE_LIVE_COOKIE_FILE");
        let raw = std::fs::read_to_string(path).unwrap();
        let cookie = raw.trim().trim_start_matches(".ROBLOSECURITY=");
        let rbx = Rbx::new();
        let (user_id, name, _) = rbx.authenticated(cookie).await.unwrap();
        let page = rbx.friends_page(cookie, user_id, 0).await.unwrap();
        println!("{name}: {} friends, {} in game, {} online, page {}, next {:?}", page.total, page.in_game, page.online, page.friends.len(), page.next);
        // Paging and names on a public friend list (another user's).
        if let Some(other) = std::env::var("ROVE_LIVE_FRIENDS_OF").ok().and_then(|v| v.parse::<u64>().ok()) {
            let first = rbx.friends_page(cookie, other, 0).await.unwrap();
            println!("user {other}: {} friends, {} in game, {} online, page {}, next {:?}", first.total, first.in_game, first.online, first.friends.len(), first.next);
            for f in first.friends.iter().take(5) {
                println!("  {} (@{}) {} avatar {} game {:?}", f.display_name, f.name, f.status, f.avatar.is_some(), f.game);
            }
            if let Some(next) = first.next {
                let second = rbx.friends_page(cookie, other, next).await.unwrap();
                println!("  page 2 from {}: {} friends, next {:?}, named {}", second.offset, second.friends.len(), second.next, second.friends.iter().filter(|f| !f.name.is_empty()).count());
            }
        }
        let universe: u64 = std::env::var("ROVE_LIVE_UNIVERSE").unwrap_or("10775804573".into()).parse().unwrap();
        let info = rbx.private_server_info(cookie, user_id, universe).await.unwrap();
        println!("available {} price {} limit {} owned {:?} robux {:?}", info.available, info.price, info.limit, info.owned.iter().map(|o| o.id).collect::<Vec<_>>(), info.robux);
        for owned in &info.owned {
            let link = rbx.private_server_link(cookie, owned.id).await.unwrap();
            println!("server {} '{}' place {} link valid {}", link.id, link.name, link.place_id, valid_share_link(&link.link));
        }
        let refused = rbx.private_server_create(cookie, user_id, universe, "rove", info.price + 1).await;
        println!("create with a wrong price: {:?}", refused.map(|l| l.id));
        // ROVE_LIVE_CREATE=1 makes one, but only a FREE one, through the
        // same path as the app, and writes its link (0600) to ROVE_LIVE_LINK_OUT.
        if std::env::var("ROVE_LIVE_CREATE").as_deref() == Ok("1") && info.available && info.price == 0 && (info.owned.len() as u64) < info.limit {
            let made = rbx.private_server_create(cookie, user_id, universe, "rove", 0).await.unwrap();
            println!("created {} '{}' place {} link valid {}", made.id, made.name, made.place_id, valid_share_link(&made.link));
            if let Ok(out) = std::env::var("ROVE_LIVE_LINK_OUT") {
                use std::os::unix::fs::OpenOptionsExt;
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(out).unwrap();
                write!(f, "{}", json!({"url": made.link})).unwrap();
            }
            let again = rbx.private_server_info(cookie, user_id, universe).await.unwrap();
            println!("after create: owned {:?}; a second free create is refused: {:?}", again.owned.iter().map(|o| o.id).collect::<Vec<_>>(), check_create(&again, 0).is_err());
        }
    }
}
