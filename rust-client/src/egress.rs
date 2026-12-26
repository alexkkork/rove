//! Where a worker's network traffic leaves this machine: directly, or through
//! the one proxy its account was given (features wave A, per-account proxies).
//!
//! With a proxy configured, every connection the worker makes for Roblox
//! (account and game-join HTTPS, clientsettings, CDN downloads, the UDP game
//! connection, script HTTP and script WebSockets) goes through it, host names
//! are resolved by the proxy, and nothing leaves directly. A proxy that can't
//! carry the game connection (UDP) is refused before anything connects.
//!
//! Scaffold: the proxy feature fills this module in. Until it does, a
//! configured proxy is refused, so a session never silently goes direct.
//! Errors and descriptions never contain the proxy's URL or credentials.
use serde_json::{json, Value};
use std::path::Path;

/// Reads this process's proxy from a private handoff file (its first
/// non-comment line is the proxy URL) and makes it the only way out.
pub fn configure_from_file(path: &Path) -> Result<(), String> {
    let _ = path;
    Err("This Rove worker can't use proxies yet; update Rove and relaunch the client".into())
}

/// Whether a proxy carries this process's traffic.
pub fn active() -> bool {
    false
}

/// What the app may show about the proxy in use: never its credentials.
pub fn describe() -> Value {
    json!({"active": false})
}

/// `--proxy-check`: tests the configured proxy (TCP, UDP, exit address) and
/// says how it went, as one JSON object.
pub fn check() -> Value {
    json!({"ok": false, "error": "This Rove worker can't check proxies yet; update Rove"})
}
