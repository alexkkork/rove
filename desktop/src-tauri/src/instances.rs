//! Running Rove clients. Each client is its own `rove-session-worker` process
//! (the same worker the terminal UI uses), driven over newline-delimited JSON
//! on stdin/stdout. Per-process RAM comes from the worker's own RSS samples;
//! CPU is sampled from the OS.
use crate::util;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};
use tokio::sync::oneshot;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
pub type Emit = Arc<dyn Fn(&'static str, Value) + Send + Sync>;

const RAM_POINTS: usize = 900;
const SPARK_POINTS: usize = 90;
/// Longest stdout line read from a worker. UI preview replies carry render
/// frames and images as base64; the worker keeps those lines under 6 MiB
/// (a longer one is replaced by an error reply).
const MAX_FRAME: usize = 8 * 1024 * 1024 + 1;
/// UI preview requests one client may have waiting for a reply at once.
const UI_MAX_IN_FLIGHT: usize = 24;
const UI_UNSUPPORTED: &str = "This client's Rove worker has no UI preview; update Rove and relaunch the client";
const NET_UNSUPPORTED: &str = "This client's Rove worker has no network tools; update Rove and relaunch the client";
/// What the network inspector, spy and controls answer (`net_request`).
const NET_ACTIONS: [&str; 6] = ["stats", "log", "spy", "set", "clear", "control"];
const REJOIN_WINDOW_MS: u64 = 10 * 60 * 1000;
const REJOIN_LIMIT: usize = 3;

#[derive(Clone, Serialize, Deserialize)]
pub struct LaunchOptions {
    pub lightweight: bool,
    pub physics: bool,
    pub lua_memory_mib: u32,
    pub minutes: u64,
    pub auto_rejoin: bool,
    /// Stay until the user leaves: no session timer.
    #[serde(default)]
    pub endless: bool,
}

/// The worker's own ceiling (30 days); auto-rejoin continues after it.
const ENDLESS_SECONDS: u64 = 30 * 24 * 60 * 60;

impl LaunchOptions {
    pub fn seconds(&self) -> u64 {
        if self.endless { ENDLESS_SECONDS } else { self.minutes.clamp(1, 60) * 60 }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct LaunchSpec {
    pub account_id: Option<String>,
    pub label: String,
    pub sandbox: bool,
    pub place_id: Option<u64>,
    pub job_id: Option<String>,
    pub private_link: Option<String>,
    pub game_name: Option<String>,
    pub options: LaunchOptions,
}

pub use crate::logbook::LogLine;
use crate::logbook::{self, ClientFeed, History, SearchPage, SearchQuery, SessionBudget};

#[derive(Serialize)]
pub struct InstanceView {
    pub id: u32,
    pub account_id: Option<String>,
    pub label: String,
    pub sandbox: bool,
    pub user_name: Option<String>,
    pub display_name: Option<String>,
    pub user_id: Option<u64>,
    pub place_id: Option<u64>,
    pub job_id: Option<String>,
    pub private: bool,
    pub game_name: Option<String>,
    pub phase: String,
    pub status: String,
    pub luau_ready: bool,
    pub rss: u64,
    pub peak: u64,
    pub cpu: f32,
    pub rtt_ms: Option<f64>,
    pub active_jobs: u64,
    pub started_at: u64,
    pub connected_at: Option<u64>,
    pub ended_at: Option<u64>,
    pub end_reason: Option<String>,
    pub failed: bool,
    pub rejoin_at: Option<u64>,
    pub generation: u32,
    pub pending: usize,
    pub ram: Vec<u64>,
}

struct Instance {
    id: u32,
    spec: LaunchSpec,
    cookie: Option<String>,
    user_name: Option<String>,
    display_name: Option<String>,
    user_id: Option<u64>,
    place_id: Option<u64>,
    job_id: Option<String>,
    phase: String,
    luau_ready: bool,
    rss: u64,
    peak: u64,
    cpu: f32,
    rtt_ms: Option<f64>,
    active_jobs: u64,
    started_at: u64,
    connected_at: Option<u64>,
    ended_at: Option<u64>,
    end_reason: Option<String>,
    failed: bool,
    report_seen: bool,
    stopping: Option<u64>,
    pid: Option<u32>,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    handoff: Option<PathBuf>,
    ram: VecDeque<(u64, u64)>,
    last_ram: u64,
    /// Its output: recent lines, rate caps and what the app has been sent.
    feed: ClientFeed,
    autoexec_sent: bool,
    pending: Vec<String>,
    rejoin_at: Option<u64>,
    generation: u32,
    rejoins: Vec<u64>,
    /// The game kicked this client (Player:Kick, close code 267). Rejoining
    /// would only be kicked again, so auto-rejoin stops.
    kicked: bool,
    /// The worker answered a UI preview request with "Unknown console
    /// request" (a build from before UI preview): fail those fast.
    ui_unsupported: bool,
}

impl Instance {
    fn status(&self) -> &'static str {
        if self.rejoin_at.is_some() {
            return "rejoining";
        }
        if self.ended_at.is_some() {
            return if self.failed { "error" } else { "ended" };
        }
        if self.stopping.is_some() {
            return "leaving";
        }
        match self.phase.as_str() {
            "" => "starting",
            "authenticating" => "signing in",
            "allocating" => "joining",
            "connecting" => "connecting",
            "connected" => {
                if self.luau_ready { "in game" } else { "loading" }
            }
            "sandbox" => "sandbox",
            "leaving" => "leaving",
            _ => "starting",
        }
    }

    fn view(&self) -> InstanceView {
        let skip = self.ram.len().saturating_sub(SPARK_POINTS);
        InstanceView {
            id: self.id,
            account_id: self.spec.account_id.clone(),
            label: self.spec.label.clone(),
            sandbox: self.spec.sandbox,
            user_name: self.user_name.clone(),
            display_name: self.display_name.clone(),
            user_id: self.user_id,
            place_id: self.place_id.or(self.spec.place_id),
            job_id: self.job_id.clone(),
            private: self.spec.private_link.is_some(),
            game_name: self.spec.game_name.clone(),
            phase: self.phase.clone(),
            status: self.status().into(),
            luau_ready: self.luau_ready,
            rss: self.rss,
            peak: self.peak,
            cpu: self.cpu,
            rtt_ms: self.rtt_ms,
            active_jobs: self.active_jobs,
            started_at: self.started_at,
            connected_at: self.connected_at,
            ended_at: self.ended_at,
            end_reason: self.end_reason.clone(),
            failed: self.failed,
            rejoin_at: self.rejoin_at,
            generation: self.generation,
            pending: self.pending.len(),
            ram: self.ram.iter().skip(skip).map(|(_, b)| *b).collect(),
        }
    }

    fn alive(&self) -> bool {
        self.child.is_some()
    }
}

/// A UI preview request sent to a worker, waiting for its `ui_reply`.
struct UiWaiter {
    instance: u32,
    generation: u32,
    /// A network tools request (`net_reply`) rather than a UI preview one.
    net: bool,
    reply: oneshot::Sender<Result<Value, String>>,
}

/// One UI preview request for a client's worker (see `Manager::ui_request`).
/// Payloads are the local session UI's /api/runtime/* bodies, unchanged; the
/// worker validates them in full. Here only their size and outer shape are
/// checked, so nothing large or malformed reaches a worker's stdin.
pub enum UiRequest {
    /// `/api/runtime/render` with `{after?}`: the newest GUI frame, or
    /// `{unchanged:true}` when it is still sample `after`. `parts: false`
    /// leaves out the 3D parts (the preview draws only GUI).
    Render { after: Option<u64>, parts: bool },
    /// `/api/runtime/gui`: a click, pointer, text or wheel action.
    Gui(Value),
    /// `/api/runtime/render-asset`: an image, mesh or font the frame uses.
    Asset(Value),
    /// `/api/runtime/display`: the viewer's screen size.
    Display(Value),
}

impl UiRequest {
    fn kind(&self) -> &'static str {
        match self {
            Self::Render { .. } => "ui_render",
            Self::Gui(_) => "ui_gui",
            Self::Asset(_) => "ui_asset",
            Self::Display(_) => "ui_display",
        }
    }

    /// How long to wait for the worker's reply (the local session UI's own
    /// waits, shortened: a viewer polls again soon anyway).
    fn timeout(&self) -> Duration {
        if cfg!(test) {
            return Duration::from_secs(2);
        }
        match self {
            Self::Asset(_) => Duration::from_secs(20),
            _ => Duration::from_secs(10),
        }
    }

    fn check(&self) -> Result<(), String> {
        let (value, limit, what) = match self {
            Self::Render { after, .. } => {
                return match after {
                    Some(n) if *n == 0 || *n >= 1u64 << 53 => Err("Invalid render sample".into()),
                    _ => Ok(()),
                };
            }
            Self::Gui(v) => (v, 16 * 1024, "GUI action"),
            Self::Asset(v) => (v, 2048, "asset request"),
            Self::Display(v) => (v, 1024, "display profile"),
        };
        if !value.is_object() {
            return Err(format!("Invalid {what}"));
        }
        if serde_json::to_vec(value).map_or(usize::MAX, |b| b.len()) > limit {
            return Err(format!("The {what} is too large"));
        }
        Ok(())
    }

    fn frame(self, id: u64) -> Value {
        let kind = self.kind();
        match self {
            Self::Render { after, parts } => {
                let mut frame = json!({"op": kind, "id": id});
                if let Some(after) = after {
                    frame["after"] = json!(after);
                }
                if !parts {
                    frame["parts"] = json!(false);
                }
                frame
            }
            Self::Gui(action) => json!({"op": kind, "id": id, "action": action}),
            Self::Asset(request) => json!({"op": kind, "id": id, "request": request}),
            Self::Display(display) => json!({"op": kind, "id": id, "display": display}),
        }
    }
}

struct Inner {
    next_id: u32,
    next_seq: u64,
    instances: Vec<Instance>,
    /// UI preview requests waiting for their reply, by request id.
    ui_waiters: std::collections::HashMap<u64, UiWaiter>,
    /// Lines for clients no longer in the list (sent with the next batch).
    orphans: Vec<LogLine>,
    /// Output caps every client shares.
    budget: SessionBudget,
    /// Every client's full output, on disk, for search.
    history: History,
}

impl Inner {
    /// One line of a client's output (see logbook.rs for what happens to it).
    fn log(&mut self, id: u32, level: &str, text: impl AsRef<str>) {
        let text = text.as_ref();
        let ts = util::now_ms();
        let Inner { instances, next_seq, budget, history, orphans, .. } = self;
        match instances.iter_mut().find(|i| i.id == id) {
            Some(inst) => {
                let took = inst.feed.push(budget, next_seq, id, ts, level, text, std::time::Instant::now());
                history.record(id, &took, ts, level, text);
            }
            None => {
                if orphans.len() < 200 {
                    orphans.push(LogLine::new(*next_seq, id, ts, level, logbook::cap_text(text).into_owned()));
                    *next_seq += 1;
                }
            }
        }
    }

    /// The batch for the app: every client's new lines, oldest first.
    fn flush_logs(&mut self, now: u64) -> Vec<LogLine> {
        let Inner { instances, next_seq, orphans, history, .. } = self;
        let mut out = std::mem::take(orphans);
        for inst in instances.iter_mut() {
            inst.feed.flush(next_seq, inst.id, now, &mut out);
        }
        history.flush();
        out.sort_by_key(|l| l.seq);
        out
    }
}

pub struct Manager {
    inner: Mutex<Inner>,
    worker: PathBuf,
    handoff_dir: PathBuf,
    emit: Emit,
    autoexec: Mutex<Vec<(String, String)>>,
    autoexec_enabled: AtomicBool,
    shutting_down: AtomicBool,
    /// Folder backing writefile/readfile for this manager's clients
    /// (ROVE_WORKSPACE_DIR), sandboxes included.
    workspace: Mutex<Option<PathBuf>>,
    /// Folder where clients keep the in-game chat they see, per account and
    /// place (ROVE_CHAT_HISTORY_DIR; read back by chat_history.rs).
    chat_history: Mutex<Option<PathBuf>>,
    /// (user identifier, fingerprint/HWID) for the UNC `request` headers.
    /// A None lets the client derive that value from this machine's ID.
    identity: Mutex<(Option<String>, Option<String>)>,
    /// Scripts' setclipboard comes back as rove://clipboard events: instead
    /// of this machine's clipboard on rove-web (the browser copies), as well
    /// as it in the desktop app (for its clipboard history).
    clipboard_to_app: AtomicBool,
    clipboard_also_system: AtomicBool,
    ui_next: AtomicU64,
    /// One log search at a time.
    search_gate: Mutex<()>,
}

fn send(stdin: &mut ChildStdin, value: &Value) -> std::io::Result<()> {
    serde_json::to_writer(&mut *stdin, value)?;
    stdin.write_all(b"\n")?;
    stdin.flush()
}

/// The start of a Rove API run's result line (rove-web's api_jobs.rs prints
/// it at the end of every script run through /api/v1/execute).
pub const API_MARK: &str = "@@rove-api@@ ";

/// A worker reply without its Rove API result lines, and those lines. None
/// when there are none (the usual case, no copy made).
fn take_api_marks(reply: &Value) -> (Option<Value>, Vec<String>) {
    let event_text = |e: &Value| e["text"].as_str().or(e["message"].as_str()).map(str::to_owned);
    let in_output = reply["output"].as_str().is_some_and(|o| o.contains(API_MARK));
    let in_events = reply["console_events"]
        .as_array()
        .is_some_and(|list| list.iter().any(|e| event_text(e).is_some_and(|t| t.starts_with(API_MARK))));
    if !in_output && !in_events {
        return (None, Vec::new());
    }
    let mut marks: Vec<String> = Vec::new();
    let mut cleaned = reply.clone();
    if let Some(output) = reply["output"].as_str().filter(|_| in_output) {
        let mut kept = Vec::new();
        for line in output.lines() {
            match line.starts_with(API_MARK) {
                true => marks.push(line.to_owned()),
                false => kept.push(line),
            }
        }
        cleaned["output"] = json!(kept.join("\n"));
    }
    if let Some(list) = cleaned["console_events"].as_array_mut().filter(|_| in_events) {
        list.retain(|e| match event_text(e).filter(|t| t.starts_with(API_MARK)) {
            Some(text) => {
                if !marks.contains(&text) {
                    marks.push(text);
                }
                false
            }
            None => true,
        });
    }
    (Some(cleaned), marks)
}

fn format_value(v: &Value) -> String {
    match v {
        Value::String(s) => format!("\"{s}\""),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", f as i64),
            _ => n.to_string(),
        },
        Value::Null => "nil".into(),
        other => other.to_string(),
    }
}

impl Manager {
    pub fn new(emit: Emit, worker: PathBuf, handoff_dir: PathBuf) -> Arc<Self> {
        // A previous run may have been killed before deleting a handoff file.
        if let Ok(entries) = std::fs::read_dir(&handoff_dir) {
            for entry in entries.flatten() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        let manager = Arc::new(Self {
            inner: Mutex::new(Inner {
                next_id: 1,
                next_seq: 1,
                instances: Vec::new(),
                ui_waiters: Default::default(),
                orphans: Vec::new(),
                budget: SessionBudget::default(),
                history: History::default(),
            }),
            worker,
            handoff_dir,
            emit,
            autoexec: Mutex::new(Vec::new()),
            autoexec_enabled: AtomicBool::new(true),
            shutting_down: AtomicBool::new(false),
            workspace: Mutex::new(None),
            chat_history: Mutex::new(None),
            identity: Mutex::new((None, None)),
            clipboard_to_app: AtomicBool::new(false),
            clipboard_also_system: AtomicBool::new(false),
            ui_next: AtomicU64::new(1),
            search_gate: Mutex::new(()),
        });
        let ticker = manager.clone();
        thread::Builder::new()
            .name("rove-instances".into())
            .spawn(move || ticker.tick_loop())
            .expect("instance ticker");
        manager
    }

    pub fn worker_path(&self) -> &PathBuf {
        &self.worker
    }

    pub fn set_autoexec(&self, scripts: Vec<(String, String)>, enabled: bool) {
        *self.autoexec.lock().unwrap() = scripts;
        self.autoexec_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn spawn(self: &Arc<Self>, spec: LaunchSpec, cookie: Option<String>) -> Result<u32, String> {
        if !self.worker.is_file() {
            return Err(format!("The Rove client worker is missing ({})", self.worker.display()));
        }
        if !spec.sandbox && cookie.is_none() {
            return Err("That account has no saved sign-in".into());
        }
        let id = {
            let mut inner = self.inner.lock().unwrap();
            let id = inner.next_id;
            inner.next_id += 1;
            inner.instances.push(Instance {
                id,
                spec,
                cookie,
                user_name: None,
                display_name: None,
                user_id: None,
                place_id: None,
                job_id: None,
                phase: String::new(),
                luau_ready: false,
                rss: 0,
                peak: 0,
                cpu: 0.0,
                rtt_ms: None,
                active_jobs: 0,
                started_at: util::now_ms(),
                connected_at: None,
                ended_at: None,
                end_reason: None,
                failed: false,
                report_seen: false,
                stopping: None,
                pid: None,
                child: None,
                stdin: None,
                handoff: None,
                ram: VecDeque::new(),
                last_ram: 0,
                feed: ClientFeed::default(),
                autoexec_sent: false,
                pending: Vec::new(),
                rejoin_at: None,
                generation: 0,
                rejoins: Vec::new(),
                kicked: false,
                ui_unsupported: false,
            });
            id
        };
        if let Err(error) = self.start_process(id) {
            let mut inner = self.inner.lock().unwrap();
            inner.log(id, "error", error.clone());
            if let Some(inst) = inner.instances.iter_mut().find(|i| i.id == id) {
                inst.ended_at = Some(util::now_ms());
                inst.failed = true;
                inst.end_reason = Some(error.clone());
            }
            return Err(error);
        }
        Ok(id)
    }

    /// Clients started from now on send setclipboard to the app.
    pub fn set_clipboard_to_app(&self, on: bool) {
        self.clipboard_to_app.store(on, Ordering::Relaxed);
    }

    /// With set_clipboard_to_app: also copy to this machine's clipboard.
    pub fn set_clipboard_also_system(&self, on: bool) {
        self.clipboard_also_system.store(on, Ordering::Relaxed);
    }

    /// Clients started from now on send these identification headers.
    pub fn set_identity(&self, user: Option<String>, fingerprint: Option<String>) {
        *self.identity.lock().unwrap() = (user, fingerprint);
    }

    /// Clients started from now on share this workspace folder.
    pub fn set_workspace(&self, dir: Option<PathBuf>) {
        *self.workspace.lock().unwrap() = dir;
    }

    /// Clients started from now on keep their chat history in this folder.
    pub fn set_chat_history(&self, dir: Option<PathBuf>) {
        *self.chat_history.lock().unwrap() = dir;
    }

    fn start_process(self: &Arc<Self>, id: u32) -> Result<(), String> {
        let mut inner = self.inner.lock().unwrap();
        let worker = self.worker.clone();
        let handoff_dir = self.handoff_dir.clone();
        let inst = inner.instances.iter_mut().find(|i| i.id == id).ok_or("That client is gone")?;
        let spec = inst.spec.clone();
        let mut command = Command::new(&worker);
        // An update can name an object the client hasn't received yet (the
        // server sent it out of order). Queue it until the object arrives
        // instead of stopping the Luau engine over it.
        command.env("ROVE_TOLERATE_UNKNOWN_SETS", "1");
        command.env_remove("ROVE_WORKSPACE_DIR");
        if let Some(dir) = self.workspace.lock().unwrap().as_ref() {
            command.env("ROVE_WORKSPACE_DIR", dir);
        }
        command.env_remove("ROVE_CHAT_HISTORY_DIR");
        if let Some(dir) = self.chat_history.lock().unwrap().as_ref() {
            command.env("ROVE_CHAT_HISTORY_DIR", dir);
        }
        command.env_remove("ROVE_USER_IDENTIFIER").env_remove("ROVE_FINGERPRINT").env_remove("ROVE_CLIPBOARD_TO_HOST");
        if self.clipboard_to_app.load(Ordering::Relaxed) {
            let both = self.clipboard_also_system.load(Ordering::Relaxed);
            command.env("ROVE_CLIPBOARD_TO_HOST", if both { "both" } else { "1" });
        }
        let (user, fingerprint) = self.identity.lock().unwrap().clone();
        if let Some(user) = user {
            command.env("ROVE_USER_IDENTIFIER", user);
        }
        if let Some(fingerprint) = fingerprint {
            command.env("ROVE_FINGERPRINT", fingerprint);
        }
        command.arg("--worker").args([
            "--seconds",
            &spec.options.seconds().to_string(),
            "--lua-memory-mib",
            &spec.options.lua_memory_mib.clamp(8, 512).to_string(),
        ]);
        if spec.sandbox {
            command.arg("--offline");
        } else if let Some(link) = &spec.private_link {
            command.args(["--private-link", link]);
        } else if let Some(place) = spec.place_id {
            command.args(["--place-id", &place.to_string()]);
            if let Some(job) = &spec.job_id {
                command.args(["--job-id", job]);
            }
        } else {
            return Err("Nothing to join: pick a place first".into());
        }
        if !spec.options.physics {
            command.arg("--no-physics");
        }
        if spec.options.lightweight {
            command.arg("--lightweight");
        }
        let mut handoff = None;
        if let Some(cookie) = &inst.cookie {
            util::private_dir(&handoff_dir)?;
            let path = handoff_dir.join(format!("{}.cookie", uuid::Uuid::new_v4().simple()));
            util::create_private_file(&path, cookie.as_bytes())?;
            command.arg("--credential-file").arg(&path);
            handoff = Some(path);
        }
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => {
                if let Some(path) = &handoff {
                    let _ = std::fs::remove_file(path);
                }
                return Err(format!("Could not start the Rove client: {e}"));
            }
        };
        inst.generation += 1;
        let generation = inst.generation;
        inst.pid = Some(child.id());
        inst.stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        inst.child = Some(child);
        inst.handoff = handoff;
        inst.phase.clear();
        inst.luau_ready = false;
        inst.ended_at = None;
        inst.end_reason = None;
        inst.failed = false;
        inst.report_seen = false;
        inst.kicked = false;
        inst.ui_unsupported = false;
        inst.stopping = None;
        inst.rejoin_at = None;
        inst.autoexec_sent = false;
        inst.started_at = util::now_ms();
        inst.connected_at = None;
        inst.rss = 0;
        let what = if spec.sandbox {
            "Starting a local sandbox (official Luau VM, fixture world, no Roblox connection)".to_owned()
        } else if spec.private_link.is_some() {
            "Starting a client for a private server".to_owned()
        } else {
            format!(
                "Starting a client for {}{}",
                spec.game_name.clone().unwrap_or_else(|| format!("place {}", spec.place_id.unwrap_or(0))),
                spec.job_id.as_ref().map(|j| format!(" · server {}", &j[..j.len().min(8)])).unwrap_or_default()
            )
        };
        inner.log(id, "notice", what);
        drop(inner);
        if let Some(stdout) = stdout {
            let manager = self.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    let mut bytes = Vec::new();
                    match (&mut reader).take(MAX_FRAME as u64).read_until(b'\n', &mut bytes) {
                        Ok(0) | Err(_) => break,
                        Ok(_) if bytes.last() != Some(&b'\n') && bytes.len() >= MAX_FRAME => {
                            // Too long: drop the rest of this line too, so it
                            // isn't read as the next frame.
                            drop(bytes);
                            let mut rest = Vec::new();
                            loop {
                                rest.clear();
                                match (&mut reader).take(64 * 1024).read_until(b'\n', &mut rest) {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) if rest.last() == Some(&b'\n') => break,
                                    Ok(_) => {}
                                }
                            }
                        }
                        Ok(_) => {
                            if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                                manager.on_frame(id, generation, value);
                            }
                        }
                    }
                }
            });
        }
        if let Some(stderr) = stderr {
            let manager = self.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                loop {
                    let mut line = String::new();
                    match (&mut reader).take(16 * 1024).read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let line = line.trim_end();
                            if !line.is_empty() {
                                manager.with_current(id, generation, |inner| inner.log(id, "debug", line));
                            }
                        }
                    }
                }
            });
        }
        Ok(())
    }

    fn with_current(&self, id: u32, generation: u32, f: impl FnOnce(&mut Inner)) {
        let mut inner = self.inner.lock().unwrap();
        if inner.instances.iter().any(|i| i.id == id && i.generation == generation) {
            f(&mut inner);
        }
    }

    fn on_frame(&self, id: u32, generation: u32, frame: Value) {
        let mut inner = self.inner.lock().unwrap();
        let Some(index) = inner.instances.iter().position(|i| i.id == id && i.generation == generation) else {
            return;
        };
        let kind = frame["kind"].as_str().unwrap_or("").to_owned();
        match kind.as_str() {
            // A script's setclipboard, for the app to copy (rove-web clients).
            "clipboard" => {
                let Some(text) = frame["text"].as_str().map(str::to_owned) else { return };
                drop(inner);
                (self.emit)("rove://clipboard", json!({"id": id, "text": text}));
            }
            "telemetry" => {
                let data = &frame["data"];
                let became_ready;
                {
                    let inst = &mut inner.instances[index];
                    if let Some(phase) = data["phase"].as_str() {
                        if phase == "connected" && inst.connected_at.is_none() {
                            inst.connected_at = Some(util::now_ms());
                        }
                        inst.phase = phase.to_owned();
                    }
                    let ready = data["luau_ready"].as_bool().unwrap_or(false);
                    became_ready = ready && !inst.luau_ready;
                    inst.luau_ready = ready;
                    if let Some(rss) = data["rss_bytes"].as_u64() {
                        inst.rss = rss;
                    }
                    if let Some(peak) = data["peak_sampled_rss_bytes"].as_u64() {
                        inst.peak = inst.peak.max(peak);
                    }
                    inst.peak = inst.peak.max(inst.rss);
                    if let Some(rtt) = data["rtt_ms"].as_f64() {
                        inst.rtt_ms = Some(rtt);
                    }
                    if let Some(jobs) = data["active_jobs"].as_u64() {
                        inst.active_jobs = jobs;
                    }
                    if inst.user_name.is_none() {
                        if let Some(account) = data["account"].as_str() {
                            inst.user_name = Some(account.to_owned());
                        }
                    }
                    if let Some(place) = data["place_id"].as_u64() {
                        inst.place_id = Some(place);
                    }
                    if let Some(job) = data["job_id"].as_str() {
                        inst.job_id = Some(job.to_owned());
                    }
                }
                if became_ready {
                    self.on_ready(&mut inner, index);
                }
            }
            "joined" => {
                let inst = &mut inner.instances[index];
                inst.place_id = frame["place_id"].as_u64().or(inst.place_id);
                inst.job_id = frame["job_id"].as_str().map(str::to_owned).or(inst.job_id.take());
                inst.user_id = frame["user_id"].as_u64();
                inst.user_name = frame["user_name"].as_str().map(str::to_owned).or(inst.user_name.take());
                inst.display_name = frame["display_name"].as_str().map(str::to_owned);
                let text = format!(
                    "Joined {} as {}{}",
                    inst.spec.game_name.clone().unwrap_or_else(|| format!("place {}", inst.place_id.unwrap_or(0))),
                    inst.display_name.clone().unwrap_or_default(),
                    inst.job_id.as_ref().map(|j| format!(" · server {}", &j[..j.len().min(8)])).unwrap_or_default()
                );
                inner.log(id, "notice", text);
            }
            "runtime" | "job" => self.runtime(&mut inner, id, &frame["reply"]),
            "notice" => {
                if let Some(message) = frame["message"].as_str() {
                    inner.log(id, "notice", message.trim().to_owned());
                }
            }
            "ui_reply" | "net_reply" => {
                let Some(request) = frame["id"].as_u64() else { return };
                let net = kind == "net_reply";
                let mine = inner.ui_waiters.get(&request).is_some_and(|w| w.instance == id && w.generation == generation && w.net == net);
                if let Some(waiter) = mine.then(|| inner.ui_waiters.remove(&request)).flatten() {
                    drop(inner);
                    let result = if frame["ok"] == false || frame["error"].is_string() {
                        Err(frame["error"].as_str().unwrap_or("The client couldn't do that").to_owned())
                    } else {
                        let mut frame = frame;
                        Ok(frame["data"].take())
                    };
                    let _ = waiter.reply.send(result);
                }
            }
            "error" => {
                let message = frame["message"].as_str().unwrap_or("The client reported an error").to_owned();
                // A worker from before the network tools refuses their
                // requests the same way: fail those, not the UI preview.
                if message == "Unknown console request" {
                    let net: Vec<u64> = inner.ui_waiters.iter().filter(|(_, w)| w.instance == id && w.net).map(|(k, _)| *k).collect();
                    if !net.is_empty() {
                        for key in net {
                            if let Some(w) = inner.ui_waiters.remove(&key) {
                                let _ = w.reply.send(Err(NET_UNSUPPORTED.into()));
                            }
                        }
                        return;
                    }
                }
                // A worker from before UI preview refuses its requests with
                // this (and no request id): fail them now, and from now on.
                let waiting = inner.ui_waiters.values().any(|w| w.instance == id && !w.net);
                if message == "Unknown console request" && (waiting || inner.instances[index].ui_unsupported) {
                    if !inner.instances[index].ui_unsupported {
                        inner.instances[index].ui_unsupported = true;
                        inner.log(id, "notice", UI_UNSUPPORTED);
                    }
                    let ids: Vec<u64> = inner.ui_waiters.iter().filter(|(_, w)| w.instance == id && !w.net).map(|(k, _)| *k).collect();
                    for key in ids {
                        if let Some(w) = inner.ui_waiters.remove(&key) {
                            let _ = w.reply.send(Err(UI_UNSUPPORTED.into()));
                        }
                    }
                    return;
                }
                inner.log(id, "error", message);
            }
            "finished" => {
                let report = &frame["report"];
                // Keep the last report per client on disk for diagnosing disconnects
                // (reports/<client #>.json). Overwritten each session; never sent anywhere.
                if let Some(dir) = self.handoff_dir.parent().map(|d| d.join("reports")) {
                    let _ = std::fs::create_dir_all(&dir);
                    let _ = std::fs::write(dir.join(format!("{id}.json")), serde_json::to_vec_pretty(report).unwrap_or_default());
                }
                let ok = report["ok"] == true;
                let stopped = report["stopped_by_user"] == true;
                // What the server said when it dropped us (a game Kick, Roblox's own
                // disconnects): far more useful than the stage the session was in.
                let server_said = find_key(report, "server_disconnect_notification")
                    .filter(|n| n.is_object())
                    .map(|n| {
                        let text = n["reason"].as_str().map(str::trim).filter(|t| !t.is_empty());
                        let code = n["reason_code"].as_i64().map(|c| format!(" (code {c})")).unwrap_or_default();
                        match (n["kind"].as_str().unwrap_or(""), text) {
                            ("server_kick", Some(t)) => format!("Kicked by the game: \"{t}\"{code}"),
                            ("server_kick", None) => format!("Kicked by the game, no message{code}"),
                            (kind, Some(t)) => format!("Disconnected by the server ({}): \"{t}\"{code}", kind.replace('_', " ")),
                            (kind, None) => format!("Disconnected by the server ({}){code}", kind.replace('_', " ")),
                        }
                    });
                // How the connection was closed, when Roblox's server closed it.
                let closed_by = {
                    let kind = report["close_kind"].as_str().unwrap_or("");
                    let app = &report["application_close"];
                    if app.is_object() {
                        format!(" · server closed the session (class {}, code {})", app["reason_class"], app["reason_code"])
                    } else if kind.starts_with("peer") || kind == "transport_timed_out" {
                        let code = report["close_code"].as_u64().map(|c| format!(" {c}")).unwrap_or_default();
                        format!(" · {}{code}", kind.replace('_', " "))
                    } else {
                        String::new()
                    }
                };
                let reason = if let Some(kick) = report["kick_message"].as_str() {
                    kick.to_owned()
                } else if stopped {
                    "Left the game".to_owned()
                } else if let Some(said) = server_said {
                    said
                } else if ok {
                    report["stage"].as_str().map(|s| s.replace('_', " ")).unwrap_or_else(|| "Session ended".into())
                } else {
                    let engine = report["engine_runtime_error"].as_str();
                    match (report["error"].as_str(), engine) {
                        // The session only knows the engine stopped; say why it did.
                        (Some("engine-update-owner-stopped") | None, Some(why)) => format!("Luau engine stopped: {why}"),
                        _ => report["error"]
                            .as_str()
                            .or(report["transport_error"].as_str())
                            .or(report["stage"].as_str())
                            .unwrap_or("The session failed")
                            .to_owned(),
                    }
                };
                let reason = if stopped || report["kick_message"].is_string() || reason.contains(" · ") { reason } else { format!("{reason}{closed_by}") };
                let kicked = game_kick(report);
                let inst = &mut inner.instances[index];
                inst.report_seen = true;
                inst.kicked = kicked;
                inst.failed = !ok || kicked;
                inst.end_reason = Some(reason.clone());
                if stopped && inst.stopping.is_none() {
                    inst.stopping = Some(util::now_ms());
                }
                inner.log(id, if ok { "notice" } else { "error" }, reason);
            }
            _ => {}
        }
    }

    fn on_ready(&self, inner: &mut Inner, index: usize) {
        let id = inner.instances[index].id;
        let mut sends = Vec::new();
        if !inner.instances[index].autoexec_sent && self.autoexec_enabled.load(Ordering::Relaxed) {
            for (name, source) in self.autoexec.lock().unwrap().iter() {
                sends.push((format!("Auto-executed “{name}”"), source.clone()));
            }
        }
        inner.instances[index].autoexec_sent = true;
        for source in std::mem::take(&mut inner.instances[index].pending) {
            sends.push(("Ran a queued script".to_owned(), source));
        }
        for (label, source) in sends {
            let result = inner.instances[index]
                .stdin
                .as_mut()
                .map(|stdin| send(stdin, &json!({"op":"execute","source":source})));
            match result {
                Some(Ok(())) => inner.log(id, "input", label),
                _ => inner.log(id, "error", "Could not send a script to this client"),
            }
        }
    }

    fn runtime(&self, inner: &mut Inner, id: u32, reply: &Value) {
        // A Rove API run (rove-web's /api/v1/execute) ends with one tagged
        // line. It isn't console output: it goes out as rove://api-mark,
        // after the lines that came before it.
        let (cleaned, marks) = take_api_marks(reply);
        let reply = cleaned.as_ref().unwrap_or(reply);

        if let Some(output) = reply["output"].as_str() {
            for line in output.lines().filter(|l| !l.is_empty()) {
                if let Some(rest) = line.strip_prefix("WARN: ") {
                    inner.log(id, "warn", rest);
                } else {
                    inner.log(id, "print", line);
                }
            }
        }
        if let Some(error) = reply["error"].as_str() {
            inner.log(id, "error", error.to_owned());
        }
        for event in reply["console_events"].as_array().into_iter().flatten() {
            if let Some(text) = event["text"].as_str().or(event["message"].as_str()) {
                let level = match event["type"].as_str().or(event["level"].as_str()) {
                    Some(kind) if kind.to_lowercase().contains("warn") => "warn",
                    Some(kind) if kind.to_lowercase().contains("err") => "error",
                    _ => "print",
                };
                inner.log(id, level, text.to_owned());
            }
        }
        for error in reply["task_errors"].as_array().into_iter().flatten() {
            inner.log(id, "error", error.as_str().map(str::to_owned).unwrap_or_else(|| error.to_string()));
        }
        if let Some(values) = reply["values"].as_array().filter(|v| !v.is_empty()) {
            inner.log(id, "result", values.iter().map(format_value).collect::<Vec<_>>().join(", "));
        }
        for job in reply["completed_jobs"].as_array().into_iter().flatten() {
            if reply["job_id"].is_number() && job["job_id"] == reply["job_id"] {
                continue;
            }
            self.runtime(inner, id, job);
        }
        if reply["output_truncated"] == true || reply["details_omitted"] == true {
            inner.log(id, "warn", "Some large script output was omitted");
        }

        for text in marks {
            // `seq`: the last line logged so far, so the API knows when it
            // has every line the run printed before this.
            (self.emit)("rove://api-mark", json!({"id": id, "text": text, "seq": inner.next_seq.saturating_sub(1)}));
        }
    }

    pub fn execute(&self, ids: &[u32], source: &str) -> Vec<Value> {
        let mut inner = self.inner.lock().unwrap();
        let first = source.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
        let summary = if source.lines().count() > 1 {
            format!("{} … ({} lines)", first.chars().take(60).collect::<String>(), source.lines().count())
        } else {
            first.chars().take(80).collect()
        };
        // Scripts learn who they run with: ROVE_TEAM lists the signed-in usernames of every
        // client this run targets, in launch order, and ROVE_SLOT is this client's place in it.
        // The prelude shares line 1 with the script, so error line numbers stay right.
        let mut order: Vec<u32> = ids.to_vec();
        order.sort_unstable();
        order.dedup();
        let team: Vec<(u32, String)> = order
            .iter()
            .filter_map(|id| inner.instances.iter().find(|i| i.id == *id && i.alive()))
            .filter_map(|i| i.user_name.as_ref().map(|n| (i.id, n.clone())))
            .filter(|(_, n)| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
            .collect();
        let team_list = team.iter().map(|(_, n)| format!("\"{n}\"")).collect::<Vec<_>>().join(",");
        let prelude = |id: u32| {
            let slot = team.iter().position(|(i, _)| *i == id).map_or(0, |p| p + 1);
            format!("do local e = (getgenv and getgenv()) or _G; e.ROVE_TEAM = {{{team_list}}}; e.ROVE_SLOT = {slot} end ")
        };
        let mut results = Vec::new();
        for &id in ids {
            let source = &format!("{}{source}", prelude(id));
            let Some(index) = inner.instances.iter().position(|i| i.id == id) else {
                results.push(json!({"id": id, "state": "missing"}));
                continue;
            };
            let inst = &mut inner.instances[index];
            if !inst.alive() {
                results.push(json!({"id": id, "state": "ended"}));
                continue;
            }
            if !inst.luau_ready {
                if inst.pending.len() >= 8 {
                    results.push(json!({"id": id, "state": "busy"}));
                    continue;
                }
                inst.pending.push(source.to_owned());
                inner.log(id, "input", format!("Queued until Luau is ready: {summary}"));
                results.push(json!({"id": id, "state": "queued"}));
                continue;
            }
            let sent = inst.stdin.as_mut().map(|s| send(s, &json!({"op":"execute","source":source})));
            if matches!(sent, Some(Ok(()))) {
                inner.log(id, "input", summary.clone());
                results.push(json!({"id": id, "state": "sent"}));
            } else {
                inner.log(id, "error", "Could not reach this client");
                results.push(json!({"id": id, "state": "failed"}));
            }
        }
        results
    }

    pub fn stop(&self, ids: &[u32]) {
        let mut inner = self.inner.lock().unwrap();
        let now = util::now_ms();
        let mut leaving = Vec::new();
        for inst in inner.instances.iter_mut().filter(|i| ids.contains(&i.id)) {
            inst.rejoin_at = None;
            if inst.alive() && inst.stopping.is_none() {
                inst.stopping = Some(now);
                if let Some(stdin) = inst.stdin.as_mut() {
                    let _ = send(stdin, &json!({"op":"leave"}));
                }
                leaving.push(inst.id);
            }
        }
        for id in leaving {
            inner.log(id, "notice", "Leaving…");
        }
    }

    pub fn stop_all(&self) {
        let ids: Vec<u32> = self.inner.lock().unwrap().instances.iter().map(|i| i.id).collect();
        self.stop(&ids);
    }

    /// Remove ended clients from the list (running ones are left alone).
    pub fn clear(&self, ids: &[u32]) {
        let mut inner = self.inner.lock().unwrap();
        inner
            .instances
            .retain(|i| !(ids.contains(&i.id) && !i.alive() && i.rejoin_at.is_none()));
    }

    pub fn kill_all(&self) {
        self.shutting_down.store(true, Ordering::Relaxed);
        let mut inner = self.inner.lock().unwrap();
        inner.ui_waiters.clear();
        for inst in inner.instances.iter_mut() {
            if let Some(stdin) = inst.stdin.as_mut() {
                let _ = send(stdin, &json!({"op":"leave"}));
            }
        }
        thread::sleep(Duration::from_millis(300));
        for inst in inner.instances.iter_mut() {
            if let Some(child) = inst.child.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
            if let Some(path) = inst.handoff.take() {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// Send one UI preview request to a running client's worker and wait for
    /// its reply: the `data` of the worker's `ui_reply` (the same JSON the
    /// local session UI's /api/runtime/* route returns). Requests are matched
    /// to replies by id, so any number may be in flight (up to
    /// UI_MAX_IN_FLIGHT per client). Nothing is sent while no one asks, so an
    /// unwatched client does no UI work.
    pub async fn ui_request(&self, instance: u32, request: UiRequest) -> Result<Value, String> {
        request.check()?;
        let timeout = request.timeout();
        let key = self.ui_next.fetch_add(1, Ordering::Relaxed);
        let rx = {
            let mut inner = self.inner.lock().unwrap();
            let index = inner.instances.iter().position(|i| i.id == instance).ok_or("That client is gone")?;
            let inst = &inner.instances[index];
            if !inst.alive() || inst.stopping.is_some() {
                return Err("That client isn't running".into());
            }
            if inst.ui_unsupported {
                return Err(UI_UNSUPPORTED.into());
            }
            // Assets come from the content store, not the VM.
            if !inst.luau_ready && !matches!(request, UiRequest::Asset(_)) {
                return Err("That client is still loading".into());
            }
            let generation = inst.generation;
            if inner.ui_waiters.values().filter(|w| w.instance == instance && !w.net).count() >= UI_MAX_IN_FLIGHT {
                return Err("Too many UI requests are waiting on this client".into());
            }
            let (tx, rx) = oneshot::channel();
            inner.ui_waiters.insert(key, UiWaiter { instance, generation, net: false, reply: tx });
            let frame = request.frame(key);
            let sent = inner.instances[index].stdin.as_mut().map(|stdin| send(stdin, &frame));
            if !matches!(sent, Some(Ok(()))) {
                inner.ui_waiters.remove(&key);
                return Err("Could not reach this client".into());
            }
            rx
        };
        // Forget the request however this ends: answered, timed out, or the
        // caller gone (a closed browser tab drops this future).
        struct Forget<'a>(&'a Manager, u64);
        impl Drop for Forget<'_> {
            fn drop(&mut self) {
                if let Ok(mut inner) = self.0.inner.lock() {
                    inner.ui_waiters.remove(&self.1);
                }
            }
        }
        let _forget = Forget(self, key);
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            // The waiter was dropped: the client exited (or the app is closing).
            Ok(Err(_)) => Err("The client exited".into()),
            Err(_) => Err("The client didn't answer in time".into()),
        }
    }

    /// One network inspector, remote spy or packet controls request (`action`
    /// is stats, log, spy, set, clear or control; `args` its fields) for a
    /// running client's worker, answered from the worker's input thread
    /// without waiting on its Luau engine. Works from the moment the worker
    /// runs, before the client is in the game.
    pub async fn net_request(&self, instance: u32, action: &str, args: Value) -> Result<Value, String> {
        if !NET_ACTIONS.contains(&action) {
            return Err(format!("Unknown network request: {action}"));
        }
        let Value::Object(mut frame) = args else {
            return Err("Invalid network request".into());
        };
        if serde_json::to_vec(&frame).map_or(usize::MAX, |b| b.len()) > 4096 {
            return Err("The network request is too large".into());
        }
        let key = self.ui_next.fetch_add(1, Ordering::Relaxed);
        frame.remove("instance");
        frame.insert("op".into(), json!("net"));
        frame.insert("id".into(), json!(key));
        frame.insert("action".into(), json!(action));
        let rx = {
            let mut inner = self.inner.lock().unwrap();
            let index = inner.instances.iter().position(|i| i.id == instance).ok_or("That client is gone")?;
            let inst = &inner.instances[index];
            if !inst.alive() || inst.stopping.is_some() {
                return Err("That client isn't running".into());
            }
            if inst.spec.sandbox {
                return Err("A sandbox has no network connection".into());
            }
            let generation = inst.generation;
            if inner.ui_waiters.values().filter(|w| w.instance == instance && w.net).count() >= UI_MAX_IN_FLIGHT {
                return Err("Too many network requests are waiting on this client".into());
            }
            let (tx, rx) = oneshot::channel();
            inner.ui_waiters.insert(key, UiWaiter { instance, generation, net: true, reply: tx });
            let sent = inner.instances[index].stdin.as_mut().map(|stdin| send(stdin, &Value::Object(frame)));
            if !matches!(sent, Some(Ok(()))) {
                inner.ui_waiters.remove(&key);
                return Err("Could not reach this client".into());
            }
            rx
        };
        struct Forget<'a>(&'a Manager, u64);
        impl Drop for Forget<'_> {
            fn drop(&mut self) {
                if let Ok(mut inner) = self.0.inner.lock() {
                    inner.ui_waiters.remove(&self.1);
                }
            }
        }
        let _forget = Forget(self, key);
        let timeout = if cfg!(test) { Duration::from_secs(2) } else { Duration::from_secs(8) };
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("The client exited".into()),
            Err(_) => Err("The client didn't answer in time".into()),
        }
    }

    pub fn views(&self) -> Vec<InstanceView> {
        self.inner.lock().unwrap().instances.iter().map(Instance::view).collect()
    }

    pub fn logs(&self, instance: Option<u32>, limit: usize) -> Vec<LogLine> {
        let inner = self.inner.lock().unwrap();
        let mut lines: Vec<LogLine> = inner
            .instances
            .iter()
            .filter(|i| instance.is_none_or(|id| id == i.id))
            .flat_map(|i| i.feed.ring.iter().cloned())
            .collect();
        lines.sort_by_key(|l| l.seq);
        let skip = lines.len().saturating_sub(limit);
        lines.split_off(skip)
    }

    /// Keep every client's full output in `dir` (emptied first), for search.
    /// Without one, search covers only the recent lines in memory.
    pub fn set_log_dir(&self, dir: Option<PathBuf>) {
        let history = History::open(dir);
        self.inner.lock().unwrap().history = history;
    }

    /// Searches every line the clients printed (the history on disk), newest
    /// first, a page at a time. Runs one search at a time; call it off the
    /// async runtime (it reads files).
    pub fn search_logs(&self, query: &SearchQuery) -> Result<SearchPage, String> {
        let _one = self.search_gate.lock().unwrap();
        let started = std::time::Instant::now();
        let matcher = logbook::Matcher::new(query)?;
        let limit = logbook::clamp_limit(query.limit);
        let before = query.before_seq.unwrap_or(u64::MAX);
        let mut inner = self.inner.lock().unwrap();
        if inner.history.enabled() {
            let files = inner.history.snapshot(query.instance);
            drop(inner);
            let hits = logbook::search_files(&matcher, &files, before, limit);
            return Ok(logbook::page(hits, limit, started, true));
        }
        let lines = inner.instances.iter().filter(|i| query.instance.is_none_or(|id| id == i.id)).flat_map(|i| i.feed.ring.iter());
        let hits = logbook::search_lines(&matcher, lines, before, limit);
        Ok(logbook::page(hits, limit, started, false))
    }

    /// A client's lines around `seq`: `before` lines, that line, `after` lines.
    pub fn logs_around(&self, instance: u32, seq: u64, before: usize, after: usize) -> Vec<LogLine> {
        let (before, after) = (before.min(500), after.min(500));
        let mut inner = self.inner.lock().unwrap();
        if inner.history.enabled() {
            let files = inner.history.snapshot(Some(instance));
            drop(inner);
            return files.first().map(|(_, segments)| logbook::around_files(instance, segments, seq, before, after)).unwrap_or_default();
        }
        let Some(inst) = inner.instances.iter().find(|i| i.id == instance) else { return Vec::new() };
        let ring = &inst.feed.ring;
        let index = ring.iter().position(|l| l.seq >= seq).unwrap_or(ring.len());
        ring.iter().skip(index.saturating_sub(before)).take(before.min(index) + after + 1).cloned().collect()
    }

    pub fn history(&self, id: u32) -> Vec<(u64, u64)> {
        self.inner
            .lock()
            .unwrap()
            .instances
            .iter()
            .find(|i| i.id == id)
            .map(|i| i.ram.iter().copied().collect())
            .unwrap_or_default()
    }

    /// The server a client actually landed in (for "same server" batches).
    pub fn job_of(&self, id: u32) -> Option<(String, bool)> {
        let inner = self.inner.lock().unwrap();
        let inst = inner.instances.iter().find(|i| i.id == id)?;
        Some((inst.job_id.clone().unwrap_or_default(), inst.ended_at.is_some()))
    }

    fn tick_loop(self: Arc<Self>) {
        let mut system = System::new();
        let mut last_cpu = 0u64;
        let mut last_emit = 0u64;
        loop {
            // Output goes to the app every FLUSH_MS; everything else here
            // keeps its own pace (see the times below).
            thread::sleep(Duration::from_millis(logbook::FLUSH_MS));
            if self.shutting_down.load(Ordering::Relaxed) {
                return;
            }
            let now = util::now_ms();
            let mut restart = Vec::new();
            let (views, logs, any_alive) = {
                let mut inner = self.inner.lock().unwrap();
                let mut exited = Vec::new();
                for (index, inst) in inner.instances.iter_mut().enumerate() {
                    if let Some(child) = inst.child.as_mut() {
                        match child.try_wait() {
                            Ok(Some(status)) => exited.push((index, Some(status))),
                            Ok(None) => {
                                if inst.stopping.is_some_and(|at| now.saturating_sub(at) > 6000) {
                                    let _ = child.kill();
                                }
                            }
                            Err(_) => exited.push((index, None)),
                        }
                    }
                    let signed_in = !matches!(inst.phase.as_str(), "" | "authenticating");
                    if inst.handoff.is_some()
                        && (signed_in || !inst.alive() || now.saturating_sub(inst.started_at) > 45_000)
                    {
                        if let Some(path) = inst.handoff.take() {
                            let _ = std::fs::remove_file(path);
                        }
                    }
                    if inst.alive() && inst.rss > 0 && now.saturating_sub(inst.last_ram) >= 1000 {
                        inst.last_ram = now;
                        if inst.ram.len() >= RAM_POINTS {
                            inst.ram.pop_front();
                        }
                        inst.ram.push_back((now, inst.rss));
                    }
                    if inst.rejoin_at.is_some_and(|at| now >= at) {
                        restart.push(inst.id);
                    }
                }
                for (index, status) in exited {
                    self.on_exit(&mut inner, index, status, now);
                }
                if now.saturating_sub(last_cpu) >= 1000 {
                    last_cpu = now;
                    let pids: Vec<Pid> = inner
                        .instances
                        .iter()
                        .filter(|i| i.alive())
                        .filter_map(|i| i.pid.map(Pid::from_u32))
                        .collect();
                    if !pids.is_empty() {
                        system.refresh_processes_specifics(
                            ProcessesToUpdate::Some(&pids),
                            true,
                            ProcessRefreshKind::nothing().with_cpu().with_memory(),
                        );
                        for inst in inner.instances.iter_mut().filter(|i| i.alive()) {
                            if let Some(process) = inst.pid.and_then(|p| system.process(Pid::from_u32(p))) {
                                inst.cpu = process.cpu_usage();
                                if inst.rss == 0 {
                                    inst.rss = process.memory();
                                }
                            }
                        }
                    }
                }
                let any_alive = inner.instances.iter().any(|i| i.alive() || i.rejoin_at.is_some());
                let logs = inner.flush_logs(now);
                // Client cards refresh twice a second, not on every batch of log lines.
                let views = if now.saturating_sub(last_emit) >= 500 {
                    Some(inner.instances.iter().map(Instance::view).collect::<Vec<_>>())
                } else {
                    None
                };
                (views, logs, any_alive)
            };
            for id in restart {
                if let Err(error) = self.start_process(id) {
                    let mut inner = self.inner.lock().unwrap();
                    inner.log(id, "error", error);
                    if let Some(inst) = inner.instances.iter_mut().find(|i| i.id == id) {
                        inst.rejoin_at = None;
                        inst.failed = true;
                        inst.ended_at = Some(util::now_ms());
                    }
                }
            }
            if !logs.is_empty() {
                (self.emit)("rove://logs", serde_json::to_value(&logs).unwrap_or_default());
            }
            if let Some(views) = views {
                if any_alive || now.saturating_sub(last_emit) >= 2000 {
                    last_emit = now;
                    (self.emit)("rove://instances", serde_json::to_value(&views).unwrap_or_default());
                }
            }
        }
    }

    fn on_exit(&self, inner: &mut Inner, index: usize, status: Option<ExitStatus>, now: u64) {
        let id = inner.instances[index].id;
        // Its UI preview requests end now ("The client exited").
        inner.ui_waiters.retain(|_, w| w.instance != id);
        let (schedule, note) = {
            let inst = &mut inner.instances[index];
            inst.child = None;
            inst.stdin = None;
            inst.pid = None;
            inst.luau_ready = false;
            inst.cpu = 0.0;
            inst.ended_at = Some(now);
            if let Some(path) = inst.handoff.take() {
                let _ = std::fs::remove_file(path);
            }
            if !inst.report_seen {
                inst.failed = inst.stopping.is_none();
                inst.end_reason = Some(match status.and_then(|s| s.code()) {
                    Some(0) | None if inst.stopping.is_some() => "Left the game".into(),
                    Some(code) => format!("The client exited (code {code})"),
                    None => "The client was stopped".into(),
                });
            }
            let planned = inst.stopping.is_some()
                || inst.kicked
                || inst.spec.sandbox
                || (!inst.failed
                    && !inst.spec.options.endless
                    && inst.connected_at.is_some_and(|at| {
                        now.saturating_sub(at) + 15_000 >= inst.spec.options.seconds() * 1000
                    }));
            if inst.spec.options.auto_rejoin && !planned && !self.shutting_down.load(Ordering::Relaxed) {
                inst.rejoins.retain(|t| now.saturating_sub(*t) < REJOIN_WINDOW_MS);
                if inst.rejoins.len() < REJOIN_LIMIT {
                    let delay = 5_000u64 << inst.rejoins.len();
                    inst.rejoins.push(now);
                    inst.rejoin_at = Some(now + delay);
                    // A chosen server that refused the join (full, shut down,
                    // restricted) will refuse again: let Roblox pick one.
                    let any_server = inst.connected_at.is_none() && inst.spec.job_id.take().is_some();
                    (true, format!(
                        "Rejoining{} in {} s (attempt {} of {})",
                        if any_server { " any server" } else { "" },
                        delay / 1000,
                        inst.rejoins.len(),
                        REJOIN_LIMIT
                    ))
                } else {
                    (false, "Stopped rejoining: 3 disconnects within 10 minutes".to_owned())
                }
            } else if inst.kicked && inst.spec.options.auto_rejoin && inst.stopping.is_none() {
                (false, "Not rejoining: the game kicked this account".to_owned())
            } else {
                (false, String::new())
            }
        };
        if !note.is_empty() {
            inner.log(id, if schedule { "notice" } else { "error" }, note);
        }
    }
}

/// Whether the game kicked the client: a server kick (packet 152, Player:Kick
/// on the server), Roblox's DisconnectLuaKick close code 267, or the local
/// player kicked by a client script. Network drops, timeouts and server
/// shutdowns are not kicks, and auto-rejoin still covers them.
fn game_kick(report: &Value) -> bool {
    const DISCONNECT_LUA_KICK: i64 = 267;
    let notification = find_key(report, "server_disconnect_notification").filter(|n| n.is_object());
    report["kick_message"].is_string()
        || notification.is_some_and(|n| {
            n["kind"] == "server_kick" || n["reason_code"].as_i64() == Some(DISCONNECT_LUA_KICK)
        })
        || report["application_close"]["reason_code"].as_i64() == Some(DISCONNECT_LUA_KICK)
}

/// The first value stored under `key` anywhere in `value` (depth-first).
fn find_key<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => map
            .get(key)
            .filter(|v| !v.is_null())
            .or_else(|| map.values().find_map(|v| find_key(v, key))),
        Value::Array(items) => items.iter().find_map(|v| find_key(v, key)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_result_lines_leave_the_console() {
        // Ordinary replies are left alone (and not copied).
        let plain = json!({"output": "hello\nWARN: careful", "console_events": [{"text": "x"}]});
        assert!(take_api_marks(&plain).0.is_none());
        let reply = json!({"output": "hello\n@@rove-api@@ j1 ok number:1\nbye",
            "console_events": [{"text": "@@rove-api@@ j1 ok number:1"}, {"text": "kept"}]});
        let (cleaned, marks) = take_api_marks(&reply);
        let cleaned = cleaned.unwrap();
        assert_eq!(cleaned["output"], "hello\nbye");
        assert_eq!(cleaned["console_events"], json!([{"text": "kept"}]));
        assert_eq!(marks, vec!["@@rove-api@@ j1 ok number:1".to_owned()], "the same line twice is one result");
        // Only at the start of a line.
        assert!(take_api_marks(&json!({"output": "say @@rove-api@@ x"})).1.is_empty());
    }

    #[test]
    fn game_kicks_stop_auto_rejoin_but_drops_and_shutdowns_do_not() {
        let kick = json!({"ok":true,"server_disconnect_notification":{"packet_id":152,"kind":"server_kick",
            "reason_code":267,"reason":"Your account must be a week old","extra":null}});
        assert!(game_kick(&kick));
        let nested = json!({"ok":false,"session":{"server_disconnect_notification":{"kind":"server_kick","reason_code":267,"reason":null}}});
        assert!(game_kick(&nested));
        assert!(game_kick(&json!({"kick_message":"You were kicked from this experience: bye"})));
        assert!(game_kick(&json!({"application_close":{"application":4,"reason_class":12,"reason_code":267}})));
        assert!(game_kick(&json!({"server_disconnect_notification":{"kind":"disconnection_notification","reason_code":267,"reason":"x"}})));
        // Not kicks: shutdowns, lost connections, timeouts, a normal end.
        for report in [
            json!({"ok":false,"server_disconnect_notification":{"kind":"disconnection_notification","reason_code":288,"reason":"The server has shut down"}}),
            json!({"ok":false,"server_disconnect_notification":{"kind":"connection_lost","reason_code":null,"reason":null}}),
            json!({"ok":false,"close_kind":"transport_timed_out","application_close":null}),
            json!({"ok":false,"application_close":{"application":4,"reason_class":12,"reason_code":34}}),
            json!({"ok":true,"stage":"receive_duration_complete"}),
        ] {
            assert!(!game_kick(&report), "{report}");
        }
    }

    fn worker() -> Option<PathBuf> {
        let path = std::env::var_os("ROVE_WORKER_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".cache/rove-terminal/target/release/rove-session-worker"));
        path.is_file().then_some(path)
    }

    fn wait(what: &str, mut ok: impl FnMut() -> bool) {
        let start = std::time::Instant::now();
        while !ok() {
            assert!(start.elapsed() < Duration::from_secs(30), "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// UI preview plumbing against a stand-in worker (a shell script that
    /// answers like the real one): replies matched by id when many are in
    /// flight, worker errors, request checks, a timeout, an old worker, and a
    /// client that exits mid-request.
    #[test]
    fn ui_requests_match_replies_time_out_and_end_with_the_client() {
        let dir = std::env::temp_dir().join(format!("rove-ui-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-worker");
        // Keys arrive sorted (after, id, op, parts). Renders answer in
        // reverse order once four have arrived, to prove matching by id.
        std::fs::write(
            &script,
            r#"#!/bin/sh
echo '{"kind":"telemetry","data":{"phase":"sandbox","luau_ready":true}}'
held=""
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"op":"leave"'*) exit 0 ;;
    *'"after":5,'*) ;;
    *'"op":"ui_render"'*'"parts":false'*)
      held="$held $id"
      set -- $held
      if [ $# -ge 4 ]; then
        for h in $(echo $held | tr ' ' '\n' | sort -rn); do
          echo '{"kind":"ui_reply","id":'$h',"ok":true,"data":{"ok":true,"sample":'$h'}}'
        done
        held=""
      fi ;;
    *'"op":"ui_render"'*) echo '{"kind":"ui_reply","id":'$id',"ok":true,"data":{"ok":true,"parts":true}}' ;;
    *'"op":"ui_gui"'*) echo '{"kind":"ui_reply","id":'$id',"ok":false,"error":"GUI target is not attached"}' ;;
    *'"op":"ui_asset"'*) echo '{"kind":"error","message":"Unknown console request"}' ;;
    *'"op":"ui_display"'*) exit 3 ;;
  esac
done
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let manager = Manager::new(Arc::new(|_, _| {}), script, dir.join("handoff"));
        let options = LaunchOptions { lightweight: false, physics: true, lua_memory_mib: 32, minutes: 1, auto_rejoin: false, endless: false };
        let spec = LaunchSpec { account_id: None, label: "fake".into(), sandbox: true, place_id: None, job_id: None,
            private_link: None, game_name: None, options };
        let id = manager.spawn(spec, None).unwrap();
        wait("readiness", || manager.views().iter().any(|v| v.id == id && v.luau_ready));
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        runtime.block_on(async {
            use UiRequest::*;
            // Unknown client, bad requests: refused before anything is sent.
            assert_eq!(manager.ui_request(999, Render { after: None, parts: false }).await.unwrap_err(), "That client is gone");
            assert!(manager.ui_request(id, Render { after: Some(0), parts: false }).await.is_err());
            assert!(manager.ui_request(id, Gui(json!("click"))).await.is_err());
            let big = json!({"kind":"text","id":"x","text":"a".repeat(20_000)});
            assert!(manager.ui_request(id, Gui(big)).await.unwrap_err().contains("too large"));
            // Four renders in flight, answered in reverse: each gets its own.
            let replies = futures::future::join_all((0..4).map(|_| manager.ui_request(id, Render { after: None, parts: false }))).await;
            let samples: Vec<u64> = replies.iter().map(|r| r.as_ref().unwrap()["sample"].as_u64().unwrap()).collect();
            let mut sorted = samples.clone();
            sorted.sort_unstable();
            sorted.dedup();
            assert_eq!(sorted.len(), 4, "{samples:?}");
            // parts:true is passed through.
            assert_eq!(manager.ui_request(id, Render { after: None, parts: true }).await.unwrap()["parts"], true);
            // A worker error comes back as Err with its message.
            let gui = manager.ui_request(id, Gui(json!({"kind":"click","id":"x"}))).await;
            assert_eq!(gui.unwrap_err(), "GUI target is not attached");
            // No reply: a timeout, and the waiter is cleaned up.
            let slow = manager.ui_request(id, Render { after: Some(5), parts: false }).await;
            assert_eq!(slow.unwrap_err(), "The client didn't answer in time");
            assert!(manager.inner.lock().unwrap().ui_waiters.is_empty());
            // An old worker: refused once, then failed fast.
            let old = manager.ui_request(id, Asset(json!({"kind":"image","reference":"rbxassetid://1"}))).await;
            assert_eq!(old.unwrap_err(), UI_UNSUPPORTED);
            assert_eq!(manager.ui_request(id, Asset(json!({"kind":"image","reference":"rbxassetid://1"}))).await.unwrap_err(), UI_UNSUPPORTED);
            manager.inner.lock().unwrap().instances[0].ui_unsupported = false;
            // The client exits while a request waits.
            let gone = manager.ui_request(id, Display(json!({"size":[800,600]}))).await;
            assert_eq!(gone.unwrap_err(), "The client exited");
            assert_eq!(
                manager.ui_request(id, Render { after: None, parts: false }).await.unwrap_err(),
                "That client isn't running"
            );
        });
        assert!(manager.inner.lock().unwrap().ui_waiters.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Network tools requests reach the worker as `{"op":"net",...}` with
    /// their fields, are matched to `net_reply` by id, and an old worker's
    /// refusal fails them without turning off the UI preview.
    #[test]
    fn net_requests_match_replies_and_old_workers_fail_cleanly() {
        let dir = std::env::temp_dir().join(format!("rove-net-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-worker");
        std::fs::write(
            &script,
            r#"#!/bin/sh
echo '{"kind":"telemetry","data":{"phase":"connecting","luau_ready":false}}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"op":"leave"'*) exit 0 ;;
    *'"action":"stats"'*) echo '{"kind":"net_reply","id":'$id',"ok":true,"data":{"connected":true}}' ;;
    *'"action":"control"'*'"freeze":true'*) echo '{"kind":"net_reply","id":'$id',"ok":true,"data":{"freeze":true}}' ;;
    *'"action":"set"'*) echo '{"kind":"net_reply","id":'$id',"ok":false,"error":"bad field"}' ;;
    *'"action":"log"'*) echo '{"kind":"error","message":"Unknown console request"}' ;;
  esac
done
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let manager = Manager::new(Arc::new(|_, _| {}), script, dir.join("handoff"));
        let options = LaunchOptions { lightweight: false, physics: true, lua_memory_mib: 32, minutes: 1, auto_rejoin: false, endless: false };
        let spec = LaunchSpec { account_id: None, label: "fake".into(), sandbox: false, place_id: Some(1), job_id: None,
            private_link: None, game_name: None, options };
        let id = manager.spawn(spec, Some("cookie".into())).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        runtime.block_on(async {
            // Before Luau is ready: the network tools already answer.
            assert_eq!(manager.net_request(id, "stats", json!({"instance": id})).await.unwrap()["connected"], true);
            assert_eq!(manager.net_request(id, "control", json!({"freeze": true})).await.unwrap()["freeze"], true);
            assert_eq!(manager.net_request(id, "set", json!({"log": 1})).await.unwrap_err(), "bad field");
            assert!(manager.net_request(id, "raw_send", json!({})).await.unwrap_err().contains("Unknown network request"));
            assert!(manager.net_request(id, "stats", json!("x")).await.is_err());
            assert!(manager.net_request(id, "log", json!({"text": "a".repeat(5000)})).await.unwrap_err().contains("too large"));
            assert_eq!(manager.net_request(999, "stats", json!({})).await.unwrap_err(), "That client is gone");
            assert_eq!(manager.net_request(id, "log", json!({})).await.unwrap_err(), NET_UNSUPPORTED);
            assert!(!manager.inner.lock().unwrap().instances[0].ui_unsupported);
        });
        assert!(manager.inner.lock().unwrap().ui_waiters.is_empty());
        manager.stop(&[id]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A real worker in its offline sandbox: launch, run Luau, read the
    /// output, then leave. Skipped when no worker build is present.
    #[test]
    fn sandbox_client_runs_scripts_and_leaves() {
        let Some(worker) = worker() else {
            eprintln!("no rove-session-worker build; skipping");
            return;
        };
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = events.clone();
        let emit: Emit = Arc::new(move |name, _| seen.lock().unwrap().push(name.to_owned()));
        let dir = std::env::temp_dir().join(format!("rove-desktop-test-{}", uuid::Uuid::new_v4().simple()));
        let manager = Manager::new(emit, worker, dir.join("handoff"));
        manager.set_autoexec(vec![("boot".into(), "print('autoexec ran')".into())], true);
        let options = LaunchOptions { lightweight: false, physics: true, lua_memory_mib: 32, minutes: 1, auto_rejoin: false, endless: false };
        let id = manager
            .spawn(LaunchSpec { account_id: None, label: "sandbox".into(), sandbox: true, place_id: None, job_id: None,
                private_link: None, game_name: Some("Local sandbox".into()), options }, None)
            .unwrap();
        // Queued before Luau is ready, then flushed on readiness.
        let early = manager.execute(&[id], "print('queued early')");
        assert!(matches!(early[0]["state"].as_str(), Some("queued" | "sent")), "{early:?}");
        wait("Luau readiness", || manager.views().iter().any(|v| v.id == id && v.luau_ready));
        let result = manager.execute(&[id], "print('hello from the test'); warn('careful'); return 6 * 7, 'done'");
        assert_eq!(result[0]["state"], "sent");
        wait("script output", || {
            let logs = manager.logs(Some(id), 500);
            logs.iter().any(|l| l.level == "result" && l.text == "42, \"done\"")
                && logs.iter().any(|l| l.level == "print" && l.text == "hello from the test")
                && logs.iter().any(|l| l.level == "warn" && l.text == "careful")
                && logs.iter().any(|l| l.text == "autoexec ran")
                && logs.iter().any(|l| l.text == "queued early")
        });
        let view = manager.views().into_iter().find(|v| v.id == id).unwrap();
        assert!(view.rss > 1_000_000, "worker RSS should be reported: {}", view.rss);
        assert_eq!(view.status, "sandbox");
        manager.stop(&[id]);
        wait("the client to end", || manager.views().iter().any(|v| v.id == id && v.ended_at.is_some()));
        let view = manager.views().into_iter().find(|v| v.id == id).unwrap();
        assert!(!view.failed, "{:?}", view.end_reason);
        assert!(view.rejoin_at.is_none());
        assert!(events.lock().unwrap().iter().any(|e| e == "rove://instances"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
