//! The worker's "save game" session: record everything, save the place,
//! package it as one zip, and leave. The engine side is
//! `headless_luau::save_game`; this file drives one session.
use headless_luau::{
    allocation::{IssuedJoinAllocation, RobloxSession},
    dashboard::DashboardControl,
    join_coordinator::CancellationToken,
    save_game,
};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    thread,
    time::{Duration, Instant},
};

struct Session {
    dir: PathBuf,
    started: Instant,
    account: Option<RobloxSession>,
    place_id: Option<u64>,
    meta: Value,
}

static SESSION: LazyLock<Mutex<Option<Session>>> = LazyLock::new(|| Mutex::new(None));

/// Longest time the save script may take before the session packages what
/// it has and leaves.
const DRIVER_LIMIT: Duration = Duration::from_secs(45 * 60);

pub fn begin(dir: &Path, credential_file: Option<&Path>) -> Result<(), String> {
    save_game::start(dir).map_err(|e| format!("Could not create the save folder: {e}"))?;
    if let Some(path) = credential_file {
        if let Ok(text) = std::fs::read_to_string(path) {
            for piece in text.split(|c: char| c.is_whitespace() || c == ';' || c == '=') {
                if piece.len() >= 24 {
                    save_game::add_secret(piece.as_bytes());
                }
            }
        }
    }
    *SESSION.lock().unwrap() = Some(Session {
        dir: dir.to_owned(),
        started: Instant::now(),
        account: None,
        place_id: None,
        meta: json!({}),
    });
    save_game::set_progress("joining", "Joining the game", json!({}));
    Ok(())
}

pub fn joined(
    allocation: &IssuedJoinAllocation,
    account: &RobloxSession,
    control: &DashboardControl,
    cancel: &CancellationToken,
) {
    let meta = join_meta(allocation);
    save_game::write_json("meta/join.json", &meta);
    if let Ok(mut session) = SESSION.lock() {
        if let Some(session) = session.as_mut() {
            session.account = account.fork().ok().map(|a| a.with_asset_place(allocation.place_id));
            session.place_id = Some(allocation.place_id);
            session.meta = meta;
        }
    }
    save_game::set_progress("loading", "Connected; loading the game", json!({}));
    let control = control.clone();
    let cancel = cancel.clone();
    thread::spawn(move || drive(control, cancel));
}

fn join_meta(allocation: &IssuedJoinAllocation) -> Value {
    json!({
        "place_id": allocation.place_id,
        "job_id": allocation.game_id,
        "private_server": allocation.private_server_routing_id().is_some(),
        "private_server_owner_id": allocation.private_server_owner_id,
        "server_endpoint": allocation.endpoint.map(|e| e.to_string()),
        "user_id": allocation.user_id,
        "user_name": allocation.user_name,
        "joined_unix_ms": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64),
        "client": "Rove",
        "join_fields": allocation.public_join_fields(),
    })
}

/// Wait for the live world, run the save script, and leave once it is done.
fn drive(control: DashboardControl, cancel: CancellationToken) {
    let started = Instant::now();
    while !control.ready() {
        if cancel.is_cancelled() || control.leave_requested() || started.elapsed() > Duration::from_secs(180) {
            return;
        }
        thread::sleep(Duration::from_millis(200));
    }
    let mut sent = false;
    for _ in 0..100 {
        match control.execute(save_game::DRIVER_SOURCE.to_owned()) {
            Ok(()) => {
                sent = true;
                break;
            }
            Err(_) if !control.leave_requested() => thread::sleep(Duration::from_millis(300)),
            Err(_) => return,
        }
    }
    if !sent {
        save_game::set_progress("failed", "Could not start the save script", json!({}));
        control.request_leave();
        return;
    }
    let deadline = Instant::now() + DRIVER_LIMIT;
    while Instant::now() < deadline {
        if cancel.is_cancelled() || control.leave_requested() {
            return;
        }
        if save_game::saved().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(250));
    }
    control.request_leave();
}

/// The session ended (saved, left, kicked or failed): stop recording, then
/// package everything that was saved.
pub fn end(result: Result<Value, String>, _control: &DashboardControl) -> Result<Value, String> {
    let capture = save_game::stop();
    let session = SESSION.lock().unwrap().take();
    let Some(session) = session else {
        return result;
    };
    let mut report = match &result {
        Ok(report) => report.clone(),
        Err(error) => json!({"ok": false, "error": error}),
    };
    let summary = save_game::package::finish(save_game::package::Inputs {
        dir: session.dir.clone(),
        account: session.account,
        place_id: session.place_id,
        meta: session.meta,
        capture: capture.unwrap_or(Value::Null),
        session: report.clone(),
        seconds: session.started.elapsed().as_secs_f64(),
    });
    let saved_itself = save_game::saved().is_some();
    save_game::clear();
    if saved_itself && report.get("stopped_by_user").and_then(Value::as_bool) == Some(true) {
        // The session left because the save was done, not because someone stopped it.
        report["stopped_by_user"] = json!(false);
        report["left_after_save"] = json!(true);
    }
    report["save"] = summary;
    match result {
        Ok(_) => Ok(report),
        Err(error) if report["save"]["zip"].is_string() => {
            report["ok"] = json!(false);
            report["error"] = json!(error);
            Ok(report)
        }
        Err(error) => Err(error),
    }
}
