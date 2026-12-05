//! What the bot's messages look like (amber Rove embeds, buttons, cards) and
//! where a long answer goes: an interaction's reply while its token lasts,
//! then a message of the bot's own (in the channel, or by DM for a private
//! answer), so a job that outlives the 15-minute token still reports.
use super::*;
use futures::future::BoxFuture;

pub const EPHEMERAL: u64 = 64;

pub fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_owned();
    }
    format!("{}…", text.chars().take(max.saturating_sub(1)).collect::<String>().trim_end())
}

/// Text someone else wrote, shown so it can't pose as formatting or a ping.
pub fn plain(text: &str, max: usize) -> String {
    clip(text, max).replace('`', "'").replace('@', "@\u{200b}").replace(['*', '_', '~', '|', '[', ']'], "")
}

pub fn button(label: &str, id: impl Into<String>, style: u8) -> Value {
    json!({"type": 2, "style": style, "label": label, "custom_id": id.into()})
}

pub fn link(label: &str, url: impl Into<String>) -> Value {
    json!({"type": 2, "style": 5, "label": label, "url": url.into()})
}

pub fn row(items: Vec<Value>) -> Value {
    json!({"type": 1, "components": items})
}

pub fn embed(title: &str, description: &str, color: u32) -> Value {
    json!({"title": clip(title, 250), "description": clip(description, 4000), "color": color})
}

/// A whole message: embeds, components, never a ping.
pub fn message(embeds: Vec<Value>, components: Vec<Value>) -> Value {
    json!({"content": "", "embeds": embeds, "components": components, "allowed_mentions": {"parse": []}})
}

/// An answer to an interaction: private unless `public`; `update` redraws
/// the message a button sits on.
pub fn respond(update: bool, public: bool, mut data: Value) -> Value {
    data["allowed_mentions"] = json!({"parse": []});
    if !update && !public {
        data["flags"] = json!(EPHEMERAL);
    }
    json!({"type": if update { 7 } else { 4 }, "data": data})
}

pub fn note(text: impl Into<String>) -> Value {
    respond(false, false, json!({"content": text.into()}))
}

/// "Working on it": the answer comes later by editing this.
pub fn defer(public: bool) -> Value {
    json!({"type": 5, "data": {"flags": if public { 0 } else { EPHEMERAL }}})
}

pub fn defer_update() -> Value {
    json!({"type": 6})
}

pub fn error_embed(title: &str, text: &str) -> Value {
    embed(title, text, RED)
}

/// For someone whose Discord isn't linked to a Rove session yet.
pub fn link_card(ended: bool) -> Value {
    let (title, text) = if ended {
        (
            "Your Rove session ended",
            "Rove on the web closes a session (and its clients) after a while with no tab open. Open Rove, signed in with Discord, and the bot reconnects to it by itself.",
        )
    } else {
        (
            "Link your Rove first",
            "The bot controls your own clients on Rove on the web. Open Rove and sign in with Discord: that links this Discord account to your Rove, and only yours.\n\nYour Roblox sign-ins stay in your browser and on Rove's server; they never pass through Discord.",
        )
    };
    message(vec![embed(title, text, AMBER)], vec![row(vec![link(if ended { "Open Rove" } else { "Link your account" }, link_url()), button("Help", "hp:page:1", 2)])])
}

pub fn uptime(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        _ => format!("{}h {}m", s / 3600, (s % 3600) / 60),
    }
}

/// A client's stage in a few words.
pub fn stage(i: &Value) -> String {
    if !i["ended_at"].is_null() && !i["rejoin_at"].is_null() {
        return "rejoining".into();
    }
    if !i["ended_at"].is_null() {
        let why = i["end_reason"].as_str().unwrap_or(if i["failed"] == true { "unknown reason" } else { "left" });
        return format!("{}: {}", if i["failed"] == true { "failed" } else { "ended" }, why);
    }
    if i["luau_ready"] == true {
        return if i["sandbox"] == true { "sandbox ready".into() } else { "in game".into() };
    }
    i["status"].as_str().filter(|s| !s.is_empty()).or(i["phase"].as_str()).unwrap_or("starting").to_owned()
}

pub fn status_mark(i: &Value) -> &'static str {
    if !i["ended_at"].is_null() {
        if !i["rejoin_at"].is_null() {
            "◐"
        } else if i["failed"] == true {
            "✕"
        } else {
            "○"
        }
    } else if i["luau_ready"] == true {
        "●"
    } else {
        "◌"
    }
}

pub fn client_name(i: &Value) -> String {
    plain(i["user_name"].as_str().or(i["label"].as_str()).unwrap_or("client"), 40)
}

pub fn game_name(i: &Value) -> String {
    if i["sandbox"] == true {
        return "Sandbox".into();
    }
    plain(i["game_name"].as_str().map(str::to_owned).unwrap_or_else(|| i["place_id"].as_u64().map(|p| format!("place {p}")).unwrap_or_else(|| "a game".into())).as_str(), 60)
}

/// The live client card: every client with its status, game and uptime;
/// a menu to pick one, and buttons for the picked one.
pub fn clients_card(list: &[Value], picked: Option<u32>, live_until: Option<u64>) -> Value {
    let now = util::now_ms();
    let running = list.iter().filter(|i| i["ended_at"].is_null()).count();
    let mut lines = Vec::new();
    for i in list.iter().take(20) {
        let id = i["id"].as_u64().unwrap_or(0);
        let up = uptime(i["ended_at"].as_u64().unwrap_or(now).saturating_sub(i["started_at"].as_u64().unwrap_or(now)));
        let mut extra = Vec::new();
        if i["ended_at"].is_null() {
            extra.push(format!("{} MB", i["rss"].as_u64().unwrap_or(0) / 1_048_576));
            if let Some(ping) = i["rtt_ms"].as_f64() {
                extra.push(format!("{} ms", ping.round()));
            }
        }
        lines.push(format!(
            "{} `#{id}` **{}** · {} · {}\n-# {} · up {up}{}",
            status_mark(i),
            client_name(i),
            game_name(i),
            plain(&stage(i), 80),
            if picked == Some(id as u32) { "selected" } else { "client" },
            if extra.is_empty() { String::new() } else { format!(" · {}", extra.join(" · ")) }
        ));
    }
    if list.len() > 20 {
        lines.push(format!("…and {} more", list.len() - 20));
    }
    let description = if lines.is_empty() { "No clients right now. Use **/join** to start one, or ask Rove AI.".to_owned() } else { lines.join("\n") };
    let mut e = embed(&format!("Your clients · {running} running"), &description, if running > 0 { GREEN } else { GREY });
    e["footer"] = json!({"text": match live_until {
        Some(until) if until > now => "● live · updates by itself for a few minutes".to_owned(),
        _ => "Press Refresh for the latest".to_owned(),
    }});
    e["timestamp"] = json!(iso_now());
    let mut components = Vec::new();
    let options: Vec<Value> = list
        .iter()
        .take(25)
        .map(|i| {
            let id = i["id"].as_u64().unwrap_or(0);
            json!({"label": clip(&format!("#{id} {}", client_name(i)), 90), "value": id.to_string(), "description": clip(&format!("{} · {}", game_name(i), stage(i)), 90), "default": picked == Some(id as u32)})
        })
        .collect();
    if !options.is_empty() {
        components.push(row(vec![json!({"type": 3, "custom_id": "cl:pick", "placeholder": "Pick a client for the buttons", "options": options})]));
    }
    let mut buttons = vec![button("Refresh", format!("cl:ref:{}", picked.unwrap_or(0)), 2)];
    if let Some(id) = picked {
        let i = list.iter().find(|i| i["id"].as_u64() == Some(id as u64));
        let ended = i.is_some_and(|i| !i["ended_at"].is_null());
        let sandbox = i.is_some_and(|i| i["sandbox"] == true);
        if !sandbox {
            buttons.push(button("Rejoin", format!("cl:rejoin:{id}"), 1));
        }
        if !ended {
            buttons.push(button("Leave", format!("cl:stop:{id}"), 4));
            buttons.push(button("Screen", format!("cl:screen:{id}"), 2));
        }
        buttons.push(button("Console", format!("cl:logs:{id}"), 2));
    } else if running > 0 {
        buttons.push(button("Leave all", "cl:stopall:0", 4));
    }
    components.push(row(buttons));
    message(vec![e], components)
}

pub fn iso_now() -> String {
    let s = util::now_ms() / 1000;
    let (days, rem) = (s / 86_400, s % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, (rem % 3600) / 60, rem % 60)
}

// ---------- where a long answer goes ----------

/// Somewhere a message can be shown and then changed.
pub trait Out: Send + Sync {
    fn show<'a>(&'a self, message: Value) -> BoxFuture<'a, Res<()>>;
    /// A link to the message, once there is one in a channel.
    fn url(&self) -> Option<String> {
        None
    }
}

#[derive(Clone, Debug)]
pub enum Target {
    /// The reply to a deferred interaction, while its token lasts.
    Interaction { app_id: String, token: String, created: Instant, channel: Option<String> },
    /// A follow-up message on the interaction (the reply itself was gone),
    /// edited through the same token while it lasts.
    Followup { app_id: String, token: String, created: Instant, channel: Option<String>, id: String },
    /// A message of the bot's own, posted when first shown and then edited.
    Message { channel: String, id: Option<String>, reply_to: Option<String> },
}

pub struct DiscordOut {
    pub bot_token: String,
    pub user: String,
    pub guild: Option<String>,
    /// A private answer never falls back to a public channel.
    pub private: bool,
    pub target: tokio::sync::Mutex<Target>,
    /// How long an interaction's token is trusted (Discord: 15 minutes).
    pub token_life: Duration,
    /// Secrets that must never be shown (the bot token).
    pub secrets: Vec<String>,
}

impl DiscordOut {
    pub fn new(bot_token: &str, user: &str, guild: Option<String>, private: bool, target: Target) -> Self {
        Self {
            bot_token: bot_token.to_owned(),
            user: user.to_owned(),
            guild,
            private,
            target: tokio::sync::Mutex::new(target),
            token_life: Duration::from_secs(14 * 60),
            secrets: vec![bot_token.to_owned()],
        }
    }

    async fn post_somewhere(&self, channel: Option<String>, reply_to: Option<String>, message: &Value) -> Res<Target> {
        if let (false, Some(channel)) = (self.private, channel.clone()) {
            let mut m = message.clone();
            if let Some(r) = &reply_to {
                m["message_reference"] = json!({"message_id": r, "fail_if_not_exists": false});
            }
            if let Ok(id) = rest::post(&self.bot_token, &channel, &m).await {
                return Ok(Target::Message { channel, id: Some(id), reply_to });
            }
        }
        // A private answer, or the bot can't write there (installed only to
        // the person's account): a direct message.
        let (dm, id) = rest::dm(&self.bot_token, &self.user, message).await.map_err(|(status, _)| format!("Discord refused the message ({status})"))?;
        Ok(Target::Message { channel: dm, id: Some(id), reply_to: None })
    }
}

/// Every message shown is cleaned first: no secrets or internals, no pings.
pub fn clean(mut message: Value, secrets: &[&str]) -> Value {
    fn walk(v: &mut Value, secrets: &[&str]) {
        match v {
            Value::String(s) => *s = scrub(s, secrets),
            Value::Array(items) => items.iter_mut().for_each(|x| walk(x, secrets)),
            Value::Object(map) => {
                for (k, x) in map.iter_mut() {
                    // Ids and addresses the bot made itself are left alone.
                    if !matches!(k.as_str(), "custom_id" | "url" | "message_reference" | "timestamp") {
                        walk(x, secrets);
                    }
                }
            }
            _ => {}
        }
    }
    walk(&mut message, secrets);
    if message.get("allowed_mentions").is_none() {
        message["allowed_mentions"] = json!({"parse": []});
    }
    message
}

impl Out for DiscordOut {
    fn show<'a>(&'a self, message: Value) -> BoxFuture<'a, Res<()>> {
        Box::pin(async move {
            let secrets: Vec<&str> = self.secrets.iter().map(String::as_str).collect();
            let message = clean(message, &secrets);
            let mut target = self.target.lock().await;
            let next = match &*target {
                Target::Interaction { app_id, token, created, channel } => {
                    if created.elapsed() < self.token_life {
                        match rest::edit_original(app_id, token, &message).await {
                            Ok(_) => return Ok(()),
                            // The reply was deleted: a follow-up while the token lasts.
                            Err((404, _)) => {
                                let mut m = message.clone();
                                if self.private {
                                    m["flags"] = json!(EPHEMERAL);
                                }
                                if let Ok(sent) = rest::followup(app_id, token, &m).await {
                                    if let Some(id) = sent["id"].as_str() {
                                        *target = Target::Followup { app_id: app_id.clone(), token: token.clone(), created: *created, channel: channel.clone(), id: id.to_owned() };
                                        return Ok(());
                                    }
                                }
                            }
                            // Expired: the bot's own message from here on.
                            Err((401 | 403, _)) => {}
                            Err((status, _)) => return Err(format!("Discord refused the update ({status})")),
                        }
                    }
                    self.post_somewhere(channel.clone(), None, &message).await?
                }
                Target::Followup { app_id, token, created, channel, id } => {
                    if created.elapsed() < self.token_life {
                        let path = format!("/webhooks/{app_id}/{token}/messages/{id}");
                        if rest::call(None, reqwest::Method::PATCH, &path, Some(&message)).await.is_ok() {
                            return Ok(());
                        }
                    }
                    self.post_somewhere(channel.clone(), None, &message).await?
                }
                Target::Message { channel, id: Some(id), reply_to } => match rest::edit(&self.bot_token, channel, id, &message).await {
                    Ok(()) => return Ok(()),
                    Err((404, _)) => self.post_somewhere(Some(channel.clone()), reply_to.clone(), &message).await?,
                    Err((status, _)) => return Err(format!("Discord refused the update ({status})")),
                },
                Target::Message { channel, id: None, reply_to } => self.post_somewhere(Some(channel.clone()), reply_to.clone(), &message).await?,
            };
            *target = next;
            Ok(())
        })
    }

    fn url(&self) -> Option<String> {
        let target = self.target.try_lock().ok()?;
        match &*target {
            Target::Message { channel, id: Some(id), .. } => Some(format!("https://discord.com/channels/{}/{channel}/{id}", self.guild.as_deref().unwrap_or("@me"))),
            _ => None,
        }
    }
}
