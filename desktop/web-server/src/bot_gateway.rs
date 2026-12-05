//! The bot's gateway connection: how mentions, DMs and "the bot was added
//! to a server" reach Rove. Slash commands, buttons and forms come over
//! HTTP (the interactions address); Discord only delivers messages over
//! this websocket, so the leader keeps one open.
//!
//! Intents: GUILDS (to welcome a new server), GUILD_MESSAGES and
//! DIRECT_MESSAGES. No privileged intent: without Message Content, Discord
//! still gives the text of messages that mention the bot and of DMs, which
//! is all the bot reads.
//!
//! Robustness: heartbeats with a missed-ack check (a dead connection is
//! dropped and resumed), RESUME with the last sequence after a drop, a fresh
//! IDENTIFY when Discord says the session can't be resumed, backoff between
//! tries, and stopping for good on a refused token until it changes. Only the
//! leader connects; a copy that stops being the leader closes its
//! connection. Each message is claimed with a file before it's answered, so
//! two copies connected for a moment during a deploy never both answer.
use super::*;
use futures::{SinkExt, StreamExt};
use reports::discord::DiscordUser;
use tokio_tungstenite::tungstenite::Message as Ws;

pub const INTENTS: u64 = (1 << 0) | (1 << 9) | (1 << 12);

/// What to do with a message the gateway delivered.
#[derive(Debug, PartialEq)]
pub enum Trigger {
    Ignore,
    /// A short answer, in reply to the message.
    Say(String),
    Reset,
    Help,
    Ask(String),
}

/// Decides what a MESSAGE_CREATE asks for. Only DMs and messages that
/// mention the bot count; other bots, webhooks and @everyone never do.
pub fn trigger(d: &Value, bot_id: &str, f: &Features, guild: &Value) -> Trigger {
    if d["author"]["bot"] == true || d["webhook_id"].is_string() || d["author"]["id"].as_str().is_none_or(|a| !snowflake(a)) || d["author"]["id"] == bot_id {
        return Trigger::Ignore;
    }
    let dm = d["guild_id"].is_null();
    let mentioned = d["mentions"].as_array().into_iter().flatten().any(|m| m["id"] == bot_id);
    if !dm && !mentioned {
        return Trigger::Ignore;
    }
    if !f.ai {
        return Trigger::Say("Rove AI is switched off right now.".into());
    }
    if dm && !f.dms {
        return Trigger::Say("Rove AI doesn't answer DMs right now. Try /ask in a server.".into());
    }
    if !dm && !f.mentions {
        return Trigger::Ignore;
    }
    if !dm {
        if let Some(only) = guild["ai_channel"].as_str() {
            if d["channel_id"] != only {
                return Trigger::Say(format!("In this server I answer mentions in <#{only}>, or use /ask anywhere."));
            }
        }
    }
    let text = d["content"].as_str().unwrap_or("").replace(&format!("<@{bot_id}>"), "").replace(&format!("<@!{bot_id}>"), "");
    let text = text.trim();
    match text.to_lowercase().as_str() {
        "" | "help" | "?" => Trigger::Help,
        "new chat" | "reset" | "start over" | "new" => Trigger::Reset,
        _ => Trigger::Ask(ui::clip(text, 4000)),
    }
}

fn set_state(app: &App, state: &str, extra: Value) {
    let mut g = app.bot.gateway.lock().unwrap();
    let mut v = json!({"state": state, "at": util::now_ms()});
    util::merge(&mut v, &extra);
    // Who the bot is and how many servers it's in stay known across reconnects.
    for key in ["guilds", "bot_id"] {
        if v[key].is_null() && !g[key].is_null() {
            v[key] = g[key].clone();
        }
    }
    *g = v;
}

/// Claims a message for this copy; false if another copy already did.
fn claim(app: &App, id: &str) -> bool {
    if !snowflake(id) {
        return false;
    }
    let dir = app.bot.dir.join("claims");
    let _ = util::private_dir(&dir);
    std::fs::OpenOptions::new().create_new(true).write(true).open(dir.join(id)).is_ok()
}

struct Resume {
    session: String,
    url: String,
    seq: Option<u64>,
}

/// Runs for the life of the server.
pub async fn run(app: Arc<App>) {
    let mut resume: Option<Resume> = None;
    let mut backoff = Duration::from_secs(1);
    let mut refused_token = String::new();
    loop {
        let s = app.reports.settings();
        if !s.bot_enabled() {
            set_state(&app, "off", json!({}));
            resume = None;
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        }
        if s.bot_token == refused_token {
            tokio::time::sleep(Duration::from_secs(30)).await;
            continue;
        }
        if !app.reports.bot_leader() {
            set_state(&app, "standby", json!({}));
            resume = None;
            tokio::time::sleep(Duration::from_secs(15)).await;
            continue;
        }
        match connect(&app, &s.bot_token, &mut resume).await {
            End::TokenRefused => {
                set_state(&app, "token refused", json!({}));
                refused_token = s.bot_token.clone();
                resume = None;
            }
            End::Fatal(why) => {
                set_state(&app, &format!("stopped: {why}"), json!({}));
                resume = None;
                tokio::time::sleep(Duration::from_secs(300)).await;
            }
            End::NotLeader => {
                resume = None;
                set_state(&app, "standby", json!({}));
            }
            End::Retry(fresh) => {
                if fresh {
                    resume = None;
                }
                set_state(&app, "reconnecting", json!({}));
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
                continue;
            }
        }
        backoff = Duration::from_secs(1);
    }
}

enum End {
    TokenRefused,
    Fatal(String),
    NotLeader,
    /// Connect again; `true`: start a fresh session.
    Retry(bool),
}

async fn connect(app: &Arc<App>, token: &str, resume: &mut Option<Resume>) -> End {
    let base = match resume.as_ref() {
        Some(r) => r.url.clone(),
        None => match rest::call(Some(token), reqwest::Method::GET, "/gateway/bot", None).await {
            Ok(v) => match v["url"].as_str() {
                Some(u) => u.to_owned(),
                None => return End::Retry(true),
            },
            Err((401, _)) => return End::TokenRefused,
            Err(_) => return End::Retry(true),
        },
    };
    let url = format!("{}/?v=10&encoding=json", base.trim_end_matches('/'));
    set_state(app, "connecting", json!({}));
    let Ok(Ok((socket, _))) = tokio::time::timeout(Duration::from_secs(20), tokio_tungstenite::connect_async(url.as_str())).await else {
        return End::Retry(false);
    };
    let (mut tx, mut rx) = socket.split();
    // HELLO first: how often to beat.
    let interval = match tokio::time::timeout(Duration::from_secs(20), rx.next()).await {
        Ok(Some(Ok(Ws::Text(t)))) => serde_json::from_str::<Value>(&t).ok().and_then(|v| v["d"]["heartbeat_interval"].as_u64()).unwrap_or(41_250),
        _ => return End::Retry(false),
    };
    let hello = match resume.as_ref() {
        Some(r) => json!({"op": 6, "d": {"token": token, "session_id": r.session, "seq": r.seq}}),
        None => json!({"op": 2, "d": {"token": token, "intents": INTENTS, "properties": {"os": "linux", "browser": "rove", "device": "rove"}}}),
    };
    if tx.send(Ws::Text(hello.to_string())).await.is_err() {
        return End::Retry(false);
    }
    let beat_every = Duration::from_millis(interval.max(1000));
    // The first beat comes after a random part of the interval (Discord asks for jitter).
    let jitter = Duration::from_millis((util::now_ms() % interval.max(1)) as u64);
    let mut next_beat = tokio::time::Instant::now() + jitter;
    let mut acked = true;
    let mut leader_check = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut bot_id = app.bot.gateway.lock().unwrap()["bot_id"].as_str().unwrap_or("").to_owned();
    let mut ready_guilds: HashSet<String> = HashSet::new();
    let settings_token = token.to_owned();
    loop {
        let wait = next_beat.min(leader_check);
        tokio::select! {
            _ = tokio::time::sleep_until(wait) => {
                let now = tokio::time::Instant::now();
                if now >= leader_check {
                    leader_check = now + Duration::from_secs(20);
                    let s = app.reports.settings();
                    if !app.reports.bot_leader() || s.bot_token != settings_token || !s.bot_enabled() {
                        let _ = tx.send(Ws::Close(None)).await;
                        return End::NotLeader;
                    }
                }
                if now >= next_beat {
                    if !acked {
                        // No answer to the last beat: the connection is dead.
                        let _ = tx.send(Ws::Close(None)).await;
                        return End::Retry(false);
                    }
                    let seq = resume.as_ref().and_then(|r| r.seq);
                    if tx.send(Ws::Text(json!({"op": 1, "d": seq}).to_string())).await.is_err() {
                        return End::Retry(false);
                    }
                    acked = false;
                    next_beat = now + beat_every;
                }
            }
            frame = rx.next() => {
                let text = match frame {
                    Some(Ok(Ws::Text(t))) => t,
                    Some(Ok(Ws::Close(close))) => {
                        let code: u16 = close.map(|c| c.code.into()).unwrap_or(1000);
                        return match code {
                            4004 => End::TokenRefused,
                            4010..=4014 => End::Fatal(format!("Discord closed with {code}")),
                            4007 | 4009 => End::Retry(true),
                            _ => End::Retry(false),
                        };
                    }
                    Some(Ok(_)) => continue,
                    _ => return End::Retry(false),
                };
                let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
                if let Some(seq) = v["s"].as_u64() {
                    if let Some(r) = resume.as_mut() {
                        r.seq = Some(seq);
                    }
                }
                match v["op"].as_u64() {
                    Some(11) => acked = true,
                    Some(1) => {
                        let seq = resume.as_ref().and_then(|r| r.seq);
                        let _ = tx.send(Ws::Text(json!({"op": 1, "d": seq}).to_string())).await;
                    }
                    Some(7) => return End::Retry(false),
                    Some(9) => {
                        // Not resumable: start over after a short wait, as Discord asks.
                        tokio::time::sleep(Duration::from_millis(1000 + util::now_ms() % 4000)).await;
                        return End::Retry(v["d"] != true);
                    }
                    Some(0) => {
                        let d = &v["d"];
                        match v["t"].as_str().unwrap_or("") {
                            "READY" => {
                                bot_id = d["user"]["id"].as_str().unwrap_or("").to_owned();
                                *resume = Some(Resume {
                                    session: d["session_id"].as_str().unwrap_or("").to_owned(),
                                    url: d["resume_gateway_url"].as_str().map(str::to_owned).unwrap_or_else(|| "wss://gateway.discord.gg".into()),
                                    seq: v["s"].as_u64(),
                                });
                                ready_guilds = d["guilds"].as_array().into_iter().flatten().filter_map(|g| g["id"].as_str().map(str::to_owned)).collect();
                                set_state(app, "ready", json!({"bot_id": bot_id, "guilds": ready_guilds.len()}));
                            }
                            "RESUMED" => set_state(app, "ready", json!({"bot_id": bot_id})),
                            "GUILD_CREATE" => {
                                let id = d["id"].as_str().unwrap_or("").to_owned();
                                if !ready_guilds.contains(&id) && snowflake(&id) {
                                    ready_guilds.insert(id.clone());
                                    set_state(app, "ready", json!({"bot_id": bot_id, "guilds": ready_guilds.len()}));
                                    welcome(app, d).await;
                                }
                            }
                            "GUILD_DELETE" => {
                                if d["unavailable"] != true {
                                    if let Some(id) = d["id"].as_str() {
                                        ready_guilds.remove(id);
                                    }
                                }
                            }
                            "MESSAGE_CREATE" => on_message(app, d, &bot_id).await,
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

/// A new server: a welcome in its system channel, once.
async fn welcome(app: &Arc<App>, d: &Value) {
    let id = d["id"].as_str().unwrap_or("");
    if app.bot.guild(id)["welcomed"] == true {
        return;
    }
    let _ = app.bot.set_guild(id, &json!({"welcomed": true, "joined": util::now_ms()}));
    let Some(channel) = d["system_channel_id"].as_str().filter(|c| snowflake(c)) else { return };
    let token = app.reports.settings().bot_token;
    let mut e = ui::embed(
        "Thanks for adding Rove",
        &format!(
            "Rove joins Roblox games without the Roblox app and runs your scripts there. In this server you can:\n\n\
• **/ask** or mention me: Rove AI runs your Rove for you (your own clients only)\n\
• **/clients**, **/join**, **/run**, **/chat**: control your clients\n\
• **/report**: tell Rove what broke\n\n\
Everyone links their own Rove by signing in with Discord at [play.rove.wtf]({}). Admins: **/setup** picks a reports channel and an alerts channel.",
            link_url()
        ),
        AMBER,
    );
    e["footer"] = json!({"text": "/help has the rest"});
    let msg = ui::message(vec![e], vec![ui::row(vec![ui::button("Help", "hp:page:0", 2), ui::button("Set up (admins)", "ob:setup", 1), ui::link("Open Rove", site())])]);
    let _ = rest::post(&token, channel, &msg).await;
}

async fn on_message(app: &Arc<App>, d: &Value, bot_id: &str) {
    if bot_id.is_empty() {
        return;
    }
    let guild_id = d["guild_id"].as_str().map(str::to_owned);
    let guild = guild_id.as_deref().map(|g| app.bot.guild(g)).unwrap_or(Value::Null);
    let t = trigger(d, bot_id, &app.bot.features(), &guild);
    if t == Trigger::Ignore {
        return;
    }
    let message_id = d["id"].as_str().unwrap_or("");
    if !claim(app, message_id) {
        return;
    }
    let author = &d["author"];
    let user = DiscordUser {
        id: author["id"].as_str().unwrap_or("").to_owned(),
        name: author["global_name"].as_str().filter(|n| !n.is_empty()).or(author["username"].as_str()).unwrap_or("someone").chars().take(64).collect(),
        avatar: String::new(),
    };
    let channel = d["channel_id"].as_str().unwrap_or("").to_owned();
    let token = app.reports.settings().bot_token;
    let reply = |msg: Value| {
        let mut m = ui::clean(msg, &[token.as_str()]);
        m["message_reference"] = json!({"message_id": message_id, "fail_if_not_exists": false});
        m
    };
    if app.bot.take("msg", &user.id, 20, Duration::from_secs(60)).is_err() {
        return;
    }
    match t {
        Trigger::Ignore => {}
        Trigger::Say(text) => {
            let _ = rest::post(&token, &channel, &reply(json!({"content": text}))).await;
        }
        Trigger::Help => {
            let _ = rest::post(&token, &channel, &reply(commands::help_page(app, 1))).await;
        }
        Trigger::Reset => {
            app.bot.save_conversation(&channel, &user.id, &[]);
            let _ = rest::post(&token, &channel, &reply(json!({"content": "New chat. Ask away."}))).await;
        }
        Trigger::Ask(question) => {
            let from = commands::AskFrom {
                user,
                channel: channel.clone(),
                guild: guild_id,
                private: false,
                target: ui::Target::Message { channel, id: None, reply_to: Some(message_id.to_owned()) },
            };
            let app = app.clone();
            tokio::spawn(async move { commands::start_job(app, from, question).await });
        }
    }
}
