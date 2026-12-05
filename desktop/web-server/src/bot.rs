//! Rove's Discord bot: Rove AI and control of your own Rove from Discord.
//!
//! The reports part (tickets, /report, the admins' feed) lives in
//! reports_bot.rs. Everything else is here:
//! - `/ask`, a mention or a DM runs Rove AI for that person: the agent loop
//!   runs on this server (bot_agent.rs), asks rove.wtf for each step and
//!   performs the tools itself against that person's own Rove session
//!   (bot_tools.rs), editing one tracker message as it goes;
//! - `/clients`, `/join`, `/run`, `/chat`, `/status`: Rove from Discord;
//! - `/alerts`, `/settings`, `/schedule`: DMs when a client dies or a job
//!   ends, and recurring tasks run by the leader (bot_watch.rs);
//! - `/help`, `/setup` (server admins), `/admin` (Rove's admins);
//! - the gateway connection that brings mentions and DMs (bot_gateway.rs).
//!
//! Whose clients: a Discord account controls only the Rove session it was
//! linked to by signing in with Discord on play.rove.wtf (the web app calls
//! `discord_link` with its Discord sign-in, which this server signed). The
//! account id comes from Discord's signed interaction or the gateway, never
//! from anything a person typed.
//!
//! State lives on disk in `<reports dir>/bot/` (0700 folder, 0600 files), so
//! every running copy during a rolling deploy sees the same links, settings,
//! conversations, schedules and job controls; only the leader (the newest
//! copy, see `Reports::bot_leader`) keeps the gateway open and runs alerts
//! and schedules.
use super::*;
use std::path::Path;

#[path = "bot_rest.rs"]
pub mod rest;
#[path = "bot_ui.rs"]
pub mod ui;
#[path = "bot_tools.rs"]
pub mod tools;
#[path = "bot_agent.rs"]
pub mod agent;
#[path = "bot_commands.rs"]
pub mod commands;
#[path = "bot_gateway.rs"]
pub mod gateway;
#[path = "bot_watch.rs"]
pub mod watch;

pub const AMBER: u32 = 0xFF9D2E;
pub const GREEN: u32 = 0x5FD68A;
pub const RED: u32 = 0xF0606A;
pub const GREY: u32 = 0x8B8B99;
pub const BLUE: u32 = 0x6FA8FF;

/// What the invite link asks for: View Channels, Send Messages, Send
/// Messages in Threads, Embed Links, Attach Files, Read Message History.
/// Nothing that manages a server, its members or its messages.
pub const INVITE_PERMISSIONS: u64 = 1024 + 2048 + 274_877_906_944 + 16_384 + 32_768 + 65_536;

/// Server-admin permission bits in an interaction's `member.permissions`.
const ADMINISTRATOR: u64 = 1 << 3;
const MANAGE_GUILD: u64 = 1 << 5;

pub fn site() -> String {
    std::env::var("ROVE_SITE_URL").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "https://play.rove.wtf".to_owned()).trim_end_matches('/').to_owned()
}

/// The page that signs a person in with Discord and links their Rove.
pub fn link_url() -> String {
    format!("{}/?link=discord", site())
}

// ---------- features ----------

/// What the owner switched on. Everything is on until switched off.
#[derive(Clone, Debug, PartialEq)]
pub struct Features {
    pub ai: bool,
    pub mentions: bool,
    pub dms: bool,
    pub control: bool,
    pub alerts: bool,
    pub schedules: bool,
    pub sandbox_run: bool,
}

pub const FEATURE_NAMES: [(&str, &str); 7] = [
    ("ai", "Rove AI (/ask)"),
    ("mentions", "Rove AI when mentioned in a server"),
    ("dms", "Rove AI in direct messages"),
    ("control", "Controlling clients (/clients, /join, /run in a client, /chat)"),
    ("alerts", "Alerts by DM"),
    ("schedules", "Scheduled tasks"),
    ("sandbox_run", "Sandbox runs (/run without a client)"),
];

impl Features {
    pub fn get(&self, name: &str) -> Option<bool> {
        Some(match name {
            "ai" => self.ai,
            "mentions" => self.mentions,
            "dms" => self.dms,
            "control" => self.control,
            "alerts" => self.alerts,
            "schedules" => self.schedules,
            "sandbox_run" => self.sandbox_run,
            _ => return None,
        })
    }

    pub fn json(&self) -> Value {
        Value::Object(FEATURE_NAMES.iter().map(|(name, _)| (name.to_string(), json!(self.get(name).unwrap_or(true)))).collect())
    }
}

pub fn features_of(reports_dir: &Path) -> Features {
    let v = util::read_json(&reports_dir.join("bot").join("features.json")).unwrap_or(Value::Null);
    let on = |k: &str| v[k].as_bool().unwrap_or(true);
    Features {
        ai: on("ai"),
        mentions: on("mentions"),
        dms: on("dms"),
        control: on("control"),
        alerts: on("alerts"),
        schedules: on("schedules"),
        sandbox_run: on("sandbox_run"),
    }
}

/// A server that set a reports channel gets a status card for a ticket
/// filed there. Queued as a file; the leader posts it (watch.rs).
pub fn queue_guild_card(reports_dir: &Path, guild: &str, ticket: &str, user: &str) {
    let dir = reports_dir.join("bot").join("cards");
    if util::private_dir(&dir).is_ok() {
        let _ = util::write_json(&dir.join(format!("pending-{ticket}.json")), &json!({"guild": guild, "ticket": ticket, "user": user, "at": util::now_ms()}));
    }
}

// ---------- the bot's state ----------

/// A person's link to their Rove session.
#[derive(Clone, Debug)]
pub struct Link {
    pub session: String,
    pub name: String,
    pub at: u64,
}

pub type Recent = Mutex<HashMap<String, Vec<Instant>>>;

pub struct Bot {
    /// `<reports dir>/bot`.
    pub dir: PathBuf,
    /// Uses per person and kind ("ask:<id>", "cmd:<id>"...).
    limits: Recent,
    /// What the gateway connection is doing, for /admin and the reports page.
    pub gateway: Mutex<Value>,
    /// The alerts watcher's memory of each person's clients.
    pub seen: Mutex<HashMap<String, HashMap<u32, Value>>>,
    /// Rove AI jobs running in this copy, by person.
    pub running: Mutex<HashMap<String, String>>,
}

/// A file name for a key that may hold anything: a short hash.
pub fn key_name(key: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(format!("rove-bot:{key}").as_bytes()).iter().take(16).map(|b| format!("{b:02x}")).collect()
}

pub fn snowflake(text: &str) -> bool {
    (15..=22).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit())
}

impl Bot {
    pub fn new(reports_dir: &Path) -> Self {
        let dir = reports_dir.join("bot");
        let _ = util::private_dir(&dir);
        Self { dir, limits: Mutex::default(), gateway: Mutex::new(json!({"state": "off"})), seen: Mutex::default(), running: Mutex::default() }
    }

    fn sub(&self, name: &str) -> PathBuf {
        let dir = self.dir.join(name);
        let _ = util::private_dir(&dir);
        dir
    }

    pub fn read(&self, folder: &str, name: &str) -> Option<Value> {
        util::read_json(&self.dir.join(folder).join(format!("{name}.json")))
    }

    pub fn write(&self, folder: &str, name: &str, value: &Value) -> Res<()> {
        util::write_json(&self.sub(folder).join(format!("{name}.json")), value)
    }

    pub fn remove(&self, folder: &str, name: &str) {
        let _ = std::fs::remove_file(self.dir.join(folder).join(format!("{name}.json")));
    }

    /// Every file in a folder, as (name, value).
    pub fn all(&self, folder: &str) -> Vec<(String, Value)> {
        let Ok(entries) = std::fs::read_dir(self.dir.join(folder)) else { return vec![] };
        let mut out: Vec<(String, Value)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_str()?.strip_suffix(".json")?.to_owned();
                Some((name, util::read_json(&e.path())?))
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    pub fn features(&self) -> Features {
        features_of(self.dir.parent().unwrap_or(&self.dir))
    }

    pub fn set_feature(&self, name: &str, on: bool) -> Res<Features> {
        if !FEATURE_NAMES.iter().any(|(n, _)| *n == name) {
            return Err(format!("There is no feature called {name}"));
        }
        let mut v = self.features().json();
        v[name] = json!(on);
        util::write_json(&self.dir.join("features.json"), &v)?;
        Ok(self.features())
    }

    // ----- links -----

    pub fn link(&self, discord_id: &str, name: &str, session: &str) -> Res<()> {
        if !snowflake(discord_id) {
            return Err("Bad Discord account".into());
        }
        self.write("links", discord_id, &json!({"session": session, "name": name, "at": util::now_ms()}))
    }

    pub fn unlink(&self, discord_id: &str) {
        if snowflake(discord_id) {
            self.remove("links", discord_id);
        }
    }

    pub fn linked(&self, discord_id: &str) -> Option<Link> {
        if !snowflake(discord_id) {
            return None;
        }
        let v = self.read("links", discord_id)?;
        Some(Link { session: v["session"].as_str()?.to_owned(), name: v["name"].as_str().unwrap_or("").to_owned(), at: v["at"].as_u64().unwrap_or(0) })
    }

    // ----- per-person settings -----

    /// `/settings`: alerts and how Rove AI answers.
    pub fn user_settings(&self, discord_id: &str) -> Value {
        let saved = self.read("users", discord_id).filter(Value::is_object).unwrap_or_else(|| json!({}));
        let mut v = json!({
            "alerts": false,
            "events": {"died": true, "kicked": true, "jobs": true, "schedules": true},
            "where": "dm",
            "private_answers": true,
        });
        util::merge(&mut v, &saved);
        v
    }

    pub fn set_user_settings(&self, discord_id: &str, patch: &Value) -> Res<Value> {
        let mut v = self.user_settings(discord_id);
        util::merge(&mut v, patch);
        // Only what this file knows about is kept.
        let clean = json!({
            "alerts": v["alerts"].as_bool().unwrap_or(false),
            "events": {
                "died": v["events"]["died"].as_bool().unwrap_or(true),
                "kicked": v["events"]["kicked"].as_bool().unwrap_or(true),
                "jobs": v["events"]["jobs"].as_bool().unwrap_or(true),
                "schedules": v["events"]["schedules"].as_bool().unwrap_or(true),
            },
            "where": if v["where"] == "server" { "server" } else { "dm" },
            "guild": v["guild"].as_str().filter(|g| snowflake(g)),
            "private_answers": v["private_answers"].as_bool().unwrap_or(true),
        });
        self.write("users", discord_id, &clean)?;
        Ok(clean)
    }

    // ----- servers (/setup) -----

    pub fn guild(&self, guild: &str) -> Value {
        if !snowflake(guild) {
            return json!({});
        }
        self.read("guilds", guild).unwrap_or_else(|| json!({}))
    }

    pub fn set_guild(&self, guild: &str, patch: &Value) -> Res<Value> {
        if !snowflake(guild) {
            return Err("Bad server".into());
        }
        let mut v = self.guild(guild);
        util::merge(&mut v, patch);
        self.write("guilds", guild, &v)?;
        Ok(v)
    }

    // ----- Rove AI memory (notes a person asked it to keep) -----

    pub fn memory(&self, discord_id: &str) -> Vec<Value> {
        self.read("memory", discord_id).and_then(|v| v.as_array().cloned()).unwrap_or_default()
    }

    pub fn set_memory(&self, discord_id: &str, facts: &[Value]) -> Res<()> {
        if facts.is_empty() {
            self.remove("memory", discord_id);
            return Ok(());
        }
        self.write("memory", discord_id, &json!(facts))
    }

    // ----- conversations, one per person per channel -----

    pub fn conversation_key(channel: &str, user: &str) -> String {
        key_name(&format!("{channel}:{user}"))
    }

    pub fn conversation(&self, channel: &str, user: &str) -> Vec<Value> {
        let Some(v) = self.read("convos", &Self::conversation_key(channel, user)) else { return vec![] };
        // A conversation quiet for 12 hours starts over.
        if util::now_ms().saturating_sub(v["at"].as_u64().unwrap_or(0)) > 12 * 3600 * 1000 || v["user"] != user {
            return vec![];
        }
        v["messages"].as_array().cloned().unwrap_or_default()
    }

    pub fn save_conversation(&self, channel: &str, user: &str, messages: &[Value]) {
        let key = Self::conversation_key(channel, user);
        if messages.is_empty() {
            self.remove("convos", &key);
            return;
        }
        let _ = self.write("convos", &key, &json!({"user": user, "at": util::now_ms(), "messages": agent::trim_conversation(messages.to_vec())}));
    }

    pub fn forget_conversations(&self, user: &str) -> usize {
        let mut n = 0;
        for (name, v) in self.all("convos") {
            if v["user"] == user {
                self.remove("convos", &name);
                n += 1;
            }
        }
        n
    }

    // ----- job controls (any copy may write them; the job's copy reads them) -----

    pub fn control(&self, job: &str, what: &str) {
        if job.len() <= 40 && job.bytes().all(|b| b.is_ascii_alphanumeric()) {
            let _ = self.write("jobs", &format!("{job}.{what}"), &json!({"at": util::now_ms()}));
        }
    }

    pub fn controlled(&self, job: &str, what: &str) -> bool {
        self.dir.join("jobs").join(format!("{job}.{what}.json")).exists()
    }

    pub fn clear_controls(&self, job: &str) {
        let Ok(entries) = std::fs::read_dir(self.dir.join("jobs")) else { return };
        for e in entries.flatten() {
            if e.file_name().to_str().is_some_and(|n| n.starts_with(&format!("{job}."))) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    // ----- usage limits -----

    /// Counts a use of `kind` by `who` unless they already had `max` in
    /// `window`. `Err(seconds until one frees up)`.
    pub fn take(&self, kind: &str, who: &str, max: usize, window: Duration) -> Result<(), u64> {
        let mut map = self.limits.lock().unwrap();
        if map.len() > 20_000 {
            map.retain(|_, list| list.iter().any(|t| t.elapsed() < Duration::from_secs(3600)));
        }
        let list = map.entry(format!("{kind}:{who}")).or_default();
        list.retain(|t| t.elapsed() < window);
        if list.len() >= max {
            let oldest = list.iter().min().copied().unwrap_or_else(Instant::now);
            return Err(window.saturating_sub(oldest.elapsed()).as_secs().max(1));
        }
        list.push(Instant::now());
        Ok(())
    }
}

/// A friendly line for a limit: "You can again <t:...:R>."
pub fn limit_text(what: &str, wait_s: u64) -> String {
    format!("{what} You can go again <t:{}:R>.", util::now_ms() / 1000 + wait_s)
}

/// Is this person allowed to run the server's /setup? Discord tells us their
/// permissions in that server with every call.
pub fn server_admin(i: &Value) -> bool {
    let bits: u64 = i["member"]["permissions"].as_str().and_then(|p| p.parse().ok()).unwrap_or(0);
    bits & (ADMINISTRATOR | MANAGE_GUILD) != 0
}

// ---------- reaching a person's Rove ----------

/// What the tools and commands need from a Rove session: one call of the
/// same API the web app uses.
pub trait RoveApi: Send + Sync {
    fn call<'a>(&'a self, cmd: &'a str, args: Value) -> futures::future::BoxFuture<'a, Res<Value>>;
}

/// A person's own session: in this copy of rove-web, or (during a rolling
/// deploy) in an older one still running it.
pub struct SessionRove {
    pub app: Arc<App>,
    pub sid: String,
    /// Reads that must not count as a visit (the alerts watcher).
    pub quiet: bool,
}

pub const EXPIRED: &str = "session-expired";

impl RoveApi for SessionRove {
    fn call<'a>(&'a self, cmd: &'a str, args: Value) -> futures::future::BoxFuture<'a, Res<Value>> {
        Box::pin(async move {
            let local = self.app.sessions.lock().unwrap().get(&self.sid).cloned();
            if let Some(s) = local {
                if !self.quiet {
                    s.touch();
                }
                let result = dispatch(&self.app, &s, cmd, args).await;
                if s.owner.is_none() && result.is_ok() && matches!(cmd, "accounts_update" | "accounts_remove") {
                    save_labels(&s);
                }
                return result;
            }
            for peer in &self.app.cfg.peers {
                let mut request = reqwest::Client::new()
                    .post(format!("{peer}/api/rpc/{cmd}"))
                    .header("x-rove-session", &self.sid)
                    .header("x-rove-forwarded", "1")
                    .json(&args)
                    .timeout(Duration::from_secs(60));
                if self.quiet {
                    request = request.header("x-rove-quiet", "1");
                }
                let Ok(reply) = request.send().await else { continue };
                if reply.status() == StatusCode::UNAUTHORIZED {
                    continue;
                }
                let v: Value = reply.json().await.map_err(|_| "Rove's server sent an unreadable reply".to_owned())?;
                return if v["ok"] == true { Ok(v["data"].clone()) } else { Err(v["error"].as_str().unwrap_or("It failed").to_owned()) };
            }
            Err(EXPIRED.into())
        })
    }
}

/// The RPC the web app calls (signed in with Discord) to let that Discord
/// account control this session from Discord. `{token, on}`; `on: false`
/// removes the link if it points here.
pub fn link_rpc(app: &Arc<App>, s: &Arc<Session>, args: &Value) -> Res<Value> {
    let token = args["token"].as_str().unwrap_or("");
    let user = app.reports.discord_user(token).ok_or("Sign in with Discord first")?;
    if !matches!(user["via"].as_str(), Some("web" | "app")) {
        return Err("That sign-in can't link a session".into());
    }
    let id = user["id"].as_str().unwrap_or("").to_owned();
    if args["on"] == false {
        if app.bot.linked(&id).is_some_and(|l| l.session == s.id) {
            app.bot.unlink(&id);
        }
        return Ok(json!({"linked": false}));
    }
    app.bot.link(&id, user["name"].as_str().unwrap_or(""), &s.id)?;
    let settings = app.reports.settings();
    Ok(json!({"linked": true, "bot": settings.bot_enabled().then(|| reports::bot::invite_url(&settings.bot_app_id))}))
}

/// How a person's Rove can be reached right now.
pub enum Reach {
    Ready(SessionRove),
    /// Never linked: they sign in with Discord on the web app.
    Unlinked,
    /// Linked, but that session has ended (closed tab for a while).
    Ended,
}

pub async fn reach(app: &Arc<App>, discord_id: &str) -> Reach {
    let Some(link) = app.bot.linked(discord_id) else { return Reach::Unlinked };
    let rove = SessionRove { app: app.clone(), sid: link.session, quiet: false };
    match rove.call("app_info", json!({})).await {
        Err(e) if e == EXPIRED => {
            app.bot.unlink(discord_id);
            Reach::Ended
        }
        _ => Reach::Ready(rove),
    }
}

// ---------- never let secrets or internals reach Discord ----------

/// Takes out of text going to Discord: Roblox cookies, private server links,
/// file paths, local addresses and host names of Rove's machines, and the
/// bot's own token.
pub fn scrub(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_owned();
    for secret in secrets.iter().filter(|s| s.len() >= 16) {
        out = out.replace(secret, "[hidden]");
    }
    let mut result = String::with_capacity(out.len());
    let mut word = String::new();
    let flush = |word: &mut String, result: &mut String| {
        if !word.is_empty() {
            result.push_str(&scrub_word(word));
            word.clear();
        }
    };
    for ch in out.chars() {
        if ch.is_whitespace() || matches!(ch, '"' | '\'' | '`' | '(' | ')' | '<' | '>' | ',') {
            flush(&mut word, &mut result);
            result.push(ch);
        } else {
            word.push(ch);
        }
    }
    flush(&mut word, &mut result);
    result
}

fn scrub_word(word: &str) -> String {
    let lower = word.to_ascii_lowercase();
    if word.contains("_|WARNING") || lower.contains(".roblosecurity") {
        return "[hidden]".into();
    }
    if lower.contains("privateserverlinkcode=") || lower.contains("share?code=") || lower.contains("linkcode=") || lower.contains("accesscode=") {
        return "[private server link]".into();
    }
    const ROOTS: [&str; 10] = ["/home/", "/run/", "/tmp/", "/root/", "/etc/", "/var/", "/opt/", "/usr/", "/proc/", "/srv/"];
    if let Some(at) = ROOTS.iter().filter_map(|r| word.find(r)).min() {
        return format!("{}[path]", &word[..at]);
    }
    const HOSTS: [&str; 6] = ["127.0.0.1", "localhost:", "sslip.io", "149.28.", "140.82.", "0.0.0.0"];
    if HOSTS.iter().any(|h| lower.contains(h)) {
        return "[server]".into();
    }
    word.to_owned()
}

#[cfg(test)]
#[path = "bot_tests.rs"]
mod tests;
