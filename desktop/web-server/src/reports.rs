//! Problem reports. Anyone can send one (low priority); the owner signs in on
//! play.rove.wtf/reports with a password to send high-priority ones and to
//! see every report and its status. Reports are JSON files under
//! ROVE_REPORTS_DIR/{low,high}; the Claude on rove-build reads them and
//! writes `<id>.status.json` next to a report when it works on it.
//! The password is never stored: only its SHA-256, in
//! ROVE_REPORTS_PASSWORD_SHA256.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::IpAddr,
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const MAX_REPORT_BYTES: usize = 1024 * 1024;
const TOKEN_HOURS: u64 = 12;

pub struct Reports {
    dir: PathBuf,
    password_sha256: Option<String>,
    secret: [u8; 32],
    /// Per IP: recent low-priority sends and failed sign-ins.
    sends: Mutex<HashMap<IpAddr, Vec<Instant>>>,
    failures: Mutex<HashMap<IpAddr, Vec<Instant>>>,
}

fn now_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Constant-time comparison of two strings.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn recent(map: &Mutex<HashMap<IpAddr, Vec<Instant>>>, ip: IpAddr, window: Duration) -> usize {
    let mut map = map.lock().unwrap();
    let list = map.entry(ip).or_default();
    list.retain(|t| t.elapsed() < window);
    list.len()
}

fn note(map: &Mutex<HashMap<IpAddr, Vec<Instant>>>, ip: IpAddr) {
    map.lock().unwrap().entry(ip).or_default().push(Instant::now());
}

impl Reports {
    pub fn from_env() -> Self {
        let dir = std::env::var_os("ROVE_REPORTS_DIR").map(PathBuf::from).unwrap_or_else(|| "/home/rove/rove-web/reports".into());
        let password_sha256 = std::env::var("ROVE_REPORTS_PASSWORD_SHA256")
            .ok()
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()));
        // Tokens survive a rolling deploy: the key is derived from the
        // password hash, so every slot accepts the same tokens.
        let secret: [u8; 32] = Sha256::digest(format!("rove-reports-token:{}", password_sha256.clone().unwrap_or_default()).as_bytes()).into();
        for queue in ["low", "high"] {
            let _ = std::fs::create_dir_all(dir.join(queue));
        }
        Self { dir, password_sha256, secret, sends: Mutex::default(), failures: Mutex::default() }
    }

    fn token_for(&self, expires: u64) -> String {
        let mac = Sha256::digest([&self.secret[..], expires.to_string().as_bytes()].concat());
        format!("{expires}.{}", hex(&mac))
    }

    pub fn token_ok(&self, token: &str) -> bool {
        let Some((expires, _)) = token.split_once('.') else { return false };
        let Ok(expires) = expires.parse::<u64>() else { return false };
        self.password_sha256.is_some() && expires > now_s() && same(token, &self.token_for(expires))
    }

    /// Password sign-in: a token for 12 hours. Five wrong tries per IP per
    /// 15 minutes, then it refuses for a while.
    pub fn login(&self, ip: IpAddr, password: &str) -> Result<Value, String> {
        let Some(expected) = &self.password_sha256 else { return Err("Reports sign-in isn't set up".into()) };
        if recent(&self.failures, ip, Duration::from_secs(900)) >= 5 {
            return Err("Too many wrong passwords. Try again in 15 minutes.".into());
        }
        if !same(&hex(&Sha256::digest(password.as_bytes())), expected) {
            note(&self.failures, ip);
            return Err("Wrong password".into());
        }
        let expires = now_s() + TOKEN_HOURS * 3600;
        Ok(json!({"token": self.token_for(expires), "expires": expires}))
    }

    /// Saves a report. Low priority: anyone, 5 per IP per 10 minutes.
    /// High priority: signed-in owner only.
    pub fn submit(&self, ip: IpAddr, high: bool, body: &Value) -> Result<Value, String> {
        let text = body["text"].as_str().unwrap_or("").trim();
        let errors = body.get("errors").cloned().unwrap_or(Value::Null);
        if text.is_empty() && errors.as_array().is_none_or(|e| e.is_empty()) {
            return Err("Write what went wrong".into());
        }
        if !high {
            if recent(&self.sends, ip, Duration::from_secs(600)) >= 5 {
                return Err("You've sent a few reports already; try again in a few minutes.".into());
            }
            note(&self.sends, ip);
        }
        let at = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        let id = format!("{at}-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let report = json!({
            "id": id,
            "priority": if high { "high" } else { "low" },
            "at": at,
            "text": text.chars().take(32_000).collect::<String>(),
            "errors": errors,
            "context": body.get("context").cloned().unwrap_or(Value::Null),
        });
        let bytes = serde_json::to_vec_pretty(&report).map_err(|e| e.to_string())?;
        if bytes.len() > MAX_REPORT_BYTES {
            return Err("That report is too big; shorten it a little".into());
        }
        let path = self.dir.join(if high { "high" } else { "low" }).join(format!("{id}.json"));
        std::fs::write(&path, bytes).map_err(|_| "Couldn't save the report".to_owned())?;
        Ok(json!({"id": id}))
    }

    fn valid_id(id: &str) -> bool {
        id.split_once('-').is_some_and(|(at, tail)| {
            !at.is_empty() && at.bytes().all(|b| b.is_ascii_digit()) && tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_hexdigit())
        })
    }

    /// Removes a report from the page. It's moved to `deleted/` (with its
    /// status) rather than erased, so a mis-click can be undone by hand.
    pub fn delete(&self, id: &str) -> Result<Value, String> {
        if !Self::valid_id(id) {
            return Err("Unknown report".into());
        }
        let trash = self.dir.join("deleted");
        let _ = std::fs::create_dir_all(&trash);
        for queue in ["high", "low"] {
            let file = self.dir.join(queue).join(format!("{id}.json"));
            if file.exists() {
                std::fs::rename(&file, trash.join(format!("{id}.json"))).map_err(|_| "Couldn't delete the report".to_owned())?;
                let status = file.with_extension("status.json");
                if status.exists() {
                    let _ = std::fs::rename(&status, trash.join(format!("{id}.status.json")));
                }
                return Ok(json!({"id": id, "deleted": true}));
            }
        }
        Err("Unknown report".into())
    }

    /// Moves a report (and its status) to the other queue, e.g. a report from
    /// the public button that the owner wants fixed right away.
    pub fn set_priority(&self, id: &str, high: bool) -> Result<Value, String> {
        if !Self::valid_id(id) {
            return Err("Unknown report".into());
        }
        let (from, to) = if high { ("low", "high") } else { ("high", "low") };
        let src = self.dir.join(from).join(format!("{id}.json"));
        let dst = self.dir.join(to).join(format!("{id}.json"));
        if !src.exists() {
            return if dst.exists() { Ok(json!({"id": id, "priority": to})) } else { Err("Unknown report".into()) };
        }
        let mut report: Value = std::fs::read(&src).ok().and_then(|b| serde_json::from_slice(&b).ok()).ok_or("Unreadable report")?;
        report["priority"] = json!(to);
        report["promoted_at"] = json!(SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0));
        std::fs::write(&dst, serde_json::to_vec_pretty(&report).map_err(|e| e.to_string())?).map_err(|_| "Couldn't move the report".to_owned())?;
        let _ = std::fs::remove_file(&src);
        let status = src.with_extension("status.json");
        if status.exists() {
            let _ = std::fs::rename(&status, dst.with_extension("status.json"));
        }
        Ok(json!({"id": id, "priority": to}))
    }

    /// Every report, newest first, with the status Claude wrote for it.
    pub fn list(&self) -> Value {
        let mut all = Vec::new();
        for queue in ["high", "low"] {
            let Ok(entries) = std::fs::read_dir(self.dir.join(queue)) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if !name.ends_with(".json") || name.ends_with(".status.json") {
                    continue;
                }
                let Some(mut report) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
                let status = std::fs::read(path.with_extension("status.json"))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                    .unwrap_or(json!({"state": "new"}));
                report["status"] = status;
                all.push(report);
            }
        }
        all.sort_by_key(|r| std::cmp::Reverse(r["at"].as_u64().unwrap_or(0)));
        all.truncate(500);
        json!(all)
    }
}
