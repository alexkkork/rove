//! Load tests in the desktop app (loadtest.rs does the work). The app's own
//! vault supplies the accounts; there's no shared-server cap, so the hard
//! limits apply (100 bots, 30 minutes). Reports are kept in the app's data
//! folder (`loadtests/`).
use crate::loadtest::{BotAccount, Caps, Host, LoadTests};
use crate::{instances::Manager, AppState};
use serde_json::Value;
use std::sync::{Arc, OnceLock};
use tauri::{Emitter, Manager as _};

static TESTS: OnceLock<Arc<LoadTests>> = OnceLock::new();

pub fn init(data_dir: &std::path::Path) {
    let _ = TESTS.set(LoadTests::new(Some(data_dir.join("loadtests"))));
}

/// The bots' tagged lines (rove://api-mark), from the client manager's events.
pub fn on_event(event: &str, payload: &Value) {
    if event == "rove://api-mark" {
        if let (Some(tests), Some(id), Some(text)) = (TESTS.get(), payload["id"].as_u64(), payload["text"].as_str()) {
            tests.feed_mark(id as u32, text);
        }
    }
}

pub fn stop() {
    if let Some(tests) = TESTS.get() {
        tests.stop();
    }
}

struct DesktopHost {
    app: tauri::AppHandle,
}

impl Host for DesktopHost {
    fn manager(&self) -> Arc<Manager> {
        self.app.state::<AppState>().manager.clone()
    }

    fn account(&self, id: &str) -> Result<BotAccount, String> {
        self.app.state::<AppState>().with_vault(|v| {
            let a = v.get(id).ok_or("An account in this load test was removed")?;
            if a.status == "expired" {
                return Err(format!("{}'s sign-in has expired", a.display_name));
            }
            let label = if a.alias.is_empty() { a.display_name.clone() } else { a.alias.clone() };
            Ok(BotAccount { user_id: a.user_id, label, cookie: a.cookie.clone() })
        })
    }

    fn room(&self) -> usize {
        usize::MAX
    }

    fn emit(&self, status: Value) {
        let _ = self.app.emit("rove://loadtest", status);
    }
}

fn spawn(f: futures::future::BoxFuture<'static, ()>) {
    tauri::async_runtime::spawn(f);
}

/// Every loadtest_* command, as one Tauri command: `loadtest(cmd, args)`.
#[tauri::command]
pub async fn loadtest(app: tauri::AppHandle, cmd: String, args: Option<Value>) -> Result<Value, String> {
    if !cmd.starts_with("loadtest_") {
        return Err(format!("Unknown command {cmd}"));
    }
    let tests = TESTS.get().ok_or("Load tests aren't ready yet")?.clone();
    let rbx = app.state::<AppState>().rbx.clone();
    let host: Arc<dyn Host> = Arc::new(DesktopHost { app });
    tests.rpc(host, &rbx, &Caps::full(), spawn, &cmd, &args.unwrap_or(Value::Null)).await
}
