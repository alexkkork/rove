//! Tests for the public API, over real HTTP against a whole rove-web App:
//! keys (only hashes on disk), authentication and scopes, rate limits,
//! isolation between people, runs with results and output (a stand-in
//! worker that answers like the real one), the event socket, keep-alive,
//! webhook signatures and address checks, audit logs, the Settings
//! endpoints, and that no answer ever carries a cookie.
use super::jobs::{read_mark, unescape, wrap, Mark};
use super::*;
use futures::{SinkExt, StreamExt};
use reports::discord::DiscordUser;

const ANA: &str = "323456789012345678";
const BEN: &str = "423456789012345678";
const COOKIE: &str = "_|WARNING:-DO-NOT-SHARE-THIS.--Sharing-this-will-allow-someone-to-log-in-as-you-and-to-steal-your-ROBUX-and-items.|_CAFEBABE0123456789SECRETCOOKIEVALUE";

fn temp() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rove-api-test-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A stand-in worker: Luau is ready at once, and each run answers like
/// api_exec.lua would (prints, then the tagged result line).
fn fake_worker(dir: &std::path::Path) -> PathBuf {
    let script = dir.join("fake-worker");
    let body = r#"#!/bin/sh
printf '%s\n' '{"kind":"telemetry","data":{"phase":"sandbox","luau_ready":true}}'
while IFS= read -r line; do
  case "$line" in
    *'"op":"leave"'*) exit 0 ;;
    *'"op":"execute"'*)
      job=$(printf '%s' "$line" | sed -n 's/.*JOB, SOURCE = \\"\(job_[0-9a-f]*\)\\".*/\1/p')
      case "$line" in
        *TRIGGER_BOOM*) printf '%s\n' '{"kind":"runtime","reply":{"output":"before the error\n@@rove-api@@ '"$job"' error script:1:%20boom","error":"script:1: boom"}}' ;;
        *TRIGGER_LEAK*) printf '%s\n' '{"kind":"runtime","reply":{"output":"my cookie is COOKIE\n@@rove-api@@ '"$job"' ok"}}' ;;
        *TRIGGER_SLOW*) printf '%s\n' '{"kind":"runtime","reply":{"output":"started"}}'; (sleep 1; printf '%s\n' '{"kind":"job","reply":{"output":"finished\n@@rove-api@@ '"$job"' ok string:late"}}') & ;;
        *) printf '%s\n' '{"kind":"runtime","reply":{"output":"hello from fake\n@@rove-api@@ '"$job"' ok number:42 string:hi%20there","values":[42,"hi there"]}}' ;;
      esac ;;
  esac
done
"#
    .replace("COOKIE", COOKIE);
    std::fs::write(&script, body).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// A whole rove-web without a listener, with the stand-in worker.
fn test_app() -> Arc<App> {
    // Fields not set below come from the environment's defaults; any that
    // name a folder on disk point into the temp folder instead.
    static ENV: std::sync::Once = std::sync::Once::new();
    ENV.call_once(|| {
        let scratch = std::env::temp_dir().join("rove-api-test-env");
        std::env::set_var("ROVE_WEB_LOGS", scratch.join("session-logs"));
    });
    let dir = temp();
    let reports = reports::Reports::for_tests(&dir.join("reports"));
    let bot = bot::Bot::new(reports.dir());
    let api = Api::new(reports.dir());
    Arc::new(App {
        cfg: Config {
            keep_accounts: None,
            worker: fake_worker(&dir),
            data_root: dir.join("run"),
            profile_root: dir.join("profiles"),
            idle: Duration::from_secs(600),
            max_clients: 20,
            max_clients_per_session: 3,
            max_sessions: 300,
            max_sessions_per_ip: 4,
            max_accounts_per_session: 20,
            origins: vec![],
            peers: vec![],
            owner_vault: None,
            ..Config::from_env()
        },
        rbx: Arc::new(Rbx::for_server()),
        cache: Mutex::new(HashMap::new()),
        pending: tokio::sync::Mutex::new(HashMap::new()),
        sessions: Mutex::new(HashMap::new()),
        created: Mutex::new(HashMap::new()),
        reports,
        bot,
        public_limit: PublicLimit::new(100),
        owner: None,
        owner_session: Mutex::new(None),
        api,
    })
}

/// Serves the API routes on a free local port; its base address.
async fn serve(app: &Arc<App>) -> String {
    let router = routes().with_state(app.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>()).await;
    });
    format!("http://{addr}")
}

/// A session for `owner`, linked as the web app would, with one account.
fn linked_session(app: &Arc<App>, owner: &str, n: u8) -> Arc<Session> {
    let (s, _) = app.create_session(IpAddr::from([10, 9, 0, n]), None, None).unwrap();
    s.vault.lock().unwrap().accounts.push(vault::Account {
        id: format!("acct-{n}"),
        user_id: 1000 + n as u64,
        name: format!("player{n}"),
        display_name: format!("Player {n}"),
        alias: if n == 1 { "Main".into() } else { String::new() },
        note: "private note".into(),
        status: "valid".into(),
        cookie: COOKIE.into(),
        ..Default::default()
    });
    app.bot.link(owner, "someone", &s.id).unwrap();
    s
}

fn key(app: &App, owner: &str, scopes: &[&str]) -> String {
    let scopes: Vec<String> = scopes.iter().map(|s| s.to_string()).collect();
    app.api.create_key(owner, "Someone", "test", &scopes).unwrap().0
}

struct Reply {
    status: u16,
    body: Value,
    text: String,
    headers: reqwest::header::HeaderMap,
}

async fn call(method: &str, url: String, key: Option<&str>, body: Option<Value>, ip: &str) -> Reply {
    let client = reqwest::Client::new();
    let mut r = client.request(method.parse().unwrap(), url).header("x-forwarded-for", ip);
    if let Some(k) = key {
        r = r.bearer_auth(k);
    }
    if let Some(b) = body {
        r = r.json(&b);
    }
    let resp = r.send().await.unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let text = resp.text().await.unwrap();
    Reply { status, body: serde_json::from_str(&text).unwrap_or(Value::Null), text, headers }
}

async fn get(base: &str, path: &str, key: &str) -> Reply {
    call("GET", format!("{base}{path}"), Some(key), None, "203.0.113.1").await
}

async fn post(base: &str, path: &str, key: &str, body: Value) -> Reply {
    call("POST", format!("{base}{path}"), Some(key), Some(body), "203.0.113.1").await
}

/// Starts a sandbox in `s` and waits until its Luau is ready.
async fn sandbox(app: &Arc<App>, s: &Arc<Session>) -> u32 {
    let request = json!({"accounts": [], "sandbox": 1, "target": {}, "server_mode": "any", "stagger_seconds": 0,
        "options": {"lightweight": true, "physics": false, "lua_memory_mib": 64, "minutes": 2, "auto_rejoin": false, "endless": false}});
    let before: Vec<u32> = s.manager.views().iter().map(|v| v.id).collect();
    dispatch(app, s, "launch", json!({"request": request})).await.unwrap();
    for _ in 0..100 {
        if let Some(v) = s.manager.views().into_iter().find(|v| !before.contains(&v.id) && v.luau_ready) {
            return v.id;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the stand-in sandbox didn't start");
}

// ---------- keys ----------

#[test]
fn keys_are_kept_only_as_hashes_in_private_files() {
    let app = test_app();
    let (token, key) = app.api.create_key(ANA, "Ana", "my bot", &["read".into(), "execute".into()]).unwrap();
    assert!(token.starts_with("rove_") && token.len() == 5 + 12 + 1 + 43, "{token}");
    assert_eq!(keys::parse(&token), Some(key.id.as_str()));
    let file = app.api.dir.join("keys").join(format!("{}.json", key.id));
    let stored = std::fs::read_to_string(&file).unwrap();
    let secret = token.rsplit('_').next().unwrap();
    assert!(!stored.contains(&token) && !stored.contains(secret), "the key itself is never stored");
    assert!(stored.contains(&app.api.hash_key(&token)));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::metadata(app.api.dir.join("keys")).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(std::fs::metadata(app.api.dir.join("pepper.key")).unwrap().permissions().mode() & 0o777, 0o600);
    // The hash depends on the pepper: the same key under another pepper doesn't match.
    let other = Api::new(&temp());
    assert_ne!(other.hash_key(&token), app.api.hash_key(&token));

    assert_eq!(app.api.lookup(&token).unwrap().owner, ANA);
    let mut wrong = token.clone();
    wrong.pop();
    wrong.push(if token.ends_with('A') { 'B' } else { 'A' });
    assert!(app.api.lookup(&wrong).is_none(), "one character off is refused");
    assert!(app.api.lookup("rove_../../etc_passwd").is_none());
    assert!(app.api.lookup(&format!("{token}x")).is_none());

    // Scopes, names and the five-key limit.
    assert!(app.api.create_key(ANA, "Ana", "x", &[]).is_err());
    assert!(app.api.create_key(ANA, "Ana", "x", &["admin".into()]).is_err());
    assert!(app.api.create_key(ANA, "Ana", " ", &["read".into()]).is_err());
    for n in 0..4 {
        app.api.create_key(ANA, "Ana", &format!("k{n}"), &["read".into()]).unwrap();
    }
    assert!(app.api.create_key(ANA, "Ana", "sixth", &["read".into()]).unwrap_err().contains("5 keys"));
    assert!(app.api.create_key(BEN, "Ben", "his", &["read".into()]).is_ok(), "the limit is per person");

    // Revoking: only the owner, and the key stops working at once.
    assert!(app.api.revoke(BEN, &key.id).is_err());
    app.api.revoke(ANA, &key.id).unwrap();
    assert!(app.api.lookup(&token).is_none());
    assert!(!file.exists());
}

#[test]
fn audit_logs_keep_seven_days_and_no_bodies() {
    let app = test_app();
    let (_, key) = app.api.create_key(ANA, "Ana", "k", &["read".into()]).unwrap();
    app.api.record_use(&key, "GET /clients", 200);
    app.api.record_use(&key, "POST /execute", 403);
    let entries = app.api.audit_of(&key.id, 10);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["e"], "POST /execute");
    assert_eq!(entries[0]["ok"], false);
    assert_eq!(entries[1]["s"], 200);
    assert_eq!(entries[0].as_object().unwrap().len(), 4, "time, endpoint, status, ok: nothing else");
    assert_eq!(app.api.last_used(&key.id)["endpoint"], "GET /clients");
    // An old day goes; so does everything of a key that's gone.
    let dir = app.api.dir.join("audit").join(&key.id);
    let old_day = util::now_ms() / 86_400_000 - 8;
    std::fs::write(dir.join(format!("{old_day}.jsonl")), "{}\n").unwrap();
    app.api.prune_audit();
    assert!(!dir.join(format!("{old_day}.jsonl")).exists());
    assert_eq!(app.api.audit_of(&key.id, 10).len(), 2);
    app.api.revoke(ANA, &key.id).unwrap();
    assert!(!dir.exists());
}

// ---------- auth, scopes, limits ----------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_need_a_valid_key_with_the_right_scope() {
    let app = test_app();
    let base = serve(&app).await;
    let reader = key(&app, ANA, &["read"]);

    let none = call("GET", format!("{base}/api/v1/clients"), None, None, "203.0.113.9").await;
    assert_eq!((none.status, none.body["error"]["code"].as_str()), (401, Some("unauthorized")));
    let junk = call("GET", format!("{base}/api/v1/clients"), Some("rove_nope"), None, "203.0.113.9").await;
    assert_eq!(junk.status, 401);

    // Valid, but no session linked yet.
    let unlinked = get(&base, "/api/v1/clients", &reader).await;
    assert_eq!((unlinked.status, unlinked.body["error"]["code"].as_str()), (409, Some("not_linked")));
    let s = linked_session(&app, ANA, 1);
    let listed = get(&base, "/api/v1/clients", &reader).await;
    assert_eq!(listed.status, 200, "{}", listed.text);
    assert_eq!(listed.body["clients"], json!([]));
    assert_eq!(listed.headers["cache-control"], "no-store");

    let denied = post(&base, "/api/v1/execute", &reader, json!({"source": "print(1)", "clients": "all"})).await;
    assert_eq!((denied.status, denied.body["error"]["code"].as_str()), (403, Some("missing_scope")));
    assert_eq!(post(&base, "/api/v1/clients", &reader, json!({"sandbox": true})).await.status, 403);
    assert_eq!(get(&base, "/api/v1/accounts", &reader).await.status, 403);

    let status = get(&base, "/api/v1/status", &reader).await;
    assert_eq!(status.status, 200);
    assert_eq!(status.body["session"]["active"], true);
    assert_eq!(status.body["user"]["discord_id"], ANA);
    assert_eq!(status.body["key"]["scopes"], json!(["read"]));

    assert_eq!(get(&base, "/api/v1/nothing-here", &reader).await.body["error"]["code"], "not_found");

    // A session that has ended: the API says so (and forgets the link).
    app.sessions.lock().unwrap().remove(&s.id);
    s.end();
    let ended = get(&base, "/api/v1/clients", &reader).await;
    assert_eq!((ended.status, ended.body["error"]["code"].as_str()), (409, Some("session_ended")));
    assert!(app.bot.linked(ANA).is_none());

    // The audit log saw every authenticated request.
    let id = keys::parse(&reader).unwrap();
    assert!(app.api.audit_of(id, 50).iter().any(|e| e["e"] == "POST /execute" && e["s"] == 403));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rate_limits_answer_429_with_retry_after() {
    let app = test_app();
    let base = serve(&app).await;
    linked_session(&app, ANA, 1);
    let k = key(&app, ANA, &["read"]);
    let mut limited = None;
    for n in 0..40 {
        let r = get(&base, "/api/v1/clients", &k).await;
        if r.status == 429 {
            limited = Some((n, r));
            break;
        }
    }
    let (n, r) = limited.expect("a burst of 40 is limited");
    assert!((30..=33).contains(&n), "the burst is 30 a key (limited at request {n})");
    assert_eq!(r.body["error"]["code"], "rate_limited");
    assert!(r.headers["retry-after"].to_str().unwrap().parse::<u64>().unwrap() >= 1);

    // Wrong keys: 20 tries per address in 5 minutes, then even a good key waits.
    for _ in 0..20 {
        call("GET", format!("{base}/api/v1/clients"), Some("rove_aaaaaaaaaaaa_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"), None, "198.51.100.7").await;
    }
    let fresh = key(&app, ANA, &["read"]);
    let blocked = call("GET", format!("{base}/api/v1/clients"), Some(&fresh), None, "198.51.100.7").await;
    assert_eq!(blocked.status, 429);
    assert_eq!(call("GET", format!("{base}/api/v1/clients"), Some(&fresh), None, "198.51.100.8").await.status, 200, "other addresses are fine");
}

// ---------- isolation ----------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_key_reaches_only_its_own_persons_session() {
    let app = test_app();
    let base = serve(&app).await;
    let _ana = linked_session(&app, ANA, 1);
    let ben = linked_session(&app, BEN, 2);
    let bens_client = sandbox(&app, &ben).await;
    let ana_key = key(&app, ANA, &["read", "control", "execute", "accounts"]);
    let ben_key = key(&app, BEN, &["read", "execute"]);

    assert_eq!(get(&base, "/api/v1/clients", &ana_key).await.body["clients"], json!([]));
    assert_eq!(get(&base, "/api/v1/clients", &ben_key).await.body["clients"].as_array().unwrap().len(), 1);
    let path = format!("/api/v1/clients/{bens_client}");
    assert_eq!(get(&base, &path, &ana_key).await.status, 404);
    assert_eq!(post(&base, &format!("{path}/stop"), &ana_key, json!({})).await.status, 404);
    let run = post(&base, "/api/v1/execute", &ana_key, json!({"source": "print(1)", "clients": [bens_client]})).await;
    assert_eq!((run.status, run.body["error"]["code"].as_str()), (404, Some("client_not_found")));
    let run = post(&base, "/api/v1/execute", &ana_key, json!({"source": "print(1)", "clients": "all"})).await;
    assert_eq!(run.body["error"]["code"], "no_clients");
    assert!(ben.manager.views()[0].ended_at.is_none(), "Ben's client is untouched");

    // Ben's job can't be read with Ana's key.
    let bens_run = post(&base, "/api/v1/execute", &ben_key, json!({"source": "print(1)", "clients": "all"})).await;
    assert_eq!(bens_run.status, 200, "{}", bens_run.text);
    let job = bens_run.body["job"].as_str().unwrap();
    assert_eq!(get(&base, &format!("/api/v1/jobs/{job}"), &ana_key).await.status, 404);
    assert_eq!(get(&base, &format!("/api/v1/jobs/{job}"), &ben_key).await.status, 200);

    // Ana's accounts are hers; Ben's never show.
    let accounts = get(&base, "/api/v1/accounts", &ana_key).await;
    assert_eq!(accounts.body["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(accounts.body["accounts"][0]["user_name"], "player1");
}

// ---------- no cookies, ever ----------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_returns_a_cookie() {
    let app = test_app();
    let base = serve(&app).await;
    let s = linked_session(&app, ANA, 1);
    let id = sandbox(&app, &s).await;
    let all = key(&app, ANA, &["read", "control", "execute", "accounts"]);
    let secret_part = "CAFEBABE0123456789SECRETCOOKIEVALUE";

    let run = post(&base, "/api/v1/execute", &all, json!({"source": "-- TRIGGER_LEAK", "clients": [id]})).await;
    assert_eq!(run.status, 200, "{}", run.text);
    assert_eq!(run.body["clients"][0]["output"][0]["text"], "my cookie is [hidden]");
    for path in ["/api/v1/accounts", "/api/v1/clients", "/api/v1/status", "/api/v1/logs?limit=1000", &format!("/api/v1/clients/{id}")] {
        let r = get(&base, path, &all).await;
        assert_eq!(r.status, 200, "{path}: {}", r.text);
        assert!(!r.text.contains(secret_part) && !r.text.contains("WARNING:-DO-NOT-SHARE"), "{path} leaked a cookie: {}", r.text);
        assert!(!r.text.contains("private note"), "{path}: account notes stay in the app");
    }
    let accounts = get(&base, "/api/v1/accounts", &all).await;
    let a = &accounts.body["accounts"][0];
    assert_eq!(a["label"], "Main");
    assert!(a.get("cookie").is_none() && a.get("note").is_none());
    let job = get(&base, &format!("/api/v1/jobs/{}", run.body["job"].as_str().unwrap()), &all).await;
    assert!(!job.text.contains(secret_part));
    // The bot's redaction catches a cookie even from a session that isn't ours.
    assert!(!scrub_for(&app, None, &format!("x {COOKIE} y")).contains(secret_part));
}

// ---------- running Luau ----------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn runs_return_results_and_output_without_the_result_line() {
    let app = test_app();
    let base = serve(&app).await;
    let s = linked_session(&app, ANA, 1);
    let id = sandbox(&app, &s).await;
    let k = key(&app, ANA, &["read", "execute"]);

    let ok = post(&base, "/api/v1/execute", &k, json!({"source": "print('hi')\nreturn 42, 'hi there'", "clients": "all"})).await;
    assert_eq!(ok.status, 200, "{}", ok.text);
    assert_eq!(ok.body["state"], "done");
    let c = &ok.body["clients"][0];
    assert_eq!(c["client"], id);
    assert_eq!(c["status"], "ok");
    assert_eq!(c["values"], json!([{"type": "number", "value": "42"}, {"type": "string", "value": "hi there"}]));
    let texts: Vec<&str> = c["output"].as_array().unwrap().iter().filter_map(|l| l["text"].as_str()).collect();
    assert_eq!(texts, vec!["hello from fake"]);

    let failed = post(&base, "/api/v1/execute", &k, json!({"source": "error('TRIGGER_BOOM')", "clients": [id]})).await;
    let c = &failed.body["clients"][0];
    assert_eq!((c["status"].as_str(), c["error"].as_str()), (Some("error"), Some("script:1: boom")));
    assert!(c["output"].as_array().unwrap().iter().any(|l| l["text"] == "before the error"));

    // Slow: the sync wait ends first (202), the job finishes later.
    let slow = post(&base, "/api/v1/execute", &k, json!({"source": "-- TRIGGER_SLOW", "clients": [id], "timeout": 0.2})).await;
    assert_eq!(slow.status, 202, "{}", slow.text);
    assert_eq!(slow.body["state"], "running");
    let job = slow.body["job"].as_str().unwrap().to_owned();
    let mut done = Value::Null;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let r = get(&base, &format!("/api/v1/jobs/{job}"), &k).await;
        if r.status == 200 {
            done = r.body;
            break;
        }
    }
    assert_eq!(done["clients"][0]["values"], json!([{"type": "string", "value": "late"}]));
    let texts: Vec<&str> = done["clients"][0]["output"].as_array().unwrap().iter().filter_map(|l| l["text"].as_str()).collect();
    assert_eq!(texts, vec!["started", "finished"]);

    // Async from the start.
    let queued = post(&base, "/api/v1/execute", &k, json!({"source": "return 1", "clients": "all", "wait": false})).await;
    assert_eq!(queued.status, 202);

    // The result lines never reach the console or the log endpoint.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!s.manager.logs(None, 5000).iter().any(|l| l.text.contains(instances::API_MARK)));
    let logs = get(&base, "/api/v1/logs?limit=1000", &k).await;
    let lines = logs.body["lines"].as_array().unwrap();
    assert!(lines.iter().any(|l| l["text"] == "hello from fake"));
    assert!(!logs.text.contains("@@rove-api@@"));
    // Paging: after the last seq there's nothing new.
    let next = logs.body["next"].as_u64().unwrap();
    assert_eq!(get(&base, &format!("/api/v1/logs?after={next}"), &k).await.body["lines"], json!([]));

    // Bad requests.
    assert_eq!(post(&base, "/api/v1/execute", &k, json!({"source": "  ", "clients": "all"})).await.status, 400);
    assert_eq!(post(&base, "/api/v1/execute", &k, json!({"source": "x"})).await.status, 400);
    let not_json = call("POST", format!("{base}/api/v1/execute"), Some(&k), None, "203.0.113.1").await;
    assert_eq!(not_json.status, 400);
}

#[test]
fn result_lines_are_read_exactly() {
    assert_eq!(unescape("a%20b%25c%0Ad"), "a b%c\nd");
    assert_eq!(unescape("100%"), "100%");
    assert_eq!(read_mark("job_1", "@@rove-api@@ job_1 ok number:1 string:a%20b nil:nil"), Some(Mark::Ok(vec![
        json!({"type": "number", "value": "1"}), json!({"type": "string", "value": "a b"}), json!({"type": "nil", "value": "nil"}),
    ])));
    assert_eq!(read_mark("job_1", "@@rove-api@@ job_1 ok "), Some(Mark::Ok(vec![])));
    assert_eq!(read_mark("job_1", "@@rove-api@@ job_1 compile_error script:1:%20bad"), Some(Mark::Error("script:1: bad".into())));
    assert_eq!(read_mark("job_1", "@@rove-api@@ job_2 ok"), None, "another job's line");
    assert_eq!(read_mark("job_1", "@@rove-api@@ job_10 ok"), None);
    assert_eq!(read_mark("job_1", "print @@rove-api@@ job_1 ok"), None);
    // The script sent: the console shows the first line; the source is a quoted string.
    let w = wrap("job_1", "print(\"]]\")\nreturn 1");
    assert!(w.starts_with("-- API: print(\"]]\")\nlocal JOB, SOURCE = \"job_1\", "));
    assert!(w.contains("loadstring") && w.contains("@@rove-api@@ "));
}

// ---------- events and keep-alive ----------

type TestSocket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The next JSON message on a test socket.
async fn next(ws: &mut TestSocket) -> Value {
    loop {
        match tokio::time::timeout(Duration::from_secs(8), ws.next()).await {
            Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Text(t)))) => return serde_json::from_str::<Value>(&t).unwrap(),
            Ok(Some(Ok(_))) => continue,
            other => panic!("socket ended: {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_event_socket_streams_and_keeps_the_session_alive() {
    let app = test_app();
    let base = serve(&app).await;
    let s = linked_session(&app, ANA, 1);
    let k = key(&app, ANA, &["read", "execute"]);
    let ws_url = format!("{}/api/v1/events?token={k}&kinds=client,output,job", base.replacen("http", "ws", 1));
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url.as_str()).await.unwrap();
    let hello = next(&mut ws).await;
    assert_eq!(hello["type"], "hello");
    let session = next(&mut ws).await;
    assert_eq!((session["type"].as_str(), session["state"].as_str()), (Some("session"), Some("active")));
    assert_eq!(next(&mut ws).await["type"], "clients", "then every client");
    // Counted like an open tab.
    assert_eq!(*s.sockets.lock().unwrap(), 1);

    let id = sandbox(&app, &s).await;
    let r = post(&base, "/api/v1/execute", &k, json!({"source": "print(1)", "clients": [id]})).await;
    assert_eq!(r.status, 200);
    let mut kinds = HashSet::new();
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && !(kinds.contains("client") && kinds.contains("output") && kinds.contains("job")) {
        let m = next(&mut ws).await;
        let kind = m["type"].as_str().unwrap_or("").to_owned();
        if kind == "output" {
            assert!(!m.to_string().contains("@@rove-api@@"));
        }
        if kind == "job" {
            assert_eq!(m["job"]["clients"][0]["status"], "ok");
        }
        kinds.insert(kind);
    }
    assert!(kinds.contains("client") && kinds.contains("output") && kinds.contains("job"), "{kinds:?}");

    // An explicit ping is a use of the session.
    *s.last_seen.lock().unwrap() = Instant::now() - Duration::from_secs(900);
    ws.send(tokio_tungstenite::tungstenite::Message::Text(r#"{"type":"ping"}"#.into())).await.unwrap();
    loop {
        if next(&mut ws).await["type"] == "pong" {
            break;
        }
    }
    assert!(s.last_seen.lock().unwrap().elapsed() < Duration::from_secs(5));

    // Revoking the key closes the socket within seconds.
    app.api.revoke(ANA, keys::parse(&k).unwrap()).unwrap();
    let mut closing = false;
    for _ in 0..200 {
        match tokio::time::timeout(Duration::from_secs(8), ws.next()).await {
            Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Text(t)))) if t.contains("\"closing\"") => {
                closing = true;
                break;
            }
            Ok(Some(Ok(_))) => continue,
            _ => break,
        }
    }
    assert!(closing, "the socket says why it closes");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(*s.sockets.lock().unwrap(), 0, "no longer counted once closed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api_calls_keep_the_session_alive_and_webhook_watching_does_not() {
    let app = test_app();
    let base = serve(&app).await;
    let s = linked_session(&app, ANA, 1);
    let k = key(&app, ANA, &["read"]);
    let long_ago = Instant::now() - Duration::from_secs(900);

    *s.last_seen.lock().unwrap() = long_ago;
    assert_eq!(get(&base, "/api/v1/clients", &k).await.status, 200);
    assert!(s.last_seen.lock().unwrap().elapsed() < Duration::from_secs(5), "an API call is a visit");

    // A webhook for client changes: the leader reads quietly.
    std::fs::create_dir_all(app.api.dir.join("hooks")).unwrap();
    util::write_json(&app.api.dir.join("hooks").join("wh_0123456789a.json"), &json!({"id": "wh_0123456789a", "owner": ANA,
        "url": "https://example.com/hook", "secret": "s".repeat(20), "events": ["client"], "clients": [], "created": 1})).unwrap();
    *s.last_seen.lock().unwrap() = long_ago;
    hooks::watch(&app).await;
    hooks::watch(&app).await;
    assert!(app.api.hooks_seen(ANA), "the watcher looked at Ana's clients");
    assert!(s.last_seen.lock().unwrap().elapsed() > Duration::from_secs(800), "watching never keeps a session alive");
    // ...so an abandoned session still ends on time.
    app.reap();
    assert!(!app.sessions.lock().unwrap().contains_key(&s.id));
}

// ---------- webhooks ----------

/// HMAC-SHA256 written out from SHA-256, to check ring's against.
fn hmac_by_hand(key: &[u8], message: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let inner: Vec<u8> = k.iter().map(|b| b ^ 0x36).collect();
    let outer: Vec<u8> = k.iter().map(|b| b ^ 0x5c).collect();
    let i = Sha256::new().chain_update(&inner).chain_update(message).finalize();
    Sha256::new().chain_update(&outer).chain_update(i).finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn webhook_signatures_are_hmac_of_timestamp_and_body() {
    let body = br#"{"type":"ping"}"#;
    let sig = hooks::signature("whsec_test_secret_123", 1700000000, body);
    assert_eq!(sig, format!("v1={}", hmac_by_hand(b"whsec_test_secret_123", b"1700000000.{\"type\":\"ping\"}")));
    // RFC 4231 test case 2.
    assert_eq!(hmac_by_hand(b"Jefe", b"what do ya want for nothing?"), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    assert_ne!(hooks::signature("other-secret-0000000", 1700000000, body), sig);
    assert_ne!(hooks::signature("whsec_test_secret_123", 1700000001, body), sig);
}

#[test]
fn webhooks_never_reach_private_addresses() {
    for ip in ["127.0.0.1", "10.1.2.3", "172.16.0.1", "192.168.1.1", "169.254.169.254", "100.64.0.1", "0.0.0.0", "255.255.255.255",
        "224.0.0.1", "198.18.0.1", "192.0.0.8", "240.0.0.1", "::1", "::", "fc00::1", "fd12:3456::1", "fe80::1", "::ffff:127.0.0.1",
        "::ffff:10.0.0.1", "64:ff9b::7f00:1", "2002:7f00:1::1", "::127.0.0.1", "2001:db8::1", "ff02::1"] {
        assert!(!hooks::public_ip(ip.parse().unwrap()), "{ip} is not public");
    }
    for ip in ["8.8.8.8", "1.1.1.1", "149.28.67.232", "2606:4700:4700::1111", "2a00:1450::1"] {
        assert!(hooks::public_ip(ip.parse().unwrap()), "{ip} is public");
    }
    for bad in ["http://example.com/x", "https://localhost/x", "https://127.0.0.1/x", "https://[::1]/x", "https://10.0.0.5:8443/x",
        "https://user:pw@example.com/x", "https://metadata.google.internal/x", "https://printer.local/x", "https://intranet/x",
        "ftp://example.com", "not a url", "https://169.254.169.254/latest/meta-data"] {
        assert!(hooks::check_url(bad).is_err(), "{bad} is refused");
    }
    assert!(hooks::check_url("https://example.com/hooks/rove?x=1").is_ok());
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        assert!(hooks::resolve_public(&url::Url::parse("https://10.0.0.1/x").unwrap()).await.is_err());
        assert!(hooks::resolve_public(&url::Url::parse("https://[fd00::1]/x").unwrap()).await.is_err());
        assert!(hooks::resolve_public(&url::Url::parse("https://8.8.8.8/x").unwrap()).await.is_ok());
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn webhook_endpoints_check_addresses_limits_and_owners() {
    let app = test_app();
    let base = serve(&app).await;
    linked_session(&app, ANA, 1);
    linked_session(&app, BEN, 2);
    let ana = key(&app, ANA, &["read"]);
    let ben = key(&app, BEN, &["read"]);
    for url in ["http://8.8.8.8/x", "https://127.0.0.1/x", "https://192.168.0.10/hook"] {
        let r = post(&base, "/api/v1/webhooks", &ana, json!({"url": url})).await;
        assert_eq!(r.status, 400, "{url}: {}", r.text);
    }
    let bad_event = post(&base, "/api/v1/webhooks", &ana, json!({"url": "https://8.8.8.8/x", "events": ["output"]})).await;
    assert_eq!(bad_event.status, 400);
    let made = post(&base, "/api/v1/webhooks", &ana, json!({"url": "https://8.8.8.8/hook", "events": ["job"]})).await;
    assert_eq!(made.status, 201, "{}", made.text);
    let id = made.body["webhook"]["id"].as_str().unwrap().to_owned();
    let secret = made.body["webhook"]["secret"].as_str().unwrap().to_owned();
    assert!(secret.starts_with("whsec_"), "a made-up secret is shown once");
    let listed = get(&base, "/api/v1/webhooks", &ana).await;
    assert!(!listed.text.contains(&secret), "never shown again");
    assert_eq!(listed.body["webhooks"].as_array().unwrap().len(), 1);
    assert_eq!(get(&base, "/api/v1/webhooks", &ben).await.body["webhooks"], json!([]));
    let theirs = call("DELETE", format!("{base}/api/v1/webhooks/{id}"), Some(&ben), None, "203.0.113.1").await;
    assert_eq!(theirs.status, 404);
    let mine = call("DELETE", format!("{base}/api/v1/webhooks/{id}"), Some(&ana), None, "203.0.113.1").await;
    assert_eq!(mine.status, 204);
    for n in 0..5 {
        let r = post(&base, "/api/v1/webhooks", &ana, json!({"url": format!("https://8.8.8.8/{n}"), "secret": "x".repeat(16)})).await;
        assert_eq!(r.status, 201);
        assert!(r.body["webhook"].get("secret").is_none(), "a secret you chose isn't echoed");
    }
    assert_eq!(post(&base, "/api/v1/webhooks", &ana, json!({"url": "https://8.8.8.8/6"})).await.status, 409);
}

// ---------- the web app's Settings ----------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settings_make_list_and_revoke_keys_with_a_discord_sign_in() {
    let app = test_app();
    let base = serve(&app).await;
    let web = app.reports.discord_session(&DiscordUser { id: ANA.into(), name: "Ana".into(), avatar: String::new() }, "web");
    let desktop = app.reports.discord_session(&DiscordUser { id: ANA.into(), name: "Ana".into(), avatar: String::new() }, "app");
    let rpc = |action: &str, body: Value| {
        let url = format!("{base}/api/keys/{action}");
        async move { call("POST", url, None, Some(body), "203.0.113.5").await }
    };
    assert_eq!(rpc("list", json!({"token": "nope"})).await.body["error"], "signed-out");
    assert_eq!(rpc("list", json!({"token": desktop})).await.status, 403);
    let made = rpc("create", json!({"token": web, "name": "My bot", "scopes": ["execute", "read"]})).await;
    assert_eq!(made.body["ok"], true, "{}", made.text);
    let token = made.body["data"]["key"].as_str().unwrap().to_owned();
    assert!(token.starts_with("rove_"));
    assert_eq!(made.body["data"]["created"]["scopes"], json!(["read", "execute"]), "scopes in their usual order");
    let listed = rpc("list", json!({"token": web})).await;
    assert!(!listed.text.contains(&token), "the key is shown once, when made");
    assert_eq!(listed.body["data"]["keys"].as_array().unwrap().len(), 1);
    assert_eq!(listed.body["data"]["linked"], false);
    let id = listed.body["data"]["keys"][0]["id"].as_str().unwrap().to_owned();

    // Use it, then see it in the audit and "last used".
    linked_session(&app, ANA, 1);
    assert_eq!(get(&base, "/api/v1/status", &token).await.status, 200);
    let listed = rpc("list", json!({"token": web})).await;
    assert_eq!(listed.body["data"]["keys"][0]["last_used"]["endpoint"], "GET /status");
    let audit = rpc("audit", json!({"token": web, "id": id})).await;
    assert_eq!(audit.body["data"]["entries"][0]["e"], "GET /status");

    // Someone else can't see or revoke it.
    let ben = app.reports.discord_session(&DiscordUser { id: BEN.into(), name: "Ben".into(), avatar: String::new() }, "web");
    assert_eq!(rpc("list", json!({"token": ben})).await.body["data"]["keys"], json!([]));
    assert_eq!(rpc("revoke", json!({"token": ben, "id": id})).await.body["ok"], false);
    assert_eq!(rpc("audit", json!({"token": ben, "id": id})).await.status, 404);

    let revoked = rpc("revoke", json!({"token": web, "id": id})).await;
    assert_eq!(revoked.body["data"]["keys"], json!([]));
    assert_eq!(get(&base, "/api/v1/status", &token).await.status, 401);
}

impl Api {
    #[cfg(test)]
    fn hooks_seen(&self, owner: &str) -> bool {
        self.hooks.seen_for(owner)
    }
}

// ---------- load tests ----------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "load testing is switched off; its API routes are not mounted"]
async fn load_tests_need_control_and_execute_and_keep_the_caps() {
    let app = test_app();
    let base = serve(&app).await;
    let s = linked_session(&app, ANA, 1);
    s.vault.lock().unwrap().accounts.push(vault::Account {
        id: "acct-bot".into(),
        user_id: 2001,
        name: "bot1".into(),
        display_name: "Bot 1".into(),
        status: "valid".into(),
        cookie: COOKIE.into(),
        ..Default::default()
    });
    let body = json!({"place_id": 126163313347522u64, "creator_account": "Main", "accounts": ["bot1"], "bots": 1, "minutes": 5});
    // control alone isn't enough: bots run Luau.
    let control = key(&app, ANA, &["control"]);
    let r = post(&base, "/api/v1/loadtests", &control, body.clone()).await;
    assert_eq!(r.status, 403, "{}", r.text);
    assert!(r.text.contains("execute"));
    let read = key(&app, ANA, &["read"]);
    assert_eq!(post(&base, "/api/v1/loadtests", &read, body.clone()).await.status, 403);
    let both = key(&app, ANA, &["control", "execute", "read"]);
    // This server allows 3 clients per person: 3 bots at most, said before Roblox is asked anything.
    let mut too_many = body.clone();
    too_many["bots"] = json!(4);
    too_many["accounts"] = json!("all");
    let r = post(&base, "/api/v1/loadtests", &both, too_many).await;
    assert_eq!(r.status, 422, "{}", r.text);
    assert!(r.body["error"]["message"].as_str().unwrap().contains("At most 3 bots"), "{}", r.text);
    let mut long = body.clone();
    long["minutes"] = json!(31);
    assert_eq!(post(&base, "/api/v1/loadtests", &both, long).await.status, 422);
    // The creator account never plays: naming it as the only bot leaves none.
    let mut only_creator = body.clone();
    only_creator["accounts"] = json!(["Main"]);
    let r = post(&base, "/api/v1/loadtests", &both, only_creator).await;
    assert_eq!(r.status, 422, "{}", r.text);
    assert!(r.text.contains("not the creator account"), "{}", r.text);
    let r = post(&base, "/api/v1/loadtests", &both, json!({"creator_account": "Main", "accounts": ["nobody"], "place_id": 1, "bots": 1, "minutes": 1})).await;
    assert_eq!(r.status, 404, "{}", r.text);
    // Nothing running, nothing to stop; status lists the limits.
    let r = get(&base, "/api/v1/loadtests", &both).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert!(r.body["running"].is_null());
    assert_eq!(r.body["limits"]["max_bots"], 3);
    let r = post(&base, "/api/v1/loadtests/stop", &both, json!({})).await;
    assert_eq!(r.body["stopped"], false);
    assert_eq!(get(&base, "/api/v1/loadtests/abc", &both).await.status, 404);
    assert!(!r.text.contains("CAFEBABE"));
}
