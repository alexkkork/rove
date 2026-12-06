//! Load tests on rove-web (loadtest.rs does the work): one per session, with
//! that session's own clients and accounts.
//!
//! Limits: a visitor on the shared server gets at most their per-visitor
//! client limit in bots (8 on play.rove.wtf) and every launch still counts
//! against the server's total; a private owner server (rovesource /play)
//! gets the full 100. The bot script's tagged lines reach the run from the
//! session's event feed (rove://api-mark).
use super::*;
use crate::loadtest::{BotAccount, Caps, Host, LoadTests, MAX_BOTS};
use std::sync::OnceLock;

/// Each session's load tests, by session id; dropped when the session ends.
fn registry() -> &'static Mutex<HashMap<String, Arc<LoadTests>>> {
    static TESTS: OnceLock<Mutex<HashMap<String, Arc<LoadTests>>>> = OnceLock::new();
    TESTS.get_or_init(Mutex::default)
}

fn tests_for(app: &App, s: &Session) -> Arc<LoadTests> {
    let mut map = registry().lock().unwrap();
    {
        let live = app.sessions.lock().unwrap();
        map.retain(|id, t| live.contains_key(id) || t.running().is_some());
    }
    map.entry(s.id.clone())
        .or_insert_with(|| {
            // The owner's private server keeps reports with its profile; a
            // visitor's live only as long as their session.
            let dir = s.owner.as_ref().map(|_| s.profile.join("loadtests"));
            LoadTests::new(dir)
        })
        .clone()
}

pub fn caps(app: &App) -> Caps {
    if app.cfg.max_clients_per_session >= MAX_BOTS as usize && app.cfg.max_clients >= MAX_BOTS as usize {
        Caps::full()
    } else {
        Caps::shared(app.cfg.max_clients_per_session.min(app.cfg.max_clients), app.cfg.max_clients)
    }
}

struct WebHost {
    app: Arc<App>,
    s: Arc<Session>,
}

impl Host for WebHost {
    fn manager(&self) -> Arc<Manager> {
        self.s.manager.clone()
    }

    fn account(&self, id: &str) -> Result<BotAccount, String> {
        if let Some(v) = &self.s.owner {
            let (user_id, display, status, cookie) = v.cookie_of(id)?;
            if status == "expired" {
                return Err(format!("{display}'s sign-in has expired"));
            }
            return Ok(BotAccount { user_id, label: display, cookie });
        }
        let vault = self.s.vault.lock().unwrap();
        let a = vault.get(id).ok_or("An account in this load test was removed")?;
        if a.status == "expired" {
            return Err(format!("{}'s sign-in has expired", a.display_name));
        }
        let label = if a.alias.is_empty() { a.display_name.clone() } else { a.alias.clone() };
        Ok(BotAccount { user_id: a.user_id, label, cookie: a.cookie.clone() })
    }

    fn room(&self) -> usize {
        let mine = self.s.active_clients();
        self.app
            .cfg
            .max_clients_per_session
            .saturating_sub(mine)
            .min(self.app.cfg.max_clients.saturating_sub(self.app.total_clients()))
    }

    fn emit(&self, status: Value) {
        self.s.emit("rove://loadtest", status);
    }

    fn alive(&self) -> bool {
        self.app.sessions.lock().unwrap().contains_key(&self.s.id)
    }
}

fn spawn(f: futures::future::BoxFuture<'static, ()>) {
    tokio::spawn(f);
}

/// Hands the bots' tagged lines to the running test until it ends.
fn follow_marks(s: &Arc<Session>, tests: Arc<LoadTests>) {
    let mut rx = s.events.subscribe();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok((event, payload)) => {
                    if event == "rove://api-mark" {
                        if let (Some(id), Some(text)) = (payload["id"].as_u64(), payload["text"].as_str()) {
                            tests.feed_mark(id as u32, text);
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            }
            if tests.running().is_none() {
                break;
            }
        }
    });
}

/// The loadtest_* commands for one session.
pub async fn rpc(app: &Arc<App>, s: &Arc<Session>, cmd: &str, args: &Value) -> Res<Value> {
    let tests = tests_for(app, s);
    let host: Arc<dyn Host> = Arc::new(WebHost { app: app.clone(), s: s.clone() });
    let result = tests.rpc(host, &app.rbx, &caps(app), spawn, cmd, args).await;
    if cmd == "loadtest_start" && result.is_ok() {
        follow_marks(s, tests);
    }
    result
}
