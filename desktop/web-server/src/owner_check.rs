//! Account validity checks for the owner vault: a throttled background job.
//!
//! Each check is `GET users.roblox.com/v1/users/authenticated` sent straight
//! to Roblox with that account's own cookie (Rbx never routes a request with
//! a cookie through the proxy). The queue lives in the database, so a job
//! survives a restart and resumes on demand. A few run at once, at most
//! `rate` per second; a 429 pauses the whole job with a growing backoff.

use crate::owner::{CheckOutcome, OwnerVault, FAKE_MARKER};
use crate::roblox::Rbx;
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct CheckState {
    pub running: AtomicBool,
    pub cancel: AtomicBool,
    pub progress: Mutex<Progress>,
}

#[derive(Default, Clone)]
pub struct Progress {
    pub done: u64,
    pub valid: u64,
    pub expired: u64,
    pub errors: u64,
    pub skipped: u64,
    pub rate_limited: u64,
    pub concurrency: usize,
    pub rate: f64,
    /// ms since the epoch until which the job waits after a 429.
    pub waiting_until: u64,
    pub last_error: String,
}

impl Progress {
    pub fn json(&self, running: bool, queued: i64) -> Value {
        json!({"running": running, "queued": queued, "done": self.done, "valid": self.valid, "expired": self.expired,
            "errors": self.errors, "skipped": self.skipped, "rate_limited": self.rate_limited, "concurrency": self.concurrency,
            "rate": self.rate, "waiting_until": self.waiting_until, "last_error": self.last_error})
    }
}

pub type Emit = Arc<dyn Fn(&str, Value) + Send + Sync>;

pub fn status(vault: &OwnerVault) -> Value {
    let p = vault.check.progress.lock().unwrap().clone();
    p.json(vault.check.running.load(Ordering::Relaxed), vault.queued().unwrap_or(0))
}

/// Starts the runner unless it is already going. `robux` also reads each
/// account's balance (one more request per account; small checks only).
pub fn start(vault: Arc<OwnerVault>, rbx: Arc<Rbx>, emit: Emit, concurrency: usize, rate: f64, robux: bool) {
    {
        let mut p = vault.check.progress.lock().unwrap();
        p.concurrency = concurrency.clamp(1, 16);
        p.rate = rate.clamp(0.2, 50.0);
    }
    if vault.check.running.swap(true, Ordering::SeqCst) {
        return; // the running job picks up the new queue and settings
    }
    vault.check.cancel.store(false, Ordering::SeqCst);
    {
        let mut p = vault.check.progress.lock().unwrap();
        let (c, r) = (p.concurrency, p.rate);
        *p = Progress { concurrency: c, rate: r, ..Default::default() };
    }
    tokio::spawn(async move {
        run(&vault, &rbx, &emit, robux).await;
        vault.check.running.store(false, Ordering::SeqCst);
        emit("rove://vault-check", status(&vault));
    });
}

fn rate_limited(e: &str) -> bool {
    e.contains("rate limiting") || e.contains("429") || e.contains("Too many requests")
}

async fn run(vault: &Arc<OwnerVault>, rbx: &Arc<Rbx>, emit: &Emit, robux: bool) {
    let mut backoff = Duration::ZERO;
    let mut last_emit = Instant::now() - Duration::from_secs(5);
    loop {
        if vault.check.cancel.load(Ordering::Relaxed) {
            break;
        }
        let (concurrency, rate) = {
            let p = vault.check.progress.lock().unwrap();
            (p.concurrency, p.rate)
        };
        let batch = match vault.next_checks(concurrency) {
            Ok(b) if !b.is_empty() => b,
            Ok(_) => break,
            Err(e) => {
                vault.check.progress.lock().unwrap().last_error = e;
                break;
            }
        };
        let started = Instant::now();
        // Spread the batch over its share of a second instead of a burst.
        let gap = Duration::from_secs_f64(1.0 / rate);
        let checks = batch.into_iter().enumerate().map(|(i, (id, cookie))| {
            let rbx = rbx.clone();
            async move {
                tokio::time::sleep(gap * i as u32).await;
                if cookie.contains(FAKE_MARKER) {
                    // Test data: never sent to Roblox.
                    return (id, Ok(None));
                }
                match rbx.authenticated(&cookie).await {
                    Ok((user_id, name, display_name)) => {
                        let balance = if robux { rbx.robux(&cookie, user_id).await } else { None };
                        (id, Ok(Some(CheckOutcome::Valid { user_id, name, display_name, robux: balance })))
                    }
                    Err(e) if e == "signed-out" => (id, Ok(Some(CheckOutcome::Expired))),
                    Err(e) => (id, Err(e)),
                }
            }
        });
        let results = futures::future::join_all(checks).await;
        let mut finished = Vec::new();
        let mut limited = false;
        {
            let mut p = vault.check.progress.lock().unwrap();
            for (id, r) in results {
                match r {
                    Ok(Some(outcome)) => {
                        match &outcome {
                            CheckOutcome::Valid { .. } => p.valid += 1,
                            CheckOutcome::Expired => p.expired += 1,
                            CheckOutcome::Skipped => {}
                        }
                        p.done += 1;
                        finished.push((id, outcome));
                    }
                    Ok(None) => {
                        p.skipped += 1;
                        p.done += 1;
                        finished.push((id, CheckOutcome::Skipped));
                    }
                    // Stays queued; tried again after the pause.
                    Err(e) if rate_limited(&e) => {
                        limited = true;
                        p.rate_limited += 1;
                    }
                    Err(e) => {
                        p.errors += 1;
                        p.done += 1;
                        p.last_error = e;
                        finished.push((id, CheckOutcome::Skipped));
                    }
                }
            }
        }
        if let Err(e) = vault.finish_checks(&finished) {
            vault.check.progress.lock().unwrap().last_error = e;
            break;
        }
        if limited {
            backoff = if backoff.is_zero() { Duration::from_secs(15) } else { (backoff * 2).min(Duration::from_secs(300)) };
            vault.check.progress.lock().unwrap().waiting_until = crate::util::now_ms() + backoff.as_millis() as u64;
            emit("rove://vault-check", status(vault));
            last_emit = Instant::now();
            let until = Instant::now() + backoff;
            while Instant::now() < until && !vault.check.cancel.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            vault.check.progress.lock().unwrap().waiting_until = 0;
            continue;
        }
        backoff /= 2;
        if backoff < Duration::from_secs(1) {
            backoff = Duration::ZERO;
        }
        if last_emit.elapsed() > Duration::from_millis(700) {
            emit("rove://vault-check", status(vault));
            last_emit = Instant::now();
        }
        // At most `rate` checks a second overall.
        let budget = Duration::from_secs_f64(finished.len().max(1) as f64 / rate);
        if let Some(rest) = budget.checked_sub(started.elapsed()) {
            tokio::time::sleep(rest).await;
        }
    }
}
