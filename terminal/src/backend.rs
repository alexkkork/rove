use crate::search::Game;
#[cfg(feature = "embedded-worker")]
use headless_luau::{
    account_auth::AccountSession,
    dashboard::{DashboardControl, DashboardPump},
    join_coordinator::{self, CancellationToken, JoinOutcome},
    live_runtime::RuntimeConfig,
    runtime_owner::Runtime,
    ui_preview::UiPreview,
};
use serde_json::{json, Value};
#[cfg(feature = "embedded-worker")]
use std::{
    io,
    sync::{mpsc::TryRecvError, Arc},
};
use std::{
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct Options {
    pub credential_file: Option<PathBuf>,
    pub seconds: u64,
    pub memory_mib: u32,
    pub physics: bool,
    pub lightweight: bool,
    /// AFK profile: lightweight, and a StreamingEnabled server is told this client has
    /// little memory, so it streams only its minimum radius around the character.
    /// Also low-power: fewer script frames while nothing happens (`afk_frame_interval`).
    pub afk: bool,
    /// The AFK idle frame rate (2..30, default 10).
    pub afk_fps: Option<u32>,
    /// A specific public server (job id) of the target place.
    pub job_id: Option<String>,
    /// Save-game session: record and save everything into this folder.
    pub save_game: Option<PathBuf>,
    /// Purchase policy (JSON, see headless_luau::purchases): `--purchases`
    /// or `ROVE_PURCHASES`. Without one, every purchase prompt is declined.
    pub purchases: Option<String>,
    /// AFK mode (`--join-only`): join and stay connected with no Luau VM and
    /// almost no world kept (headless_luau::live_session::run_presence).
    pub join_only: bool,
    /// The account's proxy (`--proxy-file`): a private handoff file holding
    /// its URL; every connection then goes through it (headless_luau::egress).
    pub proxy_file: Option<PathBuf>,
    /// `--proxy-check`: test the proxy in `proxy_file`, print the result, exit.
    pub proxy_check: bool,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            credential_file: std::env::var_os("ROVE_COOKIE_FILE").map(PathBuf::from),
            seconds: 3600,
            // Script-heavy games exhaust a small Luau heap in seconds (the VM
            // raises "not enough memory"); 512 MiB (the clamp max) holds them
            // and, being a soft allocator ceiling, costs nothing for light ones.
            memory_mib: 512,
            physics: true,
            lightweight: false,
            afk: false,
            afk_fps: None,
            job_id: None,
            save_game: None,
            purchases: std::env::var("ROVE_PURCHASES").ok().filter(|v| !v.trim().is_empty()),
            join_only: false,
            proxy_file: None,
            proxy_check: false,
        }
    }
}
#[derive(Clone)]
pub enum Target {
    Game(Game),
    /// A Roblox private-server share link (roblox.com/share?code=…&type=Server).
    PrivateLink(String),
    Sandbox,
}
impl Target {
    pub fn name(&self) -> &str {
        match self {
            Self::Game(g) => &g.name,
            Self::PrivateLink(_) => "private server",
            Self::Sandbox => "local Luau sandbox",
        }
    }
    #[allow(dead_code)]
    pub fn place_id(&self) -> Option<u64> {
        match self {
            Self::Game(g) => Some(g.place_id),
            Self::PrivateLink(_) | Self::Sandbox => None,
        }
    }
}

pub struct Backend {
    pub child: Child,
    input: ChildStdin,
    pub events: Receiver<Value>,
    pub stopping: Option<Instant>,
}
impl Backend {
    pub fn start(target: &Target, options: &Options) -> Result<Self, String> {
        let executable = worker_executable()?;
        let mut command = Command::new(executable);
        command.arg("--worker").args([
            "--seconds",
            &options.seconds.to_string(),
            "--lua-memory-mib",
            &options.memory_mib.to_string(),
        ]);
        match target {
            Target::Game(g) => {
                command.args(["--place-id", &g.place_id.to_string()]);
            }
            Target::PrivateLink(link) => {
                command.args(["--private-link", link]);
            }
            Target::Sandbox => {
                command.arg("--offline");
            }
        }
        if let Some(path) = &options.credential_file {
            command.arg("--credential-file").arg(path);
        }
        if !options.physics {
            command.arg("--no-physics");
        }
        if options.lightweight {
            command.arg("--lightweight");
        }
        if options.afk {
            command.arg("--afk");
        }
        if let Some(fps) = options.afk_fps {
            command.args(["--afk-fps", &fps.to_string()]);
        }
        if let Some(job) = &options.job_id {
            command.args(["--job-id", job]);
        }
        if options.join_only {
            command.arg("--join-only");
        }
        if let Some(path) = &options.proxy_file {
            // The person's own proxy file on their own machine, as for `rove
            // join`: its host is looked up and may be on their network. Only
            // rove-web's handoffs must name the public address it checked.
            command.arg("--proxy-file").arg(path).env("ROVE_PROXY_ALLOW_PRIVATE", "1");
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| "Could not start the Rust client worker")?;
        let input = child.stdin.take().ok_or("Worker input unavailable")?;
        let output = child.stdout.take().ok_or("Worker output unavailable")?;
        let errors = child
            .stderr
            .take()
            .ok_or("Worker error stream unavailable")?;
        let (tx, events) = mpsc::sync_channel(64);
        let errors_tx = tx.clone();
        thread::spawn(move || {
            let mut reader = BufReader::new(output);
            loop {
                match read_frame(&mut reader) {
                    Ok(Some(frame)) => {
                        if tx.send(frame).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        let _ = tx.send(json!({"kind":"error","message":error}));
                        break;
                    }
                }
            }
        });
        thread::spawn(move || {
            let mut reader = BufReader::new(errors);
            loop {
                let mut line = String::new();
                match reader.by_ref().take(16 * 1024).read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if errors_tx
                            .send(json!({"kind":"notice","message":line}))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });
        Ok(Self {
            child,
            input,
            events,
            stopping: None,
        })
    }
    pub fn send(&mut self, value: Value) -> Result<(), String> {
        serde_json::to_writer(&mut self.input, &value).map_err(|_| "Client input closed")?;
        self.input
            .write_all(b"\n")
            .and_then(|_| self.input.flush())
            .map_err(|_| "Client input closed".into())
    }
    pub fn stop(&mut self) {
        if self.stopping.is_none() {
            let _ = self.send(json!({"op":"leave"}));
            self.stopping = Some(Instant::now());
        }
    }
    pub fn reap_if_finished(&mut self) -> bool {
        if self
            .stopping
            .is_some_and(|at| at.elapsed() > Duration::from_secs(6))
        {
            let _ = self.child.kill();
        }
        self.child.try_wait().ok().flatten().is_some()
    }
}
impl Drop for Backend {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

fn worker_executable() -> Result<PathBuf, String> {
    let current = std::env::current_exe().map_err(|_| "Cannot find the terminal executable")?;
    #[cfg(feature = "embedded-worker")]
    {
        Ok(current)
    }
    #[cfg(not(feature = "embedded-worker"))]
    {
        let path = std::env::var_os("ROVE_WORKER_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                current.with_file_name(if cfg!(windows) {
                    "rove-session-worker.exe"
                } else {
                    "rove-session-worker"
                })
            });
        if !path.is_file() {
            return Err("Client worker is missing. Run terminal/run.sh --rebuild-worker (run.ps1 on Windows).".into());
        }
        if path.canonicalize().ok() == current.canonicalize().ok() {
            return Err(
                "ROVE_WORKER_BIN must point to the embedded session worker, not the dashboard."
                    .into(),
            );
        }
        Ok(path)
    }
}

// Keep the JSON worker entry point available to protocol clients and tests.
#[cfg(not(feature = "embedded-worker"))]
pub fn worker(_target: Target, _options: Options) -> Result<(), String> {
    let mut command = Command::new(worker_executable()?);
    command.args(std::env::args_os().skip(1));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(format!("Could not start client worker: {}", command.exec()))
    }
    #[cfg(not(unix))]
    {
        let status = command
            .status()
            .map_err(|e| format!("Could not start client worker: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("Client worker exited with {status}"))
        }
    }
}

pub fn read_frame(reader: &mut impl BufRead) -> Result<Option<Value>, String> {
    let mut bytes = Vec::new();
    reader
        .take(2 * 1024 * 1024 + 1)
        .read_until(b'\n', &mut bytes)
        .map_err(|_| "Worker output interrupted")?;
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.len() > 2 * 1024 * 1024 {
        return Err("Worker message exceeded 2 MiB".into());
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| "Worker sent an invalid message".into())
}
#[cfg(feature = "embedded-worker")]
fn send_stdout(event: &Value) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, event)?;
    stdout.write_all(b"\n")?;
    stdout.flush()
}

/// Answer one `{"op":"net","id":…,"action":…}` request with a `net_reply`
/// carrying the same id.
#[cfg(feature = "embedded-worker")]
fn net_reply(request: &Value) -> Value {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    if !(id.is_u64() || id.as_str().is_some_and(|s| s.len() <= 64)) {
        return json!({"kind":"net_reply","id":Value::Null,"ok":false,"error":"Network request needs an id"});
    }
    let action = request["action"].as_str().unwrap_or("");
    match headless_luau::net_inspector::handle(action, request) {
        Ok(data) => json!({"kind":"net_reply","id":id,"ok":true,"data":data}),
        Err(error) => json!({"kind":"net_reply","id":id,"ok":false,"error":error}),
    }
}

#[cfg(feature = "embedded-worker")]
pub fn worker(target: Target, options: Options) -> Result<(), String> {
    // --proxy-check: one {"kind":"proxy_check","report":{...}} line, whatever
    // goes wrong, then exit. Nothing joins.
    if options.proxy_check {
        let report = match &options.proxy_file {
            Some(path) => match headless_luau::egress::configure_from_handoff(path) {
                Ok(()) => headless_luau::egress::check(),
                Err(error) => json!({"ok": false, "error": error}),
            },
            None => json!({"ok": false, "error": "--proxy-check needs --proxy-file"}),
        };
        let _ = send_stdout(&json!({"kind":"proxy_check","report":report}));
        return Ok(());
    }
    // The account's proxy carries everything or nothing: an unusable one ends
    // the session here, before any connection, never quietly going direct.
    // It is reached only at the address rove-web checked (the handoff's
    // `addr`), never by looking its name up again. A join first tests it
    // (sign-in, a UDP relay that carries traffic, one exit address); a
    // sandbox joins nothing, so its script HTTP just uses it.
    if let Some(path) = &options.proxy_file {
        let ready = headless_luau::egress::configure_from_handoff(path)
            .map_err(|error| ("proxy_unusable", error))
            .and_then(|()| match &target {
                Target::Sandbox => Ok(()),
                _ => {
                    let _ = send_stdout(&json!({"kind":"notice","message":"Testing the account's proxy before joining…"}));
                    headless_luau::egress::prepare_join().map_err(|refusal| (refusal.stage, refusal.error))
                }
            });
        if let Err((stage, error)) = ready {
            let report = before_connection(stage, error, false);
            let _ = send_stdout(&json!({"kind":"finished","report":report}));
            return Ok(());
        }
    }
    // AFK mode reports its streaming capacity like a low-memory client, so
    // a StreamingEnabled server sends only its minimum radius (it is dropped).
    if options.afk || options.join_only {
        std::env::set_var("ROVE_AFK", "1");
    }
    if let Some(fps) = options.afk_fps {
        // Read once by the client (`afk_frame_interval`), before any session starts.
        std::env::set_var("ROVE_AFK_FPS", fps.to_string());
    }
    if options.lightweight || options.afk {
        std::env::set_var("ROVE_LIGHTWEIGHT", "1");
        if std::env::var_os("ROVE_PROPERTY_CACHE_MIB").is_none() {
            std::env::set_var("ROVE_PROPERTY_CACHE_MIB", "1");
        }
    }
    let control = DashboardControl::new();
    // The app's UI preview tab: answered only when asked (ui_* requests).
    control.attach_ui(UiPreview::new(
        Box::new(|line: &[u8]| {
            let mut stdout = io::stdout().lock();
            let _ = stdout
                .write_all(line)
                .and_then(|_| stdout.write_all(b"\n"))
                .and_then(|_| stdout.flush());
        }),
        headless_luau::engine_services::local_text::default_content_root(),
    ));
    // Live control from the app (world view, input, chat): answered between
    // frames on the VM owner thread, replies written straight to stdout.
    control.attach_live(headless_luau::live_ops::LiveOps::new(Box::new(|line: &[u8]| {
        let mut stdout = io::stdout().lock();
        let _ = stdout
            .write_all(line)
            .and_then(|_| stdout.write_all(b"\n"))
            .and_then(|_| stdout.flush());
    })));
    if options.join_only {
        control.set_presence_only(true);
        control.update(json!({"afk": true}));
    }
    let cancellation = CancellationToken::new();
    let input_control = control.clone();
    let input_cancel = cancellation.clone();
    thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        loop {
            let result = match read_frame(&mut stdin) {
                Ok(Some(value))
                    if value["op"]
                        .as_str()
                        .or(value["kind"].as_str())
                        .is_some_and(UiPreview::handles) =>
                {
                    let op = value["op"].as_str().or(value["kind"].as_str()).unwrap_or("").to_owned();
                    input_control.ui_request(&op, value)
                }
                // Live control (world view, input, chat): queued for the VM
                // owner thread; always answered with a live_reply.
                Ok(Some(value)) if value["op"].as_str().is_some_and(headless_luau::live_ops::LiveOps::handles) => {
                    input_control.live_request(value);
                    Ok(())
                }
                // The network inspector, spy and controls: answered here, on
                // the input thread, from the session's shared state (never
                // waits for the Luau engine).
                Ok(Some(value)) if value["op"] == "net" => {
                    let reply = net_reply(&value);
                    if send_stdout(&reply).is_err() {
                        break;
                    }
                    Ok(())
                }
                Ok(Some(value)) => match value["op"].as_str() {
                    Some("execute") => value["source"]
                        .as_str()
                        .ok_or_else(|| "Missing source".to_owned())
                        .and_then(|s| input_control.execute(s.to_owned())),
                    Some("status") => value["job_id"]
                        .as_u64()
                        .ok_or_else(|| "Missing job ID".to_owned())
                        .and_then(|id| input_control.status(id)),
                    Some("leave") => break,
                    _ => Err("Unknown console request".into()),
                },
                _ => break,
            };
            if let Err(error) = result {
                input_control.emit(json!({"kind":"error","message":error}));
            }
        }
        input_control.request_leave();
        input_cancel.cancel();
    });
    let run_control = control.clone();
    let run_cancel = cancellation.clone();
    let (tx, rx) = mpsc::sync_channel(1);
    let session = thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match target {
            Target::Sandbox => sandbox(&options, &run_control),
            Target::Game(game) => join(JoinRequest::Place(game.place_id), options, &run_control, &run_cancel),
            Target::PrivateLink(link) => join(JoinRequest::PrivateLink(link), options, &run_control, &run_cancel),
        }))
        .unwrap_or_else(|_| Err("The client worker stopped unexpectedly".into()));
        let _ = tx.send(result);
    });
    let start = Instant::now();
    let mut peak = 0;
    let mut loading = LoadNotice::default();
    let mut ram_budget = headless_luau::memory_budget::GrowingMemoryBudget::default();
    loop {
        let clips = headless_luau::session_control::take_clipboard()
            .into_iter()
            .map(|text| json!({"kind":"clipboard","text":text}));
        let save_progress = headless_luau::save_game::take_progress()
            .map(|progress| json!({"kind":"save_progress","progress":progress}));
        for event in control.drain_events().into_iter().chain(clips).chain(save_progress) {
            if send_stdout(&event).is_err() {
                control.request_leave();
                cancellation.cancel();
                return Err("Terminal closed".into());
            }
        }
        let rss = ram_budget.sample_process();
        peak = peak.max(rss.unwrap_or(0));
        let mut sample = control.telemetry();
        sample["elapsed_seconds"] = json!(start.elapsed().as_secs_f64());
        // Poll before announcing progress: a finished session must not leave
        // telemetry-only consumers displaying a live loading stage.
        let outcome = match rx.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Disconnected) => Some(Err("Session worker disconnected".into())),
            Err(TryRecvError::Empty) => None,
        };
        if let Some(result) = &outcome {
            finish_sample(&mut sample, result.as_ref().is_ok_and(|report| report["ok"] == true));
        } else if let Some(message) = loading.annotate(&mut sample) {
            control.emit(json!({"kind":"notice","message":message}));
        }
        sample["rss_bytes"] = json!(rss);
        sample["peak_sampled_rss_bytes"] = json!(peak);
        sample["ram_budget_bytes"] = json!(ram_budget.limit_bytes());
        sample["ram_buffer_bytes"] = json!(ram_budget.buffer_bytes());
        sample["ram_budget_scope"] = json!("client_process");
        sample["ram_budget_is_soft"] = json!(true);
        sample["live"] = control.live_capabilities();
        if headless_luau::egress::active() {
            sample["proxy"] = headless_luau::egress::describe();
        }
        if send_stdout(&json!({"kind":"telemetry","data":sample})).is_err() {
            control.request_leave();
            cancellation.cancel();
            return Err("Terminal closed".into());
        }
        match outcome {
            Some(result) => {
                for event in control.drain_events() {
                    let _ = send_stdout(&event);
                }
                if let Some(progress) = headless_luau::save_game::take_progress() {
                    let _ = send_stdout(&json!({"kind":"save_progress","progress":progress}));
                }
                let mut report = result.unwrap_or_else(|e| json!({"ok":false,"error":e}));
                ram_budget.observe(peak);
                report["ram_budget_bytes"] = json!(ram_budget.limit_bytes());
                report["ram_buffer_bytes"] = json!(ram_budget.buffer_bytes());
                report["ram_budget_scope"] = json!("client_process");
                report["ram_budget_is_soft"] = json!(true);
                let _ = send_stdout(&json!({"kind":"finished","report":report}));
                let _ = session.join();
                return Ok(());
            }
            None => thread::sleep(Duration::from_millis(250)),
        }
    }
}

#[cfg(feature = "embedded-worker")]
fn sandbox(options: &Options, control: &DashboardControl) -> Result<Value, String> {
    let snapshot = headless_luau::runtime_owner::sandbox_snapshot()?;
    let mut runtime = Runtime::new(snapshot, options.memory_mib)?;
    let mut pump = DashboardPump::new(control.clone());
    control.update(json!({"phase":"sandbox","network_used":false}));
    control.emit(json!({"kind":"notice","message":"Local sandbox ready. Official Luau VM; fixture world; no Roblox connection."}));
    let start = Instant::now();
    // Frames at Roblox's 60 Hz on a deadline, like a joined game's loop: a
    // fixed sleep after each frame's work made the sandbox run at 48 fps idle
    // and slower the more its scripts did.
    let interval = Duration::from_micros(16_667);
    let mut next = Instant::now();
    while !control.leave_requested() && start.elapsed().as_secs() < options.seconds {
        pump.poll(&mut runtime, true)?;
        runtime.step_frame()?;
        next += interval;
        let now = Instant::now();
        if next > now {
            thread::sleep(next - now);
        } else {
            // More than a frame behind: restart rather than burst.
            next = now;
        }
    }
    pump.poll(&mut runtime, false)?;
    Ok(
        json!({"ok":true,"stage":"sandbox_ended","network_used":false,"elapsed_seconds":start.elapsed().as_secs_f64(),"stopped_by_user":control.leave_requested()}),
    )
}

#[cfg(feature = "embedded-worker")]
enum JoinRequest {
    Place(u64),
    PrivateLink(String),
}

#[cfg(feature = "embedded-worker")]
fn join(
    request: JoinRequest,
    options: Options,
    control: &DashboardControl,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    // First of all: a worker that cannot run the engine does not sign in,
    // take a place in a server or start a save folder.
    if let Some(refusal) = data_folder_refusal() {
        return Ok(refusal);
    }
    let Some(dir) = options.save_game.clone() else {
        return join_session(request, options, control, cancel);
    };
    crate::save_game::begin(&dir, options.credential_file.as_deref())?;
    let result = join_session(request, options, control, cancel);
    crate::save_game::end(result, control)
}

#[cfg(feature = "embedded-worker")]
fn before_connection(stage: &str, error: impl ToString, retry: bool) -> Value {
    json!({"ok":false, "stage":stage, "error":error.to_string(), "connect_retryable":retry,
        "game_authentication_attempted":false, "player_spawned":false, "join_ready_seen":false})
}

/// What stops a joined session before it signs in: Rove's data folder is
/// missing or incomplete. Every joined session runs the Luau engine, which
/// loads the Roblox PlayerScripts this build is pinned to from that folder. A
/// worker installed without it used to sign in, take a place in a server and
/// only then stop.
///
/// The report's error is the whole explanation for the person reading it: what
/// is missing, where it was looked for and how to fix it. The app shows it as
/// the reason the client ended (`end_reason`), so it is written in words.
#[cfg(feature = "embedded-worker")]
fn data_folder_refusal() -> Option<Value> {
    use headless_luau::runtime_sources::{require_data_root, require_engine_data};
    data_refusal(require_data_root().map(|_| ()), require_engine_data)
}

/// `found` says whether the folder is in any place Rove looks, and `loads`
/// whether what is in it can be used. Each error is the message to show.
#[cfg(feature = "embedded-worker")]
fn data_refusal(
    found: Result<(), String>,
    loads: impl FnOnce() -> Result<(), String>,
) -> Option<Value> {
    let (stage, message) = match found {
        Err(message) => ("data_folder_missing", message),
        Ok(()) => ("data_folder_damaged", loads().err()?),
    };
    // Joining again cannot help: nothing changes until the folder is put right.
    Some(before_connection(stage, message, false))
}

#[cfg(feature = "embedded-worker")]
fn allocation_rejected(http_status: u16, status: Option<i64>, message: Option<String>) -> Value {
    let full = http_status == 200 && status == Some(6);
    let reason = match (message, status) {
        (Some(message), _) => format!("Roblox rejected this join: {message}"),
        (None, _) if full => "That server is full".into(),
        (None, Some(status)) => format!("Roblox rejected this join (status {status})"),
        (None, None) => format!("Roblox rejected this join (HTTP {http_status})"),
    };
    let mut report = before_connection("allocation_rejected", reason,
        full || matches!(http_status, 408 | 500..=599));
    report["server_full"] = json!(full);
    report
}

#[cfg(feature = "embedded-worker")]
fn join_session(
    request: JoinRequest,
    options: Options,
    control: &DashboardControl,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    let saving = options.save_game.is_some();
    control.update(json!({"phase":"authenticating"}));
    control.emit(json!({"kind":"notice","message":"Checking the saved Roblox session…"}));
    let account = match options.credential_file {
        Some(path) => AccountSession::from_private_file(path),
        None => AccountSession::from_default_project(),
    };
    let mut account = match account {
        Ok(account) => account,
        Err(e) => return Ok(before_connection("account_unavailable", e, false)),
    };
    let identity = match account.validate() {
        Ok(identity) => identity,
        Err(e) => return Ok(before_connection("account_check_failed", &e, e.retryable_lookup())),
    };
    let user_id = identity.user_id();
    // The identity check fetched Roblox's live version for the User-Agent;
    // the client's log says so if it isn't the build Rove supports.
    if let Some(warning) = headless_luau::supported_version::warning() {
        control.emit(json!({"kind":"notice","message":warning}));
    }
    control.update(json!({"account":identity.name(), "phase":"allocating"}));
    if cancel.is_cancelled() {
        return Ok(json!({"ok":true,"stopped_by_user":true}));
    }
    let (mut account, _) = account.into_parts();
    let purchases = match options.purchases.as_deref().map(str::trim) {
        None | Some("" | "0" | "off" | "false") => None,
        Some(text) => Some(headless_luau::purchases::PurchasePolicy::parse(text)?),
    };
    let lookup = match request {
        JoinRequest::Place(place_id) =>
            join_coordinator::lookup_target(&mut account, Some(place_id), options.job_id.as_deref(), user_id)
                .map(|target| (target, None)),
        JoinRequest::PrivateLink(link) =>
            join_coordinator::resolve_private_share_link(&mut account, &link)
                .map(|(target, invite)| (target, Some(invite))),
    };
    let (target, invite) = match lookup {
        Ok(pair) => pair,
        Err(e) => return Ok(before_connection("target_lookup_failed", &e, e.retryable_lookup())),
    };
    let outcome = join_coordinator::request_until_ready(&mut account, &target, invite.as_ref(), user_id, cancel, |progress| {
        let message = match progress.status {
            Some(22) => format!("Queued for a slot in this server · check {}", progress.attempt),
            Some(13) => format!("Roblox is rate limiting joins; retrying · attempt {}", progress.attempt),
            Some(0 | 1) => format!("Waiting for Roblox to pick a server · attempt {}", progress.attempt),
            _ => format!("Join attempt {} · {:?} · HTTP {}", progress.attempt, progress.state, progress.http_status),
        };
        control.emit(json!({"kind":"notice","message":message}));
    });
    // A lost response here may follow an accepted join POST. Do not
    // automatically submit a second join with a fresh attempt ID.
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(e) => return Ok(before_connection("allocation_failed", e, false)),
    };
    match outcome {
        JoinOutcome::Ready { allocation, .. } => {
            if cancel.is_cancelled() { return Ok(json!({"ok":true,"stopped_by_user":true})); }
            // Which server this session was actually given (for "same server" launches).
            control.emit(json!({"kind":"joined","place_id":allocation.place_id,"job_id":allocation.game_id,
                "user_id":allocation.user_id,"user_name":allocation.user_name,"display_name":allocation.display_name,
                "private":invite.is_some(),"allocation_seq":0}));
            control.update(json!({"phase":"connecting","place_id":allocation.place_id,"job_id":allocation.game_id,"allocation_seq":0}));
            if saving {
                crate::save_game::joined(&allocation, &account, control, cancel);
            }
            let budget = join_coordinator::TeleportBudget::new(options.seconds);
            let mut left = options.seconds;
            let mut allocation = allocation;
            let mut teleports = Vec::new();
            let settings = headless_luau::live_runtime::TeleportSettings::default();
            let report = loop {
                let resolver;
                let report = if options.join_only {
                    // AFK mode: no VM, no assets, no purchases; only the connection.
                    resolver = join_coordinator::TeleportResolver::spawn(account.fork().map_err(|e| e.to_string())?, user_id, budget.token(cancel));
                    headless_luau::live_session::run_presence(&allocation, left, Some(control.clone()))
                } else {
                    let assets = Arc::new(headless_luau::animation_assets::AnimationAssetBackend::authenticated(headless_luau::engine_services::local_text::default_content_root(), account.fork().map_err(|e| e.to_string())?.with_asset_place(allocation.place_id)));
                    if let Some(ui) = control.ui() {
                        ui.set_image_backend(assets.clone());
                    }
                    let config = RuntimeConfig::interactive(options.memory_mib, control.clone())?
                        .with_teleport_settings(settings.clone()).with_session_assets(user_id, assets);
                    resolver = join_coordinator::TeleportResolver::spawn(account.fork().map_err(|e| e.to_string())?, user_id, budget.token(cancel));
                    headless_luau::purchases::configure(purchases.clone(), account.fork().map_err(|e| e.to_string())?, user_id, allocation.place_id, None, Some(control.clone()));
                    let report = headless_luau::live_session::run_with_options(&allocation, left, Some(config), options.physics);
                    headless_luau::purchases::clear();
                    report
                };
                let report = report?;
                drop(resolver);
                // The game server teleported this client (a lobby sending its
                // players into a round's reserved server): join the
                // destination, as Roblox does, while the session time lasts.
                let Some((request, cached)) = headless_luau::session_control::take_session_teleport(&report) else { break report };
                // A save stays with the server it saved.
                if saving {
                    break report;
                }
                let allocation_seq = teleports.len() as u64 + 1;
                let outcome = budget.resolve(teleports.len(), cancel, |token| {
                    control.emit(json!({"kind":"notice","message":format!("The game is teleporting you to place {}…", request.place_id)}));
                    control.begin_teleport(request.place_id, allocation_seq);
                    cached.unwrap_or_else(|| join_coordinator::request_teleport_until_ready(
                        &mut account, &request, user_id, token).map_err(|e| e.to_string()))
                });
                match outcome {
                    Ok((next, _, remaining)) => {
                        left = remaining;
                        teleports.push(json!({"from_place":allocation.place_id,"to_place":next.place_id,"job_id":next.game_id}));
                        control.emit(json!({"kind":"joined","place_id":next.place_id,"job_id":next.game_id,
                            "user_id":next.user_id,"user_name":next.user_name,"display_name":next.display_name,
                            "private":true,"teleported":true,"allocation_seq":allocation_seq}));
                        control.update(json!({"phase":"connecting","place_id":next.place_id,"job_id":next.game_id}));
                        allocation = next;
                    }
                    Err(mut destination) => {
                        teleports.push(json!({"from_place":allocation.place_id,"to_place":request.place_id,
                            "followed":false,"previous_session_ok":report["ok"]}));
                        destination["teleports"] = json!(teleports);
                        if purchases.is_some() {
                            destination["purchases"] = headless_luau::purchases::status();
                        }
                        return Ok(destination);
                    }
                }
            };
            let mut public = json!({});
            for key in ["ok", "stage", "error", "transport_error", "stopped_by_user", "connected_seconds", "elapsed_seconds", "close_kind", "close_code", "application_close", "receive_failure", "transport_driver_notes", "player_spawned", "application_messages_received", "application_ping_requests_received", "application_ping_replies_sent", "peak_kernel_resident_bytes", "owned_part_physics", "physics_contact_packets_sent", "character_physics", "remote_client_replies_sent", "remote_server_calls_sent", "remote_server_results_received", "remote_server_errors_received", "remote_rpc_pending", "remote_rpc_pending_details", "remote_receive_error", "engine_error", "streaming_ready_sent", "streaming", "world_nodes", "instance_state_replication", "unknown_datagrams", "fragmented_datagrams", "unhandled_game_packets", "unreliable_packets_received", "quic_datagram_frames_received", "unreliable_channels_received", "unreliable_channel_mappings", "world_stage_timings", "attribute_receipts", "archivable_receipts", "time_sync", "remote_client_callback_successes", "remote_client_callback_errors", "last_client_callback_error", "client_version", "network_loop_max_gap_ms", "received_message_max_wait_ms", "reply_queue_max_wait_ms", "afk", "presence", "join_only"] {
                if let Some(value) = report.get(key) { public[key] = value.clone(); }
            }
            // Why the Luau engine stopped, when it did: the session's own error
            // only says that updates could no longer be delivered to it.
            public["engine_runtime_error"] = runtime_error(&report["engine_runtime"]);
            add_join_outcome(&report, &mut public);
            public["script_catalog"] = report["engine_runtime"]["script_catalog"].clone();
            public["delivery_stage_timings"] = report["engine_runtime"]["delivery_stage_timings"].clone();
            for key in ["frame_stage_timings", "actor_stage_timings"] { public[key] = report["engine_runtime"]["runtime"]["diagnostics"][key].clone(); }
            public["host_stage_timings"] = report["engine_runtime"]["runtime"]["diagnostics"]["host_stage_timings"].clone();
            public["vm_stage_timings"] = report["engine_runtime"]["vm_stage_timings"].clone();
            // AFK mode's frame counts and wake-ups; the animation rig cache; local simulation frames.
            // (AFK mode, `--join-only`, has no engine: its report says `afk: true`.)
            if report["afk"] != true {
                public["afk"] = report["engine_runtime"]["afk"].clone();
            }
            public["animation_rig_cache"] = report["engine_runtime"]["animation_rig_cache"].clone();
            public["local_simulation"] = report["engine_runtime"]["local_simulation"].clone();
            // Which scripts and Luau lines used the VM's time (diagnostics, refreshed once a second).
            for key in ["script_cpu_ms", "lua_hot_lines"] { public[key] = report["engine_runtime"]["runtime"]["diagnostics"][key].clone(); }
            public["script_runtime"] = report["engine_runtime"]["runtime"]["diagnostics"]["script_runtime"].clone();
            if !teleports.is_empty() {
                public["teleports"] = json!(teleports);
            }
            if purchases.is_some() {
                public["purchases"] = headless_luau::purchases::status();
            }
            Ok(public)
        }
        JoinOutcome::Cancelled { .. } => Ok(json!({"ok":true,"stopped_by_user":true})),
        JoinOutcome::Challenge { http_status, .. } => Ok(before_connection("account_challenge",
            format!("Roblox requires an account check (HTTP {http_status}); complete it in Roblox before retrying"), false)),
        JoinOutcome::Rejected { http_status, status, message, .. } => {
            Ok(allocation_rejected(http_status, status, message))
        }
        JoinOutcome::PendingExhausted { status: 22, .. } => Ok(before_connection("queue_expired",
            "Still queued for that server after 3 minutes; try another server", false)),
        JoinOutcome::PendingExhausted { .. } => Ok(before_connection("allocation_expired",
            "Roblox kept the join pending; try again shortly", false)),
    }
}

pub(crate) fn finish_sample(sample: &mut Value, ok: bool) {
    sample["phase"] = json!(if ok { "ended" } else { "error" });
    sample["luau_ready"] = json!(false);
    if let Some(fields) = sample.as_object_mut() {
        for key in ["load_stage", "load_progress", "active_jobs", "pending_tasks", "vm_requests"] {
            fields.remove(key);
        }
    }
}

#[cfg(any(feature = "embedded-worker", test))]
fn add_join_outcome(report: &Value, public: &mut Value) {
    if report["ok"] == false && report["game_authentication_attempted"] == false {
        if let Some(retry) = report["connect_retryable"].as_bool() {
            public["connect_retryable"] = json!(retry);
            public["join_ready_seen"] = json!(false);
            public["game_authentication_attempted"] = json!(false);
        }
    }
    if report["stage"] == "connection_rejected" {
        if let Some(status @ 100..=599) = report["connect_http_status"].as_u64() {
            public["connect_http_status"] = json!(status);
            public["join_ready_seen"] = json!(false);
        }
        return;
    }
    // Retain the replication boundary, even on an early VM exit. Only
    // forward flags and counters, never payloads or raw decode messages.
    for key in ["schema_received", "globals_received", "initial_world_tag_received"] {
        if let Some(value) = report[key].as_bool() {
            public[key] = json!(value);
        }
    }
    for key in ["world_packets_committed", "world_packets_rejected"] {
        if let Some(value) = report[key].as_u64() {
            public[key] = json!(value);
        }
    }
    let notice = &report["server_disconnect_notification"];
    if notice.is_object() {
        // Do not forward the optional opaque payload, only display fields.
        public["server_disconnect_notification"] = json!({
            "kind": notice["kind"].as_str(),
            "reason_code": notice["reason_code"].as_i64(),
            "reason": notice["reason"].as_str().map(|s| s.chars().take(600).collect::<String>()),
        });
    }
    if let Some(message) = report["kick_message"].as_str() {
        public["kick_message"] = json!(message.chars().take(600).collect::<String>());
    }
    let vm = &report["engine_runtime"];
    let ready = vm["dashboard_ready_seen"].as_bool();
    if let Some(seen) = ready {
        public["join_ready_seen"] = json!(seen);
    }
    if ready == Some(true) || report["ok"] != true || report["stopped_by_user"] == true
        || report["stage"] != "receive_duration_complete" || report["error"].is_string()
    {
        return;
    }
    // AFK mode (`--join-only`) runs no engine, so nothing in it reports
    // readiness: the world milestones its replication decoder saw are the
    // evidence, and an AFK client that reached them all and stayed its whole
    // time has done what it was asked.
    let afk = report["join_only"] == true;
    // An interactive worker needs positive evidence of readiness. Missing
    // telemetry cannot prove which loading milestone the engine reached.
    let (stage, message) = if ready.is_none() && !afk {
        ("runtime", "Session ended without a readiness report from the game runtime.")
    } else if report["schema_received"] == false && report["globals_received"] != true {
        ("schema", "Session ended before the world schema was installed.")
    } else if report["globals_received"] != true && report["world_packets_rejected"].as_u64().unwrap_or(0) > 0 {
        ("globals", "World packets were rejected before the initial world was loaded.")
    } else if report["globals_received"] != true {
        ("globals", "Session ended before the first world data arrived.")
    } else if report["initial_world_tag_received"] != true {
        ("world", "Session ended before initial world replication finished.")
    } else if afk {
        return;
    } else if vm["local_player_bound"] != true {
        ("local_player", "World received, but the local player was not bound before the session ended.")
    } else {
        ("runtime", "World and player received, but Luau did not become ready before the session ended.")
    };
    public["ok"] = json!(false);
    public["stage"] = json!("join_incomplete");
    public["load_stage"] = json!(stage);
    public["error"] = json!(message);
}

#[cfg(any(feature = "embedded-worker", test))]
#[derive(Default)]
struct LoadNotice {
    allocation_seq: Option<u64>,
    last: Option<&'static str>,
    elapsed: f64,
    was_ready: bool,
    last_heartbeat: Option<f64>,
    stale_reported: bool,
    world_commit: Option<(u64, f64)>,
    world_stalled: bool,
    runtime_progress: Option<(Option<u64>, f64)>,
    runtime_stalled: bool,
    wait_phase: Option<&'static str>,
    wait_since: f64,
}

#[cfg(any(feature = "embedded-worker", test))]
impl LoadNotice {
    fn annotate(&mut self, sample: &mut Value) -> Option<&'static str> {
        let message = self.observe(sample);
        if sample["phase"] == "connected" && !self.was_ready && sample["load_progress"].is_object() {
            let progress = &mut sample["load_progress"];
            if self.stale_reported {
                progress["stall"] = json!("connection");
            } else if self.world_stalled {
                progress["stall"] = json!("world");
            } else if self.runtime_stalled {
                progress["stall"] = json!("runtime");
            }
        }
        message
    }

    fn observe(&mut self, sample: &Value) -> Option<&'static str> {
        let allocation_seq = sample["allocation_seq"].as_u64();
        let wall = sample["elapsed_seconds"].as_f64();
        if sample["phase"] != "connected" {
            let (phase, message) = match sample["phase"].as_str() {
                Some("authenticating") => ("authenticating", "Still waiting for sign-in to finish."),
                Some("allocating") => ("allocating", "Still waiting for a game server assignment."),
                Some("connecting") => ("connecting", "Server assigned. Waiting for the connection to open."),
                Some("teleporting") => ("teleporting", "Waiting for the next game server."),
                _ => {
                    *self = Self::default();
                    return None;
                }
            };
            let now = wall?;
            if self.wait_phase != Some(phase) || self.allocation_seq != allocation_seq || now < self.wait_since {
                *self = Self { wait_phase: Some(phase), wait_since: now, allocation_seq, ..Self::default() };
            }
            if now - self.wait_since >= 10. && self.last.is_none() {
                self.last = Some(message);
                return Some(message);
            }
            return None;
        }
        let seconds = sample["connected_seconds"].as_f64()?;
        // Short teleports can skip the intermediate phase between samples.
        if self.wait_phase.is_some() || seconds < self.elapsed || self.allocation_seq != allocation_seq {
            *self = Self::default();
        }
        self.allocation_seq = allocation_seq;
        // The network loop supplies connected_seconds. A blocked loop cannot
        // advance its own timeout, so measure silence in the worker instead.
        if self.elapsed != seconds || self.last_heartbeat.is_none() {
            self.last_heartbeat = wall;
            self.stale_reported = false;
        }
        self.elapsed = seconds;
        self.was_ready |= sample["luau_ready"] == true;
        if self.was_ready {
            return None;
        }
        let progress = &sample["load_progress"];
        // A live connection clock does not imply that world data is loading.
        // Rejected packets and repeated telemetry are not forward progress.
        let commits = progress["world_packets_committed"].as_u64();
        let mut resumed = false;
        if let (true, Some(count), Some(now)) = (
            sample["load_stage"] == "world" && progress["initial_world_tag_received"] == false,
            commits, wall,
        ) {
            if self.world_commit.is_none_or(|(previous, since)| previous != count || now < since) {
                resumed = self.world_stalled && self.world_commit
                    .is_some_and(|(previous, since)| count > previous && now >= since);
                self.world_commit = Some((count, now));
                self.world_stalled = false;
            }
        } else {
            self.world_commit = None;
            self.world_stalled = false;
        }
        // The network loop can keep receiving packets while the VM is
        // starting. Count only VM activity here, including its first poll.
        if let (true, Some(now)) = (sample["load_stage"] == "runtime", wall) {
            let calls = sample["vm_requests"].as_u64();
            if self.runtime_progress.is_none_or(|(previous, since)| previous != calls || now < since) {
                self.runtime_progress = Some((calls, now));
                self.runtime_stalled = false;
            }
        } else {
            self.runtime_progress = None;
            self.runtime_stalled = false;
        }
        if matches!((wall, self.last_heartbeat), (Some(now), Some(last)) if now - last >= 10.) {
            return (!std::mem::replace(&mut self.stale_reported, true))
                .then_some("No connection update for 10 seconds. The displayed loading stage may be stale.");
        }
        if seconds < 10. {
            return None;
        }
        if matches!((wall, self.runtime_progress), (Some(now), Some((_, since))) if now - since >= 10.) {
            return (!std::mem::replace(&mut self.runtime_stalled, true))
                .then_some("World and player received. No Luau startup progress for 10 seconds.");
        }
        let rejected = progress["world_packets_rejected"].as_u64().unwrap_or(0) > 0;
        if matches!((wall, self.world_commit), (Some(now), Some((_, since))) if now - since >= 10.) {
            if !self.world_stalled {
                self.world_stalled = true;
                return Some(if rejected {
                    "No world packets accepted for 10 seconds. Some packets were rejected during loading."
                } else {
                    "No world packets accepted for 10 seconds. Still waiting for initial replication to finish."
                });
            }
            return None;
        }
        let message = match sample["load_stage"].as_str()? {
            "globals" if progress["schema_received"] == false =>
                "Connected. Waiting for the world schema.",
            "globals" if rejected && progress["globals_received"] == false =>
                "Connected. World packets were rejected before the first world data loaded.",
            "globals" => "Connected. Waiting for the first world data.",
            "world" if rejected && progress["initial_world_tag_received"] == false =>
                "Still replicating. Some world packets were rejected before loading finished.",
            "world" => "Connected. Waiting for initial world replication to finish.",
            "local_player" => "World received. Waiting for the local player.",
            "runtime" => "World and local player received. Waiting for Luau to start.",
            _ => return None,
        };
        let changed = self.last.replace(message) != Some(message);
        if resumed {
            return Some("World packets are being accepted again. Initial replication is still loading.");
        }
        changed.then_some(message)
    }
}

#[cfg(any(feature = "embedded-worker", test))]
fn runtime_error(engine: &Value) -> Value {
    ["error", "ingest_error"].into_iter()
        .find_map(|key| engine[key].as_str().filter(|s| !s.trim().is_empty()))
        .map(|text| Value::String(text.chars().take(600).collect()))
        .unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "embedded-worker")]
    #[test]
    fn http_denial_overrides_server_full_status() {
        for (http, retry, full) in [(200,true,true), (403,false,false),
            (429,false,false), (503,true,false)] {
            let report = allocation_rejected(http, Some(6), None);
            assert_eq!(report["connect_retryable"], retry);
            assert_eq!(report["server_full"], full);
            assert_eq!(report["join_ready_seen"], false);
        }
    }
    // A creator ban ends the client with the words Roblox's own client shows,
    // not the internal note gamejoin sends as its message, and the app does
    // not join again: another try is banned too.
    #[cfg(feature = "embedded-worker")]
    #[test]
    fn a_creator_ban_ends_in_the_clients_words_and_is_not_retried() {
        use headless_luau::allocation::{creator_ban_message, JOIN_STATUS_CREATOR_BAN};
        let ban = json!({"creatorExperienceBan":{"startTime":"2026-12-17T15:40:12Z",
            "durationSeconds":0,"displayReason":"Exploiting"}});
        let report = allocation_rejected(200, Some(JOIN_STATUS_CREATOR_BAN), Some(creator_ban_message(Some(&ban), 0)));
        assert_eq!(report["error"], "Roblox rejected this join: You were banned from this experience. Moderation message: Exploiting");
        assert_eq!(report["stage"], "allocation_rejected");
        assert_eq!(report["connect_retryable"], false);
        assert_eq!(report["server_full"], false);
    }
    #[cfg(feature = "embedded-worker")]
    #[test]
    fn a_worker_without_its_data_folder_refuses_before_signing_in_and_says_why() {
        // Nowhere to be found: the message is the report's error, word for
        // word, and what is in the folder is never looked at.
        let words = "Rove's data folder is missing, so scripts cannot run. To fix it, put it beside this program.";
        let missing = data_refusal(Err(words.into()), || unreachable!("a folder that is not there is not opened"));
        assert_eq!(missing, Some(json!({"ok":false, "stage":"data_folder_missing", "error":words,
            "connect_retryable":false, "game_authentication_attempted":false,
            "player_spawned":false, "join_ready_seen":false})));
        // Found, but what is in it does not load.
        let damaged = data_refusal(Ok(()), || Err("Rove's data folder is incomplete or damaged.".into())).unwrap();
        assert_eq!(damaged["stage"], "data_folder_damaged");
        assert_eq!(damaged["error"], "Rove's data folder is incomplete or damaged.");
        assert_eq!(damaged["ok"], false);
        // Neither is worth another join: the app must not rejoin on it.
        assert_eq!(damaged["connect_retryable"], false);
        assert_eq!(damaged["game_authentication_attempted"], false);
        // Found and usable: nothing stops the join.
        assert_eq!(data_refusal(Ok(()), || Ok(())), None);
        // A worker run from the source tree it was built in has its data.
        assert_eq!(data_folder_refusal(), None);
    }
    #[test]
    fn finished_sample_clears_loading_but_keeps_allocation_and_timing() {
        for (ok, phase) in [(false, "error"), (true, "ended")] {
            let mut sample = json!({"phase":"connected","load_stage":"world","luau_ready":true,
                "load_progress":{"stall":"world"},"active_jobs":1,"pending_tasks":4,"vm_requests":5,
                "allocation_seq":2,"connected_seconds":12});
            finish_sample(&mut sample, ok);
            assert_eq!(sample, json!({"phase":phase,"luau_ready":false,
                "allocation_seq":2,"connected_seconds":12}));
        }
    }
    #[test]
    fn early_connection_failure_preserves_retry_and_drops_private_data() {
        for retry in [true, false] {
            let mut public = json!({});
            add_join_outcome(&json!({"ok":false,"game_authentication_attempted":false,
                "stage":"connection_interrupted","connect_retryable":retry,"raw":"private"}), &mut public);
            assert_eq!(public, json!({"connect_retryable":retry,"join_ready_seen":false,
                "game_authentication_attempted":false}));
        }
    }

    #[test]
    fn rejected_connection_forwards_only_a_numeric_status() {
        for status in [json!(403), json!(503), json!(700), json!("private")] {
            let report = json!({"stage":"connection_rejected","connect_http_status":status});
            let mut public = json!({});
            add_join_outcome(&report, &mut public);
            if matches!(status.as_u64(), Some(403 | 503)) {
                assert_eq!(public, json!({"connect_http_status":status,"join_ready_seen":false}));
            } else {
                assert_eq!(public, json!({}));
            }
        }
    }

    #[test]
    fn failed_join_distinguishes_missing_schema_from_rejected_world_data() {
        let mut report = json!({"ok":true,"stage":"receive_duration_complete",
            "engine_runtime":{"dashboard_ready_seen":false},"schema_received":false,
            "globals_received":false,"world_packets_committed":0,"world_packets_rejected":3,
            "world_packet_reject_reasons":{"raw":3}});
        for (schema, stage) in [(false, "schema"), (true, "globals")] {
            report["schema_received"] = json!(schema);
            let mut public = json!({});
            add_join_outcome(&report, &mut public);
            assert_eq!(public["load_stage"], stage);
            assert_eq!(public["schema_received"], schema);
            assert_eq!(public["world_packets_committed"], 0);
            assert_eq!(public["world_packets_rejected"], 3);
            assert!(public.get("world_packet_reject_reasons").is_none());
        }
    }

    #[test]
    fn missing_runtime_readiness_cannot_confirm_an_interactive_join() {
        for engine in [Value::Null, json!({}), json!({"dashboard_ready_seen":"true"})] {
            let report = json!({"ok":true,"stage":"receive_duration_complete",
                "engine_runtime":engine,"globals_received":true,"initial_world_tag_received":true});
            let mut public = report.clone();
            add_join_outcome(&report, &mut public);
            assert_eq!(public["ok"], false);
            assert_eq!(public["stage"], "join_incomplete");
            assert_eq!(public["load_stage"], "runtime");
            assert!(public.get("join_ready_seen").is_none());
        }
    }

    #[test]
    fn an_afk_client_that_stayed_its_whole_time_in_the_world_completed_its_join() {
        // What run_presence reports when --seconds runs out (AFK, 26 Dec):
        // no engine, so no readiness report, but the whole world handshake.
        let report = json!({"ok":true,"stage":"receive_duration_complete","afk":true,"join_only":true,
            "schema_received":true,"globals_received":true,"initial_world_tag_received":true,
            "player_spawned":true,"connected_seconds":30.0});
        let mut public = report.clone();
        add_join_outcome(&report, &mut public);
        assert_eq!((public["ok"].clone(), public["stage"].clone()), (json!(true), json!("receive_duration_complete")));
        assert!(public.get("error").is_none() && public.get("load_stage").is_none() && public.get("join_ready_seen").is_none());
        // One that never got the world still says where it stopped.
        for (stage, schema, globals, world) in [("schema",false,false,false), ("globals",true,false,false), ("world",true,true,false)] {
            let mut report = report.clone();
            report["schema_received"] = json!(schema);
            report["globals_received"] = json!(globals);
            report["initial_world_tag_received"] = json!(world);
            let mut public = report.clone();
            add_join_outcome(&report, &mut public);
            assert_eq!((public["ok"].clone(), public["stage"].clone(), public["load_stage"].clone()),
                (json!(false), json!("join_incomplete"), json!(stage)));
        }
        // Without join_only, a report with no engine still proves nothing.
        let mut normal = report.clone();
        normal.as_object_mut().unwrap().remove("join_only");
        let mut public = normal.clone();
        add_join_outcome(&normal, &mut public);
        assert_eq!((public["stage"].clone(), public["load_stage"].clone()), (json!("join_incomplete"), json!("runtime")));
    }

    #[test]
    fn duration_alone_does_not_prove_a_join() {
        let mut report = json!({"ok":true,"stage":"receive_duration_complete",
            "engine_runtime":{"dashboard_ready_seen":false}});
        for (stage, globals, world, player) in [
            ("globals",false,false,false), ("world",true,false,true),
            ("local_player",true,true,false), ("runtime",true,true,true)
        ] {
            report["globals_received"] = json!(globals);
            report["initial_world_tag_received"] = json!(world);
            report["engine_runtime"]["local_player_bound"] = json!(player);
            let mut public = report.clone();
            add_join_outcome(&report, &mut public);
            assert_eq!(public["ok"], false);
            assert_eq!(public["load_stage"], stage);
            assert_eq!(public["stage"], "join_incomplete");
            assert!(public["error"].is_string());
        }
        for (stage, ready) in [("teleport_requested",false), ("user_left",false), ("receive_duration_complete",true)] {
            report["stage"] = json!(stage);
            report["engine_runtime"]["dashboard_ready_seen"] = json!(ready);
            let mut public = report.clone();
            add_join_outcome(&report, &mut public);
            assert_eq!(public["ok"], true);
            assert_eq!(public["join_ready_seen"], ready);
            assert_eq!(public["stage"], stage);
        }
    }

    #[test]
    fn preserves_failure_and_only_forwards_bounded_disconnect_fields() {
        let report = json!({"ok":false,"error":"connection closed",
            "engine_runtime":{"dashboard_ready_seen":false},
            "server_disconnect_notification":{"kind":"server_kick","reason_code":267,
                "reason":"é".repeat(700),"extra":"private"}});
        let mut public = json!({"ok":false,"error":"connection closed"});
        add_join_outcome(&report, &mut public);
        let notice = &public["server_disconnect_notification"];
        assert_eq!(notice["kind"], "server_kick");
        assert_eq!(notice["reason_code"], 267);
        assert_eq!(notice["reason"], "é".repeat(600));
        assert!(notice.get("extra").is_none());
        assert_eq!(public["error"], "connection closed");
    }

    #[test]
    fn worker_clock_detects_stalled_loading_without_repeating_or_crossing_allocations() {
        let mut loading = LoadNotice::default();
        let sample = |wall, connected, seq, ready| json!({
            "phase":"connected", "elapsed_seconds":wall, "connected_seconds":connected,
            "allocation_seq":seq, "luau_ready":ready, "load_stage":"world"
        });
        assert!(loading.observe(&sample(5, 1, 0, false)).is_none());
        assert!(loading.observe(&sample(14, 1, 0, false)).is_none());
        assert!(loading.observe(&sample(15, 1, 0, false)).unwrap().contains("stale"));
        assert!(loading.observe(&sample(30, 1, 0, false)).is_none());
        assert!(loading.observe(&sample(31, 2, 0, false)).is_none());
        assert!(loading.observe(&sample(41, 2, 1, false)).is_none());
        assert!(loading.observe(&sample(51, 2, 1, false)).unwrap().contains("stale"));
        assert!(loading.observe(&sample(52, 3, 1, true)).is_none());
        assert!(loading.observe(&sample(72, 3, 1, true)).is_none());
    }

    #[test]
    fn worker_marks_each_stalled_sample_and_clears_on_recovery() {
        let mut loading = LoadNotice::default();
        let mut sample = |wall, connected, count| {
            let mut data = json!({"phase":"connected","elapsed_seconds":wall,
                "connected_seconds":connected,"load_stage":"world","luau_ready":false,
                "load_progress":{"world_packets_committed":count,"initial_world_tag_received":false}});
            loading.annotate(&mut data);
            data["load_progress"]["stall"].clone()
        };
        assert_eq!(sample(1, 1, 2), Value::Null);
        assert_eq!(sample(11, 11, 2), "world");
        assert_eq!(sample(12, 12, 2), "world");
        assert_eq!(sample(22, 12, 2), "connection");
        assert_eq!(sample(23, 23, 3), Value::Null);
    }

    #[test]
    fn runtime_wait_tracks_vm_progress_independently_of_network_traffic() {
        let mut loading = LoadNotice::default();
        let mut sample = |wall, connected, calls: Option<u64>, seq, ready| {
            let mut data = json!({"phase":"connected","elapsed_seconds":wall,
                "connected_seconds":connected,"load_stage":"runtime","luau_ready":ready,
                "allocation_seq":seq,"vm_requests":calls,"load_progress":{"world_packets_committed":wall}});
            let notice = loading.annotate(&mut data);
            (data["load_progress"]["stall"].clone(), notice)
        };
        assert_eq!(sample(20, 20, None, 1, false).0, Value::Null);
        assert_eq!(sample(29, 29, None, 1, false).0, Value::Null);
        let (stall, message) = sample(30, 30, None, 1, false);
        assert_eq!(stall, "runtime");
        assert!(message.unwrap().contains("Luau startup"));
        assert_eq!(sample(31, 31, None, 1, false), (json!("runtime"), None));
        assert_eq!(sample(32, 32, Some(1), 1, false).0, Value::Null);
        assert_eq!(sample(41, 41, Some(2), 1, false).0, Value::Null);
        assert_eq!(sample(51, 41, Some(2), 1, false).0, "connection");
        assert_eq!(sample(52, 52, Some(2), 1, false).0, "runtime");
        assert_eq!(sample(53, 53, Some(2), 2, false).0, Value::Null);
        assert_eq!(sample(63, 63, Some(2), 2, false).0, "runtime");
        assert_eq!(sample(64, 64, Some(2), 2, true).0, Value::Null);
    }

    #[test]
    fn active_connection_reports_stalled_world_until_commits_resume() {
        let mut loading = LoadNotice::default();
        let sample = |t, count, rejected, seq| json!({
            "phase":"connected", "elapsed_seconds":t, "connected_seconds":t,
            "allocation_seq":seq, "load_stage":"world", "luau_ready":false,
            "load_progress":{"initial_world_tag_received":false,
                "world_packets_committed":count,"world_packets_rejected":rejected}
        });
        assert!(loading.observe(&sample(1, 2, 0, 0)).is_none());
        assert!(loading.observe(&sample(10, 3, 0, 0)).unwrap().contains("Waiting"));
        assert!(loading.observe(&sample(19, 3, 0, 0)).is_none());
        assert!(loading.observe(&sample(20, 3, 1, 0)).unwrap().contains("No world packets"));
        assert!(loading.observe(&sample(30, 3, 2, 0)).is_none());
        assert!(loading.observe(&sample(31, 4, 2, 0)).unwrap().contains("accepted again"));
        assert!(loading.observe(&sample(32, 4, 2, 0)).is_none());
        assert!(loading.observe(&sample(41, 4, 2, 0)).unwrap().contains("No world packets"));
        assert!(!loading.observe(&sample(51, 4, 0, 1)).unwrap().contains("No world packets"));
        let mut tagged = sample(61, 4, 0, 1);
        tagged["load_stage"] = json!("local_player");
        tagged["load_progress"]["initial_world_tag_received"] = json!(true);
        assert!(loading.observe(&tagged).unwrap().contains("local player"));
    }

    #[test]
    fn preconnection_notices_use_time_in_each_phase() {
        let mut loading = LoadNotice::default();
        let mut wall = 0;
        for phase in ["authenticating", "allocating", "connecting", "teleporting", "connecting"] {
            let sample = |seconds| json!({"phase":phase, "elapsed_seconds":seconds});
            assert!(loading.observe(&sample(wall)).is_none());
            assert!(loading.observe(&sample(wall + 9)).is_none());
            assert!(loading.observe(&sample(wall + 10)).is_some());
            assert!(loading.observe(&sample(wall + 20)).is_none());
            wall += 21;
        }
    }

    #[test]
    fn slow_load_reports_missing_schema_and_rejections_once() {
        let mut loading = LoadNotice::default();
        let mut sample = json!({"phase":"connected","connected_seconds":12,"luau_ready":false,
            "load_stage":"globals","load_progress":{"schema_received":false,
            "globals_received":false,"world_packets_rejected":1}});
        assert!(loading.observe(&sample).unwrap().contains("schema"));
        sample["load_progress"]["schema_received"] = json!(true);
        assert!(loading.observe(&sample).unwrap().contains("rejected"));
        sample["load_progress"]["world_packets_rejected"] = json!(2);
        assert!(loading.observe(&sample).is_none());
        sample["load_stage"] = json!("world");
        sample["load_progress"]["initial_world_tag_received"] = json!(false);
        assert!(loading.observe(&sample).unwrap().contains("rejected"));
        assert!(loading.observe(&sample).is_none());
    }

    #[test]
    fn slow_load_notices_reset_even_if_teleport_skips_clock_rollback() {
        let mut loading = LoadNotice::default();
        let mut sample = json!({"phase":"connected","connected_seconds":11,"allocation_seq":0,
            "load_stage":"ready","luau_ready":true});
        assert!(loading.observe(&sample).is_none());
        sample["allocation_seq"] = json!(1);
        sample["load_stage"] = json!("world");
        sample["luau_ready"] = json!(false);
        assert!(loading.observe(&sample).is_some());
        assert!(loading.observe(&sample).is_none());
    }

    #[test]
    fn slow_load_notices_follow_stage_changes_and_reset_on_teleport() {
        let mut loading = LoadNotice::default();
        let sample = |s, stage, ready| json!({"phase":"connected","connected_seconds":s,
            "load_stage":stage,"luau_ready":ready});
        assert!(loading.observe(&sample(9,"world",false)).is_none());
        for stage in ["globals","world","local_player","runtime"] {
            assert!(loading.observe(&sample(10,stage,false)).is_some());
            assert!(loading.observe(&sample(10,stage,false)).is_none());
        }
        assert!(loading.observe(&sample(11,"ready",true)).is_none());
        assert!(loading.observe(&sample(13,"runtime",false)).is_none());
        assert!(loading.observe(&sample(1,"world",false)).is_none());
        assert!(loading.observe(&sample(10,"world",false)).is_some());
    }

    #[test]
    fn worker_retains_bounded_vm_and_ingest_errors() {
        assert_eq!(runtime_error(&json!({"error":null,"ingest_error":"delta rejected"})), "delta rejected");
        assert_eq!(runtime_error(&json!({"error":"VM stopped","ingest_error":"second"})), "VM stopped");
        assert_eq!(runtime_error(&json!({"error":" ","ingest_error":"é".repeat(701)})), "é".repeat(600));
        assert!(runtime_error(&Value::Null).is_null());
    }

    #[test]
    fn protocol_handles_eof_bad_json_and_long_frames() {
        assert!(read_frame(&mut &b""[..]).unwrap().is_none());
        assert_eq!(
            read_frame(&mut &b"{\"op\":\"leave\"}\n"[..])
                .unwrap()
                .unwrap()["op"],
            "leave"
        );
        assert!(read_frame(&mut &b"not json\n"[..]).is_err());
        assert!(read_frame(&mut vec![b'x'; 2 * 1024 * 1024 + 2].as_slice()).is_err());
    }
}
