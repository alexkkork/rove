//! Webhooks: Rove POSTs chosen events to your own HTTPS address.
//!
//! - Events: `client` (a client was added, changed state, ended or was
//!   removed), `job` (a run finished), and `ping` (the test button).
//! - Each POST carries `x-rove-event`, `x-rove-delivery`, `x-rove-timestamp`
//!   and `x-rove-signature: v1=<hex HMAC-SHA256 of "<timestamp>.<body>"
//!   under your secret>`.
//! - A failed delivery (no answer in 10 s, or not 2xx) is tried again after
//!   5 s, 30 s, 2 min and 10 min. After 50 failures in a row the webhook is
//!   paused (`disabled`), until you make it again.
//! - Only public addresses: the address is resolved before every attempt and
//!   refused if any of its IPs is private, loopback, link-local, multicast,
//!   or otherwise not on the public internet; the request then goes to that
//!   checked IP (no second lookup, no redirects, no proxy).
//! - Webhooks never keep a session alive. Client changes are seen by the
//!   leader copy of rove-web (the one that runs the bot's alerts), which
//!   reads each person's clients every few seconds the way the bot's alerts
//!   do, without counting as a visit.
//!
//! Stored in `<reports dir>/api/hooks/<id>.json` (0600): owner, address,
//! secret, events, client filter, failures.
use super::*;
use std::net::Ipv4Addr;

pub const MAX_HOOKS: usize = 5;
pub const EVENTS: [&str; 2] = ["client", "job"];
const RETRIES: [u64; 4] = [5, 30, 120, 600];
const PAUSE_AFTER: u64 = 50;

#[derive(Default)]
pub struct Hooks {
    /// The leader's last look at each person's clients: (id -> signature).
    seen: Mutex<HashMap<String, HashMap<u32, (Value, Value)>>>,
    /// Deliveries waiting or being tried, per webhook.
    pending: Mutex<HashMap<String, usize>>,
}

impl Hooks {
    #[cfg(test)]
    pub fn seen_for(&self, owner: &str) -> bool {
        self.seen.lock().unwrap().contains_key(owner)
    }
}

fn hooks_dir(app: &App) -> PathBuf {
    let dir = app.api.dir.join("hooks");
    let _ = util::private_dir(&dir);
    dir
}

fn valid_id(id: &str) -> bool {
    id.len() == 14 && id.starts_with("wh_") && id[3..].bytes().all(|b| b.is_ascii_hexdigit())
}

fn all_hooks(app: &App) -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(hooks_dir(app)) else { return vec![] };
    let mut out: Vec<Value> = entries
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.strip_suffix(".json").is_some_and(valid_id)))
        .filter_map(|e| util::read_json(&e.path()))
        .collect();
    out.sort_by_key(|h| h["created"].as_u64().unwrap_or(0));
    out
}

fn hooks_of(app: &App, owner: &str) -> Vec<Value> {
    all_hooks(app).into_iter().filter(|h| h["owner"] == owner).collect()
}

/// What its owner sees about a webhook: never the secret.
fn public_hook(h: &Value) -> Value {
    json!({"id": h["id"], "url": h["url"], "events": h["events"], "clients": h["clients"], "created": h["created"],
        "failures": h["failures"], "disabled": h["disabled"] == true, "last_delivery": h["last_delivery"]})
}

// ---------- addresses ----------

/// Is this an address on the public internet?
pub fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return public_v4(v4);
            }
            let s = v6.segments();
            !(v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // unique local fc00::/7
                || (s[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
                || (s[0] & 0xffc0) == 0xfec0 // site-local (deprecated)
                || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
                || (s[0] == 0x0064 && s[1] == 0xff9b) // NAT64 (reaches IPv4 inside)
                || (s[0] == 0x2002) // 6to4 (embeds IPv4)
                || (s[0] == 0x2001 && s[1] == 0) // Teredo
                || s[..6] == [0, 0, 0, 0, 0, 0]) // IPv4-compatible and the like
        }
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
        || o[0] == 0 // this network
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // carrier-grade NAT 100.64/10
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF protocol assignments
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // benchmarking 198.18/15
        || o[0] >= 240) // reserved
}

/// Local tests only (never set on a real server): allow http and private addresses.
fn allow_private() -> bool {
    std::env::var("ROVE_API_WEBHOOK_ALLOW_PRIVATE").as_deref() == Ok("1")
}

/// A webhook address, checked for shape: https, a host, no credentials.
pub fn check_url(raw: &str) -> Result<url::Url, String> {
    if raw.len() > 2000 {
        return Err("That address is too long".into());
    }
    let url = url::Url::parse(raw.trim()).map_err(|_| "That isn't a web address".to_owned())?;
    if url.scheme() != "https" && !(allow_private() && url.scheme() == "http") {
        return Err("Webhook addresses must start with https://".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Put no user name or password in the address; check the signature instead".into());
    }
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if host.is_empty() {
        return Err("The address needs a host".into());
    }
    if !allow_private() && (host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") || host.ends_with(".internal") || !host.contains('.') && url.host().is_some_and(|h| matches!(h, url::Host::Domain(_)))) {
        return Err("Webhooks go to public addresses only".into());
    }
    if let Some(url::Host::Ipv4(ip)) = url.host() {
        if !public_ip(IpAddr::V4(ip)) && !allow_private() {
            return Err("Webhooks go to public addresses only".into());
        }
    }
    if let Some(url::Host::Ipv6(ip)) = url.host() {
        if !public_ip(IpAddr::V6(ip)) && !allow_private() {
            return Err("Webhooks go to public addresses only".into());
        }
    }
    Ok(url)
}

/// Resolves the address and checks every IP it has; the one to connect to.
pub async fn resolve_public(url: &url::Url) -> Result<SocketAddr, String> {
    let host = url.host_str().ok_or("The address needs a host")?.trim_start_matches('[').trim_end_matches(']').to_owned();
    let port = url.port_or_known_default().unwrap_or(443);
    let addrs: Vec<SocketAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => tokio::time::timeout(Duration::from_secs(5), tokio::net::lookup_host((host.as_str(), port)))
            .await
            .map_err(|_| "Couldn't look the address up in time".to_owned())?
            .map_err(|_| "Couldn't look the address up".to_owned())?
            .collect(),
    };
    if addrs.is_empty() {
        return Err("The address has no IP".into());
    }
    if !allow_private() && addrs.iter().any(|a| !public_ip(a.ip())) {
        return Err("That address leads to a private or internal IP; webhooks go to public addresses only".into());
    }
    Ok(addrs[0])
}

/// `v1=<hex HMAC-SHA256 of "<timestamp>.<body>" under the secret>`.
pub fn signature(secret: &str, timestamp: u64, body: &[u8]) -> String {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.as_bytes());
    let mut ctx = ring::hmac::Context::with_key(&key);
    ctx.update(timestamp.to_string().as_bytes());
    ctx.update(b".");
    ctx.update(body);
    format!("v1={}", ctx.sign().as_ref().iter().map(|b| format!("{b:02x}")).collect::<String>())
}

// ---------- delivering ----------

/// One attempt. Ok(status) for any HTTP answer; Err for no answer.
async fn attempt(url: &url::Url, secret: &str, event: &str, delivery: &str, body: &[u8]) -> Result<u16, String> {
    let addr = resolve_public(url).await?;
    let host = url.host_str().unwrap_or("").trim_start_matches('[').trim_end_matches(']').to_owned();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .resolve(&host, addr)
        .user_agent("Rove-Webhooks/1")
        .build()
        .map_err(|e| e.to_string())?;
    let ts = util::now_ms() / 1000;
    let reply = client
        .post(url.clone())
        .header("content-type", "application/json")
        .header("x-rove-event", event)
        .header("x-rove-delivery", delivery)
        .header("x-rove-timestamp", ts.to_string())
        .header("x-rove-signature", signature(secret, ts, body))
        .body(body.to_vec())
        .send()
        .await
        .map_err(|e| if e.is_timeout() { "No answer within 10 seconds".to_owned() } else { "Couldn't connect".to_owned() })?;
    Ok(reply.status().as_u16())
}

fn note_result(app: &App, id: &str, ok: bool, status: Option<u16>, error: Option<&str>) {
    let path = hooks_dir(app).join(format!("{id}.json"));
    let Some(mut h) = util::read_json(&path) else { return };
    let failures = if ok { 0 } else { h["failures"].as_u64().unwrap_or(0) + 1 };
    h["failures"] = json!(failures);
    h["last_delivery"] = json!({"at": util::now_ms(), "ok": ok, "status": status, "error": error});
    if failures >= PAUSE_AFTER {
        h["disabled"] = json!(true);
    }
    // Only if it still exists (it may have been deleted meanwhile).
    if path.is_file() {
        let _ = util::write_json(&path, &h);
    }
}

/// Sends `data` as event `event` to every webhook of `owner` that wants it,
/// in the background, with retries. `client`: the client it is about, for
/// webhooks that follow only some clients.
pub fn deliver(app: &Arc<App>, owner: &str, event: &str, data: Value, client: Option<u32>) {
    if !Api::enabled() {
        return;
    }
    for h in hooks_of(app, owner) {
        if h["disabled"] == true || !h["events"].as_array().is_some_and(|e| e.iter().any(|x| x == event)) {
            continue;
        }
        let follows = |id: u32| h["clients"].as_array().is_none_or(|list| list.is_empty() || list.iter().any(|x| x.as_u64() == Some(id as u64)));
        let wanted = match (event, client) {
            ("job", _) => data["job"]["clients"].as_array().into_iter().flatten().any(|c| follows(c["client"].as_u64().unwrap_or(0) as u32)),
            (_, Some(id)) => follows(id),
            _ => true,
        };
        if wanted {
            send_one(app.clone(), h, event, data.clone());
        }
    }
}

fn send_one(app: Arc<App>, hook: Value, event: &str, data: Value) {
    let id = hook["id"].as_str().unwrap_or("").to_owned();
    {
        let mut pending = app.api.hooks.pending.lock().unwrap();
        let n = pending.entry(id.clone()).or_default();
        // A webhook that can't keep up loses events rather than queueing forever.
        if *n >= 100 {
            return;
        }
        *n += 1;
    }
    let event = event.to_owned();
    tokio::spawn(async move {
        let delivery = format!("dl_{}", &uuid::Uuid::new_v4().simple().to_string()[..16]);
        let body = json!({"id": delivery, "type": event, "created": util::now_ms(), "data": data}).to_string();
        let (Some(secret), Ok(url)) = (hook["secret"].as_str(), check_url(hook["url"].as_str().unwrap_or(""))) else { return };
        for (try_no, wait) in std::iter::once(0).chain(RETRIES).enumerate() {
            if wait > 0 {
                tokio::time::sleep(Duration::from_secs(wait)).await;
                // Deleted or paused meanwhile: stop.
                let path = hooks_dir(&app).join(format!("{id}.json"));
                if util::read_json(&path).is_none_or(|h| h["disabled"] == true) {
                    break;
                }
            }
            match attempt(&url, secret, &event, &delivery, body.as_bytes()).await {
                Ok(status) if (200..300).contains(&status) => {
                    note_result(&app, &id, true, Some(status), None);
                    break;
                }
                Ok(status) => note_result(&app, &id, false, Some(status), None),
                Err(e) => note_result(&app, &id, false, None, Some(&e)),
            }
            let _ = try_no;
        }
        let mut pending = app.api.hooks.pending.lock().unwrap();
        if let Some(n) = pending.get_mut(&id) {
            *n = n.saturating_sub(1);
        }
    });
}

/// Every few seconds, in the leader only: each person's client changes for
/// their `client` webhooks. Reads are quiet (never keep a session alive).
pub async fn watch(app: &Arc<App>) {
    let hooks = all_hooks(app);
    let owners: HashSet<String> = hooks
        .iter()
        .filter(|h| h["disabled"] != true && h["events"].as_array().is_some_and(|e| e.iter().any(|x| x == "client")))
        .filter_map(|h| h["owner"].as_str().map(str::to_owned))
        .collect();
    if owners.is_empty() || !app.reports.bot_leader() {
        app.api.hooks.seen.lock().unwrap().clear();
        return;
    }
    app.api.hooks.seen.lock().unwrap().retain(|o, _| owners.contains(o));
    for owner in owners {
        let Some(link) = app.bot.linked(&owner) else { continue };
        let rove = bot::SessionRove { app: app.clone(), sid: link.session.clone(), quiet: true };
        let Ok(list) = rove.call("instances_list", json!({})).await else { continue };
        let views: Vec<Value> = list.as_array().into_iter().flatten().map(|v| public_client(app, Some(&link.session), v)).collect();
        let now: HashMap<u32, (Value, Value)> = views
            .into_iter()
            .map(|c| {
                let sig = json!([c["state"], c["status"], c["phase"], c["luau_ready"], c["game"]["place_id"], c["game"]["job_id"], c["ended_at"], c["rejoin_at"]]);
                (c["id"].as_u64().unwrap_or(0) as u32, (sig, c))
            })
            .collect();
        let before = app.api.hooks.seen.lock().unwrap().insert(owner.clone(), now.clone());
        // The first look only remembers (a new leader sends no backlog).
        let Some(before) = before else { continue };
        for (id, (sig, c)) in &now {
            let change = match before.get(id) {
                None => "added",
                Some((old, prev)) if old != sig => {
                    if prev["ended_at"].is_null() && !c["ended_at"].is_null() {
                        "ended"
                    } else {
                        "updated"
                    }
                }
                _ => continue,
            };
            deliver(app, &owner, "client", json!({"change": change, "client": c}), Some(*id));
        }
        for (id, (_, c)) in before.iter().filter(|(id, _)| !now.contains_key(id)) {
            deliver(app, &owner, "client", json!({"change": "removed", "client": c}), Some(*id));
        }
    }
}

// ---------- the endpoints ----------

pub async fn list(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap) -> Response {
    guarded(app, &headers, peer, "GET /webhooks", "read", |c| async move {
        let list: Vec<Value> = hooks_of(&c.app, &c.key.owner).iter().map(public_hook).collect();
        Ok(reply(StatusCode::OK, json!({"webhooks": list, "max": MAX_HOOKS})))
    })
    .await
}

pub async fn create(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, body: Bytes) -> Response {
    guarded(app, &headers, peer, "POST /webhooks", "read", |c| async move {
        let b = body_json(&body)?;
        c.limit("hooks", 0.1, 20.0, "Too many webhook changes; wait a little")?;
        let url = check_url(b["url"].as_str().ok_or_else(|| ApiError::bad("Send the address as \"url\""))?).map_err(ApiError::bad)?;
        resolve_public(&url).await.map_err(ApiError::bad)?;
        let events: Vec<String> = match &b["events"] {
            Value::Null => EVENTS.iter().map(|e| e.to_string()).collect(),
            Value::Array(list) => list.iter().map(|e| e.as_str().map(str::to_owned).ok_or_else(|| ApiError::bad("events is a list of event names"))).collect::<Result<_, _>>()?,
            _ => return Err(ApiError::bad("events is a list, like [\"client\", \"job\"]")),
        };
        if events.is_empty() {
            return Err(ApiError::bad("Pick at least one event"));
        }
        if let Some(bad) = events.iter().find(|e| !EVENTS.contains(&e.as_str())) {
            return Err(ApiError::bad(format!("There is no webhook event {bad}; events are {} (output is on the event socket only)", EVENTS.join(", "))));
        }
        let clients: Vec<u64> = match &b["clients"] {
            Value::Null => vec![],
            Value::Array(list) => list.iter().map(|x| x.as_u64().ok_or_else(|| ApiError::bad("clients is a list of client ids"))).collect::<Result<_, _>>()?,
            _ => return Err(ApiError::bad("clients is a list of client ids")),
        };
        let (secret, generated) = match b["secret"].as_str() {
            Some(s) if (16..=256).contains(&s.len()) && !s.chars().any(char::is_control) => (s.to_owned(), false),
            Some(_) => return Err(ApiError::bad("secret is 16 to 256 characters")),
            None => {
                let mut raw = [0u8; 24];
                rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut raw);
                (format!("whsec_{}", raw.iter().map(|b| format!("{b:02x}")).collect::<String>()), true)
            }
        };
        if hooks_of(&c.app, &c.key.owner).len() >= MAX_HOOKS {
            return Err(ApiError::new(StatusCode::CONFLICT, "limit_reached", format!("You have {MAX_HOOKS} webhooks already; delete one first")));
        }
        let id = format!("wh_{}", &uuid::Uuid::new_v4().simple().to_string()[..11]);
        let hook = json!({"id": id, "owner": c.key.owner, "url": url.as_str(), "secret": secret, "events": events,
            "clients": clients, "created": util::now_ms(), "failures": 0, "key": c.key.id});
        util::write_json(&hooks_dir(&c.app).join(format!("{id}.json")), &hook).map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "Couldn't save the webhook"))?;
        let mut out = public_hook(&hook);
        if generated {
            // Shown once.
            out["secret"] = json!(secret);
        }
        Ok(reply(StatusCode::CREATED, json!({"webhook": out})))
    })
    .await
}

fn own_hook(c: &Ctx, id: &str) -> Result<Value, ApiError> {
    let missing = || ApiError::not_found("webhook_not_found", "You have no such webhook");
    if !valid_id(id) {
        return Err(missing());
    }
    util::read_json(&hooks_dir(&c.app).join(format!("{id}.json"))).filter(|h| h["owner"] == c.key.owner.as_str()).ok_or_else(missing)
}

pub async fn remove(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Response {
    guarded(app, &headers, peer, "DELETE /webhooks/:id", "read", |c| async move {
        own_hook(&c, &id)?;
        let _ = std::fs::remove_file(hooks_dir(&c.app).join(format!("{id}.json")));
        Ok(StatusCode::NO_CONTENT.into_response())
    })
    .await
}

/// Sends one `ping` now and says how it went (no retries).
pub async fn test(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Response {
    guarded(app, &headers, peer, "POST /webhooks/:id/test", "read", |c| async move {
        let h = own_hook(&c, &id)?;
        c.limit("hooktest", 0.2, 3.0, "Wait a few seconds between tests")?;
        let url = check_url(h["url"].as_str().unwrap_or("")).map_err(ApiError::bad)?;
        let delivery = format!("dl_{}", &uuid::Uuid::new_v4().simple().to_string()[..16]);
        let body = json!({"id": delivery, "type": "ping", "created": util::now_ms(), "data": {"webhook": id}}).to_string();
        let result = attempt(&url, h["secret"].as_str().unwrap_or(""), "ping", &delivery, body.as_bytes()).await;
        let (ok, status, error) = match &result {
            Ok(s) => ((200..300).contains(s), Some(*s), None),
            Err(e) => (false, None, Some(e.clone())),
        };
        note_result(&c.app, &id, ok, status, error.as_deref());
        Ok(reply(StatusCode::OK, json!({"delivered": ok, "status": status, "error": error, "delivery": delivery})))
    })
    .await
}
