//! Load test tests: the ownership check against recorded Roblox replies,
//! the caps, the scheduler, failure reasons and the summary.
use super::*;
use crate::loadtest_owner::{decide, editable_games, verify, CreatorApi};
use futures::executor::block_on;
use std::cell::RefCell;

const ME: u64 = 10096159542;

/// develop.roblox.com/v1/universes/66654135 as Roblox answered it (6 Dec 2026), trimmed.
fn mm2() -> Value {
    json!({"id":66654135,"name":"Murder Mystery 2","isArchived":false,"rootPlaceId":142823291,"isActive":true,
        "privacyType":"Public","creatorType":"User","creatorTargetId":1848960,"creatorName":"Nikilis"})
}

fn mine(universe: u64) -> Value {
    json!({"id":universe,"name":"just a baseplate","isArchived":false,"rootPlaceId":126163313347522u64,"isActive":true,
        "privacyType":"Public","creatorType":"User","creatorTargetId":ME,"creatorName":"mimiawee"})
}

fn group_game(universe: u64, group: u64) -> Value {
    json!({"id":universe,"name":"Group Obby","isArchived":false,"rootPlaceId":555,"isActive":true,
        "privacyType":"Private","creatorType":"Group","creatorTargetId":group,"creatorName":"Studio"})
}

fn perms(universe: u64, manage: bool, edit: bool) -> Value {
    json!({"data":[{"universeId":universe,"canManage":manage,"canCloudEdit":edit}]})
}

#[test]
fn someone_elses_game_is_refused() {
    // The exact permissions reply Roblox gave a test account for MM2.
    let r = decide(12093415513, "LeGreedyrose", 142823291, 66654135, &mm2(), &perms(66654135, false, false), &Value::Null).unwrap_err();
    assert!(r.message.contains("can't edit “Murder Mystery 2”"), "{}", r.message);
    assert!(r.message.contains("Nikilis"));
    assert!(r.checks.iter().any(|c| c.label.contains("may manage no") && !c.ok));
}

#[test]
fn own_game_is_allowed() {
    let g = decide(ME, "mimiawee", 126163313347522, 10774313622, &mine(10774313622), &perms(10774313622, true, true), &Value::Null).unwrap();
    assert_eq!(g.role, "owner");
    assert_eq!(g.universe_id, 10774313622);
    assert_eq!(g.place_id, 126163313347522);
    assert!(!g.private);
}

#[test]
fn creator_without_manage_permission_fails_closed() {
    let r = decide(ME, "mimiawee", 1, 10774313622, &mine(10774313622), &perms(10774313622, false, true), &Value::Null).unwrap_err();
    assert!(r.message.contains("didn't confirm"), "{}", r.message);
}

#[test]
fn group_games_need_manage_permission() {
    let groups = json!({"data":[{"id":77,"name":"Studio"}]});
    let g = decide(ME, "me", 555, 9, &group_game(9, 77), &perms(9, true, true), &groups).unwrap();
    assert_eq!(g.role, "group");
    assert!(g.private);
    // A member of the group without the manage permission.
    let r = decide(ME, "me", 555, 9, &group_game(9, 77), &perms(9, false, false), &json!({"data":[]})).unwrap_err();
    assert!(r.message.contains("can't edit"));
    // Some other group entirely, even if the account manages a group.
    let r = decide(ME, "me", 555, 9, &group_game(9, 88), &perms(9, false, false), &groups).unwrap_err();
    assert!(r.checks.iter().any(|c| c.label.contains("may not manage this group")));
}

#[test]
fn team_create_collaborators_are_allowed() {
    let g = decide(ME, "me", 142823291, 66654135, &mm2(), &perms(66654135, false, true), &Value::Null).unwrap();
    assert_eq!(g.role, "collaborator");
}

#[test]
fn unreadable_or_mismatched_answers_are_refusals() {
    // No entry for this universe.
    assert!(decide(ME, "me", 1, 66654135, &mm2(), &json!({"data":[]}), &Value::Null).is_err());
    assert!(decide(ME, "me", 1, 66654135, &mm2(), &json!({}), &Value::Null).is_err());
    // Permissions for a different universe.
    assert!(decide(ME, "me", 1, 66654135, &mm2(), &perms(1, true, true), &Value::Null).is_err());
    // A description of a different universe.
    assert!(decide(ME, "me", 1, 5, &mm2(), &perms(5, true, true), &Value::Null).is_err());
    // Archived.
    let mut archived = mine(10774313622);
    archived["isArchived"] = json!(true);
    assert!(decide(ME, "me", 1, 10774313622, &archived, &perms(10774313622, true, true), &Value::Null).unwrap_err().message.contains("archived"));
}

/// A Roblox that answers from canned replies and records what was asked.
struct Mock {
    who: Result<(u64, String), String>,
    universe_of: Result<u64, String>,
    universe: Result<Value, String>,
    perms: Result<Value, String>,
    groups: Result<Value, String>,
    lists: Vec<(Option<u64>, Value)>,
    asked: RefCell<Vec<String>>,
}

impl Mock {
    fn new() -> Self {
        Self {
            who: Ok((ME, "mimiawee".into())),
            universe_of: Ok(10774313622),
            universe: Ok(mine(10774313622)),
            perms: Ok(perms(10774313622, true, true)),
            groups: Ok(json!({"data": []})),
            lists: vec![],
            asked: RefCell::new(vec![]),
        }
    }
}

impl CreatorApi for Mock {
    async fn whoami(&self, _: &str) -> Result<(u64, String), String> {
        self.asked.borrow_mut().push("whoami".into());
        self.who.clone()
    }
    async fn universe_of(&self, _: u64) -> Result<u64, String> {
        self.asked.borrow_mut().push("universe_of".into());
        self.universe_of.clone()
    }
    async fn universe(&self, _: &str, _: u64) -> Result<Value, String> {
        self.asked.borrow_mut().push("universe".into());
        self.universe.clone()
    }
    async fn permissions(&self, _: &str, ids: &[u64]) -> Result<Value, String> {
        self.asked.borrow_mut().push(format!("permissions {ids:?}"));
        if !self.lists.is_empty() {
            // Listing: answer for every id asked, managing only even ones.
            return Ok(json!({"data": ids.iter().map(|id| json!({"universeId": id, "canManage": id % 2 == 0, "canCloudEdit": *id == 7})).collect::<Vec<_>>()}));
        }
        self.perms.clone()
    }
    async fn manageable_groups(&self, _: &str) -> Result<Value, String> {
        self.asked.borrow_mut().push("groups".into());
        self.groups.clone()
    }
    async fn universes(&self, _: &str, group: Option<u64>, _: Option<&str>) -> Result<Value, String> {
        self.asked.borrow_mut().push(format!("universes {group:?}"));
        Ok(self.lists.iter().find(|(g, _)| *g == group).map(|(_, v)| v.clone()).unwrap_or(json!({"data": []})))
    }
}

#[test]
fn verify_asks_roblox_with_the_account_and_fails_closed() {
    let m = Mock::new();
    let g = block_on(verify(&m, "cookie", 126163313347522)).unwrap();
    assert_eq!(g.role, "owner");
    // A user's own game: no group lookup.
    assert!(!m.asked.borrow().iter().any(|a| a == "groups"));

    let mut m = Mock::new();
    m.universe = Ok(mm2());
    m.universe_of = Ok(66654135);
    m.perms = Ok(perms(66654135, false, false));
    let r = block_on(verify(&m, "cookie", 142823291)).unwrap_err();
    assert!(r.message.contains("can't edit"));

    let mut m = Mock::new();
    m.who = Err("signed-out".into());
    let r = block_on(verify(&m, "cookie", 1)).unwrap_err();
    assert!(r.message.contains("isn't signed in"));
    assert_eq!(m.asked.borrow().len(), 1, "nothing else is asked for a signed-out account");

    let mut m = Mock::new();
    m.perms = Err("Roblox is rate limiting; try again in a moment".into());
    let r = block_on(verify(&m, "cookie", 1)).unwrap_err();
    assert!(r.message.contains("Couldn't confirm"), "{}", r.message);

    let mut m = Mock::new();
    m.universe = Ok(group_game(10774313622, 77));
    m.groups = Err("HTTP 500".into());
    assert!(block_on(verify(&m, "cookie", 1)).is_err(), "a group game whose groups can't be read is refused");

    assert!(block_on(verify(&Mock::new(), "cookie", 0)).is_err());
}

#[test]
fn editable_games_lists_only_what_roblox_lets_the_account_edit() {
    let mut m = Mock::new();
    let u = |id: u64, ty: &str, creator: u64| json!({"id": id, "name": format!("g{id}"), "rootPlaceId": id * 10, "creatorType": ty, "creatorTargetId": creator, "creatorName": "x", "privacyType": "Public"});
    m.lists = vec![
        (None, json!({"data": [u(2, "User", ME), u(3, "User", ME)]})),
        (Some(77), json!({"data": [u(4, "Group", 77), u(7, "Group", 77), u(9, "Group", 77)]})),
    ];
    m.groups = Ok(json!({"data": [{"id": 77, "name": "Studio"}]}));
    let (user, _, games) = block_on(editable_games(&m, "cookie")).unwrap();
    assert_eq!(user, ME);
    let got: Vec<(u64, &str)> = games.iter().map(|g| (g.universe_id, g.role.as_str())).collect();
    assert_eq!(got, vec![(2, "owner"), (4, "group"), (7, "collaborator")]);
    assert_eq!(games[0].place_id, 20);
}

fn cfg(bots: u32, accounts: usize) -> Config {
    Config {
        place_id: 126163313347522,
        creator_account: "creator".into(),
        accounts: (0..accounts).map(|i| format!("a{i}")).collect(),
        bots,
        minutes: 5,
        behaviour: Behaviour::Wander { radius: 40.0, jump_chance: 0.3 },
        ramp: Ramp::Linear { seconds: 60 },
        server: ServerMode::Same,
        job_id: None,
        server_clock: None,
        join_gap_ms: None,
    }
}

#[test]
fn caps_hold() {
    let full = Caps::full();
    assert!(validate(cfg(100, 100), &full).is_ok());
    assert!(validate(cfg(101, 120), &full).unwrap_err().contains("At most 100"));
    let web = Caps::shared(8, 20);
    let e = validate(cfg(9, 20), &web).unwrap_err();
    assert!(e.contains("At most 8") && e.contains("desktop app"), "{e}");
    let mut c = cfg(5, 10);
    c.minutes = 31;
    assert!(validate(c.clone(), &full).is_err());
    c.minutes = 0;
    assert!(validate(c, &full).is_err());
    // Each bot needs its own account; the creator account is never one.
    assert!(validate(cfg(5, 4), &full).unwrap_err().contains("one session per account"));
    let mut c = cfg(2, 2);
    c.accounts.push("creator".into());
    c.accounts.push("a0".into());
    let ok = validate(c, &full).unwrap();
    assert_eq!(ok.accounts, vec!["a0", "a1"]);
    let mut c = cfg(2, 1);
    c.accounts.push("creator".into());
    assert!(validate(c, &full).is_err());
    // Join rate.
    let mut c = cfg(2, 2);
    c.join_gap_ms = Some(500);
    assert!(validate(c.clone(), &full).is_err());
    c.join_gap_ms = None;
    assert_eq!(validate(c, &full).unwrap().join_gap_ms, Some(DEFAULT_JOIN_GAP_MS));
    // Behaviours.
    let mut c = cfg(2, 2);
    c.behaviour = Behaviour::Stress { remotes: vec![RemoteCall { path: "ReplicatedStorage.Buy".into(), args: "1".into() }], per_second: 50.0 };
    assert!(validate(c.clone(), &full).is_err());
    c.behaviour = Behaviour::Stress { remotes: vec![], per_second: 1.0 };
    assert!(validate(c.clone(), &full).is_err());
    c.behaviour = Behaviour::Stress { remotes: vec![RemoteCall { path: "game.ReplicatedStorage[\"Buy\"]".into(), args: "1, \"Sword\"".into() }], per_second: 2.0 };
    assert!(validate(c.clone(), &full).is_ok());
    c.behaviour = Behaviour::Stress { remotes: vec![RemoteCall { path: "a;os.exit()".into(), args: String::new() }], per_second: 2.0 };
    assert!(validate(c.clone(), &full).is_err());
    c.behaviour = Behaviour::Chatty { every_seconds: 2, wander: false };
    assert!(validate(c.clone(), &full).is_err(), "no chat spam");
    c.behaviour = Behaviour::Custom { source: " ".into() };
    assert!(validate(c.clone(), &full).is_err());
    c.behaviour = Behaviour::Custom { source: "x".repeat(70_000) };
    assert!(validate(c.clone(), &full).is_err());
    c.behaviour = Behaviour::Idle;
    c.job_id = Some("not-a-job".into());
    assert!(validate(c.clone(), &full).is_err());
    c.job_id = Some("ABCDEF01-2345-6789-abcd-ef0123456789".into());
    assert_eq!(validate(c, &full).unwrap().job_id.as_deref(), Some("abcdef01-2345-6789-abcd-ef0123456789"));
}

#[test]
fn config_reads_the_apps_json() {
    let v = json!({"place_id": 1, "creator_account": "c", "accounts": ["a", "b"], "bots": 2, "minutes": 3,
        "behaviour": {"kind": "chatty", "every_seconds": 30}, "ramp": {"kind": "steps", "every_seconds": 10, "add": 1}, "server": "any"});
    let c: Config = serde_json::from_value(v).unwrap();
    assert_eq!(c.behaviour, Behaviour::Chatty { every_seconds: 30, wander: false });
    assert_eq!(c.ramp, Ramp::Steps { every_seconds: 10, add: 1 });
    assert_eq!(c.server, ServerMode::Any);
    let w: Behaviour = serde_json::from_value(json!({"kind": "wander"})).unwrap();
    assert_eq!(w, Behaviour::Wander { radius: 40.0, jump_chance: 0.3 });
}

#[test]
fn ramps() {
    let linear = Ramp::Linear { seconds: 100 };
    assert_eq!(ramp_target(&linear, 10, 0), 1);
    assert_eq!(ramp_target(&linear, 10, 10_000), 1);
    assert_eq!(ramp_target(&linear, 10, 10_001), 2);
    assert_eq!(ramp_target(&linear, 10, 50_000), 5);
    assert_eq!(ramp_target(&linear, 10, 500_000), 10);
    let steps = Ramp::Steps { every_seconds: 30, add: 4 };
    assert_eq!(ramp_target(&steps, 10, 0), 4);
    assert_eq!(ramp_target(&steps, 10, 29_999), 4);
    assert_eq!(ramp_target(&steps, 10, 30_000), 8);
    assert_eq!(ramp_target(&steps, 10, 60_000), 10);
    assert_eq!(ramp_target(&Ramp::All, 7, 0), 7);
    assert_eq!(ramp_target(&Ramp::Linear { seconds: 0 }, 7, 0), 7);
}

#[test]
fn scheduler_follows_the_ramp_and_the_join_rate() {
    let none = HashSet::new();
    let mut s = Scheduler::new(vec!["a".into(), "b".into(), "c".into()], 3, Ramp::All, 2000);
    assert_eq!(s.next(0, 1000, 0, 10, &none).as_deref(), Some("a"));
    // Too soon after the last join.
    assert_eq!(s.next(500, 1500, 1, 10, &none), None);
    assert_eq!(s.next(2000, 3000, 1, 10, &none).as_deref(), Some("b"));
    // No free client slot.
    assert_eq!(s.next(4000, 5000, 2, 0, &none), None);
    assert_eq!(s.next(4000, 5000, 2, 1, &none).as_deref(), Some("c"));
    // All bots in: nothing more.
    assert_eq!(s.next(9000, 10_000, 3, 10, &none), None);

    // The ramp holds launches back.
    let mut s = Scheduler::new(vec!["a".into(), "b".into()], 2, Ramp::Linear { seconds: 60 }, 1500);
    assert!(s.next(0, 0, 0, 10, &none).is_some());
    assert_eq!(s.next(10_000, 10_000, 1, 10, &none), None, "1 of 2 bots wanted at 10 s");
    assert!(s.next(31_000, 31_000, 1, 10, &none).is_some());
}

#[test]
fn scheduler_rotates_accounts_one_session_each() {
    let mut s = Scheduler::new(vec!["a".into(), "b".into(), "c".into()], 2, Ramp::All, 0);
    let elsewhere: HashSet<String> = ["a".to_owned()].into();
    // "a" has a client outside the test: skipped.
    assert_eq!(s.next(0, 0, 0, 10, &elsewhere).as_deref(), Some("b"));
    assert_eq!(s.next(0, 0, 1, 10, &elsewhere).as_deref(), Some("c"));
    // b's bot hit a captcha: it's out; c's bot dropped: c rests 20 s.
    s.release("b", release_for("captcha", 0));
    s.release("c", release_for("279", 0));
    assert_eq!(s.next(1000, 1000, 0, 10, &elsewhere), None, "a is busy elsewhere, b out, c resting");
    assert_eq!(s.next(1000, 1000, 0, 10, &HashSet::new()).as_deref(), Some("a"));
    assert_eq!(s.next(21_000, 21_000, 1, 10, &HashSet::new()).as_deref(), Some("c"));
    // A busy account is never handed out twice.
    assert_eq!(s.next(30_000, 30_000, 0, 10, &HashSet::new()), None);
    assert!(!s.exhausted());
    s.release("a", Release::Out);
    s.release("c", Release::Out);
    assert!(s.exhausted());
}

#[test]
fn scheduler_gives_up_after_three_launches_per_bot() {
    let mut s = Scheduler::new((0..50).map(|i| format!("a{i}")).collect(), 2, Ramp::All, 0);
    let none = HashSet::new();
    let mut launched = 0;
    for t in 0..100 {
        if let Some(a) = s.next(t, t, 0, 10, &none) {
            launched += 1;
            s.release(&a, Release::Rest(0));
        }
    }
    assert_eq!(launched, 8);
    assert!(s.exhausted());
}

#[test]
fn failure_reasons() {
    assert_eq!(classify("Join failed: account_challenge_required").0, "captcha");
    assert_eq!(classify("Roblox did not authenticate this account session").0, "signin");
    assert_eq!(classify("Disconnected by the server (disconnection notification): \"Same account launched experience from different device.\" (code 273)").0, "273");
    assert_eq!(classify("peer closed · 279").0, "279");
    assert_eq!(classify("Kicked by the game: \"bye\" (code 267)").0, "kicked");
    assert_eq!(classify("Join rejected (status 6): The game is full").0, "full");
    assert_eq!(classify("Let's check if you can join this game.").0, "join_check");
    // Roblox's own text, as a live join on 6 Dec 2026 got it (typographic apostrophe).
    assert_eq!(classify("Roblox rejected this join: Let\u{2019}s check if you can join this game.").0, "join_check");
    assert_eq!(release_for("join_check", 5), Release::Out);
    assert_eq!(classify("something odd").0, "other");
    assert_eq!(release_for("captcha", 5), Release::Out);
    assert_eq!(release_for("279", 5), Release::Rest(20_005));
}

#[test]
fn bot_script_carries_its_config_safely() {
    let mut c = cfg(3, 3);
    c.server_clock = Some("Workspace@Tick]]".into());
    let src = bot_source("abc123", 2, &c, 42);
    assert!(src.starts_with("local RUN = \"abc123\" local SLOT = 2 local CONFIG_JSON = [=["), "{}", &src[..80]);
    assert!(src.contains("\"kind\":\"wander\""));
    assert!(src.contains("@@rove-api@@ lt:"));
    // A custom script runs on its own; the bot script idles.
    c.behaviour = Behaviour::Custom { source: "print(1)".into() };
    assert!(bot_source("x", 1, &c, 1).contains("\"kind\":\"idle\""));
}

fn grant() -> Grant {
    decide(ME, "mimiawee", 126163313347522, 10774313622, &mine(10774313622), &perms(10774313622, true, true), &Value::Null).unwrap()
}

#[test]
fn marks_feed_the_run_and_others_are_ignored() {
    let run = Run::new(cfg(2, 2), grant(), vec![]);
    run.state.lock().unwrap().bots.push(Bot {
        slot: 1, account: "a0".into(), label: "alt".into(), instance: 9, state: BotState::Connected, launched_ms: 0,
        connected_ms: Some(1), ended_ms: None, reason: None, code: None, job: Some("j".into()), ping: Some(50.0), ping_sum: 0.0,
        ping_n: 0, ping_max: 0.0, net: None, rates: NetRates::default(), net_off: false, sampler: false, spy_seq: 0, players: None,
        fired: 0, fired_failed: 0, chat: 0, clock_updates: None, clock_rate: None, invoke: (0, 0, 0), last_seq: 0, ready: false,
    });
    let id = run.id.clone();
    run.take_mark(9, &format!("@@rove-api@@ lt:{id} {{\"k\":\"t\",\"p\":14,\"c\":2,\"f\":{{\"ReplicatedStorage.Buy\":10}},\"cu\":150}}"));
    run.take_mark(9, "@@rove-api@@ lt:otherrun {\"k\":\"t\",\"p\":99}");
    run.take_mark(9, "@@rove-api@@ j1 ok number:1");
    run.take_mark(9, &format!("@@rove-api@@ lt:{id} {{\"k\":\"e\",\"ev\":\"teleport\",\"st\":\"Started\"}}"));
    {
        let mut st = run.state.lock().unwrap();
        assert_eq!(st.bots[0].players, Some(14));
        assert_eq!(st.chat_total, 2);
        assert_eq!(st.teleports, 1);
        assert_eq!(st.remotes["ReplicatedStorage.Buy"].fired, 10);
        let at = st.started_ms + 5000;
        run.push_sample(&mut st, at);
    }
    let s = run.status(0);
    let t = &s["timeline"][0];
    assert_eq!(t["players"], 14);
    assert_eq!(t["connected"], 1);
    assert_eq!(t["fired"], 2.0);
    assert_eq!(t["clock_hz"], 30.0);
    assert_eq!(s["remotes"][0]["path"], "ReplicatedStorage.Buy");
    assert_eq!(s["game"]["role"], "owner");
}

fn tl(points: &[(u64, f64, Option<f64>)]) -> Vec<Value> {
    points.iter().enumerate().map(|(i, (c, p, inv))| json!({"t": i * 5, "connected": c, "ping_p95": p, "players": c, "invoke_ms": inv})).collect()
}

#[test]
fn summaries() {
    let calm = tl(&[(1, 60.0, None), (5, 62.0, None), (10, 70.0, None)]);
    let input = |timeline: &'static [Value], ever: u32, kicks: u32| SummaryInput {
        bots: 10, connected_peak: 10, ever_connected: ever, failed: 0, kicks, teleports: 0, timeline,
        errors: 0, error_groups: 0, top_failure: None, end: String::new(),
    };
    let calm: &'static [Value] = Box::leak(calm.into_boxed_slice());
    let (v, lines) = summarize(&input(calm, 10, 0));
    assert_eq!(v, "held");
    assert!(lines[0].starts_with("10 of 10 bots joined"));
    let laggy: &'static [Value] = Box::leak(tl(&[(1, 60.0, Some(40.0)), (5, 90.0, Some(80.0)), (10, 400.0, Some(900.0))]).into_boxed_slice());
    let (v, lines) = summarize(&input(laggy, 10, 0));
    assert_eq!(v, "strained");
    assert!(lines.iter().any(|l| l.contains("more than doubled")));
    assert_eq!(summarize(&input(calm, 10, 6)).0, "failed");
    let mut none = input(calm, 0, 0);
    none.top_failure = Some("Roblox asked the account for a captcha".into());
    let (v, lines) = summarize(&none);
    assert_eq!(v, "failed");
    assert!(lines[0].contains("captcha"));
}
