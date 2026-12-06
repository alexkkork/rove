//! Tests for the Discord bot: routing and permission gating, linking a
//! session, usage limits, never leaking secrets, the agent loop with a fake
//! rove.wtf and fake tools, the tools against a fake session, the gateway's
//! message rules, alerts and schedules, and the Discord HTTP side (rate
//! limits, expired tokens) against a stand-in Discord.
use super::*;
use agent::{Asker, End, Mark};
use futures::future::BoxFuture;
use reports::discord::DiscordUser;
use std::sync::atomic::AtomicBool;
use tools::{Risk, ToolHost, ToolRunner, Tools};
use ui::{Out, Target};

const ANA: &str = "323456789012345678";
const BEN: &str = "423456789012345678";
const ADMIN: &str = "523456789012345678";
const APP_ID: &str = "223456789012345678";

fn temp() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rove-bot-test-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A whole rove-web, without a listener: sessions, reports, the bot.
pub fn test_app() -> Arc<App> {
    let dir = temp();
    let reports = reports::Reports::for_tests(&dir.join("reports"));
    reports.set_test_bot(&"t".repeat(70), APP_ID, &"ab".repeat(32), &[ADMIN]);
    let bot = Bot::new(reports.dir());
    Arc::new(App {
        cfg: Config {
            keep_accounts: None,
            worker: "/nonexistent/rove-session-worker".into(),
            data_root: dir.join("run"),
            profile_root: dir.join("profiles"),
            log_root: dir.join("logs"),
            idle: Duration::from_secs(600),
            max_clients: 20,
            max_clients_per_session: 3,
            max_sessions: 300,
            max_sessions_per_ip: 4,
            max_accounts_per_session: 20,
            origins: vec![],
            peers: vec![],
            owner_vault: None,
        },
        rbx: Arc::new(Rbx::for_server()),
        cache: Mutex::new(HashMap::new()),
        pending: tokio::sync::Mutex::new(HashMap::new()),
        sessions: Mutex::new(HashMap::new()),
        created: Mutex::new(HashMap::new()),
        reports,
        bot,
        public_limit: PublicLimit::new(100),
        owner: None,
        owner_session: Mutex::new(None),
        api: api::Api::new(&dir.join("reports")),
    })
}

fn user(id: &str, name: &str) -> DiscordUser {
    DiscordUser { id: id.into(), name: name.into(), avatar: String::new() }
}

fn who(id: &str) -> Value {
    json!({"user": {"id": id, "username": "x", "global_name": "X"}})
}

fn command(id: &str, name: &str, options: Value) -> Value {
    json!({"type": 2, "member": who(id), "guild_id": "623456789012345678", "channel_id": "723456789012345678", "application_id": APP_ID, "token": "tok-en_1", "data": {"name": name, "options": options}})
}

fn press(id: &str, custom: &str, values: Value) -> Value {
    json!({"type": 3, "member": who(id), "channel_id": "723456789012345678", "application_id": APP_ID, "token": "tok-en_2", "message": {"id": "823456789012345678"}, "data": {"custom_id": custom, "values": values}})
}

async fn handle(app: &Arc<App>, i: Value) -> Value {
    let id = i["member"]["user"]["id"].as_str().unwrap().to_owned();
    commands::handle(app, i, user(&id, "X")).await
}

fn text_of(v: &Value) -> String {
    v.to_string()
}

/// Links `id` to a fresh session the way the web app does (discord_link).
fn linked_session(app: &Arc<App>, id: &str) -> Arc<Session> {
    let (s, _) = app.create_session("10.9.8.7".parse().unwrap(), None, None).unwrap();
    let token = app.reports.discord_session(&user(id, "Ana"), "web");
    assert_eq!(link_rpc(app, &s, &json!({"token": token}))["linked"], true);
    s
}

fn link_rpc(app: &Arc<App>, s: &Arc<Session>, args: &Value) -> Value {
    super::link_rpc(app, s, args).unwrap()
}

// ---------- linking ----------

#[tokio::test]
async fn a_session_is_linked_only_with_a_discord_sign_in_this_server_signed() {
    let app = test_app();
    let (s, _) = app.create_session("10.9.8.7".parse().unwrap(), None, None).unwrap();
    // No token, a forged one, or one minted for the bot itself: refused.
    assert!(super::link_rpc(&app, &s, &json!({})).is_err());
    assert!(super::link_rpc(&app, &s, &json!({"token": "abc.def"})).is_err());
    let bot_token = app.reports.discord_session(&user(ANA, "Ana"), "bot");
    assert!(super::link_rpc(&app, &s, &json!({"token": bot_token})).is_err(), "a token minted for the bot never links a session");
    assert!(app.bot.linked(ANA).is_none());
    // The web app's own sign-in links it.
    let web = app.reports.discord_session(&user(ANA, "Ana"), "web");
    let reply = super::link_rpc(&app, &s, &json!({"token": web})).unwrap();
    assert_eq!(reply["linked"], true);
    assert!(reply["bot"].as_str().unwrap().contains(APP_ID));
    assert_eq!(app.bot.linked(ANA).unwrap().session, s.id);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(app.bot.dir.join("links").join(format!("{ANA}.json"))).unwrap().permissions().mode() & 0o777, 0o600);
    // Unlinking from another session leaves the link alone; from this one it goes.
    let (other, _) = app.create_session("10.9.8.6".parse().unwrap(), None, None).unwrap();
    super::link_rpc(&app, &other, &json!({"token": web, "on": false})).unwrap();
    assert!(app.bot.linked(ANA).is_some());
    super::link_rpc(&app, &s, &json!({"token": web, "on": false})).unwrap();
    assert!(app.bot.linked(ANA).is_none());
}

#[tokio::test]
async fn reach_finds_the_session_and_notices_when_it_ended() {
    let app = test_app();
    assert!(matches!(reach(&app, ANA).await, Reach::Unlinked));
    let s = linked_session(&app, ANA);
    assert!(matches!(reach(&app, ANA).await, Reach::Ready(_)));
    // The session ends (idle): the bot says so and drops the link.
    app.sessions.lock().unwrap().remove(&s.id);
    assert!(matches!(reach(&app, ANA).await, Reach::Ended));
    assert!(app.bot.linked(ANA).is_none());
}

// ---------- commands, gating, limits ----------

#[tokio::test]
async fn unlinked_people_get_a_link_button_and_nobody_reaches_anyone_elses_clients() {
    let app = test_app();
    let card = handle(&app, command(ANA, "clients", json!([]))).await;
    assert_eq!(card["data"]["flags"], 64, "private");
    assert!(text_of(&card).contains("Link your Rove first"));
    assert!(text_of(&card).contains("?link=discord"));
    // Ana links her session; Ben still sees only the link card, never hers.
    let s = linked_session(&app, ANA);
    let mine = handle(&app, command(ANA, "clients", json!([]))).await;
    assert!(text_of(&mine).contains("Your clients"), "{mine}");
    let ben = handle(&app, command(BEN, "clients", json!([]))).await;
    assert!(text_of(&ben).contains("Link your Rove first"));
    // Ben pressing a client button acts on his own (missing) session, never Ana's.
    let stop = handle(&app, press(BEN, "cl:stopall2:0", json!([]))).await;
    assert!(text_of(&stop).contains("Link your Rove first"));
    assert!(app.sessions.lock().unwrap().contains_key(&s.id));
    // Autocomplete for an unlinked person says how to link.
    let auto = handle(&app, json!({"type": 4, "member": who(BEN), "data": {"name": "join", "options": [{"name": "game", "value": "", "focused": true}]}})).await;
    assert_eq!(auto["type"], 8);
    assert!(auto["data"]["choices"][0]["name"].as_str().unwrap().contains("Link your Rove"));
}

#[tokio::test]
async fn admin_commands_are_only_for_the_listed_admins() {
    let app = test_app();
    let refused = handle(&app, command(ANA, "admin", json!([{"type": 1, "name": "stats"}]))).await;
    assert!(text_of(&refused).contains("Only Rove's admins"));
    let off = handle(&app, command(ANA, "admin", json!([{"type": 1, "name": "feature", "options": [{"name": "name", "value": "ai"}, {"name": "on", "value": false}]}]))).await;
    assert!(text_of(&off).contains("Only Rove's admins"));
    assert!(app.bot.features().ai);
    let stats = handle(&app, command(ADMIN, "admin", json!([{"type": 1, "name": "stats"}]))).await;
    assert!(text_of(&stats).contains("Linked accounts"));
    assert!(!text_of(&stats).contains(ANA), "counts only, never who");
    // An admin switches Rove AI off: /ask says so, and nothing starts.
    handle(&app, command(ADMIN, "admin", json!([{"type": 1, "name": "feature", "options": [{"name": "name", "value": "ai"}, {"name": "on", "value": false}]}]))).await;
    assert!(!app.bot.features().ai);
    let ask = handle(&app, command(ANA, "ask", json!([{"name": "prompt", "value": "join greenville"}]))).await;
    assert!(text_of(&ask).contains("switched off"));
    assert!(app.bot.set_feature("nope", true).is_err());
}

#[tokio::test]
async fn setup_is_for_people_who_manage_the_server() {
    let app = test_app();
    let mut i = command(ANA, "setup", json!([{"name": "alerts_channel", "value": "923456789012345678"}]));
    assert!(text_of(&handle(&app, i.clone()).await).contains("Only people who can manage"));
    assert!(app.bot.guild("623456789012345678")["alerts_channel"].is_null());
    i["member"]["permissions"] = json!((1u64 << 5).to_string());
    let done = handle(&app, i).await;
    assert!(text_of(&done).contains("<#923456789012345678>"), "{done}");
    assert_eq!(app.bot.guild("623456789012345678")["alerts_channel"], "923456789012345678");
    // In DMs there is no server to set up.
    let mut dm = command(ANA, "setup", json!([]));
    dm.as_object_mut().unwrap().remove("guild_id");
    assert!(text_of(&handle(&app, dm).await).contains("for servers"));
    // The test button is gated too.
    let mut test = press(ANA, "su:test", json!([]));
    test["guild_id"] = json!("623456789012345678");
    assert!(text_of(&handle(&app, test).await).contains("Only people who can manage"));
}

#[tokio::test]
async fn each_person_has_their_own_allowances() {
    let app = test_app();
    for _ in 0..40 {
        handle(&app, command(ANA, "help", json!([]))).await;
    }
    let limited = handle(&app, command(ANA, "help", json!([]))).await;
    assert!(text_of(&limited).contains("You can go again <t:"), "{limited}");
    // Ben is not affected.
    assert!(text_of(&handle(&app, command(BEN, "help", json!([]))).await).contains("Getting started"));
    // The counter itself.
    let bot = Bot::new(&temp());
    for _ in 0..3 {
        assert!(bot.take("x", ANA, 3, Duration::from_secs(60)).is_ok());
    }
    let wait = bot.take("x", ANA, 3, Duration::from_secs(60)).unwrap_err();
    assert!((1..=60).contains(&wait));
    assert!(bot.take("x", BEN, 3, Duration::from_secs(60)).is_ok());
    assert!(bot.take("y", ANA, 3, Duration::from_secs(60)).is_ok());
}

#[tokio::test]
async fn help_has_pages_with_a_menu_and_buttons() {
    let app = test_app();
    let first = handle(&app, command(ANA, "help", json!([]))).await;
    assert_eq!(first["data"]["embeds"][0]["footer"]["text"], format!("Page 1 of {}", commands::HELP_TOPICS.len()));
    assert_eq!(first["data"]["components"][1]["components"][0]["disabled"], true, "no previous page on the first");
    let next = handle(&app, press(ANA, "hp:page:1", json!([]))).await;
    assert_eq!(next["type"], 7, "redraws the same message");
    assert!(next["data"]["embeds"][0]["title"].as_str().unwrap().contains("Rove AI"));
    let picked = handle(&app, press(ANA, "hp:topic", json!(["8"]))).await;
    assert!(picked["data"]["embeds"][0]["title"].as_str().unwrap().contains("Privacy"));
    assert_eq!(picked["data"]["components"][1]["components"][1]["disabled"], true, "no next page on the last");
    let topic = handle(&app, command(ANA, "help", json!([{"name": "topic", "value": "servers"}]))).await;
    assert!(text_of(&topic).contains("/setup"));
    // Every page fits Discord's limits.
    for n in 0..commands::HELP_TOPICS.len() {
        let page = commands::help_page(&app, n);
        assert!(page["embeds"][0]["description"].as_str().unwrap().chars().count() <= 4096);
    }
}

#[tokio::test]
async fn settings_and_alerts_are_per_person() {
    let app = test_app();
    let on = handle(&app, command(ANA, "alerts", json!([{"name": "on", "value": true}]))).await;
    assert!(text_of(&on).contains("Alerts are on"));
    assert_eq!(app.bot.user_settings(ANA)["alerts"], true);
    assert_eq!(app.bot.user_settings(BEN)["alerts"], false);
    // Only some events.
    handle(&app, press(ANA, "st:events", json!(["kicked", "jobs"]))).await;
    let s = app.bot.user_settings(ANA);
    assert_eq!((s["events"]["died"].as_bool(), s["events"]["kicked"].as_bool()), (Some(false), Some(true)));
    // Answers private by default; the button flips it.
    assert_eq!(s["private_answers"], true);
    handle(&app, press(ANA, "st:private", json!([]))).await;
    assert_eq!(app.bot.user_settings(ANA)["private_answers"], false);
    // Unknown keys are never stored.
    app.bot.set_user_settings(ANA, &json!({"evil": "x", "where": "elsewhere"})).unwrap();
    let saved = std::fs::read_to_string(app.bot.dir.join("users").join(format!("{ANA}.json"))).unwrap();
    assert!(!saved.contains("evil") && saved.contains("\"dm\""));
    // Forget notes and chats; unlink.
    app.bot.set_memory(ANA, &[json!({"id": "m1", "text": "main is Orbit"})]).unwrap();
    app.bot.save_conversation("c1", ANA, &[json!({"role": "user", "content": "hi"})]);
    handle(&app, press(ANA, "st:memory", json!([]))).await;
    handle(&app, press(ANA, "st:chats", json!([]))).await;
    assert!(app.bot.memory(ANA).is_empty());
    assert!(app.bot.conversation("c1", ANA).is_empty());
    linked_session(&app, ANA);
    handle(&app, press(ANA, "st:unlink", json!([]))).await;
    assert!(app.bot.linked(ANA).is_none());
}

#[tokio::test]
async fn schedules_belong_to_their_owner() {
    let app = test_app();
    let add = |id: &str, task: &str, every: &str, extra: Value| {
        let mut options = vec![json!({"name": "task", "value": task}), json!({"name": "every", "value": every})];
        options.extend(extra.as_array().cloned().unwrap_or_default());
        command(id, "schedule", json!([{"type": 1, "name": "add", "options": options}]))
    };
    // Not linked: the link card, nothing saved.
    assert!(text_of(&handle(&app, add(ANA, "rejoin_dead", "30m", json!([]))).await).contains("Link your Rove first"));
    assert!(app.bot.all("schedules").is_empty());
    linked_session(&app, ANA);
    assert!(text_of(&handle(&app, add(ANA, "ask", "30m", json!([{"name": "prompt", "value": "check my clients"}]))).await).contains("at most every hour"));
    assert!(text_of(&handle(&app, add(ANA, "run_script", "1h", json!([]))).await).contains("which saved script"));
    let added = handle(&app, add(ANA, "rejoin_dead", "30m", json!([]))).await;
    assert!(text_of(&added).contains("rejoin clients that died, every 30m"), "{added}");
    let (id, s) = app.bot.all("schedules").remove(0);
    assert_eq!(s["user"], ANA);
    assert!(s["next"].as_u64().unwrap() > util::now_ms() + 29 * 60 * 1000);
    // Ben can't remove it.
    let remove = |who: &str| command(who, "schedule", json!([{"type": 1, "name": "remove", "options": [{"name": "task", "value": id}]}]));
    assert!(text_of(&handle(&app, remove(BEN)).await).contains("isn't one of yours"));
    assert!(text_of(&handle(&app, press(BEN, "sc:remove", json!([id]))).await).contains("isn't there"), "the menu checks too");
    assert_eq!(app.bot.all("schedules").len(), 1);
    // His autocomplete never lists it.
    let auto = handle(&app, json!({"type": 4, "member": who(BEN), "data": {"name": "schedule", "options": [{"type": 1, "name": "remove", "options": [{"name": "task", "value": "", "focused": true}]}]}})).await;
    assert!(!text_of(&auto).contains(&id));
    assert!(text_of(&handle(&app, remove(ANA)).await).contains("Removed"));
    assert!(app.bot.all("schedules").is_empty());
    // At most 5 each.
    for _ in 0..5 {
        handle(&app, add(ANA, "rejoin_dead", "1h", json!([]))).await;
    }
    assert!(text_of(&handle(&app, add(ANA, "rejoin_dead", "1h", json!([]))).await).contains("5 tasks already"));
}

#[test]
fn schedules_keep_their_rhythm_and_skip_missed_runs() {
    let every = 1800;
    assert_eq!(watch::next_run(10_000_000, every, 5_000_000), 10_000_000, "not due yet");
    assert_eq!(watch::next_run(10_000_000, every, 10_000_000), 10_000_000 + 1_800_000);
    // Down for three periods: the next run is in the future, on the same rhythm.
    let next = watch::next_run(10_000_000, every, 10_000_000 + 3 * 1_800_000 + 5);
    assert_eq!(next, 10_000_000 + 4 * 1_800_000);
}

#[test]
fn only_real_deaths_and_kicks_are_alerts() {
    let running = json!({"id": 1, "ended_at": null});
    let died = json!({"id": 1, "ended_at": 5, "failed": true, "end_reason": "Luau engine stopped", "rejoin_at": null});
    let kicked = json!({"id": 1, "ended_at": 5, "failed": true, "end_reason": "Kicked by the server (267)", "rejoin_at": null});
    let left = json!({"id": 1, "ended_at": 5, "failed": false, "end_reason": "left", "rejoin_at": null});
    let rejoining = json!({"id": 1, "ended_at": 5, "failed": true, "rejoin_at": 9});
    let sandbox = json!({"id": 1, "ended_at": 5, "failed": true, "sandbox": true});
    assert_eq!(watch::classify_end(Some(&running), &died), Some("died"));
    assert_eq!(watch::classify_end(Some(&running), &kicked), Some("kicked"));
    assert_eq!(watch::classify_end(Some(&running), &left), None);
    assert_eq!(watch::classify_end(Some(&running), &rejoining), None, "Rove rejoins it by itself");
    assert_eq!(watch::classify_end(Some(&running), &sandbox), None);
    assert_eq!(watch::classify_end(Some(&died), &died), None, "told once");
}

#[test]
fn a_servers_report_card_shows_the_status_never_the_text() {
    let card = watch::guild_card(&json!({"id": "1700000000000-abcdef12", "state": "working", "priority": "medium", "kind": "a script"}), ANA);
    let text = text_of(&card);
    assert!(text.contains("#abcdef12") && text.contains("being fixed") && text.contains(&format!("<@{ANA}>")));
    assert_eq!(card["allowed_mentions"], json!({"parse": []}), "shows who, pings nobody");
}

// ---------- secrets never reach Discord ----------

#[test]
fn secrets_paths_and_hosts_are_taken_out() {
    let cookie = "_|WARNING:-DO-NOT-SHARE-THIS.--Sharing-this-will-allow-someone-to-log-in-as-you|_ABCDEF";
    let text = format!("cookie {cookie} at /home/rove/rove-web/profiles/abc/x.json via http://127.0.0.1:8790/api and 149-28-67-232.sslip.io; link https://www.roblox.com/share?code=abc&type=Server ok");
    let clean = scrub(&text, &["t0ken-t0ken-t0ken-t0ken"]);
    for bad in ["WARNING", "/home/rove", "127.0.0.1", "sslip.io", "share?code"] {
        assert!(!clean.contains(bad), "{bad} in {clean}");
    }
    assert!(clean.contains("[hidden]") && clean.contains("[path]") && clean.contains("[server]") && clean.contains("[private server link]"));
    assert_eq!(scrub("the bot token is t0ken-t0ken-t0ken-t0ken", &["t0ken-t0ken-t0ken-t0ken"]), "the bot token is [hidden]");
    assert_eq!(scrub("join Greenville with Orbit", &[]), "join Greenville with Orbit");
    // A whole message, embeds included; ids and links the bot made stay.
    let m = ui::clean(json!({"embeds": [{"description": "see /run/rove-web/x", "fields": [{"name": "a", "value": "/home/x"}]}], "components": [{"custom_id": "cl:ref:0", "url": "https://play.rove.wtf/?link=discord"}]}), &[]);
    assert!(!m.to_string().contains("/run/rove-web") && !m.to_string().contains("/home/x"));
    assert_eq!(m["components"][0]["url"], "https://play.rove.wtf/?link=discord");
    assert_eq!(m["allowed_mentions"], json!({"parse": []}));
}

#[test]
fn text_from_others_cannot_ping_or_format() {
    assert_eq!(ui::plain("@everyone **bold** `x`", 100), "@\u{200b}everyone bold 'x'");
}

// ---------- the gateway's rules ----------

#[test]
fn only_dms_and_mentions_start_rove_ai() {
    let bot = "999999999999999999";
    let f = Features { ai: true, mentions: true, dms: true, control: true, alerts: true, schedules: true, sandbox_run: true };
    let msg = |guild: bool, content: &str, mentions: Value| {
        let mut d = json!({"id": "1", "author": {"id": ANA, "username": "ana"}, "channel_id": "111111111111111111", "content": content, "mentions": mentions});
        if guild {
            d["guild_id"] = json!("222222222222222222");
        }
        d
    };
    let me = json!([{"id": bot}]);
    use gateway::{trigger, Trigger};
    assert_eq!(trigger(&msg(true, "hello all", json!([])), bot, &f, &Value::Null), Trigger::Ignore);
    assert_eq!(trigger(&msg(true, &format!("<@{bot}> join greenville"), me.clone()), bot, &f, &Value::Null), Trigger::Ask("join greenville".into()));
    assert_eq!(trigger(&msg(true, &format!("<@!{bot}>  "), me.clone()), bot, &f, &Value::Null), Trigger::Help);
    assert_eq!(trigger(&msg(false, "what's running?", json!([])), bot, &f, &Value::Null), Trigger::Ask("what's running?".into()));
    assert_eq!(trigger(&msg(false, "new chat", json!([])), bot, &f, &Value::Null), Trigger::Reset);
    // Bots, webhooks and the bot itself never.
    let mut other_bot = msg(false, "hi", json!([]));
    other_bot["author"]["bot"] = json!(true);
    assert_eq!(trigger(&other_bot, bot, &f, &Value::Null), Trigger::Ignore);
    let mut hook = msg(true, "hi", me.clone());
    hook["webhook_id"] = json!("5");
    assert_eq!(trigger(&hook, bot, &f, &Value::Null), Trigger::Ignore);
    // Switches and a server's AI channel.
    let off = Features { dms: false, ..f.clone() };
    assert!(matches!(trigger(&msg(false, "hi", json!([])), bot, &off, &Value::Null), Trigger::Say(_)));
    let quiet = Features { mentions: false, ..f.clone() };
    assert_eq!(trigger(&msg(true, "hi", me.clone()), bot, &quiet, &Value::Null), Trigger::Ignore);
    let only = json!({"ai_channel": "333333333333333333"});
    assert!(matches!(trigger(&msg(true, &format!("<@{bot}> hi"), me), bot, &f, &only), Trigger::Say(t) if t.contains("<#333333333333333333>")));
}

// ---------- the agent loop ----------

/// rove.wtf, scripted: each call gets the next reply.
struct FakeAsker {
    replies: Mutex<Vec<Result<Value, String>>>,
    seen: Mutex<Vec<Value>>,
    learned: Mutex<Vec<Value>>,
}

impl FakeAsker {
    fn new(replies: Vec<Result<Value, String>>) -> Self {
        Self { replies: Mutex::new(replies.into_iter().rev().collect()), seen: Mutex::default(), learned: Mutex::default() }
    }
}

impl Asker for FakeAsker {
    fn ask<'a>(&'a self, body: Value) -> BoxFuture<'a, Result<Value, String>> {
        self.seen.lock().unwrap().push(body);
        let next = self.replies.lock().unwrap().pop().unwrap_or_else(|| Ok(json!({"content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn"})));
        Box::pin(async move { next })
    }
    fn lessons<'a>(&'a self, body: Value) -> BoxFuture<'a, Result<Value, String>> {
        self.learned.lock().unwrap().push(body);
        Box::pin(async { Ok(json!({"ok": true, "message": "Learned Labc123: “In Doors the elevator leaves after 30 seconds”."})) })
    }
}

#[tokio::test]
async fn learn_goes_to_rove_wtf_with_its_ticket_not_to_the_session() {
    let bot = Bot::new(&temp());
    let input = json!({"lessons": [{"text": "In Doors the elevator leaves after 30 seconds", "scope": "game", "place_id": 6516141723u64, "game_name": "Doors"}]});
    let mut first = tool_use("t9", "learn", input.clone()).unwrap();
    first["learn_tickets"] = json!({"t9": "1765000000000.t9.abcdefabcdefabcdefabcdefabcdefab"});
    first["lessons"] = json!(["Sx81kqa"]);
    let asker = FakeAsker::new(vec![Ok(first), answer("Noted for next time.")]);
    let tools = FakeTools { calls: Mutex::default() };
    let out = FakeOut::default();
    assert_eq!(tools::risk_of("learn"), Risk::Act, "never waits for Approve");
    let outcome = agent::run(job(&bot, &asker, &tools, &out, "jobl")).await;
    assert_eq!(outcome.tracker.end, Some(End::Answered));
    assert!(tools.calls.lock().unwrap().is_empty(), "the session never sees learn");
    let learned = asker.learned.lock().unwrap();
    assert_eq!(learned.len(), 1);
    assert_eq!(learned[0]["op"], "learn");
    assert_eq!(learned[0]["discord"], "sealed");
    assert_eq!(learned[0]["input"], input);
    assert_eq!(learned[0]["ticket"], "1765000000000.t9.abcdefabcdefabcdefabcdefabcdefab");
    let seen = asker.seen.lock().unwrap();
    assert_eq!(seen[1]["messages"][2]["content"][0]["content"], "Learned Labc123: “In Doors the elevator leaves after 30 seconds”.");
}

fn tool_use(id: &str, name: &str, input: Value) -> Result<Value, String> {
    Ok(json!({"content": [{"type": "text", "text": "Let me look."}, {"type": "tool_use", "id": id, "name": name, "input": input}], "stop_reason": "tool_use"}))
}

fn answer(text: &str) -> Result<Value, String> {
    Ok(json!({"content": [{"type": "text", "text": text}], "stop_reason": "end_turn"}))
}

struct FakeTools {
    calls: Mutex<Vec<String>>,
}

impl ToolRunner for FakeTools {
    fn run<'a>(&'a self, name: &'a str, _input: &'a Value) -> BoxFuture<'a, Result<String, String>> {
        self.calls.lock().unwrap().push(name.to_owned());
        Box::pin(async move {
            match name {
                "list_clients" => Ok("[{\"id\":1,\"game\":\"Greenville\"}]".into()),
                "run_script" => Err("It broke.".into()),
                _ => Ok("ok".into()),
            }
        })
    }
    fn describe(&self, name: &str, _input: &Value) -> String {
        name.replace('_', " ")
    }
}

#[derive(Default)]
struct FakeOut {
    shown: Mutex<Vec<Value>>,
}

impl Out for FakeOut {
    fn show<'a>(&'a self, message: Value) -> BoxFuture<'a, Res<()>> {
        self.shown.lock().unwrap().push(message);
        Box::pin(async { Ok(()) })
    }
}

fn job<'a>(bot: &'a Bot, asker: &'a dyn Asker, tools: &'a dyn ToolRunner, out: &'a dyn Out, id: &str) -> agent::Job<'a> {
    agent::Job {
        id: id.into(),
        user_id: ANA.into(),
        channel: "c1".into(),
        question: "what's running?".into(),
        discord_token: "sealed".into(),
        memory: vec![json!({"id": "m1", "text": "main is Orbit"})],
        history: bot.conversation("c1", ANA),
        asker,
        tools,
        out,
        bot,
        stop: Arc::new(AtomicBool::new(false)),
        edit_gap: Duration::ZERO,
    }
}

#[tokio::test]
async fn the_loop_runs_tools_until_rove_ai_answers_and_shows_each_step() {
    let bot = Bot::new(&temp());
    let asker = FakeAsker::new(vec![tool_use("t1", "list_clients", json!({})), tool_use("t2", "run_script", json!({})), answer("Client **1** is in Greenville.")]);
    let tools = FakeTools { calls: Mutex::default() };
    let out = FakeOut::default();
    let outcome = agent::run(job(&bot, &asker, &tools, &out, "job1")).await;
    assert_eq!(outcome.tracker.end, Some(End::Answered));
    assert_eq!(*tools.calls.lock().unwrap(), vec!["list_clients", "run_script"]);
    assert_eq!(outcome.tracker.steps, vec![("list clients".to_owned(), Mark::Done), ("run script".to_owned(), Mark::Failed)]);
    // What went to rove.wtf: who (the sealed sign-in), the notes, Discord, and every tool result.
    let seen = asker.seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0]["discord"], "sealed");
    assert_eq!(seen[0]["surface"], "discord");
    assert_eq!(seen[0]["memory"][0]["id"], "m1");
    assert_eq!(seen[0]["messages"][0], json!({"role": "user", "content": "what's running?"}));
    let last = &seen[2]["messages"];
    assert_eq!(last[2]["content"][0]["tool_use_id"], "t1");
    assert_eq!(last[4]["content"][0], json!({"type": "tool_result", "tool_use_id": "t2", "content": "It broke.", "is_error": true}));
    // The tracker: working with Stop while it runs, then the answer.
    let shown = out.shown.lock().unwrap();
    assert!(shown.len() >= 3);
    assert_eq!(shown[0]["embeds"][0]["title"], "Rove AI · working");
    assert_eq!(shown[0]["components"][0]["components"][0]["custom_id"], "ai:stop:job1");
    let end = shown.last().unwrap();
    assert_eq!(end["embeds"][0]["title"], "Rove AI");
    assert!(end["embeds"][0]["description"].as_str().unwrap().contains("Client **1** is in Greenville."));
    assert!(end["components"][0]["components"].as_array().unwrap().iter().any(|b| b["custom_id"] == "ai:new"));
    // The conversation is kept for the next question in this channel.
    let kept = bot.conversation("c1", ANA);
    assert_eq!(kept.len(), 6);
    assert_eq!(kept[5]["role"], "assistant");
    assert!(bot.conversation("c2", ANA).is_empty() && bot.conversation("c1", BEN).is_empty(), "per channel, per person");
}

#[tokio::test]
async fn risky_steps_wait_for_approve_and_decline_is_respected() {
    let bot = Arc::new(Bot::new(&temp()));
    let tools = FakeTools { calls: Mutex::default() };
    assert_eq!(tools.risk("leave_all"), Risk::Danger);
    // Declined: the tool never runs and Rove AI is told.
    let asker = FakeAsker::new(vec![tool_use("t1", "leave_all", json!({})), answer("Okay, I left them running.")]);
    let out = FakeOut::default();
    let b = bot.clone();
    let press = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        b.control("job2", "no0");
    });
    let outcome = agent::run(job(&bot, &asker, &tools, &out, "job2")).await;
    press.await.unwrap();
    assert!(tools.calls.lock().unwrap().is_empty());
    assert_eq!(outcome.tracker.steps[0].1, Mark::Declined);
    assert_eq!(asker.seen.lock().unwrap()[1]["messages"][2]["content"][0]["content"], "The user declined this action.");
    let waiting = out.shown.lock().unwrap().iter().find(|m| m["embeds"][0]["title"] == "Rove AI · waiting for you").cloned().unwrap();
    let buttons: Vec<String> = waiting["components"][0]["components"].as_array().unwrap().iter().map(|b| b["custom_id"].as_str().unwrap().to_owned()).collect();
    assert_eq!(buttons, vec!["ai:ok:job2:0", "ai:no:job2:0", "ai:stop:job2"]);
    // Approved: it runs.
    let asker = FakeAsker::new(vec![tool_use("t1", "leave_all", json!({})), answer("Left everything.")]);
    let b = bot.clone();
    let press = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        b.control("job3", "ok0");
    });
    let outcome = agent::run(job(&bot, &asker, &tools, &FakeOut::default(), "job3")).await;
    press.await.unwrap();
    assert_eq!(*tools.calls.lock().unwrap(), vec!["leave_all"]);
    assert_eq!(outcome.tracker.steps[0].1, Mark::Done);
    assert!(!bot.controlled("job3", "ok0"), "controls are cleared after the job");
}

#[tokio::test]
async fn stop_ends_the_job_after_the_current_step() {
    let bot = Bot::new(&temp());
    let asker = FakeAsker::new(vec![tool_use("t1", "list_clients", json!({})), tool_use("t2", "list_clients", json!({})), answer("never")]);
    let tools = FakeTools { calls: Mutex::default() };
    let out = FakeOut::default();
    bot.control("job4", "stop");
    let j = job(&bot, &asker, &tools, &out, "job4");
    // The stop file is read by a watcher within half a second; here the flag is already set.
    j.stop.store(true, Ordering::Relaxed);
    let outcome = agent::run(j).await;
    assert_eq!(outcome.tracker.end, Some(End::Stopped));
    assert!(asker.seen.lock().unwrap().is_empty());
    let end = out.shown.lock().unwrap().last().cloned().unwrap();
    assert_eq!(end["embeds"][0]["title"], "Rove AI · stopped");
    assert!(end["components"][0]["components"][0]["custom_id"].as_str().unwrap().starts_with("ai:more:"), "Continue is offered");
}

#[tokio::test]
async fn a_failed_step_keeps_the_conversation_valid() {
    let bot = Bot::new(&temp());
    let asker = FakeAsker::new(vec![Err("You've asked 30 times this hour.".into())]);
    let tools = FakeTools { calls: Mutex::default() };
    let out = FakeOut::default();
    let outcome = agent::run(job(&bot, &asker, &tools, &out, "job5")).await;
    assert_eq!(outcome.tracker.end, Some(End::Failed("You've asked 30 times this hour.".into())));
    assert!(bot.conversation("c1", ANA).is_empty(), "the unanswered question is taken back");
    let end = out.shown.lock().unwrap().last().cloned().unwrap();
    assert!(end["embeds"][0]["description"].as_str().unwrap().contains("30 times"));
    // A refusal says so plainly.
    let asker = FakeAsker::new(vec![Ok(json!({"content": [], "stop_reason": "refusal"}))]);
    assert_eq!(agent::run(job(&bot, &asker, &tools, &FakeOut::default(), "job6")).await.tracker.end, Some(End::Refused));
}

#[tokio::test]
async fn too_many_steps_pause_and_continue_picks_it_up() {
    let bot = Bot::new(&temp());
    let replies: Vec<Result<Value, String>> = (0..agent::MAX_TURNS).map(|n| tool_use(&format!("t{n}"), "list_clients", json!({}))).collect();
    let asker = FakeAsker::new(replies);
    let tools = FakeTools { calls: Mutex::default() };
    let out = FakeOut::default();
    let outcome = agent::run(job(&bot, &asker, &tools, &out, "job7")).await;
    assert_eq!(outcome.tracker.end, Some(End::Paused));
    assert_eq!(tools.calls.lock().unwrap().len(), agent::MAX_TURNS);
    let end = out.shown.lock().unwrap().last().cloned().unwrap();
    assert_eq!(end["components"][0]["components"][0]["custom_id"], "ai:more:job7");
    // Many steps: the tracker shows the newest and says how many came before.
    let lines = agent::Tracker { end: None, ..outcome.tracker }.render();
    assert!(lines["embeds"][0]["description"].as_str().unwrap().contains("earlier steps"));
}

#[test]
fn long_conversations_are_cut_only_where_a_question_starts() {
    let mut messages = vec![];
    for n in 0..40 {
        messages.push(json!({"role": "user", "content": format!("question {n}")}));
        messages.push(json!({"role": "assistant", "content": [{"type": "tool_use", "id": format!("t{n}"), "name": "x", "input": {}}]}));
        messages.push(json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": format!("t{n}"), "content": "ok"}]}));
    }
    let trimmed = agent::trim_conversation(messages);
    assert!(trimmed.len() <= 60);
    assert_eq!(trimmed[0]["role"], "user");
    assert!(trimmed[0]["content"].is_string(), "starts at a question, never at a tool result");
    let big = vec![json!({"role": "user", "content": "x".repeat(300_000)})];
    assert!(agent::trim_conversation(big).is_empty());
}

// ---------- the tools against a fake session ----------

/// A Rove session, scripted per command; records every call.
struct FakeRove {
    calls: Mutex<Vec<(String, Value)>>,
    instances: Mutex<Vec<Value>>,
    logs: Mutex<Vec<Value>>,
    /// What the client "prints" when a script arrives: given the source.
    on_execute: Box<dyn Fn(&str) -> Vec<String> + Send + Sync>,
}

impl FakeRove {
    fn new(on_execute: impl Fn(&str) -> Vec<String> + Send + Sync + 'static) -> Self {
        Self {
            calls: Mutex::default(),
            instances: Mutex::new(vec![json!({"id": 1, "label": "Orbit", "user_name": "Orbit", "account_id": "acc1", "game_name": "Greenville", "place_id": 891852901, "job_id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", "luau_ready": true, "ended_at": null, "rejoin_at": null, "started_at": util::now_ms() - 60_000, "rss": 104_857_600, "peak": 0, "cpu": 1.25, "sandbox": false})]),
            logs: Mutex::default(),
            on_execute: Box::new(on_execute),
        }
    }
    fn called(&self, cmd: &str) -> Vec<Value> {
        self.calls.lock().unwrap().iter().filter(|(c, _)| c == cmd).map(|(_, a)| a.clone()).collect()
    }
}

impl RoveApi for FakeRove {
    fn call<'a>(&'a self, cmd: &'a str, args: Value) -> BoxFuture<'a, Res<Value>> {
        self.calls.lock().unwrap().push((cmd.to_owned(), args.clone()));
        let reply = match cmd {
            "instances_list" => Ok(json!(*self.instances.lock().unwrap())),
            "accounts_list" => Ok(json!([{"id": "acc1", "name": "Orbit", "display_name": "Orbit", "status": "valid", "user_id": 77}, {"id": "acc2", "name": "Alt", "display_name": "Alt", "status": "expired", "user_id": 78}])),
            "accounts_info" => Ok(json!({"presence": {"77": {"kind": 2, "location": "Greenville"}}})),
            "settings_get" => Ok(json!({"launch": {"physics": false, "lua_memory_mib": 128, "stagger_seconds": 3, "server_mode": "any"}})),
            "launch" => {
                let mut list = self.instances.lock().unwrap();
                let next = list.len() as u64 + 1;
                list.push(json!({"id": next, "account_id": args["request"]["accounts"][0], "sandbox": args["request"]["sandbox"].as_u64().unwrap_or(0) > 0, "luau_ready": false, "ended_at": null, "rejoin_at": null, "started_at": util::now_ms(), "status": "joining"}));
                Ok(json!("batch1"))
            }
            "execute" => {
                let ids = args["ids"].as_array().cloned().unwrap_or_default();
                let source = args["source"].as_str().unwrap_or("").to_owned();
                let mut logs = self.logs.lock().unwrap();
                for id in &ids {
                    for text in (self.on_execute)(&source) {
                        let seq = logs.len() as u64 + 1;
                        logs.push(json!({"seq": seq, "instance": id, "level": "print", "text": text}));
                    }
                }
                Ok(json!(ids.iter().map(|id| json!({"id": id, "state": "sent"})).collect::<Vec<_>>()))
            }
            "logs_get" => Ok(json!(*self.logs.lock().unwrap())),
            "script_read" => Ok(json!("print('saved')")),
            _ => Ok(Value::Null),
        };
        Box::pin(async move { reply })
    }
}

struct NoHost;
impl ToolHost for NoHost {
    fn memory(&self) -> Vec<Value> {
        vec![]
    }
    fn set_memory(&self, _: &[Value]) -> Res<()> {
        Ok(())
    }
    fn report(&self, _: &str, _: &str) -> Res<String> {
        Ok("r1".into())
    }
    fn my_reports(&self) -> Res<Value> {
        Ok(json!([]))
    }
}

fn tools_with(rove: FakeRove) -> Tools<FakeRove> {
    Tools::new(rove, Arc::new(NoHost), "discord:ana", Arc::new(AtomicBool::new(false)))
}

#[tokio::test]
async fn tools_use_the_same_calls_as_the_app_and_return_what_the_model_needs() {
    let tools = tools_with(FakeRove::new(|_| vec!["hello".into()]));
    let clients: Value = serde_json::from_str(&tools.run("list_clients", &json!({})).await.unwrap()).unwrap();
    assert_eq!(clients[0]["id"], 1);
    assert_eq!(clients[0]["stage"], "in game");
    assert_eq!(clients[0]["ram_mb"], 100);
    assert!(clients[0].get("cookie").is_none());
    let accounts: Value = serde_json::from_str(&tools.run("list_accounts", &json!({})).await.unwrap()).unwrap();
    assert_eq!(accounts[0]["now"], "in Greenville");
    // join_game: the user's launch settings, the first signed-in account.
    let joined = tools.run("join_game", &json!({"place_id": 4924922222u64, "game_name": "Brookhaven"})).await.unwrap();
    assert!(joined.contains("Client id 2") && joined.contains("wait_for_client"), "{joined}");
    let launch = tools.rove.called("launch").remove(0);
    assert_eq!(launch["request"]["accounts"], json!(["acc1"]));
    assert_eq!(launch["request"]["options"]["physics"], false);
    assert_eq!(launch["request"]["options"]["lua_memory_mib"], 128);
    assert_eq!(launch["request"]["stagger_seconds"], 3);
    assert_eq!(launch["request"]["target"]["place_id"], 4924922222u64);
    assert!(tools.run("join_game", &json!({"place_id": 1, "account_ids": ["nope"]})).await.unwrap_err().contains("Unknown account"));
    assert!(tools.run("join_game", &json!({"place_id": 1, "job_id": "not-a-job"})).await.unwrap_err().contains("8-4-4-4-12"));
    // run_script: what the client printed.
    let ran = tools.run("run_script", &json!({"client_ids": [1], "source": "print('hello')", "wait_seconds": 2})).await.unwrap();
    assert!(ran.contains("[client 1] print: hello"), "{ran}");
    // open_page has no meaning in Discord; settings outside three sections are refused.
    assert!(tools.run("open_page", &json!({"page": "accounts"})).await.unwrap().contains("play.rove.wtf"));
    assert!(tools.run("change_settings", &json!({"patch": {"identity": {"hwid": "x"}}})).await.unwrap_err().contains("only change"));
    // Cookies are never written.
    assert!(tools.run("write_file", &json!({"path": "a.txt", "text": "_|WARNING:-DO-NOT-SHARE-THIS"})).await.unwrap_err().contains("cookie"));
    // The labels shown in Discord.
    assert_eq!(tools.describe("join_game", &json!({"game_name": "Brookhaven", "account_ids": ["acc1"]})), "Join Brookhaven with Orbit");
}

#[tokio::test]
async fn the_explorer_and_tests_read_their_tagged_answers() {
    // The client answers the explorer in two chunks, tagged with the nonce it was given.
    let rove = FakeRove::new(|source: &str| {
        if let Some(rest) = source.split("local NONCE, TOOL, ARGS_JSON = \"").nth(1) {
            let nonce = rest.split('"').next().unwrap().to_owned();
            let answer = json!({"path": "game.Workspace", "class": "Workspace", "depth": 1, "lines": ["Map  Folder", "Baseplate  Part"]}).to_string();
            let (a, b) = answer.split_at(20);
            return vec!["noise".into(), format!("[rove-ai {nonce} 2/2] {b}|"), format!("[rove-ai {nonce} 1/2] {a}|")];
        }
        if let Some(rest) = source.split("local NONCE, SOURCE = \"").nth(1) {
            let nonce = rest.split('"').next().unwrap().to_owned();
            return vec![format!("[rove-ai-test {nonce}] start"), "hi from the test".into(), format!("[rove-ai-test {nonce}] {}|", json!({"status": "error", "error": "script:2: boom", "line": 2}))];
        }
        vec![]
    });
    let tools = tools_with(rove);
    let tree = tools.run("get_tree", &json!({"path": "Workspace", "depth": 1})).await.unwrap();
    assert!(tree.starts_with("Client 1 (Greenville): game.Workspace (Workspace), 1 level deep."), "{tree}");
    assert!(tree.contains("Baseplate  Part"));
    let test = tools.run("test_script", &json!({"source": "print('hi from the test')\nerror('boom')", "client_id": 1, "wait_seconds": 2, "watch_seconds": 0})).await.unwrap();
    let v: Value = serde_json::from_str(&test).unwrap();
    assert_eq!(v["status"], "error");
    assert_eq!(v["verdict"], "Failed with a runtime error on line 2.");
    assert_eq!(v["output"], json!(["print: hi from the test"]));
    // The source sent carries the shared Luau.
    let sent = tools.rove.called("execute");
    assert!(sent[0]["source"].as_str().unwrap().contains("Rove AI's game explorer"));
}

#[test]
fn chunks_strings_and_chat_checks_match_the_app() {
    assert_eq!(tools::lua_string("a\"b\\c\nd\u{1}"), "\"a\\\"b\\\\c\\nd\\001\"");
    let texts: Vec<String> = vec!["[rove-ai n1 2/2] world|".into(), "[rove-ai other 1/1] x|".into(), "[rove-ai n1 1/2] hello |".into()];
    assert_eq!(tools::read_chunks("n1", &texts).as_deref(), Some("hello world"));
    assert_eq!(tools::read_chunks("n1", &texts[..1]), None);
    // send_chat: empty, long, repeated characters, repeats and floods are refused.
    let now = 1_000_000;
    assert!(tools::chat_refusal("u", 1, " ", now).is_some());
    assert!(tools::chat_refusal("u", 1, &"a".repeat(201), now).unwrap().contains("201"));
    assert!(tools::chat_refusal("u", 1, "aaaaaaaaaaaaaaaa", now).unwrap().contains("repeated"));
    assert!(tools::chat_refusal("u", 1, "hi there", now).is_none());
    tools::note_sent("u", 1, "hi there", now);
    assert!(tools::chat_refusal("u", 1, "Hi  there", now + 1000).unwrap().contains("already said"));
    tools::note_sent("u", 1, "two", now + 1);
    tools::note_sent("u", 1, "three", now + 2);
    assert!(tools::chat_refusal("u", 1, "four", now + 3).unwrap().contains("Wait"));
    assert!(tools::chat_refusal("u", 2, "four", now + 3).is_none(), "per client");
    assert!(tools::chat_refusal("u", 1, "four", now + 31_000).is_none());
}

#[tokio::test]
async fn the_join_command_follows_its_clients_until_they_are_in() {
    let tools = tools_with(FakeRove::new(|_| vec![]));
    let shown: Arc<Mutex<Vec<Value>>> = Arc::default();
    // The new client gets in a moment after the launch.
    let instances = &tools.rove.instances;
    let flip = async {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        if let Some(i) = instances.lock().unwrap().iter_mut().find(|i| i["id"] == 2) {
            i["luau_ready"] = json!(true);
        }
    };
    let s = shown.clone();
    let show = move |m: Value| {
        let s = s.clone();
        async move { s.lock().unwrap().push(m) }
    };
    let (result, _) = tokio::join!(commands::join_flow(&tools, "891852901", "", "", &show), flip);
    result.unwrap();
    let shown = shown.lock().unwrap();
    assert!(shown[0]["embeds"][0]["title"].as_str().unwrap().starts_with("Joining"));
    let last = shown.last().unwrap();
    assert!(last["embeds"][0]["title"].as_str().unwrap().starts_with("In "), "{last}");
    assert_eq!(last["components"][0]["components"][0]["custom_id"], "cl:ref:0");
}

// ---------- Discord's side: a stand-in Discord ----------

/// A stand-in Discord of this test's own: a server on its own thread that
/// records every call. While the guard lives, this test's thread (and every
/// task its runtime spawns) talks to it instead of Discord.
#[derive(Default)]
struct StandIn {
    requests: Mutex<Vec<(String, String, Value)>>,
    limited: Mutex<HashMap<String, u32>>,
    gateway: Mutex<String>,
}

struct Discord {
    state: Arc<StandIn>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for Discord {
    fn drop(&mut self) {
        reports::discord::set_test_base(None);
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

impl Discord {
    fn sent_to(&self, prefix: &str) -> Vec<(String, String, Value)> {
        self.state.requests.lock().unwrap().iter().filter(|(_, p, _)| p.starts_with(prefix)).cloned().collect()
    }
}

fn stand_in() -> Discord {
    let state = Arc::new(StandIn::default());
    let shared = state.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(listener.local_addr().unwrap().port()).unwrap();
            let app = Router::new().fallback(move |method: Method, uri: axum::http::Uri, body: axum::body::Bytes| {
                let state = shared.clone();
                async move {
                    let path = uri.path().to_owned();
                    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    state.requests.lock().unwrap().push((method.to_string(), path.clone(), body));
                    // /rate/<n>/...: rate-limited n times first.
                    if let Some(rest) = path.strip_prefix("/api/v10/rate/") {
                        let n: u32 = rest.split('/').next().unwrap().parse().unwrap();
                        let mut limited = state.limited.lock().unwrap();
                        let count = limited.entry(path.clone()).or_default();
                        if *count < n {
                            *count += 1;
                            return (StatusCode::TOO_MANY_REQUESTS, Json(json!({"retry_after": 0.05, "global": false}))).into_response();
                        }
                        return Json(json!({"ok": true})).into_response();
                    }
                    if path.contains("/webhooks/") && path.contains("/gone") && path.ends_with("@original") {
                        return (StatusCode::NOT_FOUND, Json(json!({"code": 10015}))).into_response();
                    }
                    if path.contains("/webhooks/") && path.contains("/expired") {
                        return (StatusCode::UNAUTHORIZED, Json(json!({"code": 50027}))).into_response();
                    }
                    if path.starts_with("/api/v10/channels/403") {
                        return (StatusCode::FORBIDDEN, Json(json!({"code": 50001}))).into_response();
                    }
                    if path == "/api/v10/gateway/bot" {
                        return Json(json!({"url": state.gateway.lock().unwrap().clone()})).into_response();
                    }
                    if path == "/api/v10/users/@me/channels" {
                        return Json(json!({"id": "555555555555555555"})).into_response();
                    }
                    Json(json!({"id": "777777777777777777"})).into_response()
                }
            });
            let _ = axum::serve(listener, app).with_graceful_shutdown(async move {
                let _ = stopped.await;
            }).await;
        });
    });
    let port = rx.recv().unwrap();
    reports::discord::set_test_base(Some(format!("http://127.0.0.1:{port}")));
    Discord { state, stop: Some(stop) }
}

#[tokio::test]
async fn rate_limits_are_waited_out_and_then_the_call_goes_through() {
    let d = stand_in();
    let started = Instant::now();
    let ok = rest::call(Some("tok"), reqwest::Method::POST, "/rate/2/a", Some(&json!({"x": 1}))).await.unwrap();
    assert_eq!(ok["ok"], true);
    assert!(started.elapsed() >= Duration::from_millis(100));
    assert_eq!(d.sent_to("/api/v10/rate/2/a").len(), 3);
    // Limited more than four times: given up, with the status.
    assert_eq!(rest::call(Some("tok"), reqwest::Method::POST, "/rate/9/b", None).await.unwrap_err().0, 429);
}

#[tokio::test]
async fn answers_move_on_when_the_interaction_token_is_gone_or_expired() {
    let d = stand_in();
    let channel = "111111111111111112".to_owned();
    // The reply was deleted: a follow-up on the same token, then edits of that follow-up.
    let out = ui::DiscordOut::new("bot-token-bot-token-bot", ANA, None, false, Target::Interaction { app_id: APP_ID.into(), token: "gone1".into(), created: Instant::now(), channel: Some(channel.clone()) });
    out.show(json!({"content": "one"})).await.unwrap();
    out.show(json!({"content": "two"})).await.unwrap();
    let posts = d.sent_to(&format!("/api/v10/webhooks/{APP_ID}/gone1"));
    assert_eq!(posts.iter().map(|(m, p, _)| format!("{m} {}", p.rsplit('/').next().unwrap())).collect::<Vec<_>>(), vec!["PATCH @original", "POST gone1", "PATCH 777777777777777777"]);
    // Expired (or older than 14 minutes): the bot's own message in the channel, then edits of it.
    let out = ui::DiscordOut::new("bot-token-bot-token-bot", ANA, None, false, Target::Interaction { app_id: APP_ID.into(), token: "expired1".into(), created: Instant::now(), channel: Some(channel.clone()) });
    out.show(json!({"content": "late answer"})).await.unwrap();
    out.show(json!({"content": "later"})).await.unwrap();
    let mine = d.sent_to(&format!("/api/v10/channels/{channel}/messages"));
    assert_eq!(mine.len(), 2);
    assert_eq!(mine[0].0, "POST");
    assert_eq!(mine[1].1, format!("/api/v10/channels/{channel}/messages/777777777777777777"));
    assert!(out.url().unwrap().ends_with("/777777777777777777"));
    // A private answer never falls back to the channel: a DM.
    let old = Instant::now() - Duration::from_secs(15 * 60);
    let private = ui::DiscordOut::new("bot-token-bot-token-bot", ANA, None, true, Target::Interaction { app_id: APP_ID.into(), token: "fine".into(), created: old, channel: Some("111111111111111113".into()) });
    private.show(json!({"content": "secret-ish"})).await.unwrap();
    assert!(d.sent_to("/api/v10/channels/111111111111111113").is_empty());
    assert!(d.sent_to("/api/v10/channels/555555555555555555/messages").iter().any(|(_, _, b)| b["content"] == "secret-ish"));
    // The bot can't write in the channel (installed to the person only): a DM too.
    let blocked = ui::DiscordOut::new("bot-token-bot-token-bot", ANA, None, false, Target::Message { channel: "403000000000000000".into(), id: None, reply_to: None });
    blocked.show(json!({"content": "via dm"})).await.unwrap();
    assert!(d.sent_to("/api/v10/channels/555555555555555555/messages").iter().any(|(_, _, b)| b["content"] == "via dm"));
    // Everything shown was cleaned and pings nobody.
    let tok = ui::DiscordOut::new("bot-token-bot-token-bot", ANA, None, false, Target::Message { channel: "111111111111111114".into(), id: None, reply_to: Some("1".into()) });
    tok.show(json!({"content": "token bot-token-bot-token-bot at /home/rove/x"})).await.unwrap();
    let (_, _, body) = d.sent_to("/api/v10/channels/111111111111111114/messages").remove(0);
    assert_eq!(body["content"], "token [hidden] at [path]");
    assert_eq!(body["allowed_mentions"], json!({"parse": []}));
    assert_eq!(body["message_reference"]["message_id"], "1");
}

#[tokio::test]
async fn ask_answers_through_the_interaction_with_a_link_card_when_unlinked() {
    let d = stand_in();
    let app = test_app();
    let mut i = command(BEN, "ask", json!([{"name": "prompt", "value": "join greenville"}]));
    i["token"] = json!("asktoken1");
    let ack = handle(&app, i).await;
    assert_eq!(ack, json!({"type": 5, "data": {"flags": 64}}), "deferred, private by default");
    for _ in 0..50 {
        if !d.sent_to(&format!("/api/v10/webhooks/{APP_ID}/asktoken1")).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let edits = d.sent_to(&format!("/api/v10/webhooks/{APP_ID}/asktoken1/messages/@original"));
    assert!(edits[0].2.to_string().contains("Link your Rove first"));
}

// ---------- the gateway, against a stand-in gateway ----------

#[tokio::test]
async fn the_gateway_identifies_answers_mentions_welcomes_new_servers_and_resumes() {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{protocol::frame::coding::CloseCode, protocol::CloseFrame, Message as Ws};
    let d = stand_in();
    let bot_id = "999999999999999998";
    let (old_guild, new_guild, welcome_channel, dm_channel) = ("111111111111111121", "111111111111111122", "111111111111111123", "111111111111111124");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://127.0.0.1:{}", listener.local_addr().unwrap().port());
    *d.state.gateway.lock().unwrap() = url.clone();
    let hellos: Arc<Mutex<Vec<Value>>> = Arc::default();
    let seen = hellos.clone();
    let resume_url = url.clone();
    tokio::spawn(async move {
        let mut n = 0;
        while let Ok((stream, _)) = listener.accept().await {
            n += 1;
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Ws::Text(json!({"op": 10, "d": {"heartbeat_interval": 250}}).to_string())).await.unwrap();
            let first: Value = match ws.next().await {
                Some(Ok(Ws::Text(t))) => serde_json::from_str(&t).unwrap(),
                _ => continue,
            };
            seen.lock().unwrap().push(first.clone());
            let dm = |s: u64, id: &str, content: &str| json!({"op": 0, "s": s, "t": "MESSAGE_CREATE", "d": {"id": id, "channel_id": dm_channel, "content": content, "author": {"id": ANA, "username": "ana"}, "mentions": []}});
            if n == 1 {
                let events = vec![
                    json!({"op": 0, "s": 1, "t": "READY", "d": {"session_id": "sess1", "resume_gateway_url": resume_url, "user": {"id": bot_id}, "guilds": [{"id": old_guild, "unavailable": true}]}}),
                    json!({"op": 0, "s": 2, "t": "GUILD_CREATE", "d": {"id": old_guild, "system_channel_id": "111111111111111129"}}),
                    json!({"op": 0, "s": 3, "t": "GUILD_CREATE", "d": {"id": new_guild, "system_channel_id": welcome_channel}}),
                    dm(4, "111111111111111125", "help"),
                    json!({"op": 0, "s": 5, "t": "MESSAGE_CREATE", "d": {"id": "111111111111111126", "guild_id": old_guild, "channel_id": "111111111111111127", "content": "not for the bot", "author": {"id": ANA}, "mentions": []}}),
                ];
                for e in events {
                    ws.send(Ws::Text(e.to_string())).await.unwrap();
                }
                // Answer one heartbeat, then drop the connection like Discord sometimes does.
                while let Some(Ok(Ws::Text(t))) = ws.next().await {
                    let v: Value = serde_json::from_str(&t).unwrap();
                    if v["op"] == 1 {
                        seen.lock().unwrap().push(v);
                        ws.send(Ws::Text(json!({"op": 11}).to_string())).await.unwrap();
                        let _ = ws.send(Ws::Close(Some(CloseFrame { code: CloseCode::Library(4000), reason: "".into() }))).await;
                        break;
                    }
                }
            } else {
                ws.send(Ws::Text(json!({"op": 0, "s": 6, "t": "RESUMED", "d": {}}).to_string())).await.unwrap();
                // The same message again (as a second copy would see it): answered once only.
                ws.send(Ws::Text(dm(7, "111111111111111125", "help").to_string())).await.unwrap();
                ws.send(Ws::Text(dm(8, "111111111111111128", "new chat").to_string())).await.unwrap();
                while let Some(Ok(Ws::Text(t))) = ws.next().await {
                    if serde_json::from_str::<Value>(&t).map(|v| v["op"] == 1).unwrap_or(false) {
                        let _ = ws.send(Ws::Text(json!({"op": 11}).to_string())).await;
                    }
                }
            }
        }
    });
    let app = test_app();
    let running = tokio::spawn(gateway::run(app.clone()));
    let discord = &d;
    let wait_for = |what: &str| {
        let what = what.to_owned();
        async move {
            for _ in 0..100 {
                if !discord.sent_to(&what).is_empty() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            false
        }
    };
    assert!(wait_for(&format!("/api/v10/channels/{dm_channel}/messages")).await, "answered the DM");
    assert!(wait_for(&format!("/api/v10/channels/{welcome_channel}/messages")).await, "welcomed the new server");
    for _ in 0..100 {
        if hellos.lock().unwrap().iter().any(|h| h["op"] == 6) && d.sent_to(&format!("/api/v10/channels/{dm_channel}/messages")).len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    running.abort();
    let hellos = hellos.lock().unwrap().clone();
    // Identified with only the intents it needs, beat its heart, then resumed where it was.
    assert_eq!(hellos[0]["op"], 2);
    assert_eq!(hellos[0]["d"]["intents"], gateway::INTENTS);
    assert_eq!(gateway::INTENTS & (1 << 15), 0, "no Message Content intent");
    assert!(hellos.iter().any(|h| h["op"] == 1));
    let resume = hellos.iter().find(|h| h["op"] == 6).expect("resumed");
    assert_eq!((resume["d"]["session_id"].as_str(), resume["d"]["seq"].as_u64()), (Some("sess1"), Some(5)));
    // The DM: help, as a reply; the repeat was not answered twice; "new chat" reset.
    let replies = d.sent_to(&format!("/api/v10/channels/{dm_channel}/messages"));
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert_eq!(replies[0].2["message_reference"]["message_id"], "111111111111111125");
    assert!(replies[0].2["embeds"][0]["title"].as_str().unwrap().contains("Rove AI"));
    assert_eq!(replies[1].2["content"], "New chat. Ask away.");
    // Only the new server was welcomed, once; the old one's channel heard nothing.
    assert!(d.sent_to(&format!("/api/v10/channels/{welcome_channel}/messages"))[0].2.to_string().contains("Thanks for adding Rove"));
    assert!(d.sent_to("/api/v10/channels/111111111111111129").is_empty());
    assert!(d.sent_to("/api/v10/channels/111111111111111127").is_empty(), "a message without a mention is ignored");
    assert_eq!(app.bot.guild(new_guild)["welcomed"], true);
    assert_eq!(app.bot.gateway.lock().unwrap()["state"], "ready");
}

// ---------- the leader's watcher ----------

#[tokio::test]
async fn alerts_go_by_dm_or_to_the_servers_alerts_channel() {
    let d = stand_in();
    let app = test_app();
    let (guild, channel) = ("111111111111111141", "111111111111111142");
    app.bot.set_guild(guild, &json!({"alerts_channel": channel})).unwrap();
    // By DM (the default): no mention, nothing pings.
    watch::alert(&app, BEN, message_for_test("dm alert")).await;
    let dm = d.sent_to("/api/v10/channels/555555555555555555/messages");
    assert!(dm.iter().any(|(_, _, b)| b["embeds"][0]["title"] == "dm alert" && b["allowed_mentions"] == json!({"parse": []})));
    // In the server's channel when chosen: mentioning only that person.
    app.bot.set_user_settings(ANA, &json!({"alerts": true, "where": "server", "guild": guild})).unwrap();
    watch::alert(&app, ANA, message_for_test("server alert")).await;
    let posted = d.sent_to(&format!("/api/v10/channels/{channel}/messages"));
    assert_eq!(posted[0].2["content"], format!("<@{ANA}>"));
    assert_eq!(posted[0].2["allowed_mentions"], json!({"users": [ANA]}));
}

fn message_for_test(title: &str) -> Value {
    ui::message(vec![ui::embed(title, "x", RED)], vec![])
}

#[tokio::test]
async fn due_schedules_run_once_and_say_why_they_could_not() {
    let _discord = stand_in();
    let app = test_app();
    let now = util::now_ms();
    app.bot.write("schedules", "s1", &json!({"id": "s1", "user": "111111111111111151", "task": "rejoin_dead", "every": 1800, "next": now - 1000, "runs": 0})).unwrap();
    app.bot.write("schedules", "s2", &json!({"id": "s2", "user": "111111111111111151", "task": "rejoin_dead", "every": 1800, "next": now + 600_000, "runs": 0})).unwrap();
    watch::tick(&app).await;
    // The next run is saved before the task starts.
    assert!(app.bot.read("schedules", "s1").unwrap()["next"].as_u64().unwrap() > now + 1_700_000);
    assert_eq!(app.bot.read("schedules", "s2").unwrap()["next"].as_u64().unwrap(), now + 600_000, "not due, untouched");
    for _ in 0..60 {
        if app.bot.read("schedules", "s1").unwrap()["last"].is_object() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let s1 = app.bot.read("schedules", "s1").unwrap();
    assert_eq!(s1["runs"], 1);
    assert_eq!(s1["last"]["ok"], false);
    assert!(s1["last"]["result"].as_str().unwrap().contains("isn't open"));
    // Ticking again right away runs nothing (it isn't due).
    watch::tick(&app).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(app.bot.read("schedules", "s1").unwrap()["runs"], 1);
}

#[tokio::test]
async fn a_report_filed_in_a_server_gets_a_status_card_that_follows_it() {
    let d = stand_in();
    let app = test_app();
    let (guild, channel) = ("111111111111111161", "111111111111111162");
    app.bot.set_guild(guild, &json!({"reports_channel": channel})).unwrap();
    let sent = app.reports.submit("10.1.1.1".parse().unwrap(), false, &json!({"text": "secret details of my bug", "context": {"kind": "script"}})).unwrap();
    let id = sent["id"].as_str().unwrap().to_owned();
    queue_guild_card(app.reports.dir(), guild, &id, ANA);
    watch::tick(&app).await;
    let posted = d.sent_to(&format!("/api/v10/channels/{channel}/messages"));
    assert_eq!(posted.len(), 1);
    let card = posted[0].2.to_string();
    assert!(card.contains("waiting") && card.contains("a script"));
    assert!(!card.contains("secret details"), "never the report's text");
    // Rove starts working on it: the card follows.
    std::fs::write(app.reports.dir().join("low").join(format!("{id}.status.json")), json!({"state": "working", "at": 1}).to_string()).unwrap();
    watch::tick(&app).await;
    let edits = d.sent_to(&format!("/api/v10/channels/{channel}/messages/777777777777777777"));
    assert_eq!(edits.len(), 1);
    assert!(edits[0].2.to_string().contains("being fixed"));
    watch::tick(&app).await;
    assert_eq!(d.sent_to(&format!("/api/v10/channels/{channel}/messages/777777777777777777")).len(), 1, "edited only when it changes");
}

// ---------- cards ----------

#[test]
fn the_client_card_shows_each_client_and_buttons_for_the_picked_one() {
    let now = util::now_ms();
    let list = vec![
        json!({"id": 1, "user_name": "Orbit", "game_name": "Greenville", "luau_ready": true, "ended_at": null, "rejoin_at": null, "started_at": now - 3_720_000, "rss": 157_286_400, "rtt_ms": 42.4}),
        json!({"id": 2, "user_name": "Alt", "game_name": "Brookhaven", "luau_ready": false, "ended_at": now - 1000, "failed": true, "end_reason": "Kicked (267)", "rejoin_at": null, "started_at": now - 60_000}),
        json!({"id": 3, "label": "sandbox", "sandbox": true, "luau_ready": true, "ended_at": null, "rejoin_at": null, "started_at": now - 5000}),
    ];
    let card = ui::clients_card(&list, None, Some(now + 60_000));
    let text = card["embeds"][0]["description"].as_str().unwrap();
    assert_eq!(card["embeds"][0]["title"], "Your clients · 2 running");
    assert!(text.contains("● `#1` **Orbit** · Greenville · in game") && text.contains("up 1h 2m · 150 MB · 42 ms"), "{text}");
    assert!(text.contains("✕ `#2` **Alt** · Brookhaven · failed: Kicked (267)"));
    assert!(text.contains("Sandbox · sandbox ready"));
    assert!(card["embeds"][0]["footer"]["text"].as_str().unwrap().contains("live"));
    // Nothing picked: the menu, Refresh and Leave all.
    let ids: Vec<&str> = card["components"][1]["components"].as_array().unwrap().iter().map(|b| b["custom_id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec!["cl:ref:0", "cl:stopall:0"]);
    // A running client picked: Rejoin, Leave, Screen, Console for it.
    let picked = ui::clients_card(&list, Some(1), None);
    let ids: Vec<&str> = picked["components"][1]["components"].as_array().unwrap().iter().map(|b| b["custom_id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec!["cl:ref:1", "cl:rejoin:1", "cl:stop:1", "cl:screen:1", "cl:logs:1"]);
    assert_eq!(picked["components"][0]["components"][0]["options"][0]["default"], true);
    // An ended one: no Leave or Screen. A sandbox: no Rejoin.
    let ids: Vec<String> = ui::clients_card(&list, Some(2), None)["components"][1]["components"].as_array().unwrap().iter().map(|b| b["custom_id"].as_str().unwrap().to_owned()).collect();
    assert_eq!(ids, vec!["cl:ref:2", "cl:rejoin:2", "cl:logs:2"]);
    assert!(!ui::clients_card(&list, Some(3), None).to_string().contains("cl:rejoin:3"));
    // A name can't ping or format.
    let sneaky = vec![json!({"id": 9, "user_name": "@everyone**", "game_name": "x", "ended_at": null, "rejoin_at": null, "started_at": now})];
    assert!(ui::clients_card(&sneaky, None, None).to_string().contains("@\u{200b}everyone"));
    assert!(ui::clients_card(&[], None, None)["embeds"][0]["description"].as_str().unwrap().contains("/join"));
}

#[test]
fn a_run_card_shows_the_output_the_error_line_and_the_code() {
    let lines = vec![("print".to_owned(), "hi ``` there".to_owned()), ("error".to_owned(), "runtime error: persistent-source:3: nope\nstack".to_owned())];
    let card = commands::run_card("client #1", "print('hi')", &lines, None, Duration::from_millis(1500));
    let e = &card["embeds"][0];
    assert_eq!(e["title"], "Ran with an error");
    assert_eq!(e["description"], "```\nhi ''' there\nerror: line 3: nope\n```");
    assert!(e["fields"][0]["value"].as_str().unwrap().starts_with("```lua\nprint('hi')"));
    assert_eq!(e["footer"]["text"], "1.5 s · in client #1");
    let failed = commands::run_card("a fresh sandbox", "x", &[], Some("session-expired"), Duration::ZERO);
    assert!(failed["embeds"][0]["description"].as_str().unwrap().contains("Rove session ended"));
}

/// The real gateway is `wss://`: TLS websockets must work in this build.
/// Reads Discord's public HELLO and sends nothing. Run by hand with --ignored.
#[tokio::test]
#[ignore]
async fn tls_websockets_reach_discords_gateway() {
    use futures::StreamExt;
    let (mut socket, _) = tokio_tungstenite::connect_async("wss://gateway.discord.gg/?v=10&encoding=json").await.expect("TLS websocket");
    let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(hello))) = socket.next().await else { panic!("no HELLO") };
    let v: Value = serde_json::from_str(&hello).unwrap();
    assert_eq!(v["op"], 10);
    assert!(v["d"]["heartbeat_interval"].as_u64().unwrap() > 1000);
}
