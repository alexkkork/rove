//! What the bot does on its own, in the leader only (the newest running copy
//! of rove-web): alerts when a client dies or is kicked, scheduled tasks,
//! and the status cards of reports filed in servers that set a reports
//! channel. Everything it needs is on disk, so a new leader after a rolling
//! deploy picks up where the old one stopped; a schedule's next run is saved
//! before the task starts, so two copies never run it twice.
use super::*;
use reports::discord::DiscordUser;
use std::sync::atomic::AtomicBool;
use tools::{ToolHost, Tools};
use ui::{button, clip, embed, message, plain, row};

/// Sends someone an alert where they want alerts: a DM, or (if they chose
/// it and that server set one) the server's alerts channel, mentioning them.
pub async fn alert(app: &Arc<App>, user: &str, mut msg: Value) {
    let token = app.reports.settings().bot_token;
    if token.is_empty() {
        return;
    }
    let s = app.bot.user_settings(user);
    if s["where"] == "server" {
        if let Some(channel) = s["guild"].as_str().and_then(|g| app.bot.guild(g)["alerts_channel"].as_str().map(str::to_owned)) {
            let mut m = msg.clone();
            m["content"] = json!(format!("<@{user}>"));
            m["allowed_mentions"] = json!({"users": [user]});
            if rest::post(&token, &channel, &m).await.is_ok() {
                return;
            }
        }
    }
    msg["allowed_mentions"] = json!({"parse": []});
    let _ = rest::dm(&token, user, &ui::clean(msg, &[token.as_str()])).await;
}

/// Is this client's end something to tell its owner about? `Some("died")`,
/// `Some("kicked")`, or None for a normal leave or an automatic rejoin.
pub fn classify_end(before: Option<&Value>, now: &Value) -> Option<&'static str> {
    if now["ended_at"].is_null() || now["sandbox"] == true || !now["rejoin_at"].is_null() {
        return None;
    }
    // Only a change since the last look counts.
    if before.is_some_and(|b| !b["ended_at"].is_null()) {
        return None;
    }
    let reason = now["end_reason"].as_str().unwrap_or("").to_lowercase();
    if reason.contains("kick") || reason.contains("banned") || reason.contains("267") {
        return Some("kicked");
    }
    if now["failed"] == true {
        return Some("died");
    }
    None
}

fn alert_card(i: &Value, kind: &str) -> Value {
    let title = if kind == "kicked" { format!("{} was kicked", ui::client_name(i)) } else { format!("{} stopped", ui::client_name(i)) };
    let mut e = embed(&title, &format!("`#{}` in **{}**\n{}", i["id"], ui::game_name(i), plain(i["end_reason"].as_str().unwrap_or("No reason given."), 300)), RED);
    e["timestamp"] = json!(ui::iso_now());
    e["footer"] = json!({"text": "Turn these off with /alerts or /settings"});
    message(vec![e], vec![row(vec![button("Rejoin", format!("al:rejoin:{}", i["id"]), 1), button("My clients", "cl:ref:0", 2)])])
}

/// One pass. Called every 15 seconds; does nothing outside the leader.
pub async fn tick(app: &Arc<App>) {
    let s = app.reports.settings();
    if !s.bot_enabled() || !app.reports.bot_leader() {
        return;
    }
    let f = app.bot.features();
    if f.alerts {
        alerts(app).await;
    }
    if f.schedules {
        schedules(app).await;
    }
    guild_cards(app).await;
    tidy(app);
}

async fn alerts(app: &Arc<App>) {
    for (user, settings) in app.bot.all("users") {
        if settings["alerts"] != true {
            app.bot.seen.lock().unwrap().remove(&user);
            continue;
        }
        let Some(link) = app.bot.linked(&user) else { continue };
        let rove = SessionRove { app: app.clone(), sid: link.session, quiet: true };
        let list = match rove.call("instances_list", json!({})).await {
            Ok(v) => v.as_array().cloned().unwrap_or_default(),
            Err(e) if e == EXPIRED => {
                // The session ended: say so once if clients were running, and drop the link.
                let had = app.bot.seen.lock().unwrap().remove(&user).is_some_and(|m| m.values().any(|i| i["ended_at"].is_null()));
                app.bot.unlink(&user);
                if had && settings["events"]["died"] != false {
                    let msg = message(vec![embed("Your Rove session ended", "No Rove tab was open for a while, so Rove on the web closed your session and its clients. Open Rove (signed in with Discord) to start again.", GREY)], vec![row(vec![ui::link("Open Rove", link_url())])]);
                    alert(app, &user, msg).await;
                }
                continue;
            }
            Err(_) => continue,
        };
        let before = app.bot.seen.lock().unwrap().get(&user).cloned();
        let now: HashMap<u32, Value> = list.iter().filter_map(|i| Some((i["id"].as_u64()? as u32, i.clone()))).collect();
        if let Some(before) = before {
            for i in &list {
                let id = i["id"].as_u64().unwrap_or(0) as u32;
                // A client never seen before that is already over isn't news either.
                let Some(prev) = before.get(&id) else { continue };
                if let Some(kind) = classify_end(Some(prev), i) {
                    if settings["events"][kind] != false {
                        alert(app, &user, alert_card(i, kind)).await;
                    }
                }
            }
        }
        app.bot.seen.lock().unwrap().insert(user, now);
    }
}

/// When a schedule runs next: on its own rhythm, skipping runs it missed.
pub fn next_run(next: u64, every_s: u64, now: u64) -> u64 {
    let every = every_s.max(60) * 1000;
    if next > now {
        return next;
    }
    next + ((now - next) / every + 1) * every
}

async fn schedules(app: &Arc<App>) {
    let now = util::now_ms();
    for (id, mut s) in app.bot.all("schedules") {
        let next = s["next"].as_u64().unwrap_or(0);
        if next > now {
            continue;
        }
        // Saved first: another copy never runs the same turn.
        s["next"] = json!(next_run(next, s["every"].as_u64().unwrap_or(3600), now));
        if app.bot.write("schedules", &id, &s).is_err() {
            continue;
        }
        let app = app.clone();
        tokio::spawn(async move {
            let user = s["user"].as_str().unwrap_or("").to_owned();
            let result = run_schedule(&app, &s).await;
            let (text, notify) = match &result {
                Ok((text, notify)) => (text.clone(), *notify),
                Err(e) => (commands::friendly(e), s["last"]["result"].as_str() != Some(&commands::friendly(e))),
            };
            if let Some(mut saved) = app.bot.read("schedules", &id) {
                saved["last"] = json!({"at": util::now_ms(), "result": clip(&text, 200), "ok": result.is_ok()});
                saved["runs"] = json!(saved["runs"].as_u64().unwrap_or(0) + 1);
                let _ = app.bot.write("schedules", &id, &saved);
            }
            let settings = app.bot.user_settings(&user);
            if notify && settings["events"]["schedules"] != false && s["task"] != "ask" {
                let mut e = embed(&format!("Scheduled: {}", commands::schedule_label(&s)), &plain(&text, 1500), if result.is_ok() { AMBER } else { RED });
                e["footer"] = json!({"text": "/schedule list shows your tasks"});
                alert(&app, &user, message(vec![e], vec![])).await;
            }
        });
    }
}

struct Quiet;
impl ToolHost for Quiet {
    fn memory(&self) -> Vec<Value> {
        vec![]
    }
    fn set_memory(&self, _: &[Value]) -> Res<()> {
        Err("Not here".into())
    }
    fn report(&self, _: &str, _: &str) -> Res<String> {
        Err("Not here".into())
    }
    fn my_reports(&self) -> Res<Value> {
        Err("Not here".into())
    }
}

/// Runs one scheduled task. `Ok((what happened, worth a DM))`.
async fn run_schedule(app: &Arc<App>, s: &Value) -> Res<(String, bool)> {
    let user = s["user"].as_str().unwrap_or("");
    let Reach::Ready(rove) = reach(app, user).await else {
        return Err("Your Rove session isn't open, so the task couldn't run. It runs again on time once you open Rove.".into());
    };
    match s["task"].as_str() {
        Some("rejoin_dead") => {
            let tools = Tools::new(rove, Arc::new(Quiet), &format!("discord:{user}"), Arc::new(AtomicBool::new(false)));
            let list = tools.rove.call("instances_list", json!({})).await?;
            let dead: Vec<Value> = list
                .as_array()
                .into_iter()
                .flatten()
                .filter(|i| !i["ended_at"].is_null() && i["rejoin_at"].is_null() && i["sandbox"] != true && !i["account_id"].is_null() && i["private"] != true)
                .cloned()
                .collect();
            // The newest end per account: an account that already rejoined isn't dead.
            let running: HashSet<String> = list.as_array().into_iter().flatten().filter(|i| i["ended_at"].is_null()).filter_map(|i| i["account_id"].as_str().map(str::to_owned)).collect();
            let mut done = vec![];
            let mut seen = HashSet::new();
            for i in dead.iter().rev() {
                let account = i["account_id"].as_str().unwrap_or("").to_owned();
                if running.contains(&account) || !seen.insert(account) {
                    continue;
                }
                match tools.rejoin(i["id"].as_u64().unwrap_or(0), false).await {
                    Ok(_) => done.push(format!("{} into {}", ui::client_name(i), ui::game_name(i))),
                    Err(e) => done.push(format!("{}: {}", ui::client_name(i), commands::friendly(&e))),
                }
                if done.len() >= 8 {
                    break;
                }
            }
            if done.is_empty() {
                Ok(("Nothing to rejoin: every client is fine.".into(), false))
            } else {
                Ok((format!("Rejoined {}.", done.join(", ")), true))
            }
        }
        Some("run_script") => {
            let script = s["script"].as_str().unwrap_or("");
            let list = rove.call("instances_list", json!({})).await?;
            let ids: Vec<u64> = list.as_array().into_iter().flatten().filter(|i| i["ended_at"].is_null() && i["luau_ready"] == true && i["sandbox"] != true).filter_map(|i| i["id"].as_u64()).collect();
            if ids.is_empty() {
                return Ok(("No client was in a game, so nothing ran.".into(), false));
            }
            let tools = Tools::new(rove, Arc::new(Quiet), &format!("discord:{user}"), Arc::new(AtomicBool::new(false)));
            let out = tools::ToolRunner::run(&tools, "run_saved_script", &json!({"script_id": script, "client_ids": ids, "wait_seconds": 4})).await?;
            let printed = serde_json::from_str::<Value>(&out).ok().and_then(|v| v["output"].as_str().map(str::to_owned)).unwrap_or_default();
            Ok((format!("Ran in {} client{}. {}", ids.len(), if ids.len() == 1 { "" } else { "s" }, clip(&printed, 600)), true))
        }
        Some("ask") => {
            let token = app.reports.settings().bot_token;
            let channel = rest::dm_channel(&token, user).await.map_err(|_| "The bot can't DM you, so the answer had nowhere to go.".to_owned())?;
            let from = commands::AskFrom {
                user: DiscordUser { id: user.to_owned(), name: s["name"].as_str().unwrap_or("").to_owned(), avatar: String::new() },
                channel: format!("schedule-{}", s["id"].as_str().unwrap_or("")),
                guild: None,
                private: true,
                target: ui::Target::Message { channel, id: None, reply_to: None },
            };
            commands::start_job(app.clone(), from, s["prompt"].as_str().unwrap_or("").to_owned()).await;
            Ok(("Asked Rove AI; the answer is in your DMs.".into(), false))
        }
        _ => Err("Unknown task".into()),
    }
}

/// Status cards for reports filed in a server with a reports channel.
async fn guild_cards(app: &Arc<App>) {
    let token = app.reports.settings().bot_token;
    for (name, v) in app.bot.all("cards") {
        let ticket = v["ticket"].as_str().unwrap_or("").to_owned();
        let Some(state) = app.reports.public_state(&ticket) else {
            app.bot.remove("cards", &name);
            continue;
        };
        if let Some(ticket_id) = name.strip_prefix("pending-") {
            app.bot.remove("cards", &name);
            let Some(channel) = v["guild"].as_str().and_then(|g| app.bot.guild(g)["reports_channel"].as_str().map(str::to_owned)) else { continue };
            if let Ok(id) = rest::post(&token, &channel, &guild_card(&state, v["user"].as_str().unwrap_or(""))).await {
                let _ = app.bot.write("cards", &format!("card-{ticket_id}"), &json!({"ticket": ticket_id, "channel": channel, "message": id, "user": v["user"], "state": state["state"], "at": util::now_ms()}));
            }
            continue;
        }
        if state["state"] != v["state"] {
            let (channel, message_id) = (v["channel"].as_str().unwrap_or(""), v["message"].as_str().unwrap_or(""));
            let _ = rest::edit(&token, channel, message_id, &guild_card(&state, v["user"].as_str().unwrap_or(""))).await;
            let mut v = v.clone();
            v["state"] = state["state"].clone();
            let _ = app.bot.write("cards", &name, &v);
        }
        let old = util::now_ms().saturating_sub(v["at"].as_u64().unwrap_or(0)) > 30 * 86_400_000;
        if old || matches!(state["state"].as_str(), Some("fixed" | "wontfix")) && v["state"] == state["state"] {
            app.bot.remove("cards", &name);
        }
    }
}

/// A report's public card: who filed it, what it's about, where it stands.
/// Never the report's text.
pub fn guild_card(state: &Value, user: &str) -> Value {
    let (label, color) = match state["state"].as_str() {
        Some("seen") => ("seen", BLUE),
        Some("working") => ("being fixed", AMBER),
        Some("fixed") => ("fixed", GREEN),
        Some("wontfix") => ("closed", GREY),
        Some("question") => ("Rove asked a question", BLUE),
        _ => ("waiting", GREY),
    };
    let id = state["id"].as_str().unwrap_or("");
    let mut e = embed(&format!("Report #{}", &id[id.len().saturating_sub(8)..]), &format!("Filed by <@{user}>{}", state["kind"].as_str().map(|k| format!(" · about {}", plain(k, 40))).unwrap_or_default()), color);
    e["fields"] = json!([{"name": "Status", "value": label, "inline": true}, {"name": "Urgency", "value": state["priority"], "inline": true}]);
    e["footer"] = json!({"text": "Only the status is shown here. The sender follows it with /tickets."});
    message(vec![e], vec![])
}

/// Old claims, live-card marks and job files nobody needs any more.
fn tidy(app: &Arc<App>) {
    let now = std::time::SystemTime::now();
    for (folder, keep) in [("claims", 3600), ("live", 3600), ("jobs", 3 * 3600)] {
        let Ok(entries) = std::fs::read_dir(app.bot.dir.join(folder)) else { continue };
        for e in entries.flatten() {
            let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|age| age > Duration::from_secs(keep));
            if old {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}
