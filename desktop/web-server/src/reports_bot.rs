//! Rove's Discord bot: reports from inside Discord.
//!
//! The owner pastes a bot token on the reports page. This server then asks
//! Discord about the application (its id and public key), registers the slash
//! commands and points the application's interactions address at itself, so
//! there is nothing else to set up and no connection to keep open: Discord
//! calls `/api/discord/interactions` and every call is checked against the
//! application's public key (Ed25519) before anything is read from it.
//!
//! What people get:
//! - `/report`: a form; it becomes a ticket under their Discord account, the
//!   same ticket they see on play.rove.wtf/report when signed in there;
//! - `/tickets`: their tickets, each with its status and messages, a button
//!   to add a message and a menu to change the urgency;
//! - a direct message when Rove answers or the status changes;
//! - `/run`: Luau run in a fresh sandbox client (no Roblox connection), the
//!   output shown in Discord;
//! - `/status` and `/rove`.
//!
//! What the owner gets: new reports and new messages posted to a channel of
//! their choice, with buttons only the listed admins can use (mark seen,
//! being fixed, fixed; reply). A reply sent that way is shown to the sender
//! as from Rove and is marked `by: "admin"`: it is never treated as the
//! owner's instruction, and a Discord account never changes a ticket's trust.
//!
//! Who a call is from comes from Discord's signed body, so a ticket made here
//! is tied to that account exactly as one made after signing in on the site.
use super::discord::{discord_base, snowflake, DiscordUser, Settings};
use super::*;

const EPHEMERAL: u64 = 64;
const ACCENT: u32 = 0xBCA0FF;
const GREEN: u32 = 0x6FD9A0;
const AMBER: u32 = 0xE8B86B;
const RED: u32 = 0xF0717A;
const GREY: u32 = 0x8B879B;
/// Messages the bot sends on its own in one pass.
const MAX_SENDS: usize = 8;
const KINDS: [(&str, &str); 6] = [
    ("join", "joining a game"),
    ("script", "a script"),
    ("crash", "crash or freeze"),
    ("account", "accounts"),
    ("site", "the site or app"),
    ("idea", "an idea"),
];

/// The web app, for links.
fn site() -> String {
    std::env::var("ROVE_SITE_URL").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "https://play.rove.wtf".to_owned()).trim_end_matches('/').to_owned()
}

/// The link that adds the bot to a server: it may read and write in the
/// channels it is given, nothing more.
pub fn invite_url(app_id: &str) -> String {
    format!("https://discord.com/oauth2/authorize?client_id={app_id}&scope=bot%20applications.commands&permissions=19456")
}

/// The owner's view of the bot. The token is never sent back.
pub fn view(s: &Settings) -> Value {
    json!({
        "set": s.bot_enabled(),
        "name": s.bot_name,
        "app_id": s.bot_app_id,
        "invite": if s.bot_enabled() { invite_url(&s.bot_app_id) } else { String::new() },
        "endpoint_set": s.bot_endpoint_set,
        "feed_channel": s.feed_channel,
    })
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 || text.len() > 256 {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok()).collect()
}

/// Discord signs every call: Ed25519 over the timestamp header followed by
/// the body exactly as sent.
pub fn signature_ok(public_key: &str, signature: &str, timestamp: &str, body: &[u8]) -> bool {
    let (Some(key), Some(signature)) = (unhex(public_key), unhex(signature)) else { return false };
    if key.len() != 32 || signature.len() != 64 || timestamp.is_empty() || timestamp.len() > 32 {
        return false;
    }
    let mut message = Vec::with_capacity(timestamp.len() + body.len());
    message.extend_from_slice(timestamp.as_bytes());
    message.extend_from_slice(body);
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key).verify(&message, &signature).is_ok()
}

/// The slash commands, usable in servers, in direct messages and (where the
/// application allows installing to an account) anywhere.
pub fn commands(everywhere: bool) -> Value {
    let kinds: Vec<Value> = KINDS.iter().map(|(value, name)| json!({"name": name, "value": value})).collect();
    let mut list = json!([
        {"name": "report", "description": "Tell Rove what broke. It becomes a ticket you can follow here.", "options": [
            {"type": 3, "name": "about", "description": "What is it about?", "choices": kinds},
            {"type": 3, "name": "urgency", "description": "How urgent is it? Low unless you say otherwise.", "choices": [
                {"name": "low: no rush", "value": "low"},
                {"name": "medium: it gets in my way", "value": "medium"},
                {"name": "high: I can't use Rove at all", "value": "high"},
            ]},
        ]},
        {"name": "tickets", "description": "Your reports: where each one stands, and Rove's replies."},
        {"name": "run", "description": "Run Luau in a fresh Rove sandbox and see what it prints.", "options": [
            {"type": 3, "name": "code", "description": "The code. Leave this out to get a bigger box to type in.", "max_length": 3000},
            {"type": 5, "name": "share", "description": "Show the result to everyone here. Only you see it otherwise."},
        ]},
        {"name": "status", "description": "Is Rove up, and how busy is it right now?"},
        {"name": "rove", "description": "What Rove is and where everything lives."},
    ]);
    if everywhere {
        for command in list.as_array_mut().into_iter().flatten() {
            command["integration_types"] = json!([0, 1]);
            command["contexts"] = json!([0, 1, 2]);
        }
    }
    list
}

/// What to answer a call with.
pub enum Outcome {
    Reply(Value),
    /// `/status`: the caller knows the numbers; see `status_reply`.
    Status,
    /// `/run`: the caller runs the code and reports with `run_finish`.
    Run(Run),
}

/// Code to run in a sandbox for someone on Discord.
pub struct Run {
    pub code: String,
    /// Everyone in the channel sees the result, not only the caller.
    pub share: bool,
    /// The result replaces the message the "edit and run again" button is on.
    pub update: bool,
    /// Where the result goes: the application and this call's own token.
    pub app_id: String,
    pub token: String,
}

impl Run {
    /// What Discord is told at once: the answer is coming.
    pub fn ack(&self) -> Value {
        if self.update {
            json!({"type": 6})
        } else {
            json!({"type": 5, "data": {"flags": if self.share { 0 } else { EPHEMERAL }}})
        }
    }
}

/// When the sandboxes are all taken.
pub fn busy_reply() -> Value {
    note("Rove's server is busy right now. Try again in a minute.")
}

fn code_form(share: bool, code: &str) -> Value {
    let mut input = json!({"type": 4, "custom_id": "code", "style": 2, "label": "Luau", "required": true, "min_length": 1, "max_length": 3500,
        "placeholder": "print(\"hello from Rove\")"});
    if !code.is_empty() {
        input["value"] = json!(code);
    }
    modal(format!("run:new:{}", share as u8), "Run Luau in a sandbox", vec![input])
}

/// The result of a run, as a message. `lines` are `(level, text)`.
pub fn run_card(run: &Run, lines: &[(String, String)], failed: Option<&str>, took: Duration) -> Value {
    let mut out = String::new();
    let mut shown = 0;
    let mut bad = failed.is_some();
    for (level, text) in lines {
        let text = text.replace("```", "'''");
        let line = match level.as_str() {
            "error" => {
                bad = true;
                // The first line says what went wrong; the traceback is noise here.
                format!("error: {}", text.lines().next().unwrap_or("").trim_start_matches("runtime error: ").replace("persistent-source:", "line "))
            }
            "warn" => format!("warn: {text}"),
            "result" => format!("= {text}"),
            "notice" => format!("({text})"),
            _ => text,
        };
        if out.chars().count() + line.chars().count() > 3300 || shown >= 60 {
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
        (Some(why), _) => why.to_owned(),
        (None, true) => "It ran and printed nothing in the first few seconds.".to_owned(),
        (None, false) => format!("```\n{}```", out),
    };
    let whole = run.code.chars().count() <= 950 && !run.code.contains("```");
    let mut buttons = vec![];
    if whole {
        buttons.push(button("Edit and run again", format!("run:edit:{}", run.share as u8), 2));
    }
    buttons.push(link("Docs", "https://docs.rove.wtf".to_owned()));
    json!({
        "content": "",
        "embeds": [{
            "title": if bad { "Ran with an error" } else { "Ran in a Rove sandbox" },
            "description": description,
            "color": if bad { RED } else { GREEN },
            "fields": [{"name": "Code", "value": format!("```lua\n{}\n```", clip(&run.code, 950).replace("```", "'''"))}],
            "footer": {"text": format!("{:.1} s · a fresh sandbox on Rove's own Luau, no Roblox connection", took.as_secs_f32())},
        }],
        "components": [{"type": 1, "components": buttons}],
        "allowed_mentions": {"parse": []},
    })
}

/// Puts a run's result where its "the answer is coming" was.
pub async fn run_finish(run: &Run, message: &Value) {
    let url = format!("{}/api/v10/webhooks/{}/{}/messages/@original", discord_base(), run.app_id, run.token);
    let _ = reqwest::Client::new().patch(url).header("user-agent", "DiscordBot (https://rove.wtf, 1)").json(message).timeout(Duration::from_secs(15)).send().await;
}

fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_owned();
    }
    format!("{}…", text.chars().take(max.saturating_sub(1)).collect::<String>().trim_end())
}

fn short(id: &str) -> &str {
    &id[id.len().saturating_sub(8)..]
}

/// Someone else's words shown to an admin: as plain text, so nothing in them
/// can pose as a link or as formatting.
fn fenced(text: &str, max: usize) -> String {
    format!("```\n{}\n```", clip(text, max).replace("```", "'''"))
}

fn quoted(text: &str, max: usize) -> String {
    let text = clip(text, max);
    if text.is_empty() {
        return "> (nothing written)".to_owned();
    }
    // Many short lines grow with the marks added here: keep the whole under
    // what Discord takes for one field (1024).
    clip(&text.lines().map(|line| format!("> {line}")).collect::<Vec<_>>().join("\n"), max.max(200) + 300)
}

fn state_of(state: &Value) -> (&'static str, u32) {
    match state.as_str().unwrap_or("new") {
        "seen" => ("seen", ACCENT),
        "working" => ("being fixed", AMBER),
        "fixed" => ("fixed", GREEN),
        "wontfix" => ("closed", GREY),
        "question" => ("Rove asked you something", AMBER),
        _ => ("waiting", GREY),
    }
}

fn when(at: &Value) -> String {
    format!("<t:{}:R>", at.as_u64().unwrap_or(0) / 1000)
}

/// A reply only the caller sees (or, with `update`, the message the button
/// or menu sits on, redrawn). Nothing the bot writes can ping anyone.
fn say(update: bool, mut data: Value) -> Value {
    data["allowed_mentions"] = json!({"parse": []});
    if !update {
        data["flags"] = json!(EPHEMERAL);
    }
    json!({"type": if update { 7 } else { 4 }, "data": data})
}

fn note(text: impl Into<String>) -> Value {
    say(false, json!({"content": text.into()}))
}

fn link(label: &str, url: String) -> Value {
    json!({"type": 2, "style": 5, "label": label, "url": url})
}

fn button(label: &str, id: String, style: u8) -> Value {
    json!({"type": 2, "style": style, "label": label, "custom_id": id})
}

fn modal(id: String, title: &str, inputs: Vec<Value>) -> Value {
    let rows: Vec<Value> = inputs.into_iter().map(|input| json!({"type": 1, "components": [input]})).collect();
    json!({"type": 9, "data": {"custom_id": id, "title": title, "components": rows}})
}

/// One ticket as its sender sees it (`t` is a ticket view).
fn ticket_card(t: &Value, heading: &str) -> Value {
    let id = t["id"].as_str().unwrap_or("");
    let (label, color) = state_of(&t["state"]);
    let priority = t["priority"].as_str().unwrap_or("low");
    let thread = t["thread"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let mut fields = vec![
        json!({"name": "Status", "value": label, "inline": true}),
        json!({"name": "Urgency", "value": priority, "inline": true}),
        json!({"name": "Sent", "value": when(&t["at"]), "inline": true}),
    ];
    for m in &thread[thread.len().saturating_sub(5)..] {
        let who = if m["from"] == "rove" { "Rove" } else { "You" };
        fields.push(json!({"name": format!("{who} · {}", when(&m["at"])), "value": quoted(m["text"].as_str().unwrap_or(""), 700)}));
    }
    let mut embed = json!({
        "title": format!("Report #{}", short(id)),
        "description": quoted(t["text"].as_str().unwrap_or(""), 900),
        "color": color,
        "fields": fields,
    });
    if thread.len() > 5 {
        embed["footer"] = json!({"text": format!("The last 5 of {} messages. The whole conversation is on the web.", thread.len())});
    }
    let urgency: Vec<Value> = QUEUES
        .iter()
        .rev()
        .map(|q| json!({"label": format!("Urgency: {q}"), "value": q, "default": *q == priority}))
        .collect();
    json!({
        "content": heading,
        "embeds": [embed],
        "components": [
            {"type": 1, "components": [
                button("Add a message", format!("tk:reply:{id}"), 1),
                button("Refresh", format!("tk:ref:{id}"), 2),
                button("All my reports", "tk:list".to_owned(), 2),
                link("Open on the web", format!("{}/report", site())),
            ]},
            {"type": 1, "components": [{"type": 3, "custom_id": format!("tk:pri:{id}"), "options": urgency}]},
        ],
    })
}

/// Every ticket of one account, newest first, with a menu to open one.
fn list_card(tickets: &[Value]) -> Value {
    if tickets.is_empty() {
        return json!({
            "content": "",
            "embeds": [{"title": "Your reports", "description": "Nothing here yet. Use **/report** to tell Rove what broke.", "color": ACCENT}],
            "components": [{"type": 1, "components": [link("Report on the web", format!("{}/report", site()))]}],
        });
    }
    let open = tickets.iter().filter(|t| !matches!(t["state"].as_str(), Some("fixed" | "wontfix"))).count();
    let lines: Vec<String> = tickets
        .iter()
        .take(12)
        .map(|t| {
            let (label, _) = state_of(&t["state"]);
            let first = t["text"].as_str().unwrap_or("").lines().next().unwrap_or("");
            format!("`#{}` **{label}** · {} · {}\n{}", short(t["id"].as_str().unwrap_or("")), t["priority"].as_str().unwrap_or("low"), when(&t["at"]), quoted(first, 110))
        })
        .collect();
    let options: Vec<Value> = tickets
        .iter()
        .take(25)
        .map(|t| {
            let (label, _) = state_of(&t["state"]);
            let first = clip(t["text"].as_str().unwrap_or("").lines().next().unwrap_or(""), 90);
            json!({
                "label": if first.is_empty() { "(nothing written)".to_owned() } else { first },
                "value": t["id"],
                "description": format!("{label} · #{}", short(t["id"].as_str().unwrap_or(""))),
            })
        })
        .collect();
    let mut embed = json!({
        "title": "Your reports",
        "description": lines.join("\n\n"),
        "color": ACCENT,
        "footer": {"text": format!("{open} open · {} closed", tickets.len() - open)},
    });
    if tickets.len() > 12 {
        embed["footer"]["text"] = json!(format!("{open} open · {} closed · the newest 12 are shown, the menu has 25", tickets.len() - open));
    }
    json!({
        "content": "",
        "embeds": [embed],
        "components": [
            {"type": 1, "components": [{"type": 3, "custom_id": "tk:open", "placeholder": "Open a report", "options": options}]},
            {"type": 1, "components": [link("Open on the web", format!("{}/report", site()))]},
        ],
    })
}

/// A report as the admins' channel shows it (`r` is a row of `list`).
fn feed_card(r: &Value, heading: &str) -> Value {
    let id = r["id"].as_str().unwrap_or("");
    let (label, color) = state_of(&r["status"]["state"]);
    let priority = r["priority"].as_str().unwrap_or("low");
    let from = match (r["discord"]["id"].as_str(), r["discord"]["name"].as_str()) {
        (Some(id), Some(name)) => format!("{} (<@{id}>)", clip(name, 64).replace(['`', '*', '_', '~', '|', '<', '>', '[', ']', '(', ')'], "")),
        _ => "someone not signed in".to_owned(),
    };
    let mut fields = vec![
        json!({"name": "From", "value": from, "inline": true}),
        json!({"name": "Urgency", "value": priority, "inline": true}),
        json!({"name": "Status", "value": if label == "Rove asked you something" { "question asked" } else { label }, "inline": true}),
    ];
    if let Some(by) = r["status"]["by_name"].as_str() {
        fields.push(json!({"name": "Status set by", "value": clip(by, 64), "inline": true}));
    }
    let thread = r["thread"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    for m in &thread[thread.len().saturating_sub(3)..] {
        let who = if m["from"] == "rove" { "Rove" } else { "Sender" };
        fields.push(json!({"name": format!("{who} · {}", when(&m["at"])), "value": fenced(m["text"].as_str().unwrap_or(""), 600)}));
    }
    json!({
        "content": heading,
        "embeds": [{
            "title": format!("Report #{}", short(id)),
            "description": fenced(r["text"].as_str().unwrap_or(""), 1500),
            "color": if priority == "high" && !matches!(r["status"]["state"].as_str(), Some("fixed" | "wontfix")) { RED } else { color },
            "fields": fields,
            "footer": {"text": "Only Rove's admins can use these buttons. The text above was written by the sender."},
        }],
        "components": [{"type": 1, "components": [
            button("Seen", format!("ad:st:{id}:seen"), 2),
            button("Being fixed", format!("ad:st:{id}:working"), 2),
            button("Fixed", format!("ad:st:{id}:fixed"), 3),
            button("Reply", format!("ad:reply:{id}"), 1),
            link("Reports page", format!("{}/reports", site())),
        ]}],
        "allowed_mentions": {"parse": []},
    })
}

/// The answer to `/status`.
pub fn status_reply(clients: usize, max: usize) -> Value {
    let busy = if clients >= max { "Rove is up, and full right now: every client slot is in use." } else { "Rove is up." };
    say(false, json!({
        "embeds": [{
            "title": busy,
            "description": format!("**{clients}** of **{max}** clients are running on the web version right now."),
            "color": if clients >= max { AMBER } else { GREEN },
        }],
        "components": [{"type": 1, "components": [link("Open Rove", site()), link("Report a bug", format!("{}/report", site()))]}],
    }))
}

fn about_reply() -> Value {
    say(false, json!({
        "embeds": [{
            "title": "Rove",
            "description": "Rove joins Roblox games without the Roblox app and runs your scripts there. It works in the browser and as a desktop app.",
            "color": ACCENT,
            "fields": [
                {"name": "/report", "value": "Tell Rove what broke. It becomes a ticket, and you get a message here when Rove answers."},
                {"name": "/tickets", "value": "Your reports: where each one stands, Rove's replies, and a button to add more."},
                {"name": "/run", "value": "Run Luau in a fresh Rove sandbox and see what it prints."},
                {"name": "/status", "value": "Whether Rove is up and how busy it is."},
            ],
        }],
        "components": [{"type": 1, "components": [
            link("Open Rove", site()),
            link("Docs", "https://docs.rove.wtf".to_owned()),
            link("Report on the web", format!("{}/report", site())),
        ]}],
    }))
}

/// Who a call is from. Discord puts the account under `member` in a server
/// and at the top level elsewhere.
fn caller(i: &Value) -> Option<DiscordUser> {
    let user = if i["member"]["user"].is_object() { &i["member"]["user"] } else { &i["user"] };
    let id = user["id"].as_str().filter(|id| snowflake(id))?;
    if user["bot"] == true {
        return None;
    }
    let name = user["global_name"].as_str().filter(|n| !n.is_empty()).or(user["username"].as_str()).unwrap_or("someone");
    Some(DiscordUser { id: id.to_owned(), name: name.chars().take(64).collect(), avatar: user["avatar"].as_str().unwrap_or("").chars().take(64).collect() })
}

/// The limits elsewhere count per IP address. A Discord account gets an
/// address of its own (in a range nothing real uses), so each account has
/// its own allowance and none can use up another's.
fn address_of(id: &str) -> IpAddr {
    let hash = Sha256::digest(format!("rove-discord-account:{id}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash[..16]);
    bytes[0] = 0xfd;
    IpAddr::V6(std::net::Ipv6Addr::from(bytes))
}

/// The text boxes of a submitted form, by their ids.
fn inputs(value: &Value, out: &mut HashMap<String, String>) {
    match value {
        Value::Array(items) => items.iter().for_each(|item| inputs(item, out)),
        Value::Object(map) => {
            if let (Some(id), Some(text)) = (map.get("custom_id").and_then(Value::as_str), map.get("value").and_then(Value::as_str)) {
                out.insert(id.to_owned(), text.to_owned());
            }
            map.values().filter(|v| v.is_array() || v.is_object()).for_each(|v| inputs(v, out));
        }
        _ => {}
    }
}

/// Which running copy sends the bot's own messages: the one started last.
/// It writes its start time and a heartbeat to `bot-leader.json`; an older
/// copy steps back while that heartbeat is fresh, and takes over if it stops.
static STARTED: OnceLock<u64> = OnceLock::new();

impl Reports {
    /// Answers one call from Discord. `None`: the signature is wrong (the
    /// caller answers 401, which is also how Discord checks the address).
    pub fn interaction(&self, signature: &str, timestamp: &str, body: &[u8]) -> Option<Outcome> {
        let s = self.settings();
        if !s.bot_enabled() || !signature_ok(&s.bot_public_key, signature, timestamp, body) {
            return None;
        }
        let i: Value = serde_json::from_slice(body).ok()?;
        if i["type"] == 1 {
            return Some(Outcome::Reply(json!({"type": 1})));
        }
        let Some(user) = caller(&i) else { return Some(Outcome::Reply(note("That only works for people."))) };
        let custom = i["data"]["custom_id"].as_str().unwrap_or("");
        Some(match i["type"].as_u64() {
            Some(2) if i["data"]["name"] == "run" => {
                let option = |name: &str| i["data"]["options"].as_array().into_iter().flatten().find(|o| o["name"] == name).map(|o| &o["value"]);
                let share = option("share").and_then(Value::as_bool).unwrap_or(false);
                match option("code").and_then(Value::as_str).map(str::trim).filter(|code| !code.is_empty()) {
                    Some(code) => self.run(&i, &user, code, share, false),
                    None => Outcome::Reply(code_form(share, "")),
                }
            }
            Some(2) => self.command(&i, &user),
            // "Edit and run again": the form again, with the code the message shows.
            Some(3) if custom.starts_with("run:edit:") => {
                let shown = i["message"]["embeds"][0]["fields"][0]["value"].as_str().unwrap_or("");
                let code = shown.strip_prefix("```lua\n").and_then(|c| c.strip_suffix("\n```")).unwrap_or("");
                Outcome::Reply(code_form(custom.ends_with('1'), code))
            }
            Some(3) => Outcome::Reply(self.component(&s, &i, &user)),
            Some(5) if custom.starts_with("run:new:") => {
                let mut fields = HashMap::new();
                inputs(&i["data"]["components"], &mut fields);
                let code = fields.get("code").map(|c| c.trim().to_owned()).unwrap_or_default();
                if code.is_empty() {
                    Outcome::Reply(note("There was no code to run."))
                } else {
                    self.run(&i, &user, &code, custom.ends_with('1'), i["message"].is_object())
                }
            }
            Some(5) => Outcome::Reply(self.form(&s, &i, &user)),
            _ => Outcome::Reply(note("Rove doesn't know that one yet.")),
        })
    }

    /// A run someone asked for, if they have runs left: 8 per account per
    /// 10 minutes.
    fn run(&self, i: &Value, user: &DiscordUser, code: &str, share: bool, update: bool) -> Outcome {
        let token_ok = |t: &&str| !t.is_empty() && t.len() <= 400 && t.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
        let (Some(app_id), Some(token)) = (i["application_id"].as_str().filter(|id| snowflake(id)), i["token"].as_str().filter(token_ok)) else {
            return Outcome::Reply(note("Discord didn't say where to send the result. Try again."));
        };
        if code.len() > 16_000 {
            return Outcome::Reply(note("That's too much code for one run."));
        }
        let address = address_of(&user.id);
        if recent(&self.runs, address, Duration::from_secs(600)) >= 8 {
            return Outcome::Reply(note("That's a lot of runs. Try again in a few minutes, or use the sandbox on play.rove.wtf."));
        }
        note_use(&self.runs, address);
        Outcome::Run(Run { code: code.to_owned(), share, update, app_id: app_id.to_owned(), token: token.to_owned() })
    }

    fn command(&self, i: &Value, user: &DiscordUser) -> Outcome {
        let option = |name: &str| {
            i["data"]["options"].as_array().into_iter().flatten().find(|o| o["name"] == name).and_then(|o| o["value"].as_str()).unwrap_or("")
        };
        Outcome::Reply(match i["data"]["name"].as_str().unwrap_or("") {
            "report" => {
                let kind = KINDS.iter().find(|(value, _)| *value == option("about")).map(|(value, _)| *value).unwrap_or("any");
                let urgency = priority_of(&json!(option("urgency"))).unwrap_or("low");
                modal(
                    format!("rp:new:{kind}:{urgency}"),
                    "Report a bug",
                    vec![
                        json!({"type": 4, "custom_id": "game", "style": 1, "label": "Which game? (optional)", "required": false, "max_length": 120, "placeholder": "A name or a link"}),
                        json!({"type": 4, "custom_id": "text", "style": 2, "label": "What happened?", "required": true, "min_length": 10, "max_length": 3500,
                            "placeholder": "What you did, what you expected, what happened. Never paste a cookie or password."}),
                    ],
                )
            }
            "tickets" => self.list_reply(user, false),
            "status" => return Outcome::Status,
            "rove" => about_reply(),
            _ => note("Rove doesn't know that command yet."),
        })
    }

    fn list_reply(&self, user: &DiscordUser, update: bool) -> Value {
        let token = self.discord_session(user, "bot");
        match self.tickets(address_of(&user.id), &json!([]), &token) {
            Ok(list) => {
                let mut tickets = list.as_array().cloned().unwrap_or_default();
                tickets.sort_by_key(|t| std::cmp::Reverse(t["at"].as_u64().unwrap_or(0)));
                say(update, list_card(&tickets))
            }
            Err(e) => note(e),
        }
    }

    /// One of the caller's own tickets, drawn.
    fn ticket_reply(&self, user: &DiscordUser, id: &str, update: bool, heading: &str) -> Value {
        let token = self.discord_session(user, "bot");
        match self.find_with_key(id, "", &token) {
            Some((queue, path, report)) => say(update, ticket_card(&Self::ticket_view(queue, &path, &report), heading)),
            None => note("That report isn't here any more."),
        }
    }

    /// A report as the owner sees it, or `None`.
    fn full(&self, id: &str) -> Option<Value> {
        let (queue, path) = self.find(id)?;
        let mut report = read_json(&path)?;
        normalize(&mut report, queue);
        report["status"] = read_status(&path);
        report["thread"] = json!(read_thread(&path));
        Some(report)
    }

    fn component(&self, s: &Settings, i: &Value, user: &DiscordUser) -> Value {
        let custom = i["data"]["custom_id"].as_str().unwrap_or("");
        let parts: Vec<&str> = custom.split(':').collect();
        let picked = i["data"]["values"][0].as_str().unwrap_or("");
        match parts.as_slice() {
            ["tk", "list"] => self.list_reply(user, true),
            ["tk", "open"] => self.ticket_reply(user, picked, true, ""),
            ["tk", "ref", id] => self.ticket_reply(user, id, true, ""),
            // From a message the bot sent on its own: answer privately.
            ["tk", "view", id] => self.ticket_reply(user, id, false, ""),
            ["tk", "reply", id] => {
                let token = self.discord_session(user, "bot");
                if self.find_with_key(id, "", &token).is_none() {
                    return note("That report isn't here any more.");
                }
                modal(
                    format!("tk:msg:{id}"),
                    "Add a message",
                    vec![json!({"type": 4, "custom_id": "text", "style": 2, "label": "Your message", "required": true, "min_length": 1, "max_length": 3500,
                        "placeholder": "More details, or an answer to Rove's question. Never paste a cookie or password."})],
                )
            }
            ["tk", "pri", id] => {
                let token = self.discord_session(user, "bot");
                match self.ticket_priority(address_of(&user.id), id, "", &token, &json!(picked)) {
                    Ok(view) => say(true, ticket_card(&view, "")),
                    Err(e) => note(e),
                }
            }
            ["ad", "st", id, state] => {
                if !s.admin_ids.contains(&user.id) {
                    return note("Only Rove's admins can do that.");
                }
                match self.admin_state(id, state, user) {
                    Ok(()) => self.full(id).map(|r| say(true, feed_card(&r, ""))).unwrap_or_else(|| note("That report isn't here any more.")),
                    Err(e) => note(e),
                }
            }
            ["ad", "reply", id] => {
                if !s.admin_ids.contains(&user.id) {
                    return note("Only Rove's admins can do that.");
                }
                if self.find(id).is_none() {
                    return note("That report isn't here any more.");
                }
                modal(
                    format!("ad:msg:{id}"),
                    "Reply as Rove",
                    vec![json!({"type": 4, "custom_id": "text", "style": 2, "label": "Your reply (the sender sees it as Rove)", "required": true, "min_length": 1, "max_length": 3500})],
                )
            }
            _ => note("That button is from an older version of the bot. Try the command again."),
        }
    }

    fn form(&self, s: &Settings, i: &Value, user: &DiscordUser) -> Value {
        let custom = i["data"]["custom_id"].as_str().unwrap_or("");
        let parts: Vec<&str> = custom.split(':').collect();
        let mut fields = HashMap::new();
        inputs(&i["data"]["components"], &mut fields);
        let text = fields.get("text").map(|t| t.trim()).unwrap_or("");
        // A form opened from a button redraws the message the button is on.
        let update = i["message"].is_object();
        let token = self.discord_session(user, "bot");
        match parts.as_slice() {
            ["rp", "new", kind, urgency] => {
                let game = fields.get("game").map(|g| clip(g, 120)).unwrap_or_default();
                let label = KINDS.iter().find(|(value, _)| value == kind).map(|(_, label)| *label);
                let head = match (label, game.is_empty()) {
                    (Some(label), false) => format!("[{label} · {game}] "),
                    (Some(label), true) => format!("[{label}] "),
                    (None, false) => format!("[{game}] "),
                    (None, true) => String::new(),
                };
                let body = json!({
                    "text": format!("{head}{text}"),
                    "priority": urgency,
                    "discord": token,
                    "context": {"from": "discord bot", "kind": kind, "game": game},
                });
                match self.submit(address_of(&user.id), false, &body) {
                    Ok(sent) => self.ticket_reply(user, sent["id"].as_str().unwrap_or(""), false, "Sent. Thanks. Rove will message you here when there's an answer, and **/tickets** shows it any time."),
                    Err(e) => note(e),
                }
            }
            ["tk", "msg", id] => match self.ticket_message(address_of(&user.id), id, "", &token, text) {
                Ok(view) => say(update, ticket_card(&view, if update { "" } else { "Added." })),
                Err(e) => note(e),
            },
            ["ad", "msg", id] => {
                if !s.admin_ids.contains(&user.id) {
                    return note("Only Rove's admins can do that.");
                }
                match self.admin_reply(id, text, user) {
                    Ok(()) => match self.full(id) {
                        Some(r) if update => say(true, feed_card(&r, "")),
                        _ => note("Sent."),
                    },
                    Err(e) => note(e),
                }
            }
            _ => note("That form is from an older version of the bot. Try the command again."),
        }
    }

    /// An admin's reply from Discord: shown to the sender as from Rove.
    /// Marked `by: "admin"` with who wrote it; never the owner's instruction.
    fn admin_reply(&self, id: &str, text: &str, admin: &DiscordUser) -> Result<(), String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("Write a reply first".into());
        }
        let (queue, path) = self.find(id).ok_or("That report isn't here any more.")?;
        let mut report = read_json(&path).ok_or("Unreadable report")?;
        normalize(&mut report, queue);
        if report["origin"] == "owner" {
            return Err("That one is the owner's own note; answer it on the reports page.".into());
        }
        if read_thread(&path).len() >= MAX_THREAD_MESSAGES {
            return Err("This report has a lot of messages already.".into());
        }
        self.append(&path, &json!({
            "at": now_ms(), "from": "rove", "by": "admin",
            "admin": {"id": admin.id, "name": admin.name},
            "text": text.chars().take(MAX_MESSAGE_CHARS).collect::<String>(),
        }))
    }

    /// An admin sets where a ticket stands. A note written for the owner
    /// stays as it was.
    fn admin_state(&self, id: &str, state: &str, admin: &DiscordUser) -> Result<(), String> {
        if !matches!(state, "seen" | "working" | "fixed") {
            return Err("Unknown status".into());
        }
        let (_, path) = self.find(id).ok_or("That report isn't here any more.")?;
        let _guard = self.files.lock().unwrap();
        let mut status = read_status(&path);
        status["state"] = json!(state);
        status["at"] = json!(now_ms());
        status["by"] = json!(format!("discord:{}", admin.id));
        status["by_name"] = json!(admin.name);
        let target = status_path(&path);
        let tmp = target.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(&status).map_err(|e| e.to_string())?).map_err(|_| "Couldn't save the status".to_owned())?;
        std::fs::rename(&tmp, &target).map_err(|_| "Couldn't save the status".to_owned())
    }

    /// True in the one running copy that should send the bot's own messages.
    fn bot_leader(&self) -> bool {
        let mine = *STARTED.get_or_init(now_ms);
        let path = self.dir.join("bot-leader.json");
        let now = now_ms();
        if let Some(current) = read_json(&path) {
            let (started, beat) = (current["started"].as_u64().unwrap_or(0), current["beat"].as_u64().unwrap_or(0));
            if started > mine && now.saturating_sub(beat) < 90_000 {
                return false;
            }
        }
        let tmp = self.dir.join(format!("bot-leader.{mine}.tmp"));
        std::fs::write(&tmp, json!({"started": mine, "beat": now}).to_string()).is_ok() && std::fs::rename(&tmp, &path).is_ok()
    }

    /// Saves what the owner entered for the bot and sets it up at Discord:
    /// reads the application, registers the commands, points the
    /// interactions address here. Returns notes about anything left to do
    /// by hand. `base` is this server's address as Discord reaches it.
    pub async fn bot_save(&self, body: &Value, base: &str) -> Result<Vec<String>, String> {
        let mut s = self.settings();
        let mut notes = Vec::new();
        if body["bot_clear"] == true {
            (s.bot_token, s.bot_app_id, s.bot_public_key, s.bot_name, s.feed_channel, s.bot_endpoint_set) = Default::default();
            self.settings_write(&s)?;
            return Ok(notes);
        }
        let token = body["bot_token"].as_str().map(str::trim).unwrap_or("");
        if !token.is_empty() {
            if !(50..=120).contains(&token.len()) || !token.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')) {
                return Err("That doesn't look like a bot token. It's on your Discord application's Bot tab (Reset Token).".into());
            }
            let app = api(token, reqwest::Method::GET, "/applications/@me", None).await.map_err(|(status, _)| match status {
                401 => "Discord refused that bot token. Copy it again from the Bot tab (Reset Token).".to_owned(),
                0 => "Couldn't reach Discord".to_owned(),
                _ => "Discord wouldn't say which application that token belongs to".to_owned(),
            })?;
            let (Some(id), Some(key)) = (app["id"].as_str().filter(|id| snowflake(id)), app["verify_key"].as_str().filter(|k| k.len() == 64 && unhex(k).is_some())) else {
                return Err("Discord sent an unreadable reply about that application".into());
            };
            s.bot_token = token.to_owned();
            s.bot_app_id = id.to_owned();
            s.bot_public_key = key.to_ascii_lowercase();
            s.bot_name = app["bot"]["username"].as_str().or(app["name"].as_str()).unwrap_or("the bot").chars().take(64).collect();
            s.bot_endpoint_set = false;
        }
        let old_feed = s.feed_channel.clone();
        if let Some(channel) = body["feed_channel"].as_str() {
            let channel = channel.trim();
            if !channel.is_empty() && !snowflake(channel) {
                return Err("The channel is a long number: in Discord, right-click the channel and Copy Channel ID (Developer Mode must be on).".into());
            }
            s.feed_channel = channel.to_owned();
        }
        if s.bot_token.is_empty() {
            return Err("Paste the bot token first".into());
        }
        // Saved before anything else: Discord checks the address while the
        // request that sets it is still running, and that check needs the key.
        self.settings_write(&s)?;
        if !token.is_empty() || body["again"] == true {
            let path = format!("/applications/{}/commands", s.bot_app_id);
            let mut registered = api(&s.bot_token, reqwest::Method::PUT, &path, Some(&commands(true))).await;
            if registered.is_err() {
                registered = api(&s.bot_token, reqwest::Method::PUT, &path, Some(&commands(false))).await;
            }
            if registered.is_err() {
                notes.push("Discord didn't take the slash commands. Save again in a minute.".to_owned());
            }
            let address = format!("{base}/api/discord/interactions");
            match api(&s.bot_token, reqwest::Method::PATCH, "/applications/@me", Some(&json!({"interactions_endpoint_url": address}))).await {
                Ok(_) => s.bot_endpoint_set = true,
                Err(_) => {
                    s.bot_endpoint_set = false;
                    notes.push(format!("Discord didn't accept the address automatically. On the application's General Information tab, set Interactions Endpoint URL to {address} and save."));
                }
            }
            self.settings_write(&s)?;
        }
        if !s.feed_channel.is_empty() && (s.feed_channel != old_feed || body["again"] == true) {
            let hello = json!({"content": "Rove's new reports will show up in this channel.", "allowed_mentions": {"parse": []}});
            if api(&s.bot_token, reqwest::Method::POST, &format!("/channels/{}/messages", s.feed_channel), Some(&hello)).await.is_err() {
                notes.push("The bot can't write in that channel yet. Add the bot to the server (the invite link below) and let it see and write in the channel, then save again.".to_owned());
            }
        }
        Ok(notes)
    }

    /// One pass of what the bot does on its own: posts new reports and new
    /// messages from senders to the admins' channel, and tells a sender on
    /// Discord when Rove answered or the status changed. Called every few
    /// seconds; only one running copy does the work, and nothing is sent
    /// twice (what was sent is kept in `bot-state.json`).
    pub async fn bot_tick(&self) {
        let s = self.settings();
        if !s.bot_enabled() || !self.bot_leader() {
            return;
        }
        let started = now_ms();
        let state_path = self.dir.join("bot-state.json");
        let state = read_json(&state_path).unwrap_or(Value::Null);
        let save = |since: u64, done: &[String]| {
            let tmp = state_path.with_extension("json.tmp");
            let keep = &done[done.len().saturating_sub(600)..];
            if std::fs::write(&tmp, json!({"since": since, "done": keep}).to_string()).is_ok() {
                let _ = std::fs::rename(&tmp, &state_path);
            }
        };
        // The first pass only marks the starting point: nothing old is sent.
        let Some(since) = state["since"].as_u64() else { return save(started, &[]) };
        let since = since.max(started.saturating_sub(24 * 3600 * 1000));
        let mut done: Vec<String> = state["done"].as_array().into_iter().flatten().filter_map(|k| k.as_str().map(str::to_owned)).collect();
        let fresh = |at: &Value, key: &str, done: &[String]| at.as_u64().is_some_and(|at| at > since) && !done.iter().any(|k| k == key);

        // (when, what was covered, where to, the message)
        enum To { Channel(String), Person(String) }
        let mut queue: Vec<(u64, Vec<String>, To, Value)> = Vec::new();
        for r in self.list().as_array().into_iter().flatten() {
            let id = r["id"].as_str().unwrap_or("");
            if r["origin"] == "owner" || id.is_empty() {
                continue;
            }
            let thread = r["thread"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            if !s.feed_channel.is_empty() {
                let key = format!("new:{id}");
                if fresh(&r["at"], &key, &done) {
                    queue.push((r["at"].as_u64().unwrap_or(0), vec![key], To::Channel(s.feed_channel.clone()), feed_card(r, "New report")));
                } else if let Some(m) = thread.iter().rev().find(|m| m["from"] == "reporter") {
                    let key = format!("msg:{id}:{}", m["at"]);
                    if fresh(&m["at"], &key, &done) {
                        queue.push((m["at"].as_u64().unwrap_or(0), vec![key], To::Channel(s.feed_channel.clone()), feed_card(r, "The sender wrote again")));
                    }
                }
            }
            // The sender, if the ticket belongs to a Discord account.
            let Some(sender) = r["discord"]["id"].as_str().filter(|id| snowflake(id)) else { continue };
            let mut keys = Vec::new();
            let mut at = 0;
            let mut replied = false;
            for m in thread.iter().filter(|m| m["from"] == "rove") {
                let key = format!("reply:{id}:{}", m["at"]);
                if fresh(&m["at"], &key, &done) {
                    at = at.max(m["at"].as_u64().unwrap_or(0));
                    keys.push(key);
                    replied = true;
                }
            }
            let status = &r["status"];
            let mut moved = None;
            if matches!(status["state"].as_str(), Some("working" | "fixed" | "wontfix" | "question")) {
                let key = format!("state:{id}:{}:{}", status["state"].as_str().unwrap_or(""), status["at"]);
                if fresh(&status["at"], &key, &done) {
                    at = at.max(status["at"].as_u64().unwrap_or(0));
                    keys.push(key);
                    moved = Some(state_of(&status["state"]).0);
                }
            }
            if keys.is_empty() {
                continue;
            }
            let heading = match (replied, moved) {
                (true, _) => format!("Rove replied to your report `#{}`.", short(id)),
                (false, Some("Rove asked you something")) => format!("Rove has a question about your report `#{}`.", short(id)),
                (false, Some(label)) => format!("Your report `#{}` is now **{label}**.", short(id)),
                (false, None) => continue,
            };
            let Some((q, path)) = self.find(id) else { continue };
            let mut card = ticket_card(&Self::ticket_view(q, &path, r), &heading);
            card["allowed_mentions"] = json!({"parse": []});
            queue.push((at, keys, To::Person(sender.to_owned()), card));
        }
        queue.sort_by_key(|item| item.0);
        let mut left: Option<u64> = None;
        for (n, (at, keys, to, message)) in queue.into_iter().enumerate() {
            if n >= MAX_SENDS {
                left = Some(left.map_or(at, |l: u64| l.min(at)));
                continue;
            }
            let sent = match &to {
                To::Channel(channel) => api(&s.bot_token, reqwest::Method::POST, &format!("/channels/{channel}/messages"), Some(&message)).await.map(|_| ()),
                To::Person(person) => match api(&s.bot_token, reqwest::Method::POST, "/users/@me/channels", Some(&json!({"recipient_id": person}))).await {
                    Ok(channel) => match channel["id"].as_str().filter(|id| snowflake(id)) {
                        Some(channel) => api(&s.bot_token, reqwest::Method::POST, &format!("/channels/{channel}/messages"), Some(&message)).await.map(|_| ()),
                        None => Err((400, String::new())),
                    },
                    Err(e) => Err(e),
                },
            };
            match sent {
                // Sent, or Discord said no for good (the person takes no
                // messages from the bot, the channel is gone): don't retry.
                Ok(()) | Err((400..=428 | 430..=499, _)) => done.extend(keys),
                // Busy or unreachable: this one and the rest wait for the next pass.
                Err(_) => {
                    left = Some(left.map_or(at, |l: u64| l.min(at)));
                    break;
                }
            }
        }
        // A minute of overlap covers clocks that differ a little between the
        // machines that write tickets; `done` keeps that from sending twice.
        save(left.map_or(started.saturating_sub(60_000), |at| at.saturating_sub(1).min(started.saturating_sub(60_000))), &done);
    }
}

/// One call to Discord as the bot. `Err((status, text))`; status 0 means
/// Discord couldn't be reached.
async fn api(token: &str, method: reqwest::Method, path: &str, body: Option<&Value>) -> Result<Value, (u16, String)> {
    let mut request = reqwest::Client::new()
        .request(method, format!("{}/api/v10{path}", discord_base()))
        .header("authorization", format!("Bot {token}"))
        .header("user-agent", "DiscordBot (https://rove.wtf, 1)")
        .timeout(Duration::from_secs(15));
    if let Some(body) = body {
        request = request.json(body);
    }
    let reply = request.send().await.map_err(|_| (0, String::new()))?;
    let status = reply.status().as_u16();
    let text = reply.text().await.unwrap_or_default();
    if (200..300).contains(&status) {
        Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
    } else {
        Err((status, text.chars().take(300).collect()))
    }
}
