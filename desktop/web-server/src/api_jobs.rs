//! Running Luau through the API: POST /api/v1/execute and GET /api/v1/jobs/:id.
//!
//! A run is a job: one script sent to one or more clients. Each client runs
//! it wrapped by api_exec.lua, which ends with one tagged line saying how the
//! script ended (its return values, or its error). The client manager takes
//! that line out of the console and sends it as `rove://api-mark` (see
//! instances.rs `take_api_marks`); an older rove-web without that step logs
//! it as an ordinary line, which works too. A tracker per job reads the
//! session's events: the output each client printed after the job started,
//! until its tagged line, and the result.
//!
//! Jobs live in memory in the copy of rove-web that ran them: 15 minutes
//! after they finish, at most 10 minutes running, 200 per person.
use super::events::Feed;
use super::*;

const API_LUA: &str = include_str!("api_exec.lua");
/// How long a run may take before it is given up on.
const MAX_RUNNING: Duration = Duration::from_secs(600);
/// How long a finished job's result is kept.
const KEEP: Duration = Duration::from_secs(900);
/// Output kept per client per job.
const MAX_LINES: usize = 1000;
const MAX_BYTES: usize = 256 * 1024;
/// Waiting for the lines before a result line, at most.
const GRACE: Duration = Duration::from_millis(1500);

#[derive(Default)]
pub struct Jobs {
    map: Mutex<HashMap<String, Arc<Job>>>,
}

pub struct Job {
    pub id: String,
    pub owner: String,
    created: u64,
    state: Mutex<JobState>,
    done: tokio::sync::watch::Sender<bool>,
}

struct JobState {
    clients: Vec<ClientRun>,
    finished: Option<u64>,
    finished_at: Option<Instant>,
    started_at: Instant,
}

/// One client's part of a job.
#[derive(Clone, Debug)]
pub struct ClientRun {
    pub client: u32,
    /// queued, running, ok, error, not_running, busy, failed, ended, timeout, session_ended
    pub status: String,
    pub values: Vec<Value>,
    pub error: Option<String>,
    pub output: Vec<Value>,
    bytes: usize,
    truncated: bool,
    /// A result line that came before the lines it follows: (result, last seq, when).
    pending: Option<(Mark, u64, Instant)>,
}

impl ClientRun {
    fn new(client: u32, status: &str) -> Self {
        Self { client, status: status.into(), values: vec![], error: None, output: vec![], bytes: 0, truncated: false, pending: None }
    }

    pub fn finished(&self) -> bool {
        !matches!(self.status.as_str(), "queued" | "running")
    }

    fn push(&mut self, line: Value) {
        if self.truncated {
            return;
        }
        // The client logs a script's error twice (the script's and its own).
        if self.output.last().is_some_and(|l| l["level"] == line["level"] && l["text"] == line["text"]) {
            return;
        }
        let size = line["text"].as_str().map_or(0, str::len);
        if self.output.len() >= MAX_LINES || self.bytes + size > MAX_BYTES {
            self.truncated = true;
            return;
        }
        self.bytes += size;
        self.output.push(line);
    }

    fn finish(&mut self, mark: Mark) {
        self.pending = None;
        match mark {
            Mark::Ok(values) => {
                self.status = "ok".into();
                self.values = values;
            }
            Mark::Error(e) => {
                self.status = "error".into();
                self.error = Some(e);
            }
        }
    }

    fn view(&self) -> Value {
        json!({"client": self.client, "status": self.status, "values": self.values, "error": self.error,
            "output": self.output, "output_truncated": self.truncated})
    }
}

/// How a run ended, from its tagged line.
#[derive(Clone, Debug, PartialEq)]
pub enum Mark {
    Ok(Vec<Value>),
    Error(String),
}

/// Undoes api_exec.lua's encoding (`%XX` for `%`, spaces and control characters).
pub fn unescape(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Some(b) = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Reads a tagged line: `@@rove-api@@ <job> ok type:value ...`,
/// `... error <message>` or `... compile_error <message>`. None when it
/// isn't one, or belongs to another job.
pub fn read_mark(job: &str, text: &str) -> Option<Mark> {
    let rest = text.strip_prefix(instances::API_MARK)?;
    let rest = rest.strip_prefix(job)?.strip_prefix(' ')?;
    let (kind, body) = rest.split_once(' ').unwrap_or((rest, ""));
    match kind {
        "ok" => Some(Mark::Ok(
            body.split(' ')
                .filter(|v| !v.is_empty())
                .take(20)
                .map(|v| {
                    let (t, value) = v.split_once(':').unwrap_or(("string", v));
                    json!({"type": unescape(t), "value": unescape(value)})
                })
                .collect(),
        )),
        "error" | "compile_error" => Some(Mark::Error(unescape(body))),
        _ => None,
    }
}

/// The script a client is sent for job `job`.
pub fn wrap(job: &str, source: &str) -> String {
    let first = source.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let first: String = first.chars().filter(|c| !c.is_control()).take(60).collect();
    // The first line is what the console shows for this run.
    format!("-- API: {first}\nlocal JOB, SOURCE = {}, {}\n{API_LUA}", bot::tools::lua_string(job), bot::tools::lua_string(source))
}

impl Jobs {
    pub fn get(&self, id: &str, owner: &str) -> Option<Arc<Job>> {
        self.map.lock().unwrap().get(id).filter(|j| j.owner == owner).cloned()
    }

    fn running_for(&self, owner: &str) -> usize {
        self.map.lock().unwrap().values().filter(|j| j.owner == owner && j.state.lock().unwrap().finished.is_none()).count()
    }

    fn insert(&self, job: Arc<Job>) {
        let mut map = self.map.lock().unwrap();
        // At most 200 per person: the oldest finished ones go first.
        let mine: Vec<(String, u64)> = map.values().filter(|j| j.owner == job.owner).map(|j| (j.id.clone(), j.created)).collect();
        if mine.len() >= 200 {
            let mut finished: Vec<(String, u64)> = mine.into_iter().filter(|(id, _)| map[id].state.lock().unwrap().finished.is_some()).collect();
            finished.sort_by_key(|(_, at)| *at);
            for (id, _) in finished.into_iter().take(20) {
                map.remove(&id);
            }
        }
        map.insert(job.id.clone(), job);
    }

    /// Forgets jobs finished more than 15 minutes ago.
    pub fn tidy(&self) {
        self.map.lock().unwrap().retain(|_, j| j.state.lock().unwrap().finished_at.is_none_or(|at| at.elapsed() < KEEP));
    }
}

impl Job {
    pub fn view(&self) -> Value {
        let s = self.state.lock().unwrap();
        json!({
            "job": self.id,
            "state": if s.finished.is_some() { "done" } else { "running" },
            "created": self.created,
            "finished": s.finished,
            "clients": s.clients.iter().map(ClientRun::view).collect::<Vec<_>>(),
        })
    }

    fn all_finished(&self) -> bool {
        self.state.lock().unwrap().clients.iter().all(ClientRun::finished)
    }
}

/// POST /api/v1/execute `{source, clients, wait?, timeout?}`.
pub async fn execute(c: &Ctx, b: &Value) -> ApiResult {
    let source = b["source"].as_str().ok_or_else(|| ApiError::bad("Send the Luau to run as \"source\""))?;
    if source.trim().is_empty() {
        return Err(ApiError::bad("The script is empty"));
    }
    if source.len() > 1024 * 1024 {
        return Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large", "Scripts are limited to 1 MiB"));
    }
    let wait = b["wait"].as_bool().unwrap_or(true);
    let timeout = match &b["timeout"] {
        Value::Null => 15.0,
        v => v.as_f64().filter(|t| (0.0..=60.0).contains(t)).ok_or_else(|| ApiError::bad("timeout is 0 to 60 seconds"))?,
    };
    c.limit("exec", 1.0, 10.0, "Too many runs; wait a little")?;
    if c.app.api.jobs.running_for(&c.key.owner) >= 20 {
        return Err(ApiError::limited(5, "You have 20 runs still going; wait for some to finish"));
    }
    let which = if b["clients"].is_null() { &b["client"] } else { &b["clients"] };
    let ids = super::targets(c, which).await?;
    let sid = c.sid()?;

    // Listen first, so nothing the run prints is missed.
    let feed = Feed::open(&c.app, &sid).await?;
    let start_seq = c
        .call("logs_get", json!({"instance": null, "limit": 1}))
        .await?
        .as_array()
        .and_then(|l| l.iter().filter_map(|x| x["seq"].as_u64()).max())
        .unwrap_or(0);
    let id = format!("job_{}", &uuid::Uuid::new_v4().simple().to_string()[..16]);
    let states = c.call("execute", json!({"ids": ids, "source": wrap(&id, source)})).await?;
    let clients: Vec<ClientRun> = ids
        .iter()
        .map(|cid| {
            let said = states.as_array().into_iter().flatten().find(|s| s["id"].as_u64() == Some(*cid as u64)).and_then(|s| s["state"].as_str()).unwrap_or("failed");
            ClientRun::new(*cid, match said {
                "sent" => "running",
                "queued" => "queued",
                "ended" => "not_running",
                "missing" => "not_running",
                "busy" => "busy",
                _ => "failed",
            })
        })
        .collect();
    let (done, _) = tokio::sync::watch::channel(false);
    let job = Arc::new(Job {
        id: id.clone(),
        owner: c.key.owner.clone(),
        created: util::now_ms(),
        state: Mutex::new(JobState { clients, finished: None, finished_at: None, started_at: Instant::now() }),
        done,
    });
    c.app.api.jobs.insert(job.clone());
    let mut waiter = job.done.subscribe();
    tokio::spawn(track(c.app.clone(), sid, job.clone(), feed, start_seq));
    if wait && timeout > 0.0 {
        let _ = tokio::time::timeout(Duration::from_secs_f64(timeout), waiter.wait_for(|d| *d)).await;
    }
    let view = job.view();
    let status = if view["state"] == "done" { StatusCode::OK } else { StatusCode::ACCEPTED };
    Ok(reply(status, view))
}

/// Follows one job until every client has answered (or it gives up).
async fn track(app: Arc<App>, sid: String, job: Arc<Job>, mut feed: Feed, start_seq: u64) {
    let mut max_seen = start_seq;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let cookies = super::cookies_of(&app, Some(&sid));
    let secrets: Vec<&str> = cookies.iter().map(String::as_str).collect();
    loop {
        if job.all_finished() {
            break;
        }
        tokio::select! {
            event = feed.next() => match event {
                None => {
                    let mut s = job.state.lock().unwrap();
                    for c in s.clients.iter_mut().filter(|c| !c.finished()) {
                        c.status = "session_ended".into();
                    }
                }
                Some((name, payload)) => on_event(&job, &name, &payload, &mut max_seen, start_seq, &secrets),
            },
            _ = tick.tick() => {
                let mut s = job.state.lock().unwrap();
                let over = s.started_at.elapsed() > MAX_RUNNING;
                for c in s.clients.iter_mut().filter(|c| !c.finished()) {
                    if let Some((mark, _, at)) = c.pending.clone() {
                        if at.elapsed() > GRACE {
                            c.finish(mark);
                        }
                    } else if over {
                        c.status = "timeout".into();
                    }
                }
            }
        }
    }
    {
        let mut s = job.state.lock().unwrap();
        s.finished = Some(util::now_ms());
        s.finished_at = Some(Instant::now());
    }
    let _ = job.done.send(true);
    let view = job.view();
    let _ = app.api.feed.send((job.owner.clone(), json!({"type": "job", "job": view})));
    super::hooks::deliver(&app, &job.owner, "job", json!({"job": view}), None);
}

fn on_event(job: &Job, name: &str, payload: &Value, max_seen: &mut u64, start_seq: u64, secrets: &[&str]) {
    let mut s = job.state.lock().unwrap();
    match name {
        "rove://logs" => {
            for line in payload.as_array().into_iter().flatten() {
                let seq = line["seq"].as_u64().unwrap_or(0);
                *max_seen = (*max_seen).max(seq);
                if seq <= start_seq {
                    continue;
                }
                let client = line["instance"].as_u64().unwrap_or(0) as u32;
                let Some(run) = s.clients.iter_mut().find(|c| c.client == client && !c.finished()) else { continue };
                // A line after the result line belongs to something else.
                if let Some((mark, _, _)) = run.pending.clone().filter(|(_, last, _)| seq > *last) {
                    run.finish(mark);
                    continue;
                }
                let text = line["text"].as_str().unwrap_or("");
                if text.starts_with(instances::API_MARK) {
                    // An older client manager logs the result line: it comes in order.
                    if let Some(mark) = read_mark(&job.id, text) {
                        run.finish(mark);
                    }
                    continue;
                }
                // "result" is the console's line for the return values, which
                // the job reports as `values`.
                if matches!(line["level"].as_str(), Some("input" | "debug" | "result")) {
                    continue;
                }
                let mut out = json!({"seq": seq, "ts": line["ts"], "level": line["level"], "text": bot::scrub(text, secrets)});
                if let Some(n) = line["repeat"].as_u64().filter(|n| *n > 1) {
                    out["repeat"] = json!(n);
                }
                run.push(out);
            }
            // Results waiting for the lines before them.
            let seen = *max_seen;
            for c in s.clients.iter_mut() {
                if let Some((mark, _, _)) = c.pending.clone().filter(|(_, seq, _)| *seq <= seen) {
                    c.finish(mark);
                }
            }
        }
        "rove://api-mark" => {
            let client = payload["id"].as_u64().unwrap_or(0) as u32;
            let Some(mark) = payload["text"].as_str().and_then(|t| read_mark(&job.id, t)) else { return };
            let seq = payload["seq"].as_u64().unwrap_or(0);
            if let Some(run) = s.clients.iter_mut().find(|c| c.client == client && !c.finished()) {
                if seq <= *max_seen {
                    run.finish(mark);
                } else {
                    run.pending = Some((mark, seq, Instant::now()));
                }
            }
        }
        "rove://instances" => {
            // A client that ended before answering.
            for v in payload.as_array().into_iter().flatten() {
                let client = v["id"].as_u64().unwrap_or(0) as u32;
                if v["ended_at"].is_null() {
                    continue;
                }
                if let Some(run) = s.clients.iter_mut().find(|c| c.client == client && !c.finished()) {
                    match run.pending.clone() {
                        Some((mark, _, _)) => run.finish(mark),
                        None => run.status = "ended".into(),
                    }
                }
            }
        }
        _ => {}
    }
}
