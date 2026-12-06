//! GET /api/v1/events: a WebSocket of what happens in your Rove.
//!
//! Authenticate with `Authorization: Bearer` or `?token=`; needs the read
//! scope. Optional filters: `?clients=1,2` and `?kinds=client,output,job,batch`.
//! Messages (JSON text, each with `type` and `at`):
//! - `hello` once, with the key's name and scopes;
//! - `session` `{state: active|ended|not_linked}` whenever that changes
//!   (the socket stays open across sessions: when you open Rove again, it
//!   follows the new one);
//! - `clients` `{clients}`: every client, when a session is attached;
//! - `client` `{change: added|updated|ended|removed, client}`;
//! - `output` `{client, lines}`: what a client printed, at most every 250 ms;
//! - `job` `{job}`: a run through /api/v1/execute finished (any key of yours);
//! - `batch` `{batch}`: launch progress;
//! - `gap`: events were dropped because this socket fell behind;
//! - `pong`, the answer to a `{"type":"ping"}` you send;
//! - `closing` `{reason}` before the server closes it (the key was revoked).
//!
//! An open socket counts like an open Rove tab: the session stays alive
//! while it's connected (at most three sockets per person).
use super::*;
use futures::StreamExt;

pub const KINDS: [&str; 4] = ["client", "output", "job", "batch"];

// ---------- a session's events ----------

type PeerSocket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A session's events, from this rove-web (its broadcast) or, during a
/// rolling deploy, from the older one that holds it (its event socket).
pub enum Feed {
    Local { rx: broadcast::Receiver<(String, Value)>, app: Arc<App>, sid: String, checked: Instant },
    Peer(Box<PeerSocket>),
}

impl Feed {
    pub async fn open(app: &Arc<App>, sid: &str) -> Result<Feed, ApiError> {
        let local = app.sessions.lock().unwrap().get(sid).cloned();
        if let Some(s) = local {
            return Ok(Feed::Local { rx: s.events.subscribe(), app: app.clone(), sid: sid.to_owned(), checked: Instant::now() });
        }
        for peer in &app.cfg.peers {
            let owns = reqwest::Client::new()
                .post(format!("{peer}/api/rpc/selftest_enabled"))
                .header("x-rove-session", sid)
                .header("x-rove-forwarded", "1")
                .header("content-type", "application/json")
                .body("{}")
                .timeout(Duration::from_secs(3))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success());
            if !owns {
                continue;
            }
            use futures::SinkExt;
            use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as Up};
            let Ok(mut request) = format!("{}/api/events", peer.replacen("http://", "ws://", 1)).into_client_request() else { continue };
            request.headers_mut().insert("origin", HeaderValue::from_static("https://play.rove.wtf"));
            request.headers_mut().insert("x-rove-forwarded", HeaderValue::from_static("1"));
            let Ok((mut ws, _)) = tokio_tungstenite::connect_async(request).await else { continue };
            if ws.send(Up::Text(json!({"session": sid}).to_string())).await.is_ok() {
                return Ok(Feed::Peer(Box::new(ws)));
            }
        }
        Err(ApiError::session_ended())
    }

    /// The next event, `("rove://lagged", null)` after a gap, or None once
    /// the session has ended.
    pub async fn next(&mut self) -> Option<(String, Value)> {
        match self {
            Feed::Local { rx, app, sid, checked } => loop {
                match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
                    Ok(Ok(event)) => {
                        if checked.elapsed() > Duration::from_secs(2) {
                            *checked = Instant::now();
                            if !app.sessions.lock().unwrap().contains_key(sid.as_str()) {
                                return None;
                            }
                        }
                        return Some(event);
                    }
                    Ok(Err(broadcast::error::RecvError::Lagged(_))) => return Some(("rove://lagged".into(), Value::Null)),
                    Ok(Err(broadcast::error::RecvError::Closed)) => return None,
                    Err(_) => {
                        *checked = Instant::now();
                        if !app.sessions.lock().unwrap().contains_key(sid.as_str()) {
                            return None;
                        }
                    }
                }
            },
            Feed::Peer(ws) => loop {
                use tokio_tungstenite::tungstenite::Message as Up;
                match ws.next().await {
                    Some(Ok(Up::Text(text))) => {
                        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                        let name = v["event"].as_str().unwrap_or("").to_owned();
                        if name == "rove://session-expired" {
                            return None;
                        }
                        if name == "rove://logs-gap" {
                            return Some(("rove://lagged".into(), Value::Null));
                        }
                        return Some((name, v["payload"].clone()));
                    }
                    Some(Ok(_)) => continue,
                    _ => return None,
                }
            },
        }
    }
}

// ---------- the socket ----------

struct Filter {
    clients: Option<HashSet<u32>>,
    kinds: HashSet<String>,
}

impl Filter {
    fn parse(q: &HashMap<String, String>) -> Result<Self, ApiError> {
        let clients = match q.get("clients").filter(|s| !s.is_empty()) {
            Some(list) => Some(
                list.split(',')
                    .map(|x| x.trim().parse::<u32>().map_err(|_| ApiError::bad("clients is a comma-separated list of client ids")))
                    .collect::<Result<HashSet<u32>, _>>()?,
            ),
            None => None,
        };
        let kinds: HashSet<String> = match q.get("kinds").filter(|s| !s.is_empty()) {
            Some(list) => list.split(',').map(|k| k.trim().to_owned()).collect(),
            None => KINDS.iter().map(|k| k.to_string()).collect(),
        };
        if let Some(bad) = kinds.iter().find(|k| !KINDS.contains(&k.as_str())) {
            return Err(ApiError::bad(format!("There is no event kind {bad}; kinds are {}", KINDS.join(", "))));
        }
        Ok(Self { clients, kinds })
    }

    fn wants(&self, kind: &str) -> bool {
        self.kinds.contains(kind)
    }

    fn client(&self, id: u32) -> bool {
        self.clients.as_ref().is_none_or(|c| c.contains(&id))
    }
}

pub async fn socket(
    AxState(app): AxState<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    ws: Option<WebSocketUpgrade>,
) -> Response {
    if !Api::enabled() {
        return ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "disabled", "Rove's API is switched off right now").into_response();
    }
    let ip = client_ip(&headers, peer);
    let key = match app.api.authenticate(&headers, q.get("token").map(String::as_str), ip) {
        Ok(k) => k,
        Err(e) => return e.into_response(),
    };
    let refused = |e: ApiError| {
        app.api.record_use(&key, "GET /events", e.status.as_u16());
        e.into_response()
    };
    if let Err(e) = app.api.admit(&key) {
        return refused(e);
    }
    if !key.has("read") {
        return refused(ApiError::new(StatusCode::FORBIDDEN, "missing_scope", "The event stream needs a key with the \"read\" scope"));
    }
    let Some(ws) = ws else {
        return refused(ApiError::bad("Connect with a WebSocket (wss://.../api/v1/events)"));
    };
    let filter = match Filter::parse(&q) {
        Ok(f) => f,
        Err(e) => return refused(e),
    };
    if app.bot.linked(&key.owner).is_none() {
        return refused(ApiError::not_linked());
    }
    if !app.api.socket_open(&key.owner) {
        return refused(ApiError::limited(30, format!("At most {MAX_SOCKETS} event sockets at once")));
    }
    app.api.record_use(&key, "GET /events", 101);
    ws.max_message_size(16 * 1024).on_upgrade(move |socket| async move {
        let owner = key.owner.clone();
        stream(app.clone(), key, filter, socket).await;
        app.api.socket_closed(&owner);
    })
}

/// The session a socket follows right now.
struct Attached {
    sid: String,
    feed: Feed,
    /// This rove-web's session, counted as an open tab while attached.
    local: Option<Arc<Session>>,
}

impl Attached {
    fn detach(self) {
        if let Some(s) = self.local {
            let mut n = s.sockets.lock().unwrap();
            *n = n.saturating_sub(1);
            drop(n);
            s.touch();
        }
    }
}

/// The fields whose change makes a `client` event (not memory, CPU or ping).
fn signature(c: &Value) -> Value {
    json!([c["state"], c["status"], c["phase"], c["luau_ready"], c["game"]["place_id"], c["game"]["job_id"], c["ended_at"], c["rejoin_at"], c["account"]["user_name"], c["end_reason"]])
}

async fn send(socket: &mut WebSocket, mut v: Value) -> bool {
    v["at"] = json!(util::now_ms());
    matches!(tokio::time::timeout(Duration::from_secs(10), socket.send(Message::Text(v.to_string()))).await, Ok(Ok(())))
}

async fn stream(app: Arc<App>, key: Key, filter: Filter, mut socket: WebSocket) {
    let owner = key.owner.clone();
    let mut jobs = app.api.feed.subscribe();
    let mut ping = tokio::time::interval(Duration::from_secs(20));
    let mut flush = tokio::time::interval(Duration::from_millis(250));
    let mut check = tokio::time::interval(Duration::from_secs(5));
    let mut attached: Option<Attached> = None;
    let mut said = "";
    let mut seen: HashMap<u32, (Value, Value)> = HashMap::new();
    let mut buffers: std::collections::BTreeMap<u32, Vec<Value>> = Default::default();
    let mut ok = send(&mut socket, json!({"type": "hello", "key": key.public(), "kinds": filter.kinds, "clients": filter.clients})).await;
    let mut attach_due = true;
    while ok {
        if attach_due {
            attach_due = false;
            let link = app.bot.linked(&owner);
            let state = match &link {
                None => "not_linked",
                Some(l) => match Feed::open(&app, &l.session).await {
                    Ok(feed) => {
                        let local = app.sessions.lock().unwrap().get(&l.session).cloned();
                        if let Some(s) = &local {
                            *s.sockets.lock().unwrap() += 1;
                            s.touch();
                        }
                        attached = Some(Attached { sid: l.session.clone(), feed, local });
                        "active"
                    }
                    Err(_) => "ended",
                },
            };
            if state != said {
                said = state;
                ok = send(&mut socket, json!({"type": "session", "state": state})).await;
            }
            if let (Some(a), true) = (&attached, ok) {
                let rove = bot::SessionRove { app: app.clone(), sid: a.sid.clone(), quiet: false };
                let list = rove.call("instances_list", json!({})).await.ok().and_then(|v| v.as_array().cloned()).unwrap_or_default();
                let views: Vec<Value> = list.iter().map(|v| public_client(&app, Some(&a.sid), v)).collect();
                seen = views.iter().filter_map(|c| Some((c["id"].as_u64()? as u32, (signature(c), c.clone())))).collect();
                if filter.wants("client") {
                    let shown: Vec<&Value> = views.iter().filter(|c| filter.client(c["id"].as_u64().unwrap_or(0) as u32)).collect();
                    ok = send(&mut socket, json!({"type": "clients", "clients": shown})).await;
                }
            }
            continue;
        }
        let sid = attached.as_ref().map(|a| a.sid.clone());
        tokio::select! {
            event = async {
                match attached.as_mut() {
                    Some(a) => a.feed.next().await,
                    None => std::future::pending().await,
                }
            } => match event {
                None => {
                    if let Some(a) = attached.take() {
                        a.detach();
                    }
                    said = "ended";
                    ok = send(&mut socket, json!({"type": "session", "state": "ended"})).await;
                }
                Some((name, payload)) => match name.as_str() {
                    "rove://instances" => {
                        let views: Vec<Value> = payload.as_array().into_iter().flatten().map(|v| public_client(&app, sid.as_deref(), v)).collect();
                        let mut now: HashMap<u32, (Value, Value)> = HashMap::new();
                        for c in views {
                            let id = c["id"].as_u64().unwrap_or(0) as u32;
                            let sig = signature(&c);
                            let change = match seen.get(&id) {
                                None => Some("added"),
                                Some((old, prev)) if *old != sig => Some(if prev["ended_at"].is_null() && !c["ended_at"].is_null() { "ended" } else { "updated" }),
                                _ => None,
                            };
                            if let (Some(change), true, true) = (change, filter.wants("client"), filter.client(id)) {
                                ok = ok && send(&mut socket, json!({"type": "client", "change": change, "client": c})).await;
                            }
                            now.insert(id, (sig, c));
                        }
                        for (id, (_, c)) in seen.iter().filter(|(id, _)| !now.contains_key(id)) {
                            if filter.wants("client") && filter.client(*id) {
                                ok = ok && send(&mut socket, json!({"type": "client", "change": "removed", "client": c})).await;
                            }
                        }
                        seen = now;
                    }
                    "rove://logs" if filter.wants("output") => {
                        for l in payload.as_array().into_iter().flatten() {
                            let client = l["instance"].as_u64().unwrap_or(0) as u32;
                            if !filter.client(client) || matches!(l["level"].as_str(), Some("input")) {
                                continue;
                            }
                            if let Some(mut line) = public_line(&app, sid.as_deref(), l) {
                                if let Some(o) = line.as_object_mut() {
                                    o.remove("client");
                                }
                                buffers.entry(client).or_default().push(line);
                            }
                        }
                    }
                    "rove://batch" if filter.wants("batch") => {
                        ok = send(&mut socket, json!({"type": "batch", "batch": payload})).await;
                    }
                    "rove://lagged" => {
                        ok = send(&mut socket, json!({"type": "gap"})).await;
                    }
                    _ => {}
                },
            },
            job = jobs.recv() => match job {
                Ok((who, event)) if who == owner && filter.wants("job") => {
                    let mine = event["job"]["clients"].as_array().into_iter().flatten().any(|c| filter.client(c["client"].as_u64().unwrap_or(0) as u32));
                    if mine {
                        ok = send(&mut socket, event).await;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => ok = send(&mut socket, json!({"type": "gap"})).await,
                _ => {}
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(Message::Text(text))) => {
                    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                    if v["type"] == "ping" || text.trim() == "ping" {
                        // An explicit ping is a use of the session, like an API call.
                        if let Some(s) = attached.as_ref().and_then(|a| a.local.clone()) {
                            s.touch();
                        }
                        ok = send(&mut socket, json!({"type": "pong"})).await;
                    }
                }
                Some(Ok(_)) => {}
            },
            _ = flush.tick() => {
                for (client, lines) in std::mem::take(&mut buffers) {
                    let dropped = lines.len().saturating_sub(500);
                    let lines: Vec<Value> = lines.into_iter().skip(dropped).collect();
                    let mut m = json!({"type": "output", "client": client, "lines": lines});
                    if dropped > 0 {
                        m["dropped"] = json!(dropped);
                    }
                    ok = ok && send(&mut socket, m).await;
                }
            }
            _ = ping.tick() => {
                ok = matches!(tokio::time::timeout(Duration::from_secs(10), socket.send(Message::Ping(Vec::new()))).await, Ok(Ok(())));
            }
            _ = check.tick() => {
                if !app.api.still_valid(&key.id) {
                    let _ = send(&mut socket, json!({"type": "closing", "reason": "revoked"})).await;
                    break;
                }
                // Follow the session the person's browser linked last.
                let link = app.bot.linked(&owner).map(|l| l.session);
                if link != sid {
                    if let Some(a) = attached.take() {
                        a.detach();
                    }
                    attach_due = true;
                } else if attached.is_none() {
                    attach_due = true;
                }
            }
        }
    }
    if let Some(a) = attached.take() {
        a.detach();
    }
    let _ = socket.send(Message::Close(None)).await;
}
