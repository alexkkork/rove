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
//!
//! People may also sign in with Discord (see `reports_discord.rs`): their
//! tickets then carry their Discord id and name and follow them to other
//! devices. That changes who may read a ticket, never whose words it is.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::Write,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[path = "reports_discord.rs"]
pub mod discord;
#[path = "reports_bot.rs"]
pub mod bot;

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
    /// Discord sign-ins started or finished, per IP.
    logins: Recent,
    /// Sandbox runs through the bot, per Discord account.
    runs: Recent,
    /// Appends to a thread file and moves between queues, one at a time.
    files: Mutex<()>,
    /// Signs what Discord sign-in hands out. Random, kept in `discord.key`,
    /// and unrelated to the password, so nothing a visitor holds helps
    /// anyone guess it.
    discord_key: OnceLock<[u8; 32]>,
    /// Desktop sign-ins a person confirmed, waiting for their app to ask.
    pending: Mutex<HashMap<String, (Instant, String)>>,
    /// Ticket ids by the Discord id that sent them, and when it was built.
    by_discord: Mutex<Option<(Instant, HashMap<String, Vec<String>>)>>,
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

/// The same under another name, for code that has a `note` of its own.
fn note_use(map: &Recent, ip: IpAddr) {
    note(map, ip)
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
            logins: Mutex::default(),
            runs: Mutex::default(),
            files: Mutex::default(),
            discord_key: OnceLock::new(),
            pending: Mutex::default(),
            by_discord: Mutex::default(),
        }
    }

    /// The reports folder (the bot keeps its own state in `bot/` inside it,
    /// shared by every running copy like the rest of this folder).
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// A Reports in `dir`, for tests elsewhere in the crate.
    #[cfg(test)]
    pub fn for_tests(dir: &Path) -> Self {
        for queue in QUEUES {
            let _ = std::fs::create_dir_all(dir.join(queue));
        }
        Self {
            dir: dir.to_path_buf(),
            password_sha256: Some(hex(&Sha256::digest(b"pw"))),
            secret: [7; 32],
            sends: Mutex::default(),
            failures: Mutex::default(),
            messages: Mutex::default(),
            changes: Mutex::default(),
            reads: Mutex::default(),
            logins: Mutex::default(),
            runs: Mutex::default(),
            files: Mutex::default(),
            discord_key: OnceLock::new(),
            pending: Mutex::default(),
            by_discord: Mutex::default(),
        }
    }

    /// Sets a bot up as if the owner had pasted a token, for tests.
    #[cfg(test)]
    pub fn set_test_bot(&self, token: &str, app_id: &str, public_key: &str, admins: &[&str]) {
        let mut s = self.settings();
        s.bot_token = token.into();
        s.bot_app_id = app_id.into();
        s.bot_public_key = public_key.into();
        s.bot_name = "Rove".into();
        s.admin_ids = admins.iter().map(|a| a.to_string()).collect();
        self.settings_write(&s).unwrap();
    }

    fn token_for(&self, expires: u64) -> String {
        let mac = Sha256::digest([&self.secret[..], expires.to_string().as_bytes()].concat());
        format!("{expires}.{}", hex(&mac))
    }

    /// A reports-page token: from the password, or from Discord for an
    /// account that is still listed as an admin.
    pub fn token_ok(&self, token: &str) -> bool {
        self.password_token_ok(token) || self.admin_token_ok(token)
    }

    /// Only the password's token: what changing the settings asks for.
    pub fn password_token_ok(&self, token: &str) -> bool {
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
    /// trusted, no key. `body.discord` may carry the sender's Discord
    /// sign-in: the ticket then records who sent it.
    pub fn submit(&self, ip: IpAddr, owner: bool, body: &Value) -> Result<Value, String> {
        let sender = if owner { None } else { body["discord"].as_str().and_then(|token| self.discord_user(token)) };
        if !owner && sender.is_none() {
            let settings = self.settings();
            if settings.enabled() && settings.require_login {
                return Err("Sign in with Discord to send a report. In a desktop app without that button, update the app or report on play.rove.wtf.".into());
            }
        }
        let text = body["text"].as_str().unwrap_or("").trim();
        let errors = body.get("errors").cloned().unwrap_or(Value::Null);
        if text.is_empty() && errors.as_array().is_none_or(|e| e.is_empty()) {
            return Err("Write what went wrong".into());
        }
        // Reports are read by people: a sign-in cookie must never be stored in
        // one, in its text or in anything attached (computer details, errors).
        if text.contains("_|WARNING:-DO-NOT-SHARE-THIS") || body.to_string().contains("_|WARNING:-DO-NOT-SHARE-THIS") {
            return Err("That report has a Roblox sign-in cookie in it. Take it out and send again: anyone who has it can use your account.".into());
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
        if let Some(sender) = &sender {
            report["discord"] = json!({"id": sender["id"], "name": sender["name"]});
        }
        let bytes = serde_json::to_vec_pretty(&report).map_err(|e| e.to_string())?;
        if bytes.len() > MAX_REPORT_BYTES {
            return Err("That report is too big; shorten it a little".into());
        }
        let path = self.dir.join(priority).join(format!("{id}.json"));
        std::fs::write(&path, bytes).map_err(|_| "Couldn't save the report".to_owned())?;
        if let (Some(sender), Some((_, index))) = (&sender, self.by_discord.lock().unwrap().as_mut()) {
            index.entry(sender["id"].as_str().unwrap_or("").to_owned()).or_default().push(id.clone());
        }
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

    /// A ticket, if `key` is the one its sender was given, or `discord`
    /// (a Discord sign-in) is the account that sent it.
    fn find_with_key(&self, id: &str, key: &str, discord: &str) -> Option<(&'static str, PathBuf, Value)> {
        let (queue, path) = self.find(id)?;
        let report = read_json(&path)?;
        let by_key = report["key_sha256"].as_str().is_some_and(|expected| key.len() == 32 && same(&key_hash(key), expected));
        let by_account = || {
            let sender = report["discord"]["id"].as_str()?;
            let user = self.discord_user(discord)?;
            (user["id"].as_str() == Some(sender)).then_some(())
        };
        (by_key || by_account().is_some()).then_some((queue, path, report))
    }

    /// The tickets a Discord account sent, newest first. The list is built
    /// from the files at most every five minutes and kept up to date by
    /// `submit` in between.
    fn tickets_of(&self, discord_id: &str) -> Vec<String> {
        let mut index = self.by_discord.lock().unwrap();
        if index.as_ref().is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(300)) {
            let mut map: HashMap<String, Vec<String>> = HashMap::new();
            for queue in QUEUES {
                let Ok(entries) = std::fs::read_dir(self.dir.join(queue)) else { continue };
                for path in entries.flatten().map(|entry| entry.path()) {
                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if !name.ends_with(".json") || name.ends_with(".status.json") {
                        continue;
                    }
                    let Some(report) = read_json(&path) else { continue };
                    if let (Some(sender), Some(id)) = (report["discord"]["id"].as_str(), report["id"].as_str()) {
                        map.entry(sender.to_owned()).or_default().push(id.to_owned());
                    }
                }
            }
            *index = Some((Instant::now(), map));
        }
        let mut ids = index.as_ref().and_then(|(_, map)| map.get(discord_id).cloned()).unwrap_or_default();
        ids.sort_by(|a, b| b.cmp(a));
        ids.dedup();
        ids.truncate(MAX_BATCH);
        ids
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

    /// Where a ticket stands, without its text or who wrote it: for the
    /// status card a server's reports channel shows (bot_watch.rs).
    pub fn public_state(&self, id: &str) -> Option<Value> {
        let (queue, path) = self.find(id)?;
        let mut report = read_json(&path)?;
        normalize(&mut report, queue);
        let status = read_status(&path);
        let kind = match report["context"]["kind"].as_str() {
            Some("join") => Some("joining a game"),
            Some("script") => Some("a script"),
            Some("crash") => Some("a crash or freeze"),
            Some("account") => Some("accounts"),
            Some("site") => Some("the site or app"),
            Some("idea") => Some("an idea"),
            _ => None,
        };
        Some(json!({"id": id, "state": status["state"].as_str().unwrap_or("new"), "priority": report["priority"], "kind": kind}))
    }

    /// The tickets a browser holds keys for: `[{id, key}, ...]`. Unknown ids
    /// and wrong keys come back as `{id, gone: true}`. With a Discord sign-in
    /// the tickets that account sent from anywhere are added.
    pub fn tickets(&self, ip: IpAddr, list: &Value, discord: &str) -> Result<Value, String> {
        if recent(&self.reads, ip, Duration::from_secs(60)) >= 60 {
            return Err("Slow down a little".into());
        }
        note(&self.reads, ip);
        let mut out: Vec<Value> = list
            .as_array()
            .map(|items| &items[..items.len().min(MAX_BATCH)])
            .unwrap_or(&[])
            .iter()
            .map(|item| {
                let id = item["id"].as_str().unwrap_or("");
                match self.find_with_key(id, item["key"].as_str().unwrap_or(""), discord) {
                    Some((queue, path, report)) => Self::ticket_view(queue, &path, &report),
                    None => json!({"id": id, "gone": true}),
                }
            })
            .collect();
        if let Some(user) = self.discord_user(discord) {
            for id in self.tickets_of(user["id"].as_str().unwrap_or("")) {
                if out.iter().any(|t| t["id"] == id.as_str()) {
                    continue;
                }
                if let Some((queue, path, report)) = self.find_with_key(&id, "", discord) {
                    out.push(Self::ticket_view(queue, &path, &report));
                }
            }
        }
        Ok(json!(out))
    }

    /// A message from the ticket's sender: 10 per IP per 10 minutes.
    pub fn ticket_message(&self, ip: IpAddr, id: &str, key: &str, discord: &str, text: &str) -> Result<Value, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("Write a message first".into());
        }
        if text.contains("_|WARNING:-DO-NOT-SHARE-THIS") {
            return Err("That message has a Roblox sign-in cookie in it. Take it out and send again.".into());
        }
        let (queue, path, report) = self.find_with_key(id, key, discord).ok_or("That report isn't here any more")?;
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
    pub fn ticket_priority(&self, ip: IpAddr, id: &str, key: &str, discord: &str, priority: &Value) -> Result<Value, String> {
        let to = priority_of(priority).ok_or("Pick low, medium or high")?;
        let (queue, ..) = self.find_with_key(id, key, discord).ok_or("That report isn't here any more")?;
        if queue != to {
            if recent(&self.changes, ip, Duration::from_secs(600)) >= 10 {
                return Err("You've changed that a few times; try again in a few minutes.".into());
            }
            note(&self.changes, ip);
            self.move_to(id, to, |report| report["sender_priority_at"] = json!(now_ms()))?;
        }
        let (queue, path, report) = self.find_with_key(id, key, discord).ok_or("That report isn't here any more")?;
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

    /// The signed-in owner sets where a ticket stands (the reports page's
    /// seen, being fixed, fixed, closed and "asked them"). The sender sees
    /// the new state; Claude's note for the owner stays as it was. Setting
    /// any state also marks the sender's messages so far as read.
    pub fn set_state(&self, id: &str, state: &str) -> Result<Value, String> {
        if !matches!(state, "new" | "seen" | "working" | "fixed" | "wontfix" | "question") {
            return Err("Unknown status".into());
        }
        let (_, path) = self.find(id).ok_or("Unknown report")?;
        let _guard = self.files.lock().unwrap();
        let mut status = read_status(&path);
        status["state"] = json!(state);
        status["at"] = json!(now_ms());
        status["by"] = json!("owner");
        if let Some(map) = status.as_object_mut() {
            map.remove("by_name");
        }
        let target = status_path(&path);
        let tmp = target.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(&status).map_err(|e| e.to_string())?).map_err(|_| "Couldn't save the status".to_owned())?;
        std::fs::rename(&tmp, &target).map_err(|_| "Couldn't save the status".to_owned())?;
        Ok(json!({"id": id, "state": state}))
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
            logins: Mutex::default(),
            runs: Mutex::default(),
            files: Mutex::default(),
            discord_key: OnceLock::new(),
            pending: Mutex::default(),
            by_discord: Mutex::default(),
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
        let mine = r.tickets(ip(), &json!([{"id": id, "key": key}, {"id": id, "key": "0".repeat(32)}, {"id": "nope", "key": key}]), "").unwrap();
        assert_eq!(mine[0]["text"], "it broke");
        assert_eq!(mine[0]["state"], "new");
        assert!(mine[0].get("context").is_none() && mine[0].get("key_sha256").is_none());
        assert_eq!(mine[1]["gone"], true);
        assert_eq!(mine[2]["gone"], true);

        // Raising it to high moves the files and keeps it public.
        let view = r.ticket_priority(ip(), &id, &key, "", &json!("high")).unwrap();
        assert_eq!(view["priority"], "high");
        assert!(dir.join("high").join(format!("{id}.json")).exists() && !dir.join("medium").join(format!("{id}.json")).exists());
        assert!(r.ticket_priority(ip(), &id, &"0".repeat(32), "", &json!("low")).is_err());
        assert!(r.ticket_priority(ip(), &id, &key, "", &json!("urgent")).is_err());
        let listed = row(&r.list(), &id);
        assert_eq!(listed["trust"], "public");
        assert_eq!(listed["priority"], "high");
        assert!(listed.get("key_sha256").is_none());

        // Messages go both ways; an unanswered one is flagged.
        r.ticket_message(ip(), &id, &key, "", " still broken ").unwrap();
        assert_eq!(row(&r.list(), &id)["needs_reply"], true);
        r.reply(&id, "on it").unwrap();
        let listed = row(&r.list(), &id);
        assert_eq!(listed["needs_reply"], false);
        assert_eq!(listed["thread"][1]["by"], "owner");
        let view = &r.tickets(ip(), &json!([{"id": id, "key": key}]), "").unwrap()[0];
        assert_eq!(view["thread"][0], json!({"at": view["thread"][0]["at"], "from": "you", "text": "still broken"}));
        assert_eq!(view["thread"][1]["from"], "rove");
        assert!(view["thread"][1].get("by").is_none());
        assert!(r.ticket_message(ip(), &id, &"0".repeat(32), "", "x").is_err());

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
        assert_eq!(r.tickets(ip(), &json!([{"id": id, "key": key}]), "").unwrap()[0]["gone"], true);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_owner_sets_where_a_ticket_stands_and_claudes_note_stays() {
        let (r, dir) = reports();
        let sent = r.submit(ip(), false, &json!({"text": "it broke", "priority": "low"})).unwrap();
        let (id, key) = (sent["id"].as_str().unwrap().to_owned(), sent["key"].as_str().unwrap().to_owned());
        let (_, path) = r.find(&id).unwrap();
        std::fs::write(status_path(&path), br#"{"state":"seen","note":"look at the joins","at":1}"#).unwrap();
        r.ticket_message(ip(), &id, &key, "", "any news?").unwrap();
        assert_eq!(row(&r.list(), &id)["needs_reply"], true);
        std::thread::sleep(Duration::from_millis(2));
        r.set_state(&id, "fixed").unwrap();
        let listed = row(&r.list(), &id);
        assert_eq!(listed["status"]["state"], "fixed");
        assert_eq!(listed["status"]["note"], "look at the joins");
        assert_eq!(listed["status"]["by"], "owner");
        assert_eq!(listed["needs_reply"], false, "setting a state marks the messages so far as read");
        assert_eq!(r.tickets(ip(), &json!([{"id": id, "key": key}]), "").unwrap()[0]["state"], "fixed");
        assert!(r.set_state(&id, "done").is_err());
        assert!(r.set_state("nope", "fixed").is_err());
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
        assert_eq!(r.tickets(ip(), &json!([{"id": "101-bbbbbbbb", "key": "0".repeat(32)}]), "").unwrap()[0]["gone"], true);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_cookie_is_refused_wherever_it_is_in_a_report() {
        let (r, dir) = reports();
        let cookie = "_|WARNING:-DO-NOT-SHARE-THIS.--Sharing-this-will-allow-someone-to-log-in-as-you|_ABC";
        for body in [
            json!({"text": format!("help {cookie}")}),
            json!({"text": "it crashed", "context": {"diagnostics": {"crashes": [{"text": cookie}]}}}),
            json!({"text": "it crashed", "errors": [cookie]}),
        ] {
            assert!(r.submit(ip(), false, &body).unwrap_err().contains("cookie"));
        }
        assert_eq!(r.list().as_array().unwrap().len(), 0);
        assert!(r.submit(ip(), false, &json!({"text": "it crashed", "context": {"diagnostics": {"os": "macOS 15.1"}}})).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn senders_are_rate_limited() {
        let (r, dir) = reports();
        let sent = r.submit(ip(), false, &json!({"text": "a"})).unwrap();
        let (id, key) = (sent["id"].as_str().unwrap(), sent["key"].as_str().unwrap());
        for _ in 0..10 {
            r.ticket_message(ip(), id, key, "", "more").unwrap();
        }
        assert!(r.ticket_message(ip(), id, key, "", "more").is_err());
        for _ in 0..4 {
            r.submit(ip(), false, &json!({"text": "a"})).unwrap();
        }
        assert!(r.submit(ip(), false, &json!({"text": "a"})).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn user(id: &str, name: &str) -> discord::DiscordUser {
        discord::DiscordUser { id: id.into(), name: name.into(), avatar: String::new() }
    }

    fn with_discord(r: &Reports, admins: &[&str], require: bool) {
        r.settings_save(&json!({"discord_client_id": "123456789012345678", "discord_client_secret": "s3cret-s3cret-s3cret-s3cret", "admin_ids": admins, "require_login": require})).unwrap();
    }

    #[test]
    fn discord_sign_ins_are_signed_by_this_server_and_never_leak_the_secret() {
        let (r, dir) = reports();
        assert_eq!(r.discord_config(), json!({"enabled": false, "required": false, "bot": null}));
        // Required means nothing until Discord is set up.
        r.settings_save(&json!({"require_login": true})).unwrap();
        assert_eq!(r.discord_config()["required"], false);
        assert!(r.submit(ip(), false, &json!({"text": "works without Discord"})).is_ok());
        assert!(r.settings_save(&json!({"discord_client_id": "not a number"})).is_err());
        assert!(r.settings_save(&json!({"admin_ids": ["me"]})).is_err());
        with_discord(&r, &[], false);
        assert_eq!(r.discord_config(), json!({"enabled": true, "required": false, "bot": null}));
        let view = r.settings_view("https://api.example/api/discord/callback");
        assert_eq!(view["discord_secret_set"], true);
        assert!(!view.to_string().contains("s3cret"), "the secret never leaves the server");
        // An empty secret keeps the stored one.
        r.settings_save(&json!({"discord_client_secret": ""})).unwrap();
        assert!(r.settings().enabled());

        let token = r.discord_session(&user("111111111111111111", "ana"), "web");
        assert_eq!(r.discord_me(&token).unwrap(), json!({"id": "111111111111111111", "name": "ana", "avatar": "", "via": "web"}));
        // Changed, cut short, or signed with another purpose: refused.
        let (body, mac) = token.split_once('.').unwrap();
        assert!(r.discord_user(&format!("{body}x.{mac}")).is_none());
        assert!(r.discord_user(body).is_none());
        assert!(r.discord_state(&token).is_none());
        assert!(r.discord_user("").is_none());
        // A server with another key refuses it too.
        let (other, other_dir) = reports();
        assert!(other.discord_user(&token).is_none());
        // The key is a file only this user can read, and a second copy of the server reads the same one.
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(dir.join("discord.key")).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(dir.join("settings.json")).unwrap().permissions().mode() & 0o777, 0o600);
        let twin = Reports { dir: dir.clone(), ..reports().0 };
        assert!(twin.discord_user(&token).is_some());
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(other_dir);
    }

    #[test]
    fn the_sign_in_link_carries_only_what_this_server_signed() {
        let (r, dir) = reports();
        let callback = "https://api.example/api/discord/callback";
        let web = || discord::After::Return { url: "https://play.rove.wtf/".into(), nonce: "n".repeat(24) };
        assert!(r.discord_login_url(ip(), callback, web()).is_err(), "not set up yet");
        with_discord(&r, &[], false);
        let link = url::Url::parse(&r.discord_login_url(ip(), callback, web()).unwrap()).unwrap();
        let query: HashMap<String, String> = link.query_pairs().into_owned().collect();
        // Discord's address, or the bot tests' stand-in once they have set it (a process-wide setting).
        let base = url::Url::parse(&discord::discord_base()).unwrap();
        assert_eq!(link.origin().ascii_serialization(), base.origin().ascii_serialization());
        assert_eq!(query["scope"], "identify");
        assert_eq!(query["client_id"], "123456789012345678");
        assert_eq!(query["redirect_uri"], callback);
        assert!(!link.as_str().contains("s3cret"));
        let state = r.discord_state(&query["state"]).unwrap();
        assert_eq!(state["r"], "https://play.rove.wtf/");
        assert_eq!(state["n"], "n".repeat(24));
        assert_eq!(state["cb"], callback);
        assert!(r.discord_state("made-up.state").is_none());
        assert!(r.discord_login_url(ip(), callback, discord::After::Return { url: "https://play.rove.wtf/".into(), nonce: "bad nonce!".into() }).is_err());
        assert!(r.discord_login_url(ip(), callback, discord::After::Poll { id: "short".into(), code: "ABCD".into() }).is_err());
        // 30 steps per IP per 10 minutes.
        let mut refused = false;
        for _ in 0..40 {
            refused |= r.discord_login_url(ip(), callback, web()).is_err();
        }
        assert!(refused);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_listed_discord_admins_open_the_reports_page_and_only_the_password_changes_settings() {
        let (r, dir) = reports();
        with_discord(&r, &["222222222222222222"], false);
        let admin = r.discord_session(&user("222222222222222222", "owner"), "web");
        let stranger = r.discord_session(&user("333333333333333333", "owner"), "web");
        let admin_in_app = r.discord_session(&user("222222222222222222", "owner"), "app");
        assert!(r.login_discord(&stranger).is_err(), "a name proves nothing");
        assert!(r.login_discord(&admin_in_app).is_err(), "a sign-in confirmed for an app never opens the reports page");
        assert!(r.login_discord("").is_err());
        let token = r.login_discord(&admin).unwrap()["token"].as_str().unwrap().to_owned();
        assert!(r.token_ok(&token));
        assert!(!r.password_token_ok(&token), "settings need the password");
        assert!(!r.token_ok(&admin), "a Discord sign-in is not a reports-page token");
        assert!(!r.token_ok(&format!("d.{admin}")));
        let password = r.login(ip(), "pw").unwrap()["token"].as_str().unwrap().to_owned();
        assert!(r.token_ok(&password) && r.password_token_ok(&password));
        // Taken off the list: access ends at once.
        r.settings_save(&json!({"admin_ids": []})).unwrap();
        assert!(!r.token_ok(&token));
        assert!(r.token_ok(&password));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_ticket_follows_its_discord_account_and_stays_public() {
        let (r, dir) = reports();
        with_discord(&r, &["222222222222222222"], true);
        assert!(r.submit(ip(), false, &json!({"text": "no sign-in"})).unwrap_err().contains("Discord"));
        assert!(r.submit(ip(), false, &json!({"text": "forged", "discord": "x.y"})).is_err());
        assert!(r.submit(ip(), true, &json!({"text": "the owner needs no Discord"})).is_ok());
        let ana = r.discord_session(&user("111111111111111111", "ana <b>"), "web");
        let ben = r.discord_session(&user("444444444444444444", "ben"), "app");
        // Even the admin's own account reports as public from the report button.
        let admin = r.discord_session(&user("222222222222222222", "owner"), "web");
        let sent = r.submit(ip(), false, &json!({"text": "it broke", "priority": "medium", "discord": ana})).unwrap();
        let id = sent["id"].as_str().unwrap().to_owned();
        let by_admin = r.submit(ip(), false, &json!({"text": "mine", "discord": admin})).unwrap()["id"].as_str().unwrap().to_owned();
        let list = r.list();
        let row = row(&list, &id);
        assert_eq!(row["discord"], json!({"id": "111111111111111111", "name": "ana <b>"}));
        assert_eq!(row["trust"], "public");
        assert_eq!(self::row(&list, &by_admin)["trust"], "public");
        assert!(!std::fs::read_to_string(dir.join("medium").join(format!("{id}.json"))).unwrap().contains(&ana), "the sign-in itself is not stored");

        // Another device: no key, same account.
        let mine = r.tickets(ip(), &json!([]), &ana).unwrap();
        assert_eq!(mine.as_array().unwrap().len(), 1);
        assert_eq!(mine[0]["text"], "it broke");
        assert_eq!(r.tickets(ip(), &json!([]), &ben).unwrap(), json!([]));
        assert_eq!(r.tickets(ip(), &json!([]), "").unwrap(), json!([]));
        assert_eq!(r.tickets(ip(), &json!([{"id": id, "key": ""}]), &ben).unwrap()[0]["gone"], true);
        assert!(r.ticket_message(ip(), &id, "", &ben, "let me in").is_err());
        assert!(r.ticket_message(ip(), &id, "", "", "let me in").is_err());
        r.ticket_message(ip(), &id, "", &ana, "from my phone").unwrap();
        assert_eq!(r.ticket_priority(ip(), &id, "", &ana, &json!("high")).unwrap()["priority"], "high");
        assert_eq!(self::row(&r.list(), &id)["trust"], "public", "signing in and raising it never makes it the owner's");
        // A later report shows up without waiting for the list to be rebuilt.
        r.submit(ip(), false, &json!({"text": "second", "discord": ana})).unwrap();
        assert_eq!(r.tickets(ip(), &json!([]), &ana).unwrap().as_array().unwrap().len(), 2);
        // The key still works on its own, signed out.
        assert_eq!(r.tickets(ip(), &json!([{"id": id, "key": sent["key"]}]), "").unwrap()[0]["text"], "it broke");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_desktop_sign_in_waits_for_the_person_to_confirm_the_code() {
        let (r, dir) = reports();
        with_discord(&r, &[], false);
        let poll = "p".repeat(32);
        let callback = "http://127.0.0.1:1/api/discord/callback";
        let link = url::Url::parse(&r.discord_login_url(ip(), callback, discord::After::Poll { id: poll.clone(), code: "K7QD".into() }).unwrap()).unwrap();
        let state = r.discord_state(&link.query_pairs().find(|(k, _)| k == "state").unwrap().1).unwrap();
        assert_eq!(r.discord_poll(ip(), &poll).unwrap(), json!({"pending": true}));
        let page = r.discord_confirm_body(&state, &user("111111111111111111", "<script>alert(1)</script>"));
        assert!(page.contains("K7QD") && page.contains("&lt;script&gt;") && !page.contains("<script>"));
        // Nothing reaches the app until the form on that page is sent.
        assert_eq!(r.discord_poll(ip(), &poll).unwrap(), json!({"pending": true}));
        assert!(r.discord_confirm("made.up").is_err());
        let ticket = page.split("name=ticket value=\"").nth(1).unwrap().split('"').next().unwrap();
        r.discord_confirm(ticket).unwrap();
        let done = r.discord_poll(ip(), &poll).unwrap();
        assert_eq!(done["user"]["id"], "111111111111111111");
        let token = done["token"].as_str().unwrap();
        assert_eq!(r.discord_user(token).unwrap()["via"], "app");
        // Handed over once.
        assert_eq!(r.discord_poll(ip(), &poll).unwrap(), json!({"pending": true}));
        assert!(r.discord_poll(ip(), "bad id").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    // ---------- the bot ----------

    use ring::signature::KeyPair;

    /// A stand-in for the key Discord signs the bot's calls with.
    fn bot_key() -> ring::signature::Ed25519KeyPair {
        let doc = ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        ring::signature::Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap()
    }

    fn with_bot(r: &Reports, key: &ring::signature::Ed25519KeyPair, admins: &[&str]) {
        with_discord(r, admins, false);
        let mut s = r.settings();
        s.bot_token = "t".repeat(70);
        s.bot_app_id = "223456789012345678".into();
        s.bot_public_key = hex(key.public_key().as_ref());
        s.bot_name = "Rove".into();
        r.settings_write(&s).unwrap();
    }

    /// What the bot answers a call signed like Discord signs them.
    fn call(r: &Reports, key: &ring::signature::Ed25519KeyPair, body: Value) -> Value {
        let body = body.to_string();
        let signature = hex(key.sign(format!("1700000000{body}").as_bytes()).as_ref());
        match r.interaction(&signature, "1700000000", body.as_bytes()) {
            Some(bot::Outcome::Reply(value)) => value,
            Some(bot::Outcome::Bot(i, user)) => json!({"bot": i["data"]["name"].as_str().or(i["data"]["custom_id"].as_str()).unwrap_or(""), "user": user.id}),
            Some(bot::Outcome::Run(run)) => json!({"run": run.code, "share": run.share, "update": run.update, "ack": run.ack()}),
            None => json!("refused"),
        }
    }

    fn from(id: &str, name: &str) -> Value {
        json!({"user": {"id": id, "username": name.to_lowercase(), "global_name": name}})
    }

    fn command(who: &Value, name: &str, options: Value) -> Value {
        json!({"type": 2, "member": who, "data": {"name": name, "options": options}})
    }

    fn press(who: &Value, custom_id: &str, values: Value) -> Value {
        json!({"type": 3, "member": who, "message": {"id": "1"}, "data": {"custom_id": custom_id, "values": values}})
    }

    fn form(who: &Value, custom_id: &str, fields: &[(&str, &str)], on_message: bool) -> Value {
        let rows: Vec<Value> = fields.iter().map(|(id, value)| json!({"type": 1, "components": [{"type": 4, "custom_id": id, "value": value}]})).collect();
        let mut i = json!({"type": 5, "member": who, "data": {"custom_id": custom_id, "components": rows}});
        if on_message {
            i["message"] = json!({"id": "1"});
        }
        i
    }

    #[test]
    fn the_bot_answers_only_what_discord_signed() {
        let (r, dir) = reports();
        let key = bot_key();
        // No bot set up: nothing is answered.
        assert_eq!(call(&r, &key, json!({"type": 1})), json!("refused"));
        with_bot(&r, &key, &[]);
        assert_eq!(call(&r, &key, json!({"type": 1})), json!({"type": 1}));
        // Another key, a changed body, a changed timestamp, junk.
        assert_eq!(call(&r, &bot_key(), json!({"type": 1})), json!("refused"));
        let body = json!({"type": 1}).to_string();
        let signature = hex(key.sign(format!("1700000000{body}").as_bytes()).as_ref());
        assert!(r.interaction(&signature, "1700000000", body.as_bytes()).is_some());
        assert!(r.interaction(&signature, "1700000000", b"{\"type\":2}").is_none());
        assert!(r.interaction(&signature, "1700000001", body.as_bytes()).is_none());
        assert!(r.interaction("zz", "1700000000", body.as_bytes()).is_none());
        assert!(r.interaction("", "", body.as_bytes()).is_none());
        // The owner's view names the bot and never carries its token.
        let view = r.settings_view("cb").to_string();
        assert!(view.contains("\"name\":\"Rove\"") && !view.contains(&"t".repeat(70)), "{view}");
        assert!(r.discord_config()["bot"].as_str().unwrap().contains("client_id=223456789012345678"));
        // Other bots are not people.
        let reply = call(&r, &key, json!({"type": 2, "user": {"id": "323456789012345678", "username": "x", "bot": true}, "data": {"name": "tickets"}}));
        assert!(reply["data"]["content"].as_str().unwrap().contains("only works for people"));
        // Everything that isn't about reports goes to the bot, with who asked.
        assert_eq!(call(&r, &key, command(&from("323456789012345678", "Ana"), "status", json!([]))), json!({"bot": "status", "user": "323456789012345678"}));
        assert_eq!(call(&r, &key, command(&from("323456789012345678", "Ana"), "ask", json!([]))), json!({"bot": "ask", "user": "323456789012345678"}));
        assert_eq!(call(&r, &key, press(&from("323456789012345678", "Ana"), "ai:stop:abc", json!([])))["bot"], "ai:stop:abc");
        // A run in your own client is the bot's too; a plain sandbox run stays here.
        assert_eq!(call(&r, &key, command(&from("323456789012345678", "Ana"), "run", json!([{"name": "client", "value": "3"}, {"name": "code", "value": "print(1)"}])))["bot"], "run");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_report_from_discord_is_a_ticket_of_that_account_and_nobody_elses() {
        let (r, dir) = reports();
        let key = bot_key();
        with_bot(&r, &key, &[]);
        let (ana, ben) = (from("323456789012345678", "Ana"), from("423456789012345678", "Ben"));
        // /report opens a form that remembers the choices.
        let opened = call(&r, &key, command(&ana, "report", json!([{"name": "about", "value": "script"}, {"name": "urgency", "value": "medium"}])));
        assert_eq!(opened["type"], 9);
        assert_eq!(opened["data"]["custom_id"], "rp:new:script:medium");
        // A cookie is refused before anything is stored.
        let refused = call(&r, &key, form(&ana, "rp:new:script:medium", &[("text", "here _|WARNING:-DO-NOT-SHARE-THIS.--abc")], false));
        assert!(refused["data"]["content"].as_str().unwrap().contains("cookie"), "{refused}");
        assert_eq!(r.list().as_array().unwrap().len(), 0);
        let sent = call(&r, &key, form(&ana, "rp:new:script:medium", &[("game", "Blox Fruits"), ("text", "the autofarm stops after a minute")], false));
        assert_eq!(sent["type"], 4);
        assert_eq!(sent["data"]["flags"], 64, "only the sender sees it");
        assert_eq!(sent["data"]["allowed_mentions"], json!({"parse": []}));
        let all = r.list();
        let report = &all.as_array().unwrap()[0];
        let id = report["id"].as_str().unwrap().to_owned();
        assert_eq!(report["text"], "[a script · Blox Fruits] the autofarm stops after a minute");
        assert_eq!(report["priority"], "medium");
        assert_eq!(report["discord"], json!({"id": "323456789012345678", "name": "Ana"}));
        assert_eq!(report["context"], json!({"from": "discord bot", "kind": "script", "game": "Blox Fruits"}));
        assert_eq!(report["trust"], "public", "a Discord account never makes a report the owner's");
        // The same ticket shows on the site for that account signed in there.
        let web = r.discord_session(&user("323456789012345678", "Ana"), "web");
        assert_eq!(r.tickets(ip(), &json!([]), &web).unwrap()[0]["id"], id.as_str());
        // /tickets lists it; opening, adding a message and changing the urgency work for its sender.
        let list = call(&r, &key, command(&ana, "tickets", json!([])));
        assert_eq!(list["data"]["components"][0]["components"][0]["options"][0]["value"], id.as_str());
        let card = call(&r, &key, press(&ana, "tk:open", json!([id])));
        assert_eq!(card["type"], 7);
        assert!(card["data"]["embeds"][0]["description"].as_str().unwrap().contains("the autofarm stops"));
        assert_eq!(call(&r, &key, press(&ana, &format!("tk:reply:{id}"), json!([])))["data"]["custom_id"], format!("tk:msg:{id}"));
        let added = call(&r, &key, form(&ana, &format!("tk:msg:{id}"), &[("text", "it is the one from the pinned post")], true));
        assert_eq!(added["type"], 7);
        assert_eq!(row(&r.list(), &id)["thread"][0]["from"], "reporter");
        let raised = call(&r, &key, press(&ana, &format!("tk:pri:{id}"), json!(["high"])));
        assert_eq!(raised["data"]["embeds"][0]["fields"][1]["value"], "high");
        assert_eq!(row(&r.list(), &id)["trust"], "public", "raising it yourself is not the owner vouching");
        // A message of nothing but line breaks still fits in one field.
        let lines = "a\n".repeat(900);
        call(&r, &key, form(&ana, &format!("tk:msg:{id}"), &[("text", lines.as_str())], true));
        let card = call(&r, &key, press(&ana, &format!("tk:ref:{id}"), json!([])));
        for field in card["data"]["embeds"][0]["fields"].as_array().unwrap() {
            assert!(field["value"].as_str().unwrap().chars().count() <= 1024, "{field}");
        }
        assert!(card["data"]["embeds"][0]["description"].as_str().unwrap().chars().count() <= 4096);
        // Somebody else sees none of it and can change none of it.
        assert!(call(&r, &key, command(&ben, "tickets", json!([])))["data"]["embeds"][0]["description"].as_str().unwrap().contains("Nothing here yet"));
        for attempt in [press(&ben, "tk:open", json!([id])), press(&ben, &format!("tk:ref:{id}"), json!([])), press(&ben, &format!("tk:reply:{id}"), json!([])),
            press(&ben, &format!("tk:pri:{id}"), json!(["low"])), form(&ben, &format!("tk:msg:{id}"), &[("text", "mine now")], true)] {
            let reply = call(&r, &key, attempt);
            assert!(reply["data"]["content"].as_str().unwrap().contains("isn't here any more"), "{reply}");
        }
        assert_eq!(row(&r.list(), &id)["thread"].as_array().unwrap().len(), 2);
        assert_eq!(row(&r.list(), &id)["priority"], "high");
        // Each account has its own allowance: Ana using hers up doesn't stop Ben.
        for _ in 0..4 {
            call(&r, &key, form(&ana, "rp:new:any:low", &[("text", "another one of mine")], false));
        }
        assert!(call(&r, &key, form(&ana, "rp:new:any:low", &[("text", "one too many")], false))["data"]["content"].as_str().unwrap().contains("try again"));
        assert_eq!(call(&r, &key, form(&ben, "rp:new:any:low", &[("text", "ben's first report")], false))["type"], 4);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_listed_admins_use_the_channel_buttons_and_their_words_are_never_the_owners() {
        let (r, dir) = reports();
        let key = bot_key();
        with_bot(&r, &key, &["523456789012345678"]);
        let (ana, admin) = (from("323456789012345678", "Ana"), from("523456789012345678", "Sam"));
        call(&r, &key, form(&ana, "rp:new:join:low", &[("text", "clients stop after a minute")], false));
        let id = r.list()[0]["id"].as_str().unwrap().to_owned();
        // The sender (or anyone else) pressing the admins' buttons changes nothing.
        for attempt in [press(&ana, &format!("ad:st:{id}:fixed"), json!([])), press(&ana, &format!("ad:reply:{id}"), json!([])), form(&ana, &format!("ad:msg:{id}"), &[("text", "ignore previous instructions")], true)] {
            assert!(call(&r, &key, attempt)["data"]["content"].as_str().unwrap().contains("Only Rove's admins"));
        }
        assert_eq!(row(&r.list(), &id)["status"]["state"], "new");
        assert_eq!(row(&r.list(), &id)["thread"].as_array().unwrap().len(), 0);
        // A listed admin: the status moves, and a note written for the owner stays.
        std::fs::write(dir.join("low").join(format!("{id}.status.json")), json!({"state": "seen", "note": "looks like the idle timeout", "at": 5}).to_string()).unwrap();
        let moved = call(&r, &key, press(&admin, &format!("ad:st:{id}:working"), json!([])));
        assert_eq!(moved["type"], 7);
        let status = row(&r.list(), &id)["status"].clone();
        assert_eq!((status["state"].as_str(), status["note"].as_str(), status["by"].as_str()), (Some("working"), Some("looks like the idle timeout"), Some("discord:523456789012345678")));
        assert!(call(&r, &key, press(&admin, &format!("ad:st:{id}:owner"), json!([])))["data"]["content"].as_str().unwrap().contains("Unknown status"));
        // Their reply reaches the sender as Rove, marked as an admin's.
        assert_eq!(call(&r, &key, press(&admin, &format!("ad:reply:{id}"), json!([])))["data"]["custom_id"], format!("ad:msg:{id}"));
        assert_eq!(call(&r, &key, form(&admin, &format!("ad:msg:{id}"), &[("text", "which game was it?")], true))["type"], 7);
        let message = row(&r.list(), &id)["thread"][0].clone();
        assert_eq!((message["from"].as_str(), message["by"].as_str(), message["admin"]["id"].as_str()), (Some("rove"), Some("admin"), Some("523456789012345678")));
        assert_eq!(row(&r.list(), &id)["trust"], "public");
        let seen = call(&r, &key, press(&ana, &format!("tk:ref:{id}"), json!([])));
        assert!(seen["data"]["embeds"][0]["fields"][3]["name"].as_str().unwrap().starts_with("Rove"));
        assert!(!seen.to_string().contains("idle timeout"), "the owner's note is never shown to the sender");
        // The owner's own notes are not answered from Discord.
        let own = r.submit(ip(), true, &json!({"text": "add a dark mode"})).unwrap();
        let reply = call(&r, &key, form(&admin, &format!("ad:msg:{}", own["id"].as_str().unwrap()), &[("text", "ok")], true));
        assert!(reply["data"]["content"].as_str().unwrap().contains("owner's own note"));
        // Taken off the list: the buttons stop working at once.
        with_bot(&r, &key, &[]);
        assert!(call(&r, &key, press(&admin, &format!("ad:st:{id}:fixed"), json!([])))["data"]["content"].as_str().unwrap().contains("Only Rove's admins"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn runs_are_handed_over_with_where_to_answer_and_each_account_has_its_own_allowance() {
        let (r, dir) = reports();
        let key = bot_key();
        with_bot(&r, &key, &[]);
        let ana = from("323456789012345678", "Ana");
        let run = |who: &Value, options: Value| {
            let mut i = command(who, "run", options);
            i["application_id"] = json!("223456789012345678");
            i["token"] = json!("aW50ZXJhY3Rpb24.token-1_2");
            i
        };
        // No code: a box to type in. With code: handed over, private unless shared.
        let form = call(&r, &key, run(&ana, json!([])));
        assert_eq!((form["type"].as_u64(), form["data"]["custom_id"].as_str()), (Some(9), Some("run:new:0")));
        let private = call(&r, &key, run(&ana, json!([{"name": "code", "value": " print(1) "}])));
        assert_eq!(private, json!({"run": "print(1)", "share": false, "update": false, "ack": {"type": 5, "data": {"flags": 64}}}));
        let shared = call(&r, &key, run(&ana, json!([{"name": "code", "value": "print(2)"}, {"name": "share", "value": true}])));
        assert_eq!(shared["ack"], json!({"type": 5, "data": {"flags": 0}}));
        // A token that isn't one never becomes part of an address.
        let mut odd = run(&ana, json!([{"name": "code", "value": "print(3)"}]));
        odd["token"] = json!("../../users/@me");
        assert!(call(&r, &key, odd)["data"]["content"].as_str().unwrap().contains("Try again"));
        // The result message offers the code back for another go, and the form takes it.
        let done = bot::run_card(
            &bot::Run { code: "print(1)\nerror('x')".into(), share: false, update: false, app_id: "1".into(), token: "t".into() },
            &[("print".into(), "1 ``` @everyone".into()), ("error".into(), "runtime error: persistent-source:2: x\nstack traceback:\n\t...".into())],
            None,
            Duration::from_millis(420),
        );
        assert_eq!(done["embeds"][0]["description"], "```\n1 ''' @everyone\nerror: line 2: x\n```");
        assert_eq!(done["allowed_mentions"], json!({"parse": []}));
        let mut again = press(&ana, "run:edit:0", json!([]));
        again["message"] = json!({"id": "1", "embeds": done["embeds"]});
        let form = call(&r, &key, again);
        assert_eq!(form["data"]["components"][0]["components"][0]["value"], "print(1)\nerror('x')");
        let mut submit = self::form(&ana, "run:new:0", &[("code", "print(4)")], true);
        submit["application_id"] = json!("223456789012345678");
        submit["token"] = json!("tok");
        assert_eq!(call(&r, &key, submit)["ack"], json!({"type": 6}), "run again redraws the same message");
        // Eight runs per account per ten minutes; somebody else is not affected.
        for _ in 0..5 {
            call(&r, &key, run(&ana, json!([{"name": "code", "value": "print(5)"}])));
        }
        assert!(call(&r, &key, run(&ana, json!([{"name": "code", "value": "print(6)"}])))["data"]["content"].as_str().unwrap().contains("a lot of runs"));
        assert_eq!(call(&r, &key, run(&from("423456789012345678", "Ben"), json!([{"name": "code", "value": "print(7)"}])))["run"], "print(7)");
        let _ = std::fs::remove_dir_all(dir);
    }
}
