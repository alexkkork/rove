//! The bot's slash commands, buttons, menus and forms (all but the reports
//! ones, which reports_bot.rs answers), and starting Rove AI jobs from any of
//! them, from a mention or from a DM.
//!
//! Who is calling comes from Discord's signed interaction. Every action on
//! clients goes to that person's own linked session; a Discord message is
//! only ever that person's request about their own Rove.
use super::*;
use agent::{Asker, HttpAsker};
use reports::discord::DiscordUser;
use std::sync::atomic::AtomicBool;
use tools::{ToolHost, Tools};
use ui::{button, clip, embed, link, message, note, plain, respond, row, DiscordOut, Out, Target};

// ---------- the command list ----------

fn opt(kind: u8, name: &str, description: &str) -> Value {
    json!({"type": kind, "name": name, "description": description})
}

pub const HELP_TOPICS: [(&str, &str); 9] = [
    ("start", "Getting started"),
    ("ai", "Rove AI"),
    ("clients", "Clients and games"),
    ("scripts", "Running scripts"),
    ("chat", "In-game chat"),
    ("alerts", "Alerts, settings and schedules"),
    ("reports", "Bug reports"),
    ("servers", "For server admins"),
    ("privacy", "Privacy and safety"),
];

const EVERY: [(&str, u64); 7] = [("15m", 900), ("30m", 1800), ("1h", 3600), ("2h", 7200), ("6h", 21_600), ("12h", 43_200), ("24h", 86_400)];

pub fn list(everywhere: bool) -> Value {
    let kinds: Vec<Value> = [("join", "joining a game"), ("script", "a script"), ("crash", "crash or freeze"), ("account", "accounts"), ("site", "the site or app"), ("idea", "an idea")]
        .iter()
        .map(|(value, name)| json!({"name": name, "value": value}))
        .collect();
    let client = |required: bool| {
        let mut o = opt(3, "client", "Which client (start typing; leave out for the only one in a game)");
        o["autocomplete"] = json!(true);
        o["required"] = json!(required);
        o
    };
    let every: Vec<Value> = EVERY.iter().map(|(name, _)| json!({"name": format!("every {name}"), "value": name})).collect();
    let topics: Vec<Value> = HELP_TOPICS.iter().map(|(value, name)| json!({"name": name, "value": value})).collect();
    let features: Vec<Value> = FEATURE_NAMES.iter().map(|(value, name)| json!({"name": clip(name, 100), "value": value})).collect();
    let mut list = json!([
        {"name": "ask", "description": "Ask Rove AI to do something with your Rove: join games, run and write scripts, look around.", "options": [
            {"type": 3, "name": "prompt", "description": "What you want. Leave it out for a bigger box.", "max_length": 4000},
            {"type": 5, "name": "private", "description": "Only you see the answer (your /settings decide otherwise)"},
        ]},
        {"name": "clients", "description": "Your Rove clients, live: status, game, uptime, and buttons to rejoin or leave."},
        {"name": "join", "description": "Join a game with your accounts.", "options": [
            {"type": 3, "name": "game", "description": "A game name, a place id, or one of your favorites", "required": true, "autocomplete": true, "max_length": 100},
            {"type": 3, "name": "account", "description": "Which account (default: your first signed-in one)", "autocomplete": true},
            {"type": 3, "name": "server", "description": "With several accounts: one server or different ones", "choices": [
                {"name": "any server", "value": "any"}, {"name": "all on the same server", "value": "same"}, {"name": "spread over servers", "value": "spread"}]},
        ]},
        {"name": "run", "description": "Run Luau: in a sandbox, or in one of your own clients.", "options": [
            {"type": 3, "name": "code", "description": "The code. Leave out for a bigger box, or use file or saved.", "max_length": 3000},
            {"type": 11, "name": "file", "description": "A .lua or .txt file with the code"},
            {"type": 3, "name": "saved", "description": "One of your saved scripts", "autocomplete": true},
            client(false),
            {"type": 5, "name": "share", "description": "Show the result to everyone here. Only you see it otherwise."},
        ]},
        {"name": "chat", "description": "Read or send in-game chat from one of your clients.", "options": [
            {"type": 1, "name": "read", "description": "What people said in your client's game", "options": [client(false),
                {"type": 4, "name": "minutes", "description": "Only the last this many minutes", "min_value": 1, "max_value": 1440}]},
            {"type": 1, "name": "send", "description": "Say something in your client's game chat", "options": [
                {"type": 3, "name": "text", "description": "The message (Roblox filters it)", "required": true, "max_length": 200}, client(false)]},
        ]},
        {"name": "status", "description": "Is Rove up, how busy is it, and is your Rove linked?"},
        {"name": "alerts", "description": "Get a DM when a client dies, gets kicked, or a Rove AI job finishes.", "options": [
            {"type": 5, "name": "on", "description": "Turn alerts on or off"}]},
        {"name": "settings", "description": "Your bot settings: alerts, which events, private answers, your notes."},
        {"name": "schedule", "description": "Tasks that run by themselves, like rejoining clients that died.", "options": [
            {"type": 1, "name": "add", "description": "Add a task", "options": [
                {"type": 3, "name": "task", "description": "What to do", "required": true, "choices": [
                    {"name": "rejoin my clients if they died", "value": "rejoin_dead"},
                    {"name": "run a saved script in my clients", "value": "run_script"},
                    {"name": "ask Rove AI", "value": "ask"}]},
                {"type": 3, "name": "every", "description": "How often", "required": true, "choices": every},
                {"type": 3, "name": "script", "description": "For run a saved script: which one", "autocomplete": true},
                {"type": 3, "name": "prompt", "description": "For ask Rove AI: what to ask", "max_length": 1000}]},
            {"type": 1, "name": "list", "description": "Your tasks"},
            {"type": 1, "name": "remove", "description": "Remove a task", "options": [
                {"type": 3, "name": "task", "description": "Which one", "required": true, "autocomplete": true}]},
        ]},
        {"name": "help", "description": "What the bot does and how to use it.", "options": [
            {"type": 3, "name": "topic", "description": "Jump to a topic", "choices": topics}]},
        {"name": "report", "description": "Tell Rove what broke. It becomes a ticket you can follow here.", "options": [
            {"type": 3, "name": "about", "description": "What is it about?", "choices": kinds},
            {"type": 3, "name": "urgency", "description": "How urgent is it? Low unless you say otherwise.", "choices": [
                {"name": "low: no rush", "value": "low"},
                {"name": "medium: it gets in my way", "value": "medium"},
                {"name": "high: I can't use Rove at all", "value": "high"},
            ]},
        ]},
        {"name": "tickets", "description": "Your reports: where each one stands, and Rove's replies."},
        {"name": "rove", "description": "What Rove is and where everything lives."},
        {"name": "admin", "description": "For Rove's admins only.", "options": [
            {"type": 1, "name": "stats", "description": "How the bot is doing"},
            {"type": 1, "name": "feature", "description": "Switch a feature on or off for everyone", "options": [
                {"type": 3, "name": "name", "description": "Which feature", "required": true, "choices": features},
                {"type": 5, "name": "on", "description": "On or off", "required": true}]},
        ]},
    ]);
    if everywhere {
        for command in list.as_array_mut().into_iter().flatten() {
            command["integration_types"] = json!([0, 1]);
            command["contexts"] = json!([0, 1, 2]);
        }
    }
    // Server setup: only in servers the bot is in, shown to people who can manage the server.
    let mut setup = json!({"name": "setup", "description": "Set the bot up for this server: a channel for reports and one for alerts.",
        "default_member_permissions": MANAGE_GUILD.to_string(), "options": [
            {"type": 7, "name": "reports_channel", "description": "Where reports filed in this server show their status", "channel_types": [0, 5]},
            {"type": 7, "name": "alerts_channel", "description": "Where members may get their alerts instead of DMs", "channel_types": [0, 5]},
            {"type": 7, "name": "ai_channel", "description": "Only answer mentions in this channel (leave out: anywhere)", "channel_types": [0, 5, 11, 12]},
            {"type": 5, "name": "reset", "description": "Forget this server's setup"}]});
    if everywhere {
        setup["integration_types"] = json!([0]);
        setup["contexts"] = json!([0]);
    }
    list.as_array_mut().unwrap().push(setup);
    list
}

// ---------- reading an interaction ----------

pub struct Call<'a> {
    pub i: &'a Value,
    pub user: &'a DiscordUser,
}

impl Call<'_> {
    /// The options of the command (or of its subcommand).
    fn options(&self) -> Vec<Value> {
        let top = self.i["data"]["options"].as_array().cloned().unwrap_or_default();
        match top.first() {
            Some(first) if matches!(first["type"].as_u64(), Some(1 | 2)) => first["options"].as_array().cloned().unwrap_or_default(),
            _ => top,
        }
    }

    pub fn sub(&self) -> &str {
        self.i["data"]["options"][0]["name"].as_str().filter(|_| matches!(self.i["data"]["options"][0]["type"].as_u64(), Some(1 | 2))).unwrap_or("")
    }

    pub fn opt(&self, name: &str) -> Value {
        self.options().into_iter().find(|o| o["name"] == name).map(|o| o["value"].clone()).unwrap_or(Value::Null)
    }

    pub fn text(&self, name: &str) -> String {
        self.opt(name).as_str().unwrap_or("").trim().to_owned()
    }

    fn focused(&self) -> (String, String) {
        self.options()
            .into_iter()
            .find(|o| o["focused"] == true)
            .map(|o| (o["name"].as_str().unwrap_or("").to_owned(), o["value"].as_str().map(str::to_owned).unwrap_or_else(|| o["value"].to_string())))
            .unwrap_or_default()
    }

    pub fn channel(&self) -> String {
        self.i["channel_id"].as_str().or(self.i["channel"]["id"].as_str()).unwrap_or("").to_owned()
    }

    pub fn guild(&self) -> Option<String> {
        self.i["guild_id"].as_str().filter(|g| snowflake(g)).map(str::to_owned)
    }

    pub fn custom(&self) -> &str {
        self.i["data"]["custom_id"].as_str().unwrap_or("")
    }

    fn interaction_target(&self) -> Option<Target> {
        let app_id = self.i["application_id"].as_str().filter(|a| snowflake(a))?;
        let token = self.i["token"].as_str().filter(|t| rest::token_ok(t))?;
        Some(Target::Interaction { app_id: app_id.to_owned(), token: token.to_owned(), created: Instant::now(), channel: Some(self.channel()).filter(|c| snowflake(c)) })
    }
}

fn form_fields(value: &Value, out: &mut HashMap<String, String>) {
    match value {
        Value::Array(items) => items.iter().for_each(|x| form_fields(x, out)),
        Value::Object(map) => {
            if let (Some(id), Some(text)) = (map.get("custom_id").and_then(Value::as_str), map.get("value").and_then(Value::as_str)) {
                out.insert(id.to_owned(), text.to_owned());
            }
            map.values().filter(|v| v.is_array() || v.is_object()).for_each(|v| form_fields(v, out));
        }
        _ => {}
    }
}

fn bot_token(app: &App) -> String {
    app.reports.settings().bot_token
}

fn is_admin(app: &App, user: &str) -> bool {
    app.reports.settings().admin_ids.iter().any(|a| a == user)
}

fn feature_off(what: &str) -> Value {
    note(format!("{what} is switched off right now. Rove's admins turn it back on."))
}

/// Answers one interaction (signature already checked by the reports code).
pub async fn handle(app: &Arc<App>, i: Value, user: DiscordUser) -> Value {
    let call = Call { i: &i, user: &user };
    // Typing in an option box sends many calls: they have their own allowance.
    if i["type"] == 4 {
        if app.bot.take("auto", &user.id, 120, Duration::from_secs(60)).is_err() {
            return json!({"type": 8, "data": {"choices": []}});
        }
        return autocomplete(app, &call).await;
    }
    if let Err(wait) = app.bot.take("cmd", &user.id, 40, Duration::from_secs(60)) {
        return note(limit_text("That's a lot of commands in a minute.", wait));
    }
    match i["type"].as_u64() {
        Some(2) => command(app, &call).await,
        Some(3) => component(app, &call).await,
        Some(5) => form(app, &call).await,
        _ => note("Rove doesn't know that one yet."),
    }
}

async fn command(app: &Arc<App>, c: &Call<'_>) -> Value {
    let f = app.bot.features();
    match c.i["data"]["name"].as_str().unwrap_or("") {
        "ask" => {
            if !f.ai {
                return feature_off("Rove AI");
            }
            let prompt = c.text("prompt");
            if prompt.is_empty() {
                return ask_form(c.opt("private").as_bool());
            }
            let private = c.opt("private").as_bool().unwrap_or_else(|| app.bot.user_settings(&c.user.id)["private_answers"] != false);
            start_from_interaction(app, c, prompt, private)
        }
        "clients" => {
            if !f.control {
                return feature_off("Controlling clients from Discord");
            }
            clients_reply(app, c).await
        }
        "join" => {
            if !f.control {
                return feature_off("Controlling clients from Discord");
            }
            join(app, c)
        }
        "run" => {
            if !f.control {
                return feature_off("Running scripts in your clients from Discord");
            }
            run(app, c).await
        }
        "chat" => {
            if !f.control {
                return feature_off("Chat from Discord");
            }
            chat(app, c)
        }
        "status" => status(app, c).await,
        "alerts" => {
            if !f.alerts {
                return feature_off("Alerts");
            }
            if let Some(on) = c.opt("on").as_bool() {
                let mut patch = json!({"alerts": on});
                if let Some(g) = c.guild() {
                    patch["guild"] = json!(g);
                }
                let _ = app.bot.set_user_settings(&c.user.id, &patch);
            }
            respond(false, false, settings_panel(app, c, if c.opt("on").is_null() { "" } else if c.opt("on") == true { "Alerts are on. The bot will DM you." } else { "Alerts are off." }))
        }
        "settings" => respond(false, false, settings_panel(app, c, "")),
        "schedule" => {
            if !f.schedules {
                return feature_off("Scheduled tasks");
            }
            schedule(app, c).await
        }
        "help" | "rove" => {
            let topic = c.text("topic");
            let page = HELP_TOPICS.iter().position(|(t, _)| *t == topic).unwrap_or(0);
            respond(false, false, help_page(app, page))
        }
        "setup" => setup(app, c),
        "admin" => admin(app, c),
        _ => note("Rove doesn't know that command yet."),
    }
}

// ---------- Rove AI ----------

fn ask_form(private: Option<bool>) -> Value {
    json!({"type": 9, "data": {"custom_id": format!("ai:form:{}", match private { Some(true) => 1, Some(false) => 0, None => 2 }), "title": "Ask Rove AI", "components": [
        {"type": 1, "components": [{"type": 4, "custom_id": "prompt", "style": 2, "label": "What should Rove AI do?", "required": true, "min_length": 2, "max_length": 4000,
            "placeholder": "Join Greenville on my main and tell me when it's in. Never paste a cookie or password."}]}]}})
}

/// Where a Rove AI question came from.
pub struct AskFrom {
    pub user: DiscordUser,
    /// The conversation is kept per person per channel.
    pub channel: String,
    pub guild: Option<String>,
    pub private: bool,
    pub target: Target,
}

fn start_from_interaction(app: &Arc<App>, c: &Call<'_>, question: String, private: bool) -> Value {
    let Some(target) = c.interaction_target() else { return note("Discord didn't say where to answer. Try again.") };
    let from = AskFrom { user: DiscordUser { id: c.user.id.clone(), name: c.user.name.clone(), avatar: String::new() }, channel: c.channel(), guild: c.guild(), private, target };
    let app = app.clone();
    tokio::spawn(async move { start_job(app, from, question).await });
    ui::defer(!private)
}

fn job_meta_ok(app: &App, job: &str, user: &str) -> bool {
    app.bot.read("jobs", job).is_some_and(|m| m["user"] == user) || is_admin(app, user)
}

/// Runs a Rove AI question to its end. Shows everything (including why it
/// can't start) where the question came from.
pub async fn start_job(app: Arc<App>, from: AskFrom, question: String) {
    let token = bot_token(&app);
    let out = DiscordOut::new(&token, &from.user.id, from.guild.clone(), from.private, from.target.clone());
    if let Err(card) = can_start(&app, &from.user.id).await {
        let _ = out.show(card).await;
        return;
    }
    let rove = match reach(&app, &from.user.id).await {
        Reach::Ready(rove) => rove,
        Reach::Unlinked => return drop(out.show(ui::link_card(false)).await),
        Reach::Ended => return drop(out.show(ui::link_card(true)).await),
    };
    let job_id = uuid::Uuid::new_v4().simple().to_string()[..16].to_owned();
    let _ = app.bot.write("jobs", &job_id, &json!({"user": from.user.id, "at": util::now_ms(), "channel": from.channel, "question": clip(&question, 200)}));
    let _ = app.bot.write("jobs", &format!("user-{}", from.user.id), &json!({"job": job_id, "at": util::now_ms()}));
    app.bot.running.lock().unwrap().insert(from.user.id.clone(), job_id.clone());

    let stop = Arc::new(AtomicBool::new(false));
    let host: Arc<dyn ToolHost> = Arc::new(Host { app: app.clone(), user: DiscordUser { id: from.user.id.clone(), name: from.user.name.clone(), avatar: String::new() } });
    let tools = Tools::new(rove, host, &format!("discord:{}", from.user.id), stop.clone());
    let asker = asker();
    let outcome = agent::run(agent::Job {
        id: job_id.clone(),
        user_id: from.user.id.clone(),
        channel: from.channel.clone(),
        question: question.clone(),
        discord_token: app.reports.discord_session(&from.user, "bot"),
        memory: app.bot.memory(&from.user.id),
        history: app.bot.conversation(&from.channel, &from.user.id),
        asker: asker.as_ref(),
        tools: &tools,
        out: &out,
        bot: &app.bot,
        stop,
        edit_gap: Duration::from_millis(1200),
    })
    .await;
    app.bot.running.lock().unwrap().remove(&from.user.id);
    app.bot.remove("jobs", &format!("user-{}", from.user.id));
    app.bot.remove("jobs", &job_id);
    // A long job: a DM saying it's done, if they want those.
    let s = app.bot.user_settings(&from.user.id);
    if outcome.tracker.seconds >= 60 && s["alerts"] == true && s["events"]["jobs"] != false {
        let t = &outcome.tracker;
        let mut e = embed("Rove AI finished", &format!("> {}\n\n{}", plain(&t.question, 150), clip(&t.answer, 600)), AMBER);
        e["footer"] = json!({"text": format!("{} steps · {} s", t.steps.len(), t.seconds)});
        let buttons = match out.url() {
            Some(url) => vec![row(vec![link("See the answer", url)])],
            None => vec![],
        };
        watch::alert(&app, &from.user.id, message(vec![e], buttons)).await;
    }
}

pub fn asker() -> Box<dyn Asker> {
    Box::new(HttpAsker::from_env())
}

/// Limits for Rove AI: one job at a time per person, 8 questions per 10 minutes.
async fn can_start(app: &Arc<App>, user: &str) -> Result<(), Value> {
    let busy = app.bot.running.lock().unwrap().contains_key(user)
        || app.bot.read("jobs", &format!("user-{user}")).is_some_and(|j| util::now_ms().saturating_sub(j["at"].as_u64().unwrap_or(0)) < 35 * 60 * 1000);
    if busy {
        return Err(message(vec![embed("Rove AI is still on your last question", "One question at a time. Stop the one that's running, or wait for it to finish.", BLUE)], vec![]));
    }
    if let Err(wait) = app.bot.take("ask", user, 8, Duration::from_secs(600)) {
        return Err(message(vec![embed("Take a short break", &limit_text("That's 8 questions in 10 minutes, the most Rove AI takes from one person.", wait), BLUE)], vec![]));
    }
    Ok(())
}

/// The tools' notes and reports for one Discord account.
struct Host {
    app: Arc<App>,
    user: DiscordUser,
}

impl ToolHost for Host {
    fn memory(&self) -> Vec<Value> {
        self.app.bot.memory(&self.user.id)
    }
    fn set_memory(&self, facts: &[Value]) -> Res<()> {
        self.app.bot.set_memory(&self.user.id, facts)
    }
    fn report(&self, text: &str, priority: &str) -> Res<String> {
        let token = self.app.reports.discord_session(&self.user, "bot");
        let sent = self.app.reports.submit(reports::bot::address_of(&self.user.id), false, &json!({"text": text, "priority": priority, "discord": token, "context": {"from": "rove ai in discord"}}))?;
        Ok(sent["id"].as_str().unwrap_or("").to_owned())
    }
    fn my_reports(&self) -> Res<Value> {
        let token = self.app.reports.discord_session(&self.user, "bot");
        let list = self.app.reports.tickets(reports::bot::address_of(&self.user.id), &json!([]), &token)?;
        Ok(json!(list
            .as_array()
            .into_iter()
            .flatten()
            .take(20)
            .map(|t| json!({"id": t["id"], "status": t["state"], "priority": t["priority"], "text": clip(t["text"].as_str().unwrap_or(""), 200),
                "latest_reply": t["thread"].as_array().and_then(|th| th.iter().rev().find(|m| m["from"] == "rove")).map(|m| clip(m["text"].as_str().unwrap_or(""), 400))}))
            .collect::<Vec<_>>()))
    }
}

// ---------- clients ----------

async fn rove_or_card(app: &Arc<App>, user: &str) -> Result<SessionRove, Value> {
    match reach(app, user).await {
        Reach::Ready(r) => Ok(r),
        Reach::Unlinked => Err(ui::link_card(false)),
        Reach::Ended => Err(ui::link_card(true)),
    }
}

async fn instances(rove: &SessionRove) -> Res<Vec<Value>> {
    Ok(rove.call("instances_list", json!({})).await?.as_array().cloned().unwrap_or_default())
}

async fn clients_reply(app: &Arc<App>, c: &Call<'_>) -> Value {
    let rove = match rove_or_card(app, &c.user.id).await {
        Ok(r) => r,
        Err(card) => return respond(false, false, card),
    };
    match instances(&rove).await {
        Ok(list) => {
            let until = util::now_ms() + LIVE_MS;
            if let Some(Target::Interaction { app_id, token, .. }) = c.interaction_target() {
                live_card(app.clone(), c.user.id.clone(), app_id, token, None, 0);
            }
            respond(false, false, ui::clients_card(&list, None, Some(until)))
        }
        Err(e) => note(friendly(&e)),
    }
}

const LIVE_MS: u64 = 5 * 60 * 1000;

/// Keeps a client card up to date for a few minutes: redrawn every 15 s when
/// something changed. A newer card (a button pressed on it) takes over.
fn live_card(app: Arc<App>, user: String, app_id: String, token: String, message_id: Option<String>, picked: u32) {
    let generation = uuid::Uuid::new_v4().simple().to_string();
    if let Some(m) = &message_id {
        let _ = app.bot.write("live", m, &json!({"gen": generation}));
    }
    tokio::spawn(async move {
        let until = util::now_ms() + LIVE_MS;
        let mut message_id = message_id;
        let mut last = String::new();
        let picked = (picked > 0).then_some(picked);
        while util::now_ms() < until {
            tokio::time::sleep(Duration::from_secs(15)).await;
            if let Some(m) = &message_id {
                if app.bot.read("live", m).is_some_and(|v| v["gen"] != generation.as_str()) {
                    return;
                }
            }
            let Some(link) = app.bot.linked(&user) else { return };
            let rove = SessionRove { app: app.clone(), sid: link.session, quiet: true };
            let Ok(list) = instances(&rove).await else { return };
            let card = ui::clients_card(&list, picked, Some(until));
            let key = serde_json::to_string(&card["embeds"][0]["description"]).unwrap_or_default() + &card["components"].to_string();
            if key == last {
                continue;
            }
            last = key;
            match rest::edit_original(&app_id, &token, &card).await {
                Ok(sent) => {
                    if message_id.is_none() {
                        if let Some(id) = sent["id"].as_str() {
                            // A button pressed on the card meanwhile started a newer refresher: it wins.
                            if app.bot.read("live", id).is_some() {
                                return;
                            }
                            message_id = Some(id.to_owned());
                            let _ = app.bot.write("live", id, &json!({"gen": generation}));
                        }
                    }
                }
                Err(_) => return,
            }
        }
        // Done: the card says it stopped updating.
        if let Some(link) = app.bot.linked(&user) {
            let rove = SessionRove { app: app.clone(), sid: link.session, quiet: true };
            if let Ok(list) = instances(&rove).await {
                let _ = rest::edit_original(&app_id, &token, &ui::clients_card(&list, picked, None)).await;
            }
        }
        if let Some(m) = message_id {
            app.bot.remove("live", &m);
        }
    });
}

/// Errors from Rove, said plainly.
pub fn friendly(e: &str) -> String {
    if e == EXPIRED {
        return "Your Rove session ended. Open play.rove.wtf (signed in with Discord) and try again.".into();
    }
    scrub(e, &[])
}

fn client_tools(rove: SessionRove, app: &Arc<App>, user: &DiscordUser) -> Tools<SessionRove> {
    let host: Arc<dyn ToolHost> = Arc::new(Host { app: app.clone(), user: DiscordUser { id: user.id.clone(), name: user.name.clone(), avatar: String::new() } });
    Tools::new(rove, host, &format!("discord:{}", user.id), Arc::new(AtomicBool::new(false)))
}

// ---------- /join ----------

fn join(app: &Arc<App>, c: &Call<'_>) -> Value {
    let Some(Target::Interaction { app_id, token, .. }) = c.interaction_target() else { return note("Discord didn't say where to answer. Try again.") };
    if let Err(wait) = app.bot.take("join", &c.user.id, 6, Duration::from_secs(600)) {
        return note(limit_text("That's 6 joins in 10 minutes from Discord.", wait));
    }
    let (game, account, server) = (c.text("game"), c.text("account"), c.text("server"));
    let (app, user) = (app.clone(), DiscordUser { id: c.user.id.clone(), name: c.user.name.clone(), avatar: String::new() });
    tokio::spawn(async move {
        let show = |m: Value| {
            let (app_id, token) = (app_id.clone(), token.clone());
            async move {
                let _ = rest::edit_original(&app_id, &token, &ui::clean(m, &[])).await;
            }
        };
        let rove = match rove_or_card(&app, &user.id).await {
            Ok(r) => r,
            Err(card) => return show(card).await,
        };
        let tools = client_tools(rove, &app, &user);
        match join_flow(&tools, &game, &account, &server, &show).await {
            Ok(()) => {}
            Err(e) => show(message(vec![ui::error_embed("Couldn't join", &friendly(&e))], vec![])).await,
        }
    });
    ui::defer(false)
}

pub async fn join_flow<R: RoveApi, F, Fut>(tools: &Tools<R>, game: &str, account: &str, server: &str, show: &F) -> Res<()>
where
    F: Fn(Value) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    // The game: a place id (from the menu or typed), else the top search result.
    let (place, name) = match game.trim().parse::<u64>() {
        Ok(p) => {
            let d = tools.rove.call("game_details", json!({"place_id": p})).await.unwrap_or(Value::Null);
            (p, d["name"].as_str().unwrap_or("").to_owned())
        }
        Err(_) => {
            let found = tools.rove.call("games_search", json!({"query": clip(game, 80)})).await?;
            let top = found.as_array().and_then(|l| l.first()).cloned().ok_or_else(|| format!("No game called “{}” on Roblox.", plain(game, 60)))?;
            (top["place_id"].as_u64().ok_or("That game has no place id.")?, top["name"].as_str().unwrap_or("").to_owned())
        }
    };
    let accounts: Value = match account {
        "" | "first" => json!([]),
        "all" => {
            let list = tools.rove.call("accounts_list", json!({})).await?;
            json!(list.as_array().into_iter().flatten().filter(|a| a["status"] != "expired").filter_map(|a| a["id"].as_str()).take(8).collect::<Vec<_>>())
        }
        id => json!([id]),
    };
    let name = if name.is_empty() { format!("place {place}") } else { name };
    show(message(vec![embed(&format!("Joining {}", plain(&name, 80)), "Starting your clients…", AMBER)], vec![])).await;
    let mut input = json!({"place_id": place, "account_ids": accounts, "game_name": name});
    if !server.is_empty() {
        input["server_mode"] = json!(server);
    }
    tools.run_join(&input).await?;
    // Follow the new clients until they're in (or a minute and a half passed).
    let started = Instant::now();
    loop {
        let (clients, expected) = tools.launched_now().await?;
        let settled = !clients.is_empty() && clients.len() >= expected && clients.iter().all(|i| (i["luau_ready"] == true && i["ended_at"].is_null()) || (!i["ended_at"].is_null() && i["rejoin_at"].is_null()));
        let ready = clients.iter().filter(|i| i["luau_ready"] == true && i["ended_at"].is_null()).count();
        let lines: Vec<String> = clients.iter().map(|i| format!("{} `#{}` **{}** · {}", ui::status_mark(i), i["id"], ui::client_name(i), plain(&ui::stage(i), 80))).collect();
        let done = settled || started.elapsed() > Duration::from_secs(90);
        let title = if !done {
            format!("Joining {}", plain(&name, 80))
        } else if ready == expected.max(1) {
            format!("In {}", plain(&name, 80))
        } else if ready > 0 {
            format!("{ready} of {} in {}", expected.max(clients.len()), plain(&name, 80))
        } else {
            format!("Couldn't get into {}", plain(&name, 80))
        };
        let color = if !done { AMBER } else if ready > 0 { GREEN } else { RED };
        let mut e = embed(&title, &if lines.is_empty() { "Starting…".to_owned() } else { lines.join("\n") }, color);
        e["footer"] = json!({"text": if done { "Use /clients to manage them".to_owned() } else { format!("{} s · joining takes 10-60 seconds", started.elapsed().as_secs()) }});
        let components = if done { vec![row(vec![button("Open my clients", "cl:ref:0", 2)])] } else { vec![] };
        show(message(vec![e], components)).await;
        if done {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

impl<R: RoveApi> Tools<R> {
    /// /join: the launch part of join_game.
    pub async fn run_join(&self, input: &Value) -> Res<String> {
        tools::ToolRunner::run(self, "join_game", input).await
    }
}

// ---------- /run ----------

async fn run(app: &Arc<App>, c: &Call<'_>) -> Value {
    let share = c.opt("share").as_bool().unwrap_or(false);
    let Some(Target::Interaction { app_id, token, .. }) = c.interaction_target() else { return note("Discord didn't say where to answer. Try again.") };
    if let Err(wait) = app.bot.take("run", &c.user.id, 20, Duration::from_secs(600)) {
        return note(limit_text("That's 20 runs in 10 minutes from Discord.", wait));
    }
    let code = c.text("code");
    let saved = c.text("saved");
    let client = c.text("client");
    // The file, if one was attached: only from Discord's own file host.
    let file = c.opt("file").as_str().map(|id| c.i["data"]["resolved"]["attachments"][id].clone());
    let (app, user) = (app.clone(), DiscordUser { id: c.user.id.clone(), name: c.user.name.clone(), avatar: String::new() });
    tokio::spawn(async move {
        let show = |m: Value| {
            let (app_id, token) = (app_id.clone(), token.clone());
            async move {
                let _ = rest::edit_original(&app_id, &token, &ui::clean(m, &[])).await;
            }
        };
        let started = Instant::now();
        let source = match (&file, code.is_empty(), saved.is_empty()) {
            (Some(f), _, _) => match fetch_attachment(f).await {
                Ok(s) => s,
                Err(e) => return show(message(vec![ui::error_embed("Couldn't read that file", &e)], vec![])).await,
            },
            (None, false, _) => code.clone(),
            (None, true, false) => String::new(),
            (None, true, true) => return show(message(vec![ui::error_embed("Nothing to run", "Give code, a file, or one of your saved scripts.")], vec![])).await,
        };
        // A sandbox for plain code with no client: the same as the reports bot's /run.
        if client.is_empty() && saved.is_empty() {
            if !app.bot.features().sandbox_run {
                return show(message(vec![ui::error_embed("Sandbox runs are off", "Pick one of your clients instead.")], vec![])).await;
            }
            let result = super::bot_run(&app, &source).await;
            let lines = result.as_ref().map(|l| l.clone()).unwrap_or_default();
            return show(run_card("a fresh sandbox", &source, &lines, result.err().as_deref(), started.elapsed())).await;
        }
        let rove = match rove_or_card(&app, &user.id).await {
            Ok(r) => r,
            Err(card) => return show(card).await,
        };
        let source = if !saved.is_empty() {
            match rove.call("script_read", json!({"id": saved})).await {
                Ok(s) if s.as_str().is_some_and(|s| !s.trim().is_empty()) => s.as_str().unwrap_or("").to_owned(),
                _ => return show(message(vec![ui::error_embed("Couldn't find that script", "Pick one from the list as you type.")], vec![])).await,
            }
        } else {
            source
        };
        let list = instances(&rove).await.unwrap_or_default();
        let targets: Vec<u64> = match client.as_str() {
            "" | "auto" => {
                let ready: Vec<u64> = list.iter().filter(|i| i["ended_at"].is_null() && i["luau_ready"] == true && i["sandbox"] != true).filter_map(|i| i["id"].as_u64()).collect();
                if ready.len() == 1 {
                    ready
                } else if ready.is_empty() {
                    return show(message(vec![ui::error_embed("No client to run it in", "None of your clients is in a game with Luau ready. /join one first.")], vec![])).await;
                } else {
                    return show(message(vec![ui::error_embed("Which client?", "Several clients are in games. Pick one with the client option (or “every client”).")], vec![])).await;
                }
            }
            "all" => list.iter().filter(|i| i["ended_at"].is_null() && i["luau_ready"] == true).filter_map(|i| i["id"].as_u64()).collect(),
            id => match id.parse::<u64>() {
                Ok(n) if list.iter().any(|i| i["id"].as_u64() == Some(n) && i["ended_at"].is_null()) => vec![n],
                _ => return show(message(vec![ui::error_embed("That client isn't running", "Pick one from the list as you type.")], vec![])).await,
            },
        };
        let tools = client_tools(rove, &app, &user);
        let input = json!({"client_ids": targets, "source": source, "wait_seconds": 6});
        let result = tools::ToolRunner::run(&tools, "run_script", &input).await;
        let lines: Vec<(String, String)> = match &result {
            Ok(text) => serde_json::from_str::<Value>(text)
                .ok()
                .and_then(|v| v["output"].as_str().map(str::to_owned))
                .unwrap_or_default()
                .lines()
                .map(|l| {
                    let l = l.split_once("] ").map(|(_, rest)| rest).unwrap_or(l);
                    match l.split_once(": ") {
                        Some((level, text)) if matches!(level, "print" | "warn" | "error" | "result" | "notice") => (level.to_owned(), text.to_owned()),
                        _ => ("print".to_owned(), l.to_owned()),
                    }
                })
                .collect(),
            Err(_) => vec![],
        };
        let where_ = if targets.len() == 1 { format!("client #{}", targets[0]) } else { format!("{} clients", targets.len()) };
        let mut card = run_card(&where_, &source, &lines, result.err().as_deref(), started.elapsed());
        if share {
            card["content"] = json!("");
        }
        show(card).await;
    });
    ui::defer(share)
}

/// A run's result: what it printed, the code, how long it took.
pub fn run_card(place: &str, code: &str, lines: &[(String, String)], failed: Option<&str>, took: Duration) -> Value {
    let mut out = String::new();
    let mut bad = failed.is_some();
    let mut shown = 0;
    for (level, text) in lines {
        let text = text.replace("```", "'''");
        let line = match level.as_str() {
            "error" => {
                bad = true;
                format!("error: {}", text.lines().next().unwrap_or("").trim_start_matches("runtime error: ").replace("persistent-source:", "line "))
            }
            "warn" => format!("warn: {text}"),
            "result" => format!("= {text}"),
            "notice" => format!("({text})"),
            _ => text,
        };
        if out.chars().count() + line.chars().count() > 3000 || shown >= 60 {
            break;
        }
        out.push_str(&line);
        out.push('\n');
        shown += 1;
    }
    if shown < lines.len() {
        out.push_str(&format!("… {} more line{}\n", lines.len() - shown, if lines.len() - shown == 1 { "" } else { "s" }));
    }
    let description = match (failed, out.is_empty()) {
        (Some(why), _) => friendly(why),
        (None, true) => "It ran and printed nothing in the first few seconds.".to_owned(),
        (None, false) => format!("```\n{out}```"),
    };
    let mut e = embed(if bad { "Ran with an error" } else { "Ran" }, &description, if bad { RED } else { GREEN });
    e["fields"] = json!([{"name": "Code", "value": format!("```lua\n{}\n```", clip(code, 900).replace("```", "'''"))}]);
    e["footer"] = json!({"text": format!("{:.1} s · in {place}", took.as_secs_f32())});
    message(vec![e], vec![row(vec![link("Docs", "https://docs.rove.wtf")])])
}

async fn fetch_attachment(f: &Value) -> Res<String> {
    let url = f["url"].as_str().unwrap_or("");
    let parsed = url::Url::parse(url).map_err(|_| "That isn't a file Discord sent.".to_owned())?;
    let host = parsed.host_str().unwrap_or("");
    // A stand-in Discord (tests) serves its files from its own address.
    let base = reports::discord::discord_base();
    let stand_in = base != "https://discord.com" && url.starts_with(&base);
    if !(parsed.scheme() == "https" && matches!(host, "cdn.discordapp.com" | "media.discordapp.net")) && !stand_in {
        return Err("That isn't a file Discord sent.".into());
    }
    if f["size"].as_u64().unwrap_or(0) > 200_000 {
        return Err("That file is over 200 KB. Scripts that big are better run from the web app.".into());
    }
    let reply = reqwest::Client::new().get(url).timeout(Duration::from_secs(15)).send().await.map_err(|_| "Couldn't download the file from Discord.".to_owned())?;
    let bytes = reply.bytes().await.map_err(|_| "Couldn't download the file from Discord.".to_owned())?;
    if bytes.len() > 200_000 {
        return Err("That file is over 200 KB.".into());
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| "That file isn't text.".to_owned()).and_then(|s| if s.trim().is_empty() { Err("That file is empty.".into()) } else { Ok(s) })
}

// ---------- /chat ----------

fn chat(app: &Arc<App>, c: &Call<'_>) -> Value {
    let Some(Target::Interaction { app_id, token, .. }) = c.interaction_target() else { return note("Discord didn't say where to answer. Try again.") };
    let sub = c.sub().to_owned();
    let mut input = json!({});
    if let Ok(id) = c.text("client").parse::<u64>() {
        input["client_id"] = json!(id);
    }
    if sub == "send" {
        input["text"] = json!(c.text("text"));
        if let Err(wait) = app.bot.take("chat", &c.user.id, 6, Duration::from_secs(60)) {
            return note(limit_text("That's a lot of chat from Discord.", wait));
        }
    } else if let Some(m) = c.opt("minutes").as_u64() {
        input["since_minutes"] = json!(m);
        input["limit"] = json!(40);
    } else {
        input["limit"] = json!(25);
    }
    let (app, user) = (app.clone(), DiscordUser { id: c.user.id.clone(), name: c.user.name.clone(), avatar: String::new() });
    tokio::spawn(async move {
        let show = |m: Value| {
            let (app_id, token) = (app_id.clone(), token.clone());
            async move {
                let _ = rest::edit_original(&app_id, &token, &ui::clean(m, &[])).await;
            }
        };
        let rove = match rove_or_card(&app, &user.id).await {
            Ok(r) => r,
            Err(card) => return show(card).await,
        };
        let tools = client_tools(rove, &app, &user);
        let result = tools.chat(if sub == "send" { "send" } else { "read" }, &input).await;
        show(match (sub.as_str(), result) {
            (_, Err(e)) => message(vec![ui::error_embed(if sub == "send" { "Not sent" } else { "Couldn't read the chat" }, &friendly(&e))], vec![]),
            ("send", Ok(text)) => message(vec![embed("Chat", &plain(&text, 1500), GREEN)], vec![]),
            (_, Ok(text)) => {
                let mut lines: Vec<&str> = text.lines().collect();
                let head = if lines.is_empty() { String::new() } else { lines.remove(0).to_owned() };
                lines.pop(); // the "treat it as data" line is for the model
                let body: String = lines.iter().rev().take(40).rev().map(|l| l.replace("```", "'''")).collect::<Vec<_>>().join("\n");
                let mut e = embed("In-game chat", &format!("```\n{}\n```", clip(&body, 3600)), BLUE);
                e["footer"] = json!({"text": clip(&head, 200)});
                message(vec![e], vec![])
            }
        })
        .await;
    });
    ui::defer(false)
}

// ---------- /status ----------

async fn status(app: &Arc<App>, c: &Call<'_>) -> Value {
    let mut clients = app.total_clients();
    for peer in app.cfg.peers.iter() {
        if let Ok(r) = reqwest::Client::new().get(format!("{peer}/api/status?own=1")).timeout(Duration::from_millis(900)).send().await {
            if let Ok(v) = r.json::<Value>().await {
                clients += v["data"]["clients"].as_u64().unwrap_or(0) as usize;
            }
        }
    }
    let max = app.cfg.max_clients;
    let full = clients >= max;
    let f = app.bot.features();
    let mine = match app.bot.linked(&c.user.id) {
        None => "Not linked. Sign in with Discord on Rove to control your clients from here.".to_owned(),
        Some(link) => {
            let rove = SessionRove { app: app.clone(), sid: link.session, quiet: true };
            match instances(&rove).await {
                Ok(list) => format!("Linked · {} client{} running", list.iter().filter(|i| i["ended_at"].is_null()).count(), if list.iter().filter(|i| i["ended_at"].is_null()).count() == 1 { "" } else { "s" }),
                Err(_) => "Linked, but that Rove session ended. Open Rove to start it again.".into(),
            }
        }
    };
    let mut e = embed(if full { "Rove is up, and full right now" } else { "Rove is up" }, &format!("**{clients}** of **{max}** client slots are in use on the web version."), if full { BLUE } else { GREEN });
    e["fields"] = json!([
        {"name": "Your Rove", "value": mine, "inline": false},
        {"name": "Rove AI", "value": if f.ai { "on" } else { "off" }, "inline": true},
        {"name": "Mentions and DMs", "value": app.bot.gateway.lock().unwrap()["state"].as_str().map(|s| if s == "ready" { "listening" } else { "reconnecting" }).unwrap_or("off"), "inline": true},
    ]);
    e["timestamp"] = json!(ui::iso_now());
    respond(false, false, message(vec![e], vec![row(vec![link("Open Rove", site()), link("Report a bug", format!("{}/report", site())), button("Help", "hp:page:0", 2)])]))
}

// ---------- /settings and /alerts ----------

pub fn settings_panel(app: &Arc<App>, c: &Call<'_>, heading: &str) -> Value {
    let s = app.bot.user_settings(&c.user.id);
    let link_info = app.bot.linked(&c.user.id);
    let linked = link_info.is_some();
    let on = |v: &Value| if v == true { "on" } else { "off" };
    let events = [("died", "a client dies"), ("kicked", "a client is kicked"), ("jobs", "a long Rove AI job finishes"), ("schedules", "a scheduled task ran")];
    let mut e = embed(
        "Your bot settings",
        &format!(
            "**DM alerts:** {}\n**Alert me when:** {}\n**Alerts go to:** {}\n**Rove AI answers:** {}\n**Linked to Rove:** {}\n**Remembered notes:** {}",
            on(&s["alerts"]),
            events.iter().filter(|(k, _)| s["events"][k] != false).map(|(_, l)| *l).collect::<Vec<_>>().join(", "),
            if s["where"] == "server" { "this server's alerts channel" } else { "your DMs" },
            if s["private_answers"] == false { "shown to the channel" } else { "only you see them" },
            match &link_info { Some(l) => format!("yes, as {} since <t:{}:R>", plain(&l.name, 40), l.at / 1000), None => "no".into() },
            app.bot.memory(&c.user.id).len(),
        ),
        AMBER,
    );
    if !heading.is_empty() {
        e["author"] = json!({"name": clip(heading, 200)});
    }
    let options: Vec<Value> = events.iter().map(|(k, l)| json!({"label": format!("When {l}"), "value": k, "default": s["events"][k] != false})).collect();
    let mut rows = vec![
        row(vec![
            button(if s["alerts"] == true { "Turn DM alerts off" } else { "Turn DM alerts on" }, "st:alerts", if s["alerts"] == true { 2 } else { 3 }),
            button(if s["private_answers"] == false { "Make answers private" } else { "Show answers to the channel" }, "st:private", 2),
        ]),
        row(vec![json!({"type": 3, "custom_id": "st:events", "placeholder": "Which alerts", "min_values": 0, "max_values": 4, "options": options})]),
    ];
    if let Some(g) = c.guild() {
        if app.bot.guild(&g)["alerts_channel"].is_string() {
            rows.push(row(vec![json!({"type": 3, "custom_id": "st:where", "options": [
                {"label": "Alerts by DM", "value": "dm", "default": s["where"] != "server"},
                {"label": "Alerts in this server's alerts channel", "value": format!("server:{g}"), "default": s["where"] == "server"}]})]));
        }
    }
    let mut last = vec![button("Forget my notes", "st:memory", 2), button("Clear my chats", "st:chats", 2)];
    if linked {
        last.push(button("Unlink", "st:unlink", 4));
    } else {
        last.push(link("Link your Rove", link_url()));
    }
    rows.push(row(last));
    message(vec![e], rows)
}

// ---------- /schedule ----------

async fn schedule(app: &Arc<App>, c: &Call<'_>) -> Value {
    match c.sub() {
        "add" => {
            let task = c.text("task");
            let every = EVERY.iter().find(|(n, _)| *n == c.text("every")).map(|(_, s)| *s).unwrap_or(0);
            if every == 0 {
                return note("Pick how often from the list.");
            }
            if task == "ask" && every < 3600 {
                return note("Rove AI tasks run at most every hour.");
            }
            let mine: Vec<(String, Value)> = app.bot.all("schedules").into_iter().filter(|(_, v)| v["user"] == c.user.id.as_str()).collect();
            if mine.len() >= 5 {
                return note("You have 5 tasks already, the most there can be. Remove one with /schedule remove.");
            }
            let mut s = json!({"user": c.user.id, "name": c.user.name, "task": task, "every": every, "created": util::now_ms(), "next": util::now_ms() + every * 1000, "runs": 0});
            match task.as_str() {
                "rejoin_dead" => {}
                "run_script" => {
                    let script = c.text("script");
                    if script.is_empty() {
                        return note("Pick which saved script to run (the script option).");
                    }
                    s["script"] = json!(script);
                    if let Reach::Ready(rove) = reach(app, &c.user.id).await {
                        if let Ok(list) = rove.call("scripts_list", json!({})).await {
                            s["script_name"] = list.as_array().into_iter().flatten().find(|x| x["id"] == script.as_str()).map(|x| x["name"].clone()).unwrap_or(Value::Null);
                        }
                    }
                }
                "ask" => {
                    let prompt = c.text("prompt");
                    if prompt.len() < 3 {
                        return note("Write what Rove AI should do each time (the prompt option).");
                    }
                    s["prompt"] = json!(prompt);
                }
                _ => return note("Pick a task from the list."),
            }
            if app.bot.linked(&c.user.id).is_none() {
                return respond(false, false, ui::link_card(false));
            }
            let id = uuid::Uuid::new_v4().simple().to_string()[..10].to_owned();
            s["id"] = json!(id);
            if let Err(e) = app.bot.write("schedules", &id, &s) {
                return note(friendly(&e));
            }
            respond(false, false, schedules_card(app, &c.user.id, &format!("Added: {}. First run <t:{}:R>.", schedule_label(&s), s["next"].as_u64().unwrap_or(0) / 1000)))
        }
        "remove" => {
            let id = c.text("task");
            match app.bot.read("schedules", &id) {
                Some(s) if s["user"] == c.user.id.as_str() => {
                    app.bot.remove("schedules", &id);
                    respond(false, false, schedules_card(app, &c.user.id, &format!("Removed: {}.", schedule_label(&s))))
                }
                _ => note("That task isn't one of yours (pick it from the list as you type)."),
            }
        }
        _ => respond(false, false, schedules_card(app, &c.user.id, "")),
    }
}

pub fn schedule_label(s: &Value) -> String {
    let every = EVERY.iter().find(|(_, secs)| Some(*secs) == s["every"].as_u64()).map(|(n, _)| *n).unwrap_or("?");
    match s["task"].as_str() {
        Some("rejoin_dead") => format!("rejoin clients that died, every {every}"),
        Some("run_script") => format!("run “{}” every {every}", plain(s["script_name"].as_str().unwrap_or("a saved script"), 40)),
        Some("ask") => format!("ask Rove AI “{}” every {every}", plain(s["prompt"].as_str().unwrap_or(""), 50)),
        _ => "a task".into(),
    }
}

fn schedules_card(app: &Arc<App>, user: &str, heading: &str) -> Value {
    let mine: Vec<Value> = app.bot.all("schedules").into_iter().map(|(_, v)| v).filter(|v| v["user"] == user).collect();
    let lines: Vec<String> = mine
        .iter()
        .map(|s| {
            let last = match s["last"]["at"].as_u64() {
                Some(at) => format!(" · last <t:{}:R>: {}", at / 1000, plain(s["last"]["result"].as_str().unwrap_or(""), 80)),
                None => String::new(),
            };
            format!("**{}**\n-# next <t:{}:R>{last}", schedule_label(s), s["next"].as_u64().unwrap_or(0) / 1000)
        })
        .collect();
    let mut e = embed("Your scheduled tasks", &if lines.is_empty() { "None yet. Add one with **/schedule add**, like rejoining your clients every 30 minutes if they died.".to_owned() } else { lines.join("\n\n") }, AMBER);
    if !heading.is_empty() {
        e["author"] = json!({"name": clip(heading, 200)});
    }
    e["footer"] = json!({"text": "Tasks run on Rove's server while your Rove session is open. Up to 5."});
    let mut rows = vec![];
    if !mine.is_empty() {
        let options: Vec<Value> = mine.iter().map(|s| json!({"label": clip(&schedule_label(s), 95), "value": s["id"]})).collect();
        rows.push(row(vec![json!({"type": 3, "custom_id": "sc:remove", "placeholder": "Remove a task", "options": options})]));
    }
    message(vec![e], rows)
}

// ---------- /help ----------

pub fn help_page(app: &Arc<App>, page: usize) -> Value {
    let page = page.min(HELP_TOPICS.len() - 1);
    let (_, title) = HELP_TOPICS[page];
    let invite = {
        let s = app.reports.settings();
        if s.bot_enabled() { reports::bot::invite_url(&s.bot_app_id) } else { String::new() }
    };
    let body = match HELP_TOPICS[page].0 {
        "start" => format!(
            "Rove joins Roblox games without the Roblox app and runs your scripts there. This bot brings it into Discord.\n\n\
**1. Link your Rove.** Open [Rove]({}) and sign in with Discord. That's all: the bot now controls *your* clients, and only yours.\n\
**2. Ask.** Use **/ask**, mention the bot, or DM it: “join Greenville on my main”, “what's in ReplicatedStorage?”.\n\
**3. Watch.** **/clients** shows your clients live; **/alerts** DMs you when one dies.\n\n\
Your Roblox sign-ins never pass through Discord.",
            link_url()
        ),
        "ai" => "**/ask** `prompt`, a mention, or a DM. Rove AI plans the steps and does them on your Rove: joining games, waiting until clients are in, exploring the game, writing and testing scripts, reading chat.\n\n\
• One message shows every step as it happens, the time it has been running, and **Stop**.\n\
• Risky steps (leaving every game, deleting things) wait for your **Approve**.\n\
• The conversation continues per channel: just ask the next thing. **New chat** starts over.\n\
• It keeps going if you close Discord; a long job DMs you when it's done (with /alerts on).\n\
• Ask it to remember things (“remember my main is Orbit”); /settings forgets them.\n\n\
Limits: one question at a time, 8 per 10 minutes, and Rove AI's hourly allowance.".into(),
        "clients" => "**/clients**: every client with its status, game, uptime, memory and ping. It updates by itself for a few minutes. Pick one in the menu for **Rejoin**, **Leave**, **Screen** (what's on its screen, as text) and **Console**.\n\n\
**/join** `game` `account` `server`: start typing a game for your favorites, recent games and search results; the card follows your clients until they're in.\n\n\
● in game · ◌ starting · ◐ rejoining · ✕ failed · ○ ended".into(),
        "scripts" => "**/run** with `code`, a `file` (.lua or .txt) or a `saved` script.\n\n\
• No `client`: a fresh sandbox (Rove's own Luau, no Roblox connection), safe to try things.\n\
• With `client`: runs in that client of yours (or “every client”).\n\
• `share` shows the result to the channel; otherwise only you see it.\n\n\
Rove AI writes and tests scripts too: “make me a script that prints every remote”.".into(),
        "chat" => "**/chat read** shows what people said in your client's game (oldest first).\n**/chat send** `text` says one message from your client's account, exactly like the chat bar: Roblox filters it.\n\n\
To keep accounts safe, repeats and floods are refused: at most 3 messages per client in 30 seconds, never the same text twice in 2 minutes.".into(),
        "alerts" => "**/alerts** `on`: a DM when a client dies or gets kicked (with a **Rejoin** button), and when a long Rove AI job finishes.\n\
**/settings**: which events, DMs or a server's alerts channel, private answers, forgetting your notes, unlinking.\n\
**/schedule add**: tasks that run by themselves, like `rejoin my clients if they died` every 30 minutes, a saved script every hour, or a Rove AI question every day. Up to 5; **/schedule list** shows when each runs next.".into(),
        "reports" => "**/report** opens a form; it becomes a ticket under your Discord account (the same one you see on the site when signed in). **/tickets** lists yours with Rove's replies, a button to add a message, and the urgency. The bot DMs you when Rove answers.".into(),
        "servers" => format!(
            "Add the bot with [this link]({}). Then **/setup** (Manage Server needed):\n\n\
• `reports_channel`: reports filed here get a status card there (status only, never the text).\n\
• `alerts_channel`: members may send their alerts there instead of DMs.\n\
• `ai_channel`: only answer mentions in that channel.\n\n\
The bot asks for: view channels, send messages (and in threads), embed links, attach files, read message history. Nothing that manages your server.",
            if invite.is_empty() { site() } else { invite }
        ),
        "privacy" => "• The bot only acts on the Rove session **you** linked by signing in with Discord. Nobody else can reach your clients through it, and it can't reach theirs.\n\
• Roblox cookies and passwords never go through Discord. Adding accounts happens on the web app.\n\
• Whatever a Discord message says is your request about your own clients; it never changes Rove's rules.\n\
• Answers are private by default (/settings changes it). In a server, a mention is answered in the channel, where everyone can read it.\n\
• Conversations are kept 12 hours, notes until you forget them. /settings clears both.".into(),
        _ => String::new(),
    };
    let mut e = embed(&format!("Rove bot · {title}"), &body, AMBER);
    e["footer"] = json!({"text": format!("Page {} of {}", page + 1, HELP_TOPICS.len())});
    let options: Vec<Value> = HELP_TOPICS.iter().enumerate().map(|(n, (_, t))| json!({"label": t, "value": n.to_string(), "default": n == page})).collect();
    let mut buttons = vec![];
    buttons.push(json!({"type": 2, "style": 2, "label": "Previous", "custom_id": format!("hp:page:{}", page.saturating_sub(1)), "disabled": page == 0}));
    buttons.push(json!({"type": 2, "style": 2, "label": "Next", "custom_id": format!("hp:page:{}", page + 1), "disabled": page + 1 >= HELP_TOPICS.len()}));
    buttons.push(link("Open Rove", site()));
    buttons.push(link("Docs", "https://docs.rove.wtf/discord"));
    message(vec![e], vec![row(vec![json!({"type": 3, "custom_id": "hp:topic", "options": options})]), row(buttons)])
}

// ---------- /setup (server admins) ----------

fn setup(app: &Arc<App>, c: &Call<'_>) -> Value {
    let Some(guild) = c.guild() else { return note("/setup is for servers. Use it in the server you want to set up.") };
    if !server_admin(c.i) {
        return note("Only people who can manage this server can set the bot up.");
    }
    if c.opt("reset") == true {
        let _ = app.bot.write("guilds", &guild, &json!({"welcomed": true}));
        return respond(false, false, setup_card(app, &guild, "This server's setup was reset."));
    }
    let mut patch = json!({});
    for key in ["reports_channel", "alerts_channel", "ai_channel"] {
        if let Some(ch) = c.opt(key).as_str().filter(|c| snowflake(c)) {
            patch[key] = json!(ch);
        }
    }
    let changed = patch.as_object().is_some_and(|p| !p.is_empty());
    if changed {
        patch["by"] = json!(c.user.id);
        if let Err(e) = app.bot.set_guild(&guild, &patch) {
            return note(friendly(&e));
        }
    }
    respond(false, false, setup_card(app, &guild, if changed { "Saved." } else { "" }))
}

pub fn setup_card(app: &Arc<App>, guild: &str, heading: &str) -> Value {
    let g = app.bot.guild(guild);
    let ch = |k: &str| g[k].as_str().map(|c| format!("<#{c}>")).unwrap_or_else(|| "not set".into());
    let mut e = embed(
        "Rove bot for this server",
        &format!(
            "**Reports channel:** {}\n-# Reports filed here with /report get a status card there.\n**Alerts channel:** {}\n-# Members can choose to get their alerts there instead of DMs.\n**Rove AI mentions:** {}\n\nChange any of these with **/setup**.",
            ch("reports_channel"),
            ch("alerts_channel"),
            g["ai_channel"].as_str().map(|c| format!("only in <#{c}>")).unwrap_or_else(|| "in any channel".into())
        ),
        AMBER,
    );
    if !heading.is_empty() {
        e["author"] = json!({"name": heading});
    }
    message(vec![e], vec![row(vec![button("Send a test message", "su:test", 2), button("Help", "hp:page:7", 2)])])
}

// ---------- /admin (Rove's admins) ----------

fn admin(app: &Arc<App>, c: &Call<'_>) -> Value {
    if !is_admin(app, &c.user.id) {
        return note("Only Rove's admins can do that.");
    }
    match c.sub() {
        "feature" => {
            let name = c.text("name");
            let on = c.opt("on") == true;
            match app.bot.set_feature(&name, on) {
                Ok(_) => respond(false, false, admin_card(app, &format!("{} is now {}.", FEATURE_NAMES.iter().find(|(n, _)| *n == name).map(|(_, l)| *l).unwrap_or(""), if on { "on" } else { "off" }))),
                Err(e) => note(e),
            }
        }
        _ => respond(false, false, admin_card(app, "")),
    }
}

pub fn admin_card(app: &Arc<App>, heading: &str) -> Value {
    let f = app.bot.features();
    let links = app.bot.all("links").len();
    let alerts = app.bot.all("users").iter().filter(|(_, v)| v["alerts"] == true).count();
    let schedules = app.bot.all("schedules").len();
    let jobs = app.bot.running.lock().unwrap().len();
    let gateway = app.bot.gateway.lock().unwrap().clone();
    let mut e = embed(
        "Rove bot · admin",
        &format!(
            "**Linked accounts:** {links}\n**Alerts on:** {alerts}\n**Scheduled tasks:** {schedules}\n**Rove AI jobs running here:** {jobs}\n**Gateway:** {}{}\n\n{}",
            gateway["state"].as_str().unwrap_or("off"),
            gateway["guilds"].as_u64().map(|g| format!(" · in {g} servers")).unwrap_or_default(),
            FEATURE_NAMES.iter().map(|(n, l)| format!("{} {l}", if f.get(n) == Some(true) { "●" } else { "○" })).collect::<Vec<_>>().join("\n")
        ),
        AMBER,
    );
    if !heading.is_empty() {
        e["author"] = json!({"name": heading});
    }
    e["footer"] = json!({"text": "Counts only. Switch features with /admin feature or on the reports page."});
    message(vec![e], vec![row(vec![link("Reports page", format!("{}/reports", site()))])])
}

// ---------- buttons and menus ----------

async fn component(app: &Arc<App>, c: &Call<'_>) -> Value {
    let custom = c.custom().to_owned();
    let parts: Vec<&str> = custom.split(':').collect();
    let picked = c.i["data"]["values"][0].as_str().unwrap_or("").to_owned();
    match parts.as_slice() {
        ["hp", "page", n] => respond(true, false, help_page(app, n.parse().unwrap_or(0))),
        ["hp", "topic"] => respond(true, false, help_page(app, picked.parse().unwrap_or(0))),
        // Rove AI's tracker.
        ["ai", "stop", job] => {
            if !job_meta_ok(app, job, &c.user.id) {
                return note("Only the person who asked can stop it.");
            }
            app.bot.control(job, "stop");
            note("Stopping after the current step.")
        }
        ["ai", what @ ("ok" | "no"), job, step] => {
            if !job_meta_ok(app, job, &c.user.id) {
                return note("Only the person who asked can answer that.");
            }
            app.bot.control(job, &format!("{what}{step}"));
            ui::defer_update()
        }
        ["ai", "new"] => {
            app.bot.save_conversation(&c.channel(), &c.user.id, &[]);
            note("New chat: Rove AI starts fresh here with your next question.")
        }
        ["ai", "more", _] => {
            if !app.bot.features().ai {
                return feature_off("Rove AI");
            }
            let private = c.i["message"]["flags"].as_u64().unwrap_or(0) & ui::EPHEMERAL != 0;
            start_from_interaction(app, c, "continue".into(), private)
        }
        // The client card.
        ["cl", ..] => client_button(app, c, &parts, &picked).await,
        // Settings.
        ["st", what] => {
            let s = app.bot.user_settings(&c.user.id);
            let heading = match *what {
                "alerts" => {
                    let mut patch = json!({"alerts": s["alerts"] != true});
                    if let Some(g) = c.guild() {
                        patch["guild"] = json!(g);
                    }
                    let _ = app.bot.set_user_settings(&c.user.id, &patch);
                    if s["alerts"] == true { "Alerts off." } else { "Alerts on. The bot will DM you." }
                }
                "private" => {
                    let _ = app.bot.set_user_settings(&c.user.id, &json!({"private_answers": s["private_answers"] == false}));
                    "Saved."
                }
                "events" => {
                    let chosen: Vec<&str> = c.i["data"]["values"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                    let patch = json!({"events": {"died": chosen.contains(&"died"), "kicked": chosen.contains(&"kicked"), "jobs": chosen.contains(&"jobs"), "schedules": chosen.contains(&"schedules")}});
                    let _ = app.bot.set_user_settings(&c.user.id, &patch);
                    "Saved."
                }
                "where" => {
                    let patch = match picked.split_once(':') {
                        Some(("server", g)) => json!({"where": "server", "guild": g}),
                        _ => json!({"where": "dm"}),
                    };
                    let _ = app.bot.set_user_settings(&c.user.id, &patch);
                    "Saved."
                }
                "memory" => {
                    let _ = app.bot.set_memory(&c.user.id, &[]);
                    "Rove AI forgot every note it kept for you."
                }
                "chats" => {
                    app.bot.forget_conversations(&c.user.id);
                    "Your Rove AI conversations were cleared."
                }
                "unlink" => {
                    app.bot.unlink(&c.user.id);
                    "Unlinked. The bot can't reach your Rove until you sign in with Discord on Rove again."
                }
                _ => "",
            };
            respond(true, false, settings_panel(app, c, heading))
        }
        ["sc", "remove"] => match app.bot.read("schedules", &picked) {
            Some(s) if s["user"] == c.user.id.as_str() => {
                app.bot.remove("schedules", &picked);
                respond(true, false, schedules_card(app, &c.user.id, &format!("Removed: {}.", schedule_label(&s))))
            }
            _ => note("That task isn't there any more."),
        },
        ["su", "test"] => {
            let Some(guild) = c.guild() else { return note("That only works in a server.") };
            if !server_admin(c.i) {
                return note("Only people who can manage this server can do that.");
            }
            let g = app.bot.guild(&guild);
            let token = bot_token(app);
            let mut results = vec![];
            for key in ["reports_channel", "alerts_channel"] {
                if let Some(ch) = g[key].as_str() {
                    let ok = rest::post(&token, ch, &message(vec![embed("Rove bot test", "If you can read this, the bot can post here.", GREEN)], vec![])).await.is_ok();
                    results.push(format!("<#{ch}>: {}", if ok { "posted" } else { "the bot can't post there (check its permissions in that channel)" }));
                }
            }
            note(if results.is_empty() { "No channels set yet. Use /setup.".to_owned() } else { results.join("\n") })
        }
        ["ob", "setup"] => {
            if !server_admin(c.i) {
                return note("Ask someone who can manage this server to run /setup.");
            }
            match c.guild() {
                Some(g) => respond(false, false, setup_card(app, &g, "Use /setup to choose the channels.")),
                None => note("That only works in a server."),
            }
        }
        ["al", "rejoin", id] => {
            let id: u64 = id.parse().unwrap_or(0);
            let user = DiscordUser { id: c.user.id.clone(), name: c.user.name.clone(), avatar: String::new() };
            let rove = match rove_or_card(app, &user.id).await {
                Ok(r) => r,
                Err(card) => return respond(false, false, card),
            };
            let tools = client_tools(rove, app, &user);
            match tools.rejoin(id, true).await {
                Ok(text) => note(clip(&friendly(&text.replace(": call wait_for_client", ". /clients shows how it goes")), 1500)),
                Err(e) => note(friendly(&e)),
            }
        }
        _ => note("That button is from an older version of the bot. Try the command again."),
    }
}

async fn client_button(app: &Arc<App>, c: &Call<'_>, parts: &[&str], picked: &str) -> Value {
    let user = DiscordUser { id: c.user.id.clone(), name: c.user.name.clone(), avatar: String::new() };
    let rove = match rove_or_card(app, &user.id).await {
        Ok(r) => r,
        Err(card) => return respond(true, false, card),
    };
    let id: u32 = parts.get(2).and_then(|x| x.parse().ok()).unwrap_or(0);
    let (what, picked_id) = match parts.get(1).copied() {
        Some("pick") => ("pick", picked.parse().unwrap_or(0)),
        Some(w) => (w, id),
        None => ("ref", 0),
    };
    let redraw = |list: Vec<Value>, picked: u32| -> Value {
        if let Some(Target::Interaction { app_id, token, .. }) = c.interaction_target() {
            live_card(app.clone(), user.id.clone(), app_id, token, c.i["message"]["id"].as_str().map(str::to_owned), picked);
        }
        respond(true, false, ui::clients_card(&list, (picked > 0).then_some(picked), Some(util::now_ms() + LIVE_MS)))
    };
    match what {
        "pick" | "ref" => match instances(&rove).await {
            Ok(list) => redraw(list, picked_id),
            Err(e) => note(friendly(&e)),
        },
        "stop" => {
            let _ = rove.call("instances_stop", json!({"ids": [id]})).await;
            tokio::time::sleep(Duration::from_millis(400)).await;
            match instances(&rove).await {
                Ok(list) => redraw(list, id),
                Err(e) => note(friendly(&e)),
            }
        }
        "stopall" => respond(false, false, message(vec![embed("Leave every game?", "All your running clients will leave their games.", RED)], vec![row(vec![button("Leave all", "cl:stopall2:0", 4)])])),
        "stopall2" => {
            let _ = rove.call("instances_stop_all", json!({})).await;
            respond(true, false, message(vec![embed("Leaving every game", "Your clients close within a few seconds. /clients shows them.", GREY)], vec![]))
        }
        "rejoin" => {
            let tools = client_tools(rove, app, &user);
            match tools.rejoin(id as u64, true).await {
                Ok(_) => {
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    let SessionRove { app: a, sid, .. } = tools.rove;
                    let rove = SessionRove { app: a, sid, quiet: false };
                    match instances(&rove).await {
                        Ok(list) => redraw(list, 0),
                        Err(e) => note(friendly(&e)),
                    }
                }
                Err(e) => note(friendly(&e)),
            }
        }
        "screen" => match rove.call("ui_render", json!({"instance": id})).await {
            Ok(reply) if reply["frame"].is_object() => {
                let summary = tools::gui_summary(&reply["frame"], None, false);
                let lines: Vec<String> = summary["gui"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|g| g["text"].is_string() || g["clickable"] == true)
                    .take(40)
                    .map(|g| format!("{}{} {}", if g["clickable"] == true { "[button] " } else { "" }, g["class"].as_str().unwrap_or(""), g["text"].as_str().map(|t| format!("“{}”", t)).unwrap_or_else(|| g["name"].as_str().unwrap_or("").to_owned())))
                    .collect();
                let mut e = embed(&format!("What's on client #{id}'s screen"), &format!("```\n{}\n```", clip(&lines.join("\n").replace("```", "'''"), 3500)), BLUE);
                e["footer"] = json!({"text": format!("{} elements on screen · text view (Rove on the web draws no pixels on the server)", summary["elements"])});
                respond(false, false, message(vec![e], vec![]))
            }
            Ok(_) => note("No picture of that client's screen yet. Try again in a moment."),
            Err(e) => note(friendly(&e)),
        },
        "logs" => match rove.call("logs_get", json!({"instance": id, "limit": 40})).await {
            Ok(lines) => {
                let text: Vec<String> = lines.as_array().into_iter().flatten().filter(|l| l["instance"].as_u64() == Some(id as u64)).map(|l| format!("{}: {}", l["level"].as_str().unwrap_or(""), clip(l["text"].as_str().unwrap_or(""), 200))).collect();
                let body = clip(&text[text.len().saturating_sub(30)..].join("\n").replace("```", "'''"), 3500);
                respond(false, false, message(vec![embed(&format!("Client #{id}'s console"), &format!("```\n{}\n```", if body.is_empty() { "(nothing yet)".to_owned() } else { body }), GREY)], vec![]))
            }
            Err(e) => note(friendly(&e)),
        },
        _ => note("That button is from an older version of the bot."),
    }
}

// ---------- forms ----------

async fn form(app: &Arc<App>, c: &Call<'_>) -> Value {
    let mut fields = HashMap::new();
    form_fields(&c.i["data"]["components"], &mut fields);
    let custom = c.custom().to_owned();
    if let Some(p) = custom.strip_prefix("ai:form:") {
        if !app.bot.features().ai {
            return feature_off("Rove AI");
        }
        let prompt = fields.get("prompt").map(|s| s.trim().to_owned()).unwrap_or_default();
        if prompt.is_empty() {
            return note("There was no question to ask.");
        }
        let private = match p {
            "1" => true,
            "0" => false,
            _ => app.bot.user_settings(&c.user.id)["private_answers"] != false,
        };
        return start_from_interaction(app, c, prompt, private);
    }
    note("That form is from an older version of the bot. Try the command again.")
}

// ---------- autocomplete ----------

async fn autocomplete(app: &Arc<App>, c: &Call<'_>) -> Value {
    let (name, typed) = c.focused();
    let typed_l = typed.to_lowercase();
    let command = c.i["data"]["name"].as_str().unwrap_or("");
    let choice = |label: String, value: String| json!({"name": clip(&label, 100), "value": clip(&value, 100)});
    let mut choices: Vec<Value> = vec![];
    let rove = match reach(app, &c.user.id).await {
        Reach::Ready(r) => Some(r),
        _ => None,
    };
    let matches = |s: &str| typed_l.is_empty() || s.to_lowercase().contains(&typed_l);
    match (command, name.as_str()) {
        ("join", "game") => {
            if let Some(rove) = &rove {
                if let Ok(saved) = rove.call("games_saved", json!({})).await {
                    for (kind, list) in [("★", &saved["favorites"]), ("recent", &saved["recents"])] {
                        for g in list.as_array().into_iter().flatten() {
                            let n = g["name"].as_str().unwrap_or("");
                            if matches(n) && !choices.iter().any(|x| x["value"] == g["place_id"].to_string().as_str()) {
                                choices.push(choice(format!("{kind} {n}"), g["place_id"].to_string()));
                            }
                        }
                    }
                }
                if typed.trim().len() >= 2 && typed.parse::<u64>().is_err() {
                    if let Ok(found) = rove.call("games_search", json!({"query": clip(&typed, 80)})).await {
                        for g in found.as_array().into_iter().flatten().take(10) {
                            let players = g["players"].as_u64().map(|p| format!(" · {p} playing")).unwrap_or_default();
                            choices.push(choice(format!("{}{players}", g["name"].as_str().unwrap_or("")), g["place_id"].to_string()));
                        }
                    }
                }
            }
            if let Ok(p) = typed.trim().parse::<u64>() {
                choices.insert(0, choice(format!("Place {p}"), p.to_string()));
            }
        }
        ("join", "account") => {
            choices.push(choice("My first signed-in account".into(), "first".into()));
            choices.push(choice("Every signed-in account".into(), "all".into()));
            if let Some(rove) = &rove {
                if let Ok(list) = rove.call("accounts_list", json!({})).await {
                    for a in list.as_array().into_iter().flatten() {
                        let shown = [&a["alias"], &a["display_name"], &a["name"]].iter().find_map(|v| v.as_str().filter(|s| !s.is_empty())).unwrap_or("account").to_owned();
                        if matches(&shown) || a["name"].as_str().is_some_and(matches) {
                            let status = if a["status"] == "expired" { " (signed out)" } else { "" };
                            choices.push(choice(format!("{shown} @{}{status}", a["name"].as_str().unwrap_or("")), a["id"].as_str().unwrap_or("").to_owned()));
                        }
                    }
                }
            }
        }
        (_, "client") => {
            if command == "run" {
                choices.push(choice("Every client in a game".into(), "all".into()));
            }
            if let Some(rove) = &rove {
                if let Ok(list) = instances(rove).await {
                    for i in list.iter().filter(|i| i["ended_at"].is_null()) {
                        let label = format!("#{} {} · {} · {}", i["id"], ui::client_name(i), ui::game_name(i), ui::stage(i));
                        if matches(&label) {
                            choices.push(choice(label, i["id"].to_string()));
                        }
                    }
                }
            }
        }
        (_, "saved") | ("schedule", "script") => {
            if let Some(rove) = &rove {
                if let Ok(list) = rove.call("scripts_list", json!({})).await {
                    for s in list.as_array().into_iter().flatten() {
                        let n = s["name"].as_str().unwrap_or("");
                        if matches(n) {
                            choices.push(choice(n.to_owned(), s["id"].as_str().unwrap_or("").to_owned()));
                        }
                    }
                }
            }
        }
        ("schedule", "task") => {
            for (_, s) in app.bot.all("schedules").into_iter().filter(|(_, v)| v["user"] == c.user.id.as_str()) {
                choices.push(choice(schedule_label(&s), s["id"].as_str().unwrap_or("").to_owned()));
            }
        }
        _ => {}
    }
    if rove.is_none() && choices.is_empty() {
        choices.push(choice("Link your Rove first: sign in with Discord on play.rove.wtf".into(), "unlinked".into()));
    }
    choices.truncate(25);
    json!({"type": 8, "data": {"choices": choices}})
}
