//! Problem reports, kept as tickets.
//!
//! Anyone can send a report from the app or the site. The sender gets a
//! ticket: its id plus a secret key that only their browser keeps. With the
//! key they can read the ticket's status and replies, add messages, and set
//! how urgent it is (low, medium or high). The owner signs in on
//! play.rove.wtf/reports with a password to send their own (high priority)
//! requests, see every ticket, reply, and move tickets between priorities.
//!
//! Two things are kept apart on purpose:
//! - `priority` (low / medium / high) is how soon a ticket is looked at.
//!   Its sender may raise it.
//! - `trust` says whose words the text is: "owner" for what the signed-in
//!   owner wrote or moved to high themselves, "public" for everything else.
//!   A sender can never change it. The Claude on rove-build acts on owner
//!   text as a request, and treats public text only as a bug description,
//!   whatever its priority.
//!
//! Files under ROVE_REPORTS_DIR/{high,medium,low}: `<id>.json` (the report),
//! `<id>.status.json` (state and a note for the owner, written by Claude) and
//! `<id>.thread.jsonl` (one message per line; the sender, the owner and
//! Claude append to it). The password is never stored: only its SHA-256, in
//! ROVE_REPORTS_PASSWORD_SHA256. A ticket key is stored only as a hash.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::Write,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const MAX_REPORT_BYTES: usize = 1024 * 1024;
const TOKEN_HOURS: u64 = 12;
const QUEUES: [&str; 3] = ["high", "medium", "low"];
const MAX_MESSAGE_CHARS: usize = 4000;
const MAX_THREAD_MESSAGES: usize = 200;
/// Tickets one browser may ask about in a single call.
const MAX_BATCH: usize = 40;

type Recent = Mutex<HashMap<IpAddr, Vec<Instant>>>;

pub struct Reports {
    dir: PathBuf,
    password_sha256: Option<String>,
    secret: [u8; 32],
    /// Per IP: recent sends, failed sign-ins, ticket messages, priority
    /// changes and ticket reads.
    sends: Recent,
    failures: Recent,
    messages: Recent,
    changes: Recent,
    reads: Recent,
    /// Appends to a thread file and moves between queues, one at a time.
    files: Mutex<()>,
}

fn now_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Constant-time comparison of two strings.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn recent(map: &Recent, ip: IpAddr, window: Duration) -> usize {
    let mut map = map.lock().unwrap();
    let list = map.entry(ip).or_default();
    list.retain(|t| t.elapsed() < window);
    list.len()
}

fn note(map: &Recent, ip: IpAddr) {
    map.lock().unwrap().entry(ip).or_default().push(Instant::now());
}

fn key_hash(key: &str) -> String {
    hex(&Sha256::digest(format!("rove-ticket:{key}").as_bytes()))
}

fn priority_of(value: &Value) -> Option<&'static str> {
    QUEUES.iter().copied().find(|q| value.as_str() == Some(q))
}

fn read_json(path: &Path) -> Option<Value> {
    std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

fn status_path(report: &Path) -> PathBuf {
    report.with_extension("status.json")
}

fn thread_path(report: &Path) -> PathBuf {
    report.with_extension("thread.jsonl")
}

fn read_thread(report: &Path) -> Vec<Value> {
    std::fs::read_to_string(thread_path(report))
        .map(|text| text.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()).collect())
        .unwrap_or_default()
}

fn read_status(report: &Path) -> Value {
    read_json(&status_path(report)).unwrap_or(json!({"state": "new"}))
}

/// Fills in what older reports don't carry: who wrote it. Before tickets,
/// only the owner could put a report in the high queue.
fn normalize(report: &mut Value, queue: &str) {
    if report.get("origin").and_then(Value::as_str).is_none() {
        report["origin"] = json!(if queue == "high" { "owner" } else { "public" });
    }
    report["priority"] = json!(queue);
    let owner = report["origin"] == "owner" || report["vouched"] == true;
    report["trust"] = json!(if owner { "owner" } else { "public" });
}

/// True when the sender wrote after the last thing Rove did (a reply in the
/// thread or a status change).
fn needs_reply(thread: &[Value], status: &Value) -> bool {
    thread.last().is_some_and(|last| {
        last["from"] == "reporter" && last["at"].as_u64().unwrap_or(0) > status["at"].as_u64().unwrap_or(0)
    })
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
        for queue in QUEUES {
            let _ = std::fs::create_dir_all(dir.join(queue));
        }
        Self {
            dir,
            password_sha256,
            secret,
            sends: Mutex::default(),
            failures: Mutex::default(),
            messages: Mutex::default(),
            changes: Mutex::default(),
            reads: Mutex::default(),
            files: Mutex::default(),
        }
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

    /// Saves a report as a ticket. From anyone: 5 per IP per 10 minutes, at
    /// the priority they picked (low unless they say otherwise); the reply
    /// carries the ticket's key. From the signed-in owner: high priority,
    /// trusted, no key.
    pub fn submit(&self, ip: IpAddr, owner: bool, body: &Value) -> Result<Value, String> {
        let text = body["text"].as_str().unwrap_or("").trim();
        let errors = body.get("errors").cloned().unwrap_or(Value::Null);
        if text.is_empty() && errors.as_array().is_none_or(|e| e.is_empty()) {
            return Err("Write what went wrong".into());
        }
        if !owner {
            if recent(&self.sends, ip, Duration::from_secs(600)) >= 5 {
                return Err("You've sent a few reports already; try again in a few minutes.".into());
            }
            note(&self.sends, ip);
        }
        let priority = if owner { "high" } else { priority_of(&body["priority"]).unwrap_or("low") };
        let at = now_ms();
        let id = format!("{at}-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let key = (!owner).then(|| uuid::Uuid::new_v4().simple().to_string());
        let mut report = json!({
            "id": id,
            "priority": priority,
            "origin": if owner { "owner" } else { "public" },
            "at": at,
            "text": text.chars().take(32_000).collect::<String>(),
            "errors": errors,
            "context": body.get("context").cloned().unwrap_or(Value::Null),
        });
        if let Some(key) = &key {
            report["key_sha256"] = json!(key_hash(key));
        }
        let bytes = serde_json::to_vec_pretty(&report).map_err(|e| e.to_string())?;
        if bytes.len() > MAX_REPORT_BYTES {
            return Err("That report is too big; shorten it a little".into());
        }
        let path = self.dir.join(priority).join(format!("{id}.json"));
        std::fs::write(&path, bytes).map_err(|_| "Couldn't save the report".to_owned())?;
        Ok(json!({"id": id, "key": key, "priority": priority, "at": at}))
    }

    fn valid_id(id: &str) -> bool {
        id.split_once('-').is_some_and(|(at, tail)| {
            !at.is_empty() && at.len() <= 20 && at.bytes().all(|b| b.is_ascii_digit()) && tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_hexdigit())
        })
    }

    /// The queue a ticket is in and its report file.
    fn find(&self, id: &str) -> Option<(&'static str, PathBuf)> {
        if !Self::valid_id(id) {
            return None;
        }
        QUEUES.iter().copied().find_map(|queue| {
            let path = self.dir.join(queue).join(format!("{id}.json"));
            path.exists().then_some((queue, path))
        })
    }

    /// A ticket, if `key` is the one its sender was given.
    fn find_with_key(&self, id: &str, key: &str) -> Option<(&'static str, PathBuf, Value)> {
        let (queue, path) = self.find(id)?;
        let report = read_json(&path)?;
        let expected = report["key_sha256"].as_str()?;
        (key.len() == 32 && same(&key_hash(key), expected)).then_some((queue, path, report))
    }

    /// Moves a ticket's files to another queue, with `edit` applied to the
    /// report first.
    fn move_to(&self, id: &str, to: &'static str, edit: impl FnOnce(&mut Value)) -> Result<Value, String> {
        let _guard = self.files.lock().unwrap();
        let (from, src) = self.find(id).ok_or("Unknown report")?;
        let mut report = read_json(&src).ok_or("Unreadable report")?;
        normalize(&mut report, from);
        edit(&mut report);
        report["priority"] = json!(to);
        if from != to {
            report["moved_at"] = json!(now_ms());
        }
        // `trust` is worked out when a report is read; it isn't stored.
        if let Some(map) = report.as_object_mut() {
            map.remove("trust");
        }
        let dst = self.dir.join(to).join(format!("{id}.json"));
        std::fs::write(&dst, serde_json::to_vec_pretty(&report).map_err(|e| e.to_string())?).map_err(|_| "Couldn't move the report".to_owned())?;
        if from != to {
            let _ = std::fs::remove_file(&src);
            for (old, new) in [(status_path(&src), status_path(&dst)), (thread_path(&src), thread_path(&dst))] {
                if old.exists() {
                    let _ = std::fs::rename(&old, &new);
                }
            }
        }
        Ok(json!({"id": id, "priority": to}))
    }

    fn append(&self, report: &Path, message: &Value) -> Result<(), String> {
        let _guard = self.files.lock().unwrap();
        let mut line = serde_json::to_vec(message).map_err(|e| e.to_string())?;
        line.push(b'\n');
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(thread_path(report))
            .and_then(|mut file| file.write_all(&line))
            .map_err(|_| "Couldn't save the message".to_owned())
    }

    /// What a ticket's sender sees: no report details beyond their own text,
    /// no notes written for the owner.
    fn ticket_view(queue: &str, path: &Path, report: &Value) -> Value {
        let status = read_status(path);
        let thread: Vec<Value> = read_thread(path)
            .into_iter()
            .map(|m| json!({"at": m["at"], "from": if m["from"] == "reporter" { "you" } else { "rove" }, "text": m["text"]}))
            .collect();
        json!({
            "id": report["id"],
            "at": report["at"],
            "priority": queue,
            "text": report["text"],
            "state": status["state"],
            "state_at": status["at"],
            "thread": thread,
        })
    }

    /// The tickets a browser holds keys for: `[{id, key}, ...]`. Unknown ids
    /// and wrong keys come back as `{id, gone: true}`.
    pub fn tickets(&self, ip: IpAddr, list: &Value) -> Result<Value, String> {
        if recent(&self.reads, ip, Duration::from_secs(60)) >= 60 {
            return Err("Slow down a little".into());
        }
        note(&self.reads, ip);
        let out: Vec<Value> = list
            .as_array()
            .map(|items| &items[..items.len().min(MAX_BATCH)])
            .unwrap_or(&[])
            .iter()
            .map(|item| {
                let id = item["id"].as_str().unwrap_or("");
                match self.find_with_key(id, item["key"].as_str().unwrap_or("")) {
                    Some((queue, path, report)) => Self::ticket_view(queue, &path, &report),
                    None => json!({"id": id, "gone": true}),
                }
            })
            .collect();
        Ok(json!(out))
    }

    /// A message from the ticket's sender: 10 per IP per 10 minutes.
    pub fn ticket_message(&self, ip: IpAddr, id: &str, key: &str, text: &str) -> Result<Value, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("Write a message first".into());
        }
        let (queue, path, report) = self.find_with_key(id, key).ok_or("That report isn't here any more")?;
        if recent(&self.messages, ip, Duration::from_secs(600)) >= 10 {
            return Err("That's a lot of messages; try again in a few minutes.".into());
        }
        if read_thread(&path).len() >= MAX_THREAD_MESSAGES {
            return Err("This report has a lot of messages already. Please send a new report.".into());
        }
        note(&self.messages, ip);
        self.append(&path, &json!({"at": now_ms(), "from": "reporter", "text": text.chars().take(MAX_MESSAGE_CHARS).collect::<String>()}))?;
        Ok(Self::ticket_view(queue, &path, &report))
    }

    /// The sender says how urgent their ticket is: 10 changes per IP per 10
    /// minutes. It moves the ticket up or down the queues; it never changes
    /// whose words the text is.
    pub fn ticket_priority(&self, ip: IpAddr, id: &str, key: &str, priority: &Value) -> Result<Value, String> {
        let to = priority_of(priority).ok_or("Pick low, medium or high")?;
        let (queue, ..) = self.find_with_key(id, key).ok_or("That report isn't here any more")?;
        if queue != to {
            if recent(&self.changes, ip, Duration::from_secs(600)) >= 10 {
                return Err("You've changed that a few times; try again in a few minutes.".into());
            }
            note(&self.changes, ip);
            self.move_to(id, to, |report| report["sender_priority_at"] = json!(now_ms()))?;
        }
        let (queue, path, report) = self.find_with_key(id, key).ok_or("That report isn't here any more")?;
        Ok(Self::ticket_view(queue, &path, &report))
    }

    /// Removes a report from the page. It's moved to `deleted/` (with its
    /// status and messages) rather than erased, so a mis-click can be undone
    /// by hand.
    pub fn delete(&self, id: &str) -> Result<Value, String> {
        let _guard = self.files.lock().unwrap();
        let (_, file) = self.find(id).ok_or("Unknown report")?;
        let trash = self.dir.join("deleted");
        let _ = std::fs::create_dir_all(&trash);
        let moved = trash.join(format!("{id}.json"));
        std::fs::rename(&file, &moved).map_err(|_| "Couldn't delete the report".to_owned())?;
        for (old, new) in [(status_path(&file), status_path(&moved)), (thread_path(&file), thread_path(&moved))] {
            if old.exists() {
                let _ = std::fs::rename(&old, &new);
            }
        }
        Ok(json!({"id": id, "deleted": true}))
    }

    /// The owner moves a ticket to another priority. Moving one to high
    /// themselves vouches for it ("fix this right away"): its text then
    /// counts as theirs. Moving it back down takes that away again.
    pub fn set_priority(&self, id: &str, priority: &Value) -> Result<Value, String> {
        let to = priority_of(priority).ok_or("Pick low, medium or high")?;
        self.move_to(id, to, |report| {
            report["vouched"] = json!(to == "high");
            report["promoted_at"] = json!(now_ms());
        })
    }

    /// A message from the signed-in owner. On someone else's ticket it is a
    /// reply, shown to the sender as from Rove. On the owner's own report it
    /// is a follow-up for Claude (it flags the report as waiting again).
    /// Either way it is marked `by: "owner"`: those words are the owner's.
    pub fn reply(&self, id: &str, text: &str) -> Result<Value, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("Write a reply first".into());
        }
        let (queue, path) = self.find(id).ok_or("Unknown report")?;
        let mut report = read_json(&path).ok_or("Unreadable report")?;
        normalize(&mut report, queue);
        let from = if report["origin"] == "owner" { "reporter" } else { "rove" };
        self.append(&path, &json!({"at": now_ms(), "from": from, "by": "owner", "text": text.chars().take(MAX_MESSAGE_CHARS).collect::<String>()}))?;
        Ok(json!({"id": id}))
    }

    /// Every report, newest first, with its status, messages and trust.
    pub fn list(&self) -> Value {
        let mut all = Vec::new();
        for queue in QUEUES {
            let Ok(entries) = std::fs::read_dir(self.dir.join(queue)) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if !name.ends_with(".json") || name.ends_with(".status.json") {
                    continue;
                }
                let Some(mut report) = read_json(&path) else { continue };
                normalize(&mut report, queue);
                let status = read_status(&path);
                let thread = read_thread(&path);
                report["needs_reply"] = json!(needs_reply(&thread, &status));
                report["has_ticket"] = json!(report["key_sha256"].is_string());
                report["status"] = status;
                report["thread"] = json!(thread);
                if let Some(map) = report.as_object_mut() {
                    map.remove("key_sha256");
                }
                all.push(report);
            }
        }
        all.sort_by_key(|r| std::cmp::Reverse(r["at"].as_u64().unwrap_or(0)));
        all.truncate(500);
        json!(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reports() -> (Reports, PathBuf) {
        let dir = std::env::temp_dir().join(format!("rove-reports-test-{}", uuid::Uuid::new_v4().simple()));
        let reports = Reports {
            dir: dir.clone(),
            password_sha256: Some(hex(&Sha256::digest(b"pw"))),
            secret: [7; 32],
            sends: Mutex::default(),
            failures: Mutex::default(),
            messages: Mutex::default(),
            changes: Mutex::default(),
            reads: Mutex::default(),
            files: Mutex::default(),
        };
        for queue in QUEUES {
            std::fs::create_dir_all(dir.join(queue)).unwrap();
        }
        (reports, dir)
    }

    fn ip() -> IpAddr {
        "10.1.2.3".parse().unwrap()
    }

    fn row(list: &Value, id: &str) -> Value {
        list.as_array().unwrap().iter().find(|r| r["id"] == id).cloned().unwrap()
    }

    #[test]
    fn a_sender_can_follow_message_and_raise_their_ticket_but_never_gains_trust() {
        let (r, dir) = reports();
        let sent = r.submit(ip(), false, &json!({"text": "it broke", "priority": "medium"})).unwrap();
        let (id, key) = (sent["id"].as_str().unwrap().to_owned(), sent["key"].as_str().unwrap().to_owned());
        assert_eq!(sent["priority"], "medium");
        assert!(dir.join("medium").join(format!("{id}.json")).exists());

        // The key opens the ticket; a wrong key or id shows nothing.
        let mine = r.tickets(ip(), &json!([{"id": id, "key": key}, {"id": id, "key": "0".repeat(32)}, {"id": "nope", "key": key}])).unwrap();
        assert_eq!(mine[0]["text"], "it broke");
        assert_eq!(mine[0]["state"], "new");
        assert!(mine[0].get("context").is_none() && mine[0].get("key_sha256").is_none());
        assert_eq!(mine[1]["gone"], true);
        assert_eq!(mine[2]["gone"], true);

        // Raising it to high moves the files and keeps it public.
        let view = r.ticket_priority(ip(), &id, &key, &json!("high")).unwrap();
        assert_eq!(view["priority"], "high");
        assert!(dir.join("high").join(format!("{id}.json")).exists() && !dir.join("medium").join(format!("{id}.json")).exists());
        assert!(r.ticket_priority(ip(), &id, &"0".repeat(32), &json!("low")).is_err());
        assert!(r.ticket_priority(ip(), &id, &key, &json!("urgent")).is_err());
        let listed = row(&r.list(), &id);
        assert_eq!(listed["trust"], "public");
        assert_eq!(listed["priority"], "high");
        assert!(listed.get("key_sha256").is_none());

        // Messages go both ways; an unanswered one is flagged.
        r.ticket_message(ip(), &id, &key, " still broken ").unwrap();
        assert_eq!(row(&r.list(), &id)["needs_reply"], true);
        r.reply(&id, "on it").unwrap();
        let listed = row(&r.list(), &id);
        assert_eq!(listed["needs_reply"], false);
        assert_eq!(listed["thread"][1]["by"], "owner");
        let view = &r.tickets(ip(), &json!([{"id": id, "key": key}])).unwrap()[0];
        assert_eq!(view["thread"][0], json!({"at": view["thread"][0]["at"], "from": "you", "text": "still broken"}));
        assert_eq!(view["thread"][1]["from"], "rove");
        assert!(view["thread"][1].get("by").is_none());
        assert!(r.ticket_message(ip(), &id, &"0".repeat(32), "x").is_err());

        // The owner vouching for it is what makes its text trusted, and
        // moving it back down takes that away. The thread moves with it.
        r.set_priority(&id, &json!("low")).unwrap();
        assert_eq!(row(&r.list(), &id)["trust"], "public");
        r.set_priority(&id, &json!("high")).unwrap();
        let listed = row(&r.list(), &id);
        assert_eq!(listed["trust"], "owner");
        assert_eq!(listed["thread"].as_array().unwrap().len(), 2);
        r.set_priority(&id, &json!("medium")).unwrap();
        assert_eq!(row(&r.list(), &id)["trust"], "public");

        r.delete(&id).unwrap();
        assert!(dir.join("deleted").join(format!("{id}.thread.jsonl")).exists());
        assert_eq!(r.tickets(ip(), &json!([{"id": id, "key": key}])).unwrap()[0]["gone"], true);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn owner_reports_are_trusted_and_reports_from_before_tickets_keep_their_meaning() {
        let (r, dir) = reports();
        let sent = r.submit(ip(), true, &json!({"text": "do the thing", "priority": "low"})).unwrap();
        assert!(sent["key"].is_null());
        assert_eq!(sent["priority"], "high");
        let id = sent["id"].as_str().unwrap();
        assert_eq!(row(&r.list(), id)["trust"], "owner");
        // A follow-up from the owner on their own report waits for Claude.
        r.reply(id, "also this").unwrap();
        let listed = row(&r.list(), id);
        assert_eq!(listed["needs_reply"], true);
        assert_eq!(listed["thread"][0]["from"], "reporter");
        assert_eq!(listed["thread"][0]["by"], "owner");
        // The owner's own report stays theirs wherever it is moved.
        r.set_priority(id, &json!("low")).unwrap();
        assert_eq!(row(&r.list(), id)["trust"], "owner");

        // Written before tickets existed: no origin field.
        std::fs::write(dir.join("high/100-aaaaaaaa.json"), r#"{"id":"100-aaaaaaaa","priority":"high","at":100,"text":"old owner"}"#).unwrap();
        std::fs::write(dir.join("low/101-bbbbbbbb.json"), r#"{"id":"101-bbbbbbbb","priority":"low","at":101,"text":"old public"}"#).unwrap();
        let list = r.list();
        assert_eq!(row(&list, "100-aaaaaaaa")["trust"], "owner");
        assert_eq!(row(&list, "101-bbbbbbbb")["trust"], "public");
        assert_eq!(row(&list, "101-bbbbbbbb")["has_ticket"], false);
        r.set_priority("100-aaaaaaaa", &json!("low")).unwrap();
        assert_eq!(row(&r.list(), "100-aaaaaaaa")["trust"], "owner");
        // No key was ever given for it, so nobody can open it as a ticket.
        assert_eq!(r.tickets(ip(), &json!([{"id": "101-bbbbbbbb", "key": "0".repeat(32)}])).unwrap()[0]["gone"], true);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn senders_are_rate_limited() {
        let (r, dir) = reports();
        let sent = r.submit(ip(), false, &json!({"text": "a"})).unwrap();
        let (id, key) = (sent["id"].as_str().unwrap(), sent["key"].as_str().unwrap());
        for _ in 0..10 {
            r.ticket_message(ip(), id, key, "more").unwrap();
        }
        assert!(r.ticket_message(ip(), id, key, "more").is_err());
        for _ in 0..4 {
            r.submit(ip(), false, &json!({"text": "a"})).unwrap();
        }
        assert!(r.submit(ip(), false, &json!({"text": "a"})).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
