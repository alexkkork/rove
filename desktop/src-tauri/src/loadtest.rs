//! Load tests: a creator points Rove at their own experience and bots (their
//! own alt accounts, one client each) join and behave like players, while
//! Rove records how the server held up.
//!
//! Shared by the desktop app (lib.rs) and rove-web (loadtest_web.rs); each
//! host supplies its clients, accounts and limits through `Host`.
//!
//! The guard (loadtest_owner.rs): before any bot joins, Roblox must confirm
//! that the creator account can edit the experience. The creator account
//! never plays; bots are the other accounts the person picked, at most one
//! session each, rotating when one fails. Bot count, duration and join rate
//! are capped (`MAX_BOTS`, `MAX_MINUTES`, `MIN_JOIN_GAP_MS`, plus the host's
//! own client limit).
//!
//! What a run measures, every 5 s: each bot's state, ping and packet rates
//! (the network inspector's counters), remote calls (the spy, on up to three
//! sampled bots, plus what the bots' own scripts fired), what bots see of the
//! server (player count, the game's own replicated server clock when named,
//! teleports; kicks come from the client's end reason) and the errors bots'
//! consoles printed, grouped. The bot script (loadtest_bot.lua) reports
//! through tagged lines the client manager takes out of the console.
use crate::instances::{LaunchOptions, LaunchSpec, Manager, API_MARK};
use crate::loadtest_owner::{self as owner, Grant};
use crate::roblox::Rbx;
use crate::util;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

/// Bots in one run, anywhere.
pub const MAX_BOTS: u32 = 100;
/// Longest run.
pub const MAX_MINUTES: u32 = 30;
/// Joins are at least this far apart (at most 40 a minute).
pub const MIN_JOIN_GAP_MS: u64 = 1500;
pub const DEFAULT_JOIN_GAP_MS: u64 = 2500;
/// Fastest remote rate one bot may be asked for.
pub const MAX_REMOTE_RATE: f64 = 10.0;
const SAMPLE_MS: u64 = 5000;
const GRANT_TTL: Duration = Duration::from_secs(600);
const KEEP_REPORTS: usize = 10;
/// Bots sampled with the remote spy.
const SPY_SAMPLES: usize = 3;
const BOT_LUA: &str = include_str!("loadtest_bot.lua");
const MARK_TAG: &str = "lt:";

// ---------- what a host provides ----------

pub struct BotAccount {
    pub user_id: u64,
    pub label: String,
    pub cookie: String,
}

pub trait Host: Send + Sync + 'static {
    fn manager(&self) -> Arc<Manager>;
    /// An account's id, label and cookie (the cookie only ever goes to the
    /// client launch and Roblox).
    fn account(&self, id: &str) -> Result<BotAccount, String>;
    /// Client slots free right now.
    fn room(&self) -> usize;
    /// Live status for the app (rove://loadtest).
    fn emit(&self, _status: Value) {}
    /// False once the session that owns the run is gone.
    fn alive(&self) -> bool {
        true
    }
}

/// Runs a run's loop on the host's runtime.
pub type Spawner = fn(BoxFuture<'static, ()>);

#[derive(Serialize, Clone, Debug)]
pub struct Caps {
    pub max_bots: u32,
    pub max_minutes: u32,
    pub min_join_gap_ms: u64,
    /// Shown next to the bot count (the web's small cap).
    pub note: Option<String>,
}

impl Caps {
    pub fn full() -> Self {
        Self { max_bots: MAX_BOTS, max_minutes: MAX_MINUTES, min_join_gap_ms: MIN_JOIN_GAP_MS, note: None }
    }
    /// A shared server: at most what one visitor may run.
    #[allow(dead_code)]
    pub fn shared(per_visitor: usize, total: usize) -> Self {
        let max = (per_visitor as u32).clamp(1, MAX_BOTS);
        Self {
            max_bots: max,
            note: Some(format!(
                "Rove on the web runs up to {max} bots per person ({total} clients across the whole server). The Rove desktop app runs up to {MAX_BOTS}."
            )),
            ..Self::full()
        }
    }
}

// ---------- configuration ----------

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Behaviour {
    Idle,
    Wander {
        #[serde(default = "default_radius")]
        radius: f64,
        #[serde(default = "default_jump")]
        jump_chance: f64,
    },
    Chatty {
        #[serde(default = "default_chat_every")]
        every_seconds: u32,
        #[serde(default)]
        wander: bool,
    },
    Stress {
        remotes: Vec<RemoteCall>,
        #[serde(default = "default_rate")]
        per_second: f64,
    },
    Custom {
        source: String,
    },
}

fn default_radius() -> f64 {
    40.0
}
fn default_jump() -> f64 {
    0.3
}
fn default_chat_every() -> u32 {
    45
}
fn default_rate() -> f64 {
    1.0
}

impl Default for Behaviour {
    fn default() -> Self {
        Behaviour::Idle
    }
}

/// One of the game's own remotes and the arguments to send it, as Luau
/// expressions (`1, "Sword"`), like the network page's spy copies them.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct RemoteCall {
    pub path: String,
    #[serde(default)]
    pub args: String,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Ramp {
    /// As fast as the join rate allows.
    All,
    /// Evenly over `seconds`.
    Linear { seconds: u32 },
    /// `add` more bots every `every_seconds`.
    Steps { every_seconds: u32, add: u32 },
}

impl Default for Ramp {
    fn default() -> Self {
        Ramp::Linear { seconds: 60 }
    }
}

#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ServerMode {
    /// Every bot in the first bot's server (or `job_id`).
    #[default]
    Same,
    /// Wherever Roblox's matchmaking puts each one.
    Any,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct Config {
    pub place_id: u64,
    /// The account Roblox checks: it must be able to edit the experience. It never plays.
    pub creator_account: String,
    /// Bot accounts, used in turn; one session each.
    pub accounts: Vec<String>,
    pub bots: u32,
    pub minutes: u32,
    #[serde(default)]
    pub behaviour: Behaviour,
    #[serde(default)]
    pub ramp: Ramp,
    #[serde(default)]
    pub server: ServerMode,
    #[serde(default)]
    pub job_id: Option<String>,
    /// A value (or `Path@Attribute`) the game's server updates; its update
    /// rate is charted as the server's rate.
    #[serde(default)]
    pub server_clock: Option<String>,
    #[serde(default)]
    pub join_gap_ms: Option<u64>,
}

fn valid_job(job: &str) -> bool {
    job.len() == 36 && job.chars().enumerate().all(|(i, c)| if matches!(i, 8 | 13 | 18 | 23) { c == '-' } else { c.is_ascii_hexdigit() })
}

fn valid_path(path: &str) -> bool {
    !path.trim().is_empty()
        && path.len() <= 200
        && path.chars().all(|c| c.is_alphanumeric() || " _-.[]\"'@:#()".contains(c))
}

/// Checks a request against the hard limits and the host's caps. Returns
/// the config with defaults filled in.
pub fn validate(mut cfg: Config, caps: &Caps) -> Result<Config, String> {
    if cfg.place_id == 0 || cfg.place_id > (1 << 53) - 1 {
        return Err("Pick the experience to test".into());
    }
    if cfg.creator_account.is_empty() {
        return Err("Pick the creator account (the one that can edit the experience)".into());
    }
    if cfg.bots == 0 {
        return Err("Pick at least one bot".into());
    }
    if cfg.bots > caps.max_bots {
        return Err(match &caps.note {
            Some(note) => format!("At most {} bots here. {note}", caps.max_bots),
            None => format!("At most {} bots in one load test", caps.max_bots),
        });
    }
    if !(1..=caps.max_minutes).contains(&cfg.minutes) {
        return Err(format!("A load test lasts 1 to {} minutes", caps.max_minutes));
    }
    let mut seen = HashSet::new();
    cfg.accounts.retain(|a| !a.is_empty() && *a != cfg.creator_account && seen.insert(a.clone()));
    cfg.accounts.truncate(500);
    if cfg.accounts.is_empty() {
        return Err("Pick the accounts the bots use (not the creator account)".into());
    }
    if (cfg.accounts.len() as u32) < cfg.bots {
        return Err(format!(
            "{} bots need {} accounts; you picked {}. Roblox allows one session per account.",
            cfg.bots,
            cfg.bots,
            cfg.accounts.len()
        ));
    }
    if let Some(job) = cfg.job_id.as_deref().map(str::trim).filter(|j| !j.is_empty()) {
        if !valid_job(job) {
            return Err("A server ID looks like 8-4-4-4-12 hexadecimal digits".into());
        }
        cfg.job_id = Some(job.to_lowercase());
    } else {
        cfg.job_id = None;
    }
    cfg.server_clock = cfg.server_clock.map(|c| c.trim().to_owned()).filter(|c| !c.is_empty());
    if let Some(clock) = &cfg.server_clock {
        if !valid_path(clock) {
            return Err("The server clock is a path like ReplicatedStorage.ServerTime or Workspace@Tick".into());
        }
    }
    let gap = cfg.join_gap_ms.unwrap_or(DEFAULT_JOIN_GAP_MS);
    if !(caps.min_join_gap_ms..=60_000).contains(&gap) {
        return Err(format!("Joins are {:.1} to 60 seconds apart", caps.min_join_gap_ms as f64 / 1000.0));
    }
    cfg.join_gap_ms = Some(gap);
    match &mut cfg.ramp {
        Ramp::All => {}
        Ramp::Linear { seconds } => {
            if *seconds > caps.max_minutes * 60 {
                return Err("The ramp-up can't be longer than the test".into());
            }
        }
        Ramp::Steps { every_seconds, add } => {
            if *every_seconds == 0 || *every_seconds > 600 || *add == 0 {
                return Err("Steps add at least one bot, every 1 to 600 seconds".into());
            }
        }
    }
    match &mut cfg.behaviour {
        Behaviour::Idle => {}
        Behaviour::Wander { radius, jump_chance } => {
            if !radius.is_finite() || !(5.0..=500.0).contains(radius) {
                return Err("Wander radius is 5 to 500 studs".into());
            }
            if !jump_chance.is_finite() {
                *jump_chance = 0.3;
            }
            *jump_chance = jump_chance.clamp(0.0, 1.0);
        }
        Behaviour::Chatty { every_seconds, .. } => {
            if !(15..=600).contains(every_seconds) {
                return Err("Chatty bots speak every 15 to 600 seconds".into());
            }
        }
        Behaviour::Stress { remotes, per_second } => {
            remotes.retain(|r| !r.path.trim().is_empty());
            if remotes.is_empty() {
                return Err("Add at least one remote to call (record them from a client, or type their paths)".into());
            }
            if remotes.len() > 20 {
                return Err("At most 20 remotes".into());
            }
            for r in remotes.iter_mut() {
                r.path = r.path.trim().to_owned();
                if !valid_path(&r.path) {
                    return Err(format!("“{}” isn't a path to a remote (like ReplicatedStorage.Events.Buy)", r.path.chars().take(60).collect::<String>()));
                }
                if r.args.len() > 2000 {
                    return Err(format!("The arguments for {} are too long", r.path));
                }
            }
            if !per_second.is_finite() || !(0.1..=MAX_REMOTE_RATE).contains(per_second) {
                return Err(format!("Each bot calls remotes 0.1 to {MAX_REMOTE_RATE} times a second"));
            }
        }
        Behaviour::Custom { source } => {
            if source.trim().is_empty() {
                return Err("The custom script is empty".into());
            }
            if source.len() > 64 * 1024 {
                return Err("The custom script is limited to 64 KB".into());
            }
        }
    }
    Ok(cfg)
}

// ---------- the scheduler ----------

/// How many bots should be in the game `elapsed_ms` into the run.
pub fn ramp_target(ramp: &Ramp, bots: u32, elapsed_ms: u64) -> u32 {
    match *ramp {
        Ramp::All => bots,
        Ramp::Linear { seconds: 0 } => bots,
        Ramp::Linear { seconds } => {
            let want = (bots as u64 * elapsed_ms).div_ceil(seconds as u64 * 1000);
            (want.max(1) as u32).min(bots)
        }
        Ramp::Steps { every_seconds, add } => {
            let steps = elapsed_ms / (every_seconds.max(1) as u64 * 1000) + 1;
            (steps.saturating_mul(add as u64)).min(bots as u64) as u32
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Pool {
    Free,
    Busy,
    /// Resting until this time (ms).
    Until(u64),
    /// Not used again this run (captcha, signed out, in use elsewhere).
    Out,
}

/// What happens to an account when its bot ends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Release {
    Free,
    Rest(u64),
    Out,
}

/// Decides when the next bot joins and with which account: follows the
/// ramp, keeps joins `gap_ms` apart, uses accounts in turn (one session
/// each), and gives up after three launches per bot.
pub struct Scheduler {
    pub accounts: Vec<(String, Pool)>,
    cursor: usize,
    bots: u32,
    ramp: Ramp,
    gap_ms: u64,
    last_join: Option<u64>,
    pub launches: u32,
    max_launches: u32,
}

impl Scheduler {
    pub fn new(accounts: Vec<String>, bots: u32, ramp: Ramp, gap_ms: u64) -> Self {
        Self {
            accounts: accounts.into_iter().map(|a| (a, Pool::Free)).collect(),
            cursor: 0,
            bots,
            ramp,
            gap_ms,
            last_join: None,
            launches: 0,
            max_launches: bots * 3 + 2,
        }
    }

    pub fn target(&self, elapsed_ms: u64) -> u32 {
        ramp_target(&self.ramp, self.bots, elapsed_ms)
    }

    fn usable(pool: &Pool, now_ms: u64) -> bool {
        match pool {
            Pool::Free => true,
            Pool::Until(t) => *t <= now_ms,
            Pool::Busy | Pool::Out => false,
        }
    }

    /// The account to launch now, if a bot should join now. `active` counts
    /// bots joining or in the game; `elsewhere` are accounts with a client
    /// outside this run.
    pub fn next(&mut self, elapsed_ms: u64, now_ms: u64, active: u32, room: usize, elsewhere: &HashSet<String>) -> Option<String> {
        if active >= self.target(elapsed_ms) || active >= self.bots || room == 0 || self.launches >= self.max_launches {
            return None;
        }
        if self.last_join.is_some_and(|t| now_ms < t + self.gap_ms) {
            return None;
        }
        let n = self.accounts.len();
        for step in 0..n {
            let i = (self.cursor + step) % n;
            let (id, pool) = &self.accounts[i];
            if Self::usable(pool, now_ms) && !elsewhere.contains(id) {
                let id = id.clone();
                self.accounts[i].1 = Pool::Busy;
                self.cursor = (i + 1) % n;
                self.last_join = Some(now_ms);
                self.launches += 1;
                return Some(id);
            }
        }
        None
    }

    pub fn release(&mut self, account: &str, how: Release) {
        if let Some((_, pool)) = self.accounts.iter_mut().find(|(a, _)| a == account) {
            *pool = match how {
                Release::Free => Pool::Free,
                Release::Rest(until) => Pool::Until(until),
                Release::Out => Pool::Out,
            };
        }
    }

    /// No bot can ever join again: every account is out, or the launch budget is spent.
    pub fn exhausted(&self) -> bool {
        self.launches >= self.max_launches || self.accounts.iter().all(|(_, p)| *p == Pool::Out)
    }
}

/// Why a bot didn't join or left: (code, label for people).
pub fn classify(reason: &str) -> (&'static str, &'static str) {
    let r = reason.to_lowercase().replace('\u{2019}', "'");
    let has = |words: &[&str]| words.iter().any(|w| r.contains(w));
    if has(&["account_challenge", "captcha", "challenge"]) {
        ("captcha", "Roblox asked the account for a captcha")
    } else if has(&["kicked by the game", "you were kicked", "kick"]) {
        ("kicked", "Kicked by the game")
    } else if has(&["273"]) {
        ("273", "The account joined somewhere else (273)")
    } else if has(&["279"]) {
        ("279", "Couldn't connect to the server (279)")
    } else if has(&["277"]) {
        ("277", "Lost the connection (277)")
    } else if has(&["did not authenticate", "signed-out", "sign-in has expired", "not authenticated", "moderated", "banned"]) {
        ("signin", "The account's sign-in doesn't work")
    } else if has(&["full", "status 6"]) {
        ("full", "The server was full")
    } else if has(&["let's check if you can join", "status 30", "rejected this join"]) {
        ("join_check", "Roblox's join check stopped it")
    } else if has(&["unauthorized", "not authorized", "don't have permission", "do not have permission", "restricted", "status 12", "private"]) {
        ("access", "The account can't join this experience")
    } else if has(&["shut down", "shutdown", "server closed", "260"]) {
        ("shutdown", "The server shut down")
    } else if has(&["timed out", "timeout", "no response"]) {
        ("timeout", "The connection timed out")
    } else {
        ("other", "Other")
    }
}

/// How long an account rests after its bot ended this way.
fn release_for(code: &str, now_ms: u64) -> Release {
    match code {
        "captcha" | "signin" | "273" | "access" | "join_check" => Release::Out,
        "kicked" => Release::Rest(now_ms + 60_000),
        _ => Release::Rest(now_ms + 20_000),
    }
}

/// A Luau long string holding `text` verbatim.
fn long_string(text: &str) -> String {
    let mut eq = String::new();
    while text.contains(&format!("]{eq}]")) {
        eq.push('=');
    }
    format!("[{eq}[{text}]{eq}]")
}

/// The script one bot runs.
pub fn bot_source(run_id: &str, slot: u32, cfg: &Config, seed: u64) -> String {
    let behaviour = match &cfg.behaviour {
        Behaviour::Custom { .. } => json!({"kind": "idle"}),
        other => serde_json::to_value(other).unwrap_or(json!({"kind": "idle"})),
    };
    let config = json!({
        "bots": cfg.bots,
        "seed": seed % 1_000_000,
        "behaviour": behaviour,
        "server_clock": cfg.server_clock,
    });
    format!(
        "local RUN = \"{run_id}\" local SLOT = {slot} local CONFIG_JSON = {}\n{BOT_LUA}",
        long_string(&config.to_string())
    )
}

// ---------- a run ----------

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum BotState {
    Joining,
    Connected,
    Failed,
    Ended,
    Left,
}

#[derive(Default, Clone, Copy)]
struct NetTotals {
    at_ms: u64,
    in_packets: u64,
    out_packets: u64,
    in_bytes: u64,
    out_bytes: u64,
    remotes_in: u64,
    remotes_out: u64,
    physics_in: u64,
}

#[derive(Default, Clone, Copy)]
struct NetRates {
    in_pps: f64,
    out_pps: f64,
    in_kbps: f64,
    out_kbps: f64,
    remotes_in: f64,
    remotes_out: f64,
    physics_in: f64,
}

struct Bot {
    slot: u32,
    account: String,
    label: String,
    instance: u32,
    state: BotState,
    launched_ms: u64,
    connected_ms: Option<u64>,
    ended_ms: Option<u64>,
    reason: Option<String>,
    code: Option<&'static str>,
    job: Option<String>,
    ping: Option<f64>,
    ping_sum: f64,
    ping_n: u64,
    ping_max: f64,
    net: Option<NetTotals>,
    rates: NetRates,
    net_off: bool,
    sampler: bool,
    spy_seq: u64,
    players: Option<u32>,
    fired: u64,
    fired_failed: u64,
    chat: u64,
    clock_updates: Option<u64>,
    clock_rate: Option<f64>,
    invoke: (u64, u64, u64),
    last_seq: u64,
    ready: bool,
}

#[derive(Default, Clone, Serialize)]
struct RemoteStat {
    path: String,
    kinds: Vec<String>,
    /// Calls the spy saw on the sampled bots.
    spied_in: u64,
    spied_out: u64,
    /// Calls the bots' own script made (stress), on every bot.
    fired: u64,
    failed: u64,
    /// Highest 5 s rate, calls a second.
    peak_per_s: f64,
    #[serde(skip)]
    window: u64,
}

#[derive(Clone, Serialize)]
struct ErrorGroup {
    text: String,
    level: String,
    count: u64,
    bots: Vec<u32>,
    first_s: u64,
}

struct RunState {
    phase: &'static str,
    started_ms: u64,
    ended_ms: Option<u64>,
    end: Option<String>,
    bots: Vec<Bot>,
    timeline: Vec<Value>,
    events: Vec<Value>,
    errors: HashMap<String, ErrorGroup>,
    remotes: HashMap<String, RemoteStat>,
    failures: BTreeMap<&'static str, (&'static str, u64)>,
    notes: Vec<String>,
    job: Option<String>,
    last_sample_ms: u64,
    chat_total: u64,
    teleports: u64,
    kicks: u64,
    window_errors: u64,
    window_chat: u64,
    window_fired: u64,
    window_teleports: u64,
    spy_bots: usize,
    target: u32,
}

pub struct Run {
    pub id: String,
    cfg: Config,
    grant: Grant,
    excluded: Vec<String>,
    seed: u64,
    cancel: AtomicBool,
    inbox: Mutex<Vec<(u32, String)>>,
    state: Mutex<RunState>,
}

fn pct(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    Some(sorted[i.min(sorted.len() - 1)])
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

/// Error text with numbers and quoted names made generic, so the same error
/// from different bots groups together.
fn error_key(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_digit = false;
    for c in text.chars().take(240) {
        if c.is_ascii_digit() {
            if !last_digit {
                out.push('#');
            }
            last_digit = true;
        } else {
            last_digit = false;
            out.push(c);
        }
    }
    out
}

impl Run {
    fn new(cfg: Config, grant: Grant, excluded: Vec<String>) -> Self {
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_owned();
        let seed = util::now_ms() ^ (cfg.place_id.rotate_left(17));
        Self {
            id,
            cfg,
            grant,
            excluded,
            seed,
            cancel: AtomicBool::new(false),
            inbox: Mutex::new(Vec::new()),
            state: Mutex::new(RunState {
                phase: "starting",
                started_ms: util::now_ms(),
                ended_ms: None,
                end: None,
                bots: Vec::new(),
                timeline: Vec::new(),
                events: Vec::new(),
                errors: HashMap::new(),
                remotes: HashMap::new(),
                failures: BTreeMap::new(),
                notes: Vec::new(),
                job: None,
                last_sample_ms: 0,
                chat_total: 0,
                teleports: 0,
                kicks: 0,
                window_errors: 0,
                window_chat: 0,
                window_fired: 0,
                window_teleports: 0,
                spy_bots: 0,
                target: 0,
            }),
        }
    }

    pub fn running(&self) -> bool {
        self.state.lock().unwrap().ended_ms.is_none()
    }

    fn event(st: &mut RunState, kind: &str, slot: Option<u32>, text: String) {
        let t = util::now_ms().saturating_sub(st.started_ms) / 1000;
        st.events.push(json!({"t": t, "kind": kind, "bot": slot, "text": text}));
        if st.events.len() > 2000 {
            st.events.drain(..500);
        }
    }

    fn note(st: &mut RunState, text: &str) {
        if !st.notes.iter().any(|n| n == text) {
            st.notes.push(text.to_owned());
        }
    }

    /// One tagged line from a bot's script.
    fn take_mark(&self, client: u32, text: &str) {
        let Some(rest) = text.strip_prefix(API_MARK).and_then(|t| t.strip_prefix(MARK_TAG)) else { return };
        let Some((run, body)) = rest.split_once(' ') else { return };
        if run != self.id {
            return;
        }
        let Ok(data) = serde_json::from_str::<Value>(body.trim()) else { return };
        let mut st = self.state.lock().unwrap();
        let st = &mut *st;
        let Some(index) = st.bots.iter().rposition(|b| b.instance == client) else { return };
        let slot = st.bots[index].slot;
        match data["k"].as_str() {
            Some("t") => {
                let b = &mut st.bots[index];
                b.players = data["p"].as_u64().map(|p| p as u32);
                let chat = data["c"].as_u64().unwrap_or(0);
                b.chat += chat;
                st.chat_total += chat;
                st.window_chat += chat;
                if let Some(u) = data["cu"].as_u64() {
                    b.clock_updates = Some(u);
                }
                b.clock_rate = data["cr"].as_f64().filter(|r| r.is_finite());
                if let Some(iv) = data["iv"].as_array() {
                    let n = iv.first().and_then(Value::as_u64).unwrap_or(0);
                    let sum = iv.get(1).and_then(Value::as_u64).unwrap_or(0);
                    let max = iv.get(2).and_then(Value::as_u64).unwrap_or(0);
                    b.invoke = (b.invoke.0 + n, b.invoke.1 + sum, b.invoke.2.max(max));
                }
                let mut fired_now = 0;
                for (path, n) in data["f"].as_object().into_iter().flatten() {
                    let n = n.as_u64().unwrap_or(0);
                    fired_now += n;
                    let r = st.remotes.entry(path.clone()).or_insert_with(|| RemoteStat { path: path.clone(), ..Default::default() });
                    r.fired += n;
                    r.window += n;
                    if !r.kinds.iter().any(|k| k == "fired by bots") {
                        r.kinds.push("fired by bots".into());
                    }
                }
                let mut failed_now = 0;
                for (path, n) in data["ff"].as_object().into_iter().flatten() {
                    let n = n.as_u64().unwrap_or(0);
                    failed_now += n;
                    st.remotes.entry(path.clone()).or_insert_with(|| RemoteStat { path: path.clone(), ..Default::default() }).failed += n;
                }
                let b = &mut st.bots[index];
                b.fired += fired_now;
                b.fired_failed += failed_now;
                st.window_fired += fired_now;
            }
            Some("e") => match data["ev"].as_str() {
                Some("teleport") => {
                    st.teleports += 1;
                    st.window_teleports += 1;
                    let state = data["st"].as_str().unwrap_or("").to_owned();
                    Self::event(st, "teleport", Some(slot), format!("The game teleported bot {slot} ({state})"));
                }
                Some("ready") => st.bots[index].ready = true,
                _ => {}
            },
            _ => {}
        }
    }

    /// Bot states from the client manager.
    fn update_bots(&self, manager: &Manager, sched: &mut Scheduler) {
        let views = manager.views();
        let now = util::now_ms();
        let mut st = self.state.lock().unwrap();
        let st = &mut *st;
        let stopping = st.phase == "stopping";
        for i in 0..st.bots.len() {
            let (instance, state) = (st.bots[i].instance, st.bots[i].state);
            if !matches!(state, BotState::Joining | BotState::Connected) {
                continue;
            }
            let view = views.iter().find(|v| v.id == instance);
            let ended = view.map_or(true, |v| v.ended_at.is_some());
            if let Some(v) = view {
                let b = &mut st.bots[i];
                if let Some(rtt) = v.rtt_ms.filter(|r| r.is_finite() && *r > 0.0) {
                    b.ping = Some(rtt);
                }
                if let Some(job) = v.job_id.clone().filter(|j| !j.is_empty()) {
                    b.job = Some(job);
                }
            }
            if ended {
                let reason = view.and_then(|v| v.end_reason.clone()).unwrap_or_else(|| "The client was removed".into());
                let (code, label) = classify(&reason);
                let slot = st.bots[i].slot;
                let account = st.bots[i].account.clone();
                st.bots[i].ended_ms = Some(now);
                st.bots[i].reason = Some(reason.clone());
                if stopping {
                    st.bots[i].state = BotState::Left;
                    sched.release(&account, Release::Free);
                    continue;
                }
                if state == BotState::Joining {
                    st.bots[i].state = BotState::Failed;
                    st.bots[i].code = Some(code);
                    st.failures.entry(code).or_insert((label, 0)).1 += 1;
                    Self::event(st, "failed", Some(slot), format!("Bot {slot} couldn't join: {reason}"));
                    sched.release(&account, release_for(code, now));
                } else {
                    st.bots[i].state = BotState::Ended;
                    st.bots[i].code = Some(code);
                    if code == "kicked" {
                        st.kicks += 1;
                        st.failures.entry(code).or_insert((label, 0)).1 += 1;
                        Self::event(st, "kick", Some(slot), format!("Bot {slot}: {reason}"));
                    } else {
                        st.failures.entry(code).or_insert((label, 0)).1 += 1;
                        Self::event(st, "dropped", Some(slot), format!("Bot {slot} left: {reason}"));
                    }
                    sched.release(&account, release_for(code, now));
                }
                continue;
            }
            let v = view.unwrap();
            if state == BotState::Joining && (v.connected_at.is_some() || v.phase == "connected" || v.luau_ready) {
                let b = &mut st.bots[i];
                b.state = BotState::Connected;
                b.connected_ms = Some(now);
                let slot = b.slot;
                let took = now.saturating_sub(b.launched_ms) as f64 / 1000.0;
                let job = b.job.clone();
                Self::event(st, "joined", Some(slot), format!("Bot {slot} joined in {took:.1} s"));
                if self.cfg.server == ServerMode::Same && st.job.is_none() {
                    st.job = job;
                }
            }
            if let Some(b) = st.bots.get_mut(i).filter(|b| b.state == BotState::Connected) {
                if let Some(p) = b.ping {
                    b.ping_sum += p;
                    b.ping_n += 1;
                    b.ping_max = b.ping_max.max(p);
                }
            }
        }
    }

    fn launch(&self, manager: &Arc<Manager>, host: &dyn Host, account: &str, job: Option<String>) -> Result<u32, String> {
        let acc = host.account(account)?;
        let slot = {
            let st = self.state.lock().unwrap();
            st.bots.len() as u32 + 1
        };
        let left_min = {
            let st = self.state.lock().unwrap();
            let elapsed = util::now_ms().saturating_sub(st.started_ms);
            ((self.cfg.minutes as u64 * 60_000).saturating_sub(elapsed) / 60_000 + 2).clamp(1, 60)
        };
        let spec = LaunchSpec {
            account_id: Some(account.to_owned()),
            label: format!("bot {slot} · {}", acc.label),
            sandbox: false,
            place_id: Some(self.grant.place_id),
            job_id: job.clone(),
            private_link: None,
            game_name: Some(format!("{} · load test", self.grant.name)),
            options: LaunchOptions { lightweight: false, physics: true, lua_memory_mib: 64, minutes: left_min, auto_rejoin: false, endless: false },
        };
        let instance = manager.spawn(spec, Some(acc.cookie))?;
        manager.execute(&[instance], &bot_source(&self.id, slot, &self.cfg, self.seed));
        if let Behaviour::Custom { source } = &self.cfg.behaviour {
            manager.execute(&[instance], source);
        }
        let mut st = self.state.lock().unwrap();
        st.bots.push(Bot {
            slot,
            account: account.to_owned(),
            label: acc.label,
            instance,
            state: BotState::Joining,
            launched_ms: util::now_ms(),
            connected_ms: None,
            ended_ms: None,
            reason: None,
            code: None,
            job,
            ping: None,
            ping_sum: 0.0,
            ping_n: 0,
            ping_max: 0.0,
            net: None,
            rates: NetRates::default(),
            net_off: false,
            sampler: false,
            spy_seq: 0,
            players: None,
            fired: 0,
            fired_failed: 0,
            chat: 0,
            clock_updates: None,
            clock_rate: None,
            invoke: (0, 0, 0),
            last_seq: 0,
            ready: false,
        });
        Ok(instance)
    }

    /// Packet counters, the spy on sampled bots, and console errors.
    async fn sample(&self, manager: &Manager) {
        let (connected, samplers): (Vec<u32>, Vec<(u32, u64)>) = {
            let mut st = self.state.lock().unwrap();
            let mut want = SPY_SAMPLES.saturating_sub(st.spy_bots);
            let mut newly = 0;
            for b in st.bots.iter_mut().filter(|b| b.state == BotState::Connected && !b.net_off) {
                if want > 0 && !b.sampler && b.net.is_some() {
                    b.sampler = true;
                    want -= 1;
                    newly += 1;
                }
            }
            st.spy_bots += newly;
            let live = st.bots.iter().filter(|b| b.state == BotState::Connected && !b.net_off);
            (live.clone().map(|b| b.instance).collect(), live.filter(|b| b.sampler).map(|b| (b.instance, b.spy_seq)).collect())
        };
        let stats = futures::future::join_all(connected.iter().map(|id| manager.net_request(*id, "stats", json!({})))).await;
        let spies = futures::future::join_all(samplers.iter().map(|(id, seq)| async move {
            if *seq == 0 {
                let _ = manager.net_request(*id, "set", json!({"spy": true})).await;
            }
            manager.net_request(*id, "spy", json!({"after": seq, "limit": 2000})).await
        }))
        .await;
        let now = util::now_ms();
        let mut st = self.state.lock().unwrap();
        let st = &mut *st;
        for (id, reply) in connected.iter().zip(stats) {
            let Some(b) = st.bots.iter_mut().rev().find(|b| b.instance == *id) else { continue };
            match reply {
                Ok(v) => {
                    let cat = |dir: &str, names: &[&str]| -> u64 {
                        v["categories"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter(|c| c["dir"] == dir && names.iter().any(|n| c["category"] == *n))
                            .filter_map(|c| c["packets"].as_u64())
                            .sum()
                    };
                    let totals = NetTotals {
                        at_ms: now,
                        in_packets: v["totals"]["in"]["packets"].as_u64().unwrap_or(0),
                        out_packets: v["totals"]["out"]["packets"].as_u64().unwrap_or(0),
                        in_bytes: v["totals"]["in"]["bytes"].as_u64().unwrap_or(0),
                        out_bytes: v["totals"]["out"]["bytes"].as_u64().unwrap_or(0),
                        remotes_in: cat("in", &["remotes"]),
                        remotes_out: cat("out", &["remotes"]),
                        physics_in: cat("in", &["physics", "movement"]),
                    };
                    if let Some(prev) = b.net.filter(|p| totals.at_ms > p.at_ms) {
                        let dt = (totals.at_ms - prev.at_ms) as f64 / 1000.0;
                        let r = |a: u64, b: u64| a.saturating_sub(b) as f64 / dt;
                        b.rates = NetRates {
                            in_pps: r(totals.in_packets, prev.in_packets),
                            out_pps: r(totals.out_packets, prev.out_packets),
                            in_kbps: r(totals.in_bytes, prev.in_bytes) * 8.0 / 1000.0,
                            out_kbps: r(totals.out_bytes, prev.out_bytes) * 8.0 / 1000.0,
                            remotes_in: r(totals.remotes_in, prev.remotes_in),
                            remotes_out: r(totals.remotes_out, prev.remotes_out),
                            physics_in: r(totals.physics_in, prev.physics_in),
                        };
                    } else {
                        let rates = &v["rates"];
                        b.rates.in_pps = rates["in_pps"].as_f64().unwrap_or(0.0);
                        b.rates.out_pps = rates["out_pps"].as_f64().unwrap_or(0.0);
                        b.rates.in_kbps = rates["in_bps"].as_f64().unwrap_or(0.0) * 8.0 / 1000.0;
                        b.rates.out_kbps = rates["out_bps"].as_f64().unwrap_or(0.0) * 8.0 / 1000.0;
                    }
                    b.net = Some(totals);
                }
                Err(e) if e.contains("no network tools") => {
                    b.net_off = true;
                    Self::note(st, "This Rove worker has no network inspector, so packet and remote rates are missing. Update Rove for them.");
                }
                Err(_) => {}
            }
        }
        for ((id, _), reply) in samplers.iter().zip(spies) {
            let Ok(v) = reply else { continue };
            if let Some(b) = st.bots.iter_mut().rev().find(|b| b.instance == *id) {
                b.spy_seq = v["seq"].as_u64().unwrap_or(b.spy_seq).max(1);
            }
            for call in v["calls"].as_array().into_iter().flatten() {
                let Some(path) = call["path"].as_str().filter(|p| !p.is_empty()) else { continue };
                let r = st.remotes.entry(path.to_owned()).or_insert_with(|| RemoteStat { path: path.to_owned(), ..Default::default() });
                let kind = call["kind"].as_str().unwrap_or("call").to_owned();
                if !r.kinds.contains(&kind) && r.kinds.len() < 6 {
                    r.kinds.push(kind);
                }
                if call["dir"] == "out" {
                    r.spied_out += 1;
                } else {
                    r.spied_in += 1;
                }
                r.window += 1;
            }
        }
        // Console errors and warnings, grouped.
        let elapsed_s = now.saturating_sub(st.started_ms) / 1000;
        for i in 0..st.bots.len() {
            if matches!(st.bots[i].state, BotState::Failed | BotState::Left) && st.bots[i].ended_ms.is_some_and(|t| now - t > 15_000) {
                continue;
            }
            let (instance, last, slot, reason) = (st.bots[i].instance, st.bots[i].last_seq, st.bots[i].slot, st.bots[i].reason.clone());
            let lines = manager.logs(Some(instance), 400);
            let mut newest = last;
            for l in lines.iter().filter(|l| l.seq > last) {
                newest = newest.max(l.seq);
                if !matches!(l.level.as_str(), "error" | "warn") || reason.as_deref() == Some(l.text.as_str()) {
                    continue;
                }
                let key = format!("{}|{}", l.level, error_key(&l.text));
                let g = st.errors.entry(key).or_insert_with(|| ErrorGroup {
                    text: l.text.chars().take(400).collect(),
                    level: l.level.clone(),
                    count: 0,
                    bots: Vec::new(),
                    first_s: elapsed_s,
                });
                g.count += l.repeat.max(1);
                if !g.bots.contains(&slot) && g.bots.len() < 100 {
                    g.bots.push(slot);
                }
                if l.level == "error" {
                    st.window_errors += l.repeat.max(1);
                }
            }
            st.bots[i].last_seq = newest;
        }
        if st.errors.len() > 500 {
            let mut keep: Vec<(String, ErrorGroup)> = st.errors.drain().collect();
            keep.sort_by(|a, b| b.1.count.cmp(&a.1.count));
            keep.truncate(300);
            st.errors = keep.into_iter().collect();
        }
        self.push_sample(st, now);
    }

    fn push_sample(&self, st: &mut RunState, now: u64) {
        let dt = if st.last_sample_ms == 0 { SAMPLE_MS as f64 / 1000.0 } else { (now.saturating_sub(st.last_sample_ms)).max(1000) as f64 / 1000.0 };
        st.last_sample_ms = now;
        let live: Vec<&Bot> = st.bots.iter().filter(|b| b.state == BotState::Connected).collect();
        let mut pings: Vec<f64> = live.iter().filter_map(|b| b.ping).collect();
        pings.sort_by(|a, b| a.partial_cmp(b).unwrap());
        // Players: the largest count any bot in a server reports, summed over servers.
        let mut per_server: HashMap<String, u32> = HashMap::new();
        for b in &live {
            if let Some(p) = b.players {
                let e = per_server.entry(b.job.clone().unwrap_or_default()).or_default();
                *e = (*e).max(p);
            }
        }
        let servers = live.iter().filter_map(|b| b.job.as_deref()).collect::<HashSet<_>>().len();
        let sum = |f: fn(&NetRates) -> f64| live.iter().filter(|b| b.net.is_some()).map(|b| f(&b.rates)).sum::<f64>();
        let netted = live.iter().filter(|b| b.net.is_some()).count();
        let clock: Vec<f64> = live.iter().filter_map(|b| b.clock_updates).map(|u| u as f64 / dt).collect();
        let clock_rate: Vec<f64> = live.iter().filter_map(|b| b.clock_rate).collect();
        let invokes: (u64, u64) = live.iter().fold((0, 0), |a, b| (a.0 + b.invoke.0, a.1 + b.invoke.1));
        let mut remote_window = 0.0;
        for r in st.remotes.values_mut() {
            let rate = r.window as f64 / dt;
            r.peak_per_s = r.peak_per_s.max(rate);
            remote_window += r.window as f64;
            r.window = 0;
        }
        let _ = remote_window;
        let sample = json!({
            "t": now.saturating_sub(st.started_ms) / 1000,
            "connected": live.len(),
            "joining": st.bots.iter().filter(|b| b.state == BotState::Joining).count(),
            "failed": st.bots.iter().filter(|b| b.state == BotState::Failed).count(),
            "ended": st.bots.iter().filter(|b| b.state == BotState::Ended).count(),
            "players": if per_server.is_empty() { Value::Null } else { json!(per_server.values().sum::<u32>()) },
            "servers": servers,
            "ping_avg": if pings.is_empty() { Value::Null } else { json!(round1(pings.iter().sum::<f64>() / pings.len() as f64)) },
            "ping_p95": pct(&pings, 0.95).map(round1),
            "ping_max": pings.last().copied().map(round1),
            "in_pps": if netted > 0 { json!(round1(sum(|r| r.in_pps))) } else { Value::Null },
            "out_pps": if netted > 0 { json!(round1(sum(|r| r.out_pps))) } else { Value::Null },
            "in_kbps": if netted > 0 { json!(round1(sum(|r| r.in_kbps))) } else { Value::Null },
            "out_kbps": if netted > 0 { json!(round1(sum(|r| r.out_kbps))) } else { Value::Null },
            "remotes_in": if netted > 0 { json!(round1(sum(|r| r.remotes_in))) } else { Value::Null },
            "remotes_out": if netted > 0 { json!(round1(sum(|r| r.remotes_out))) } else { Value::Null },
            "physics_in": if netted > 0 { json!(round1(sum(|r| r.physics_in) / netted as f64)) } else { Value::Null },
            "fired": round1(st.window_fired as f64 / dt),
            "chat": st.window_chat,
            "errors": st.window_errors,
            "teleports": st.window_teleports,
            "clock_hz": if clock.is_empty() { Value::Null } else { json!(round1(clock.iter().sum::<f64>() / clock.len() as f64)) },
            "clock_rate": if clock_rate.is_empty() { Value::Null } else { json!((clock_rate.iter().sum::<f64>() / clock_rate.len() as f64 * 1000.0).round() / 1000.0) },
            "invoke_ms": if invokes.0 > 0 { json!(invokes.1 / invokes.0) } else { Value::Null },
        });
        // Invoke latency is per window.
        for b in st.bots.iter_mut() {
            b.invoke = (0, 0, b.invoke.2);
            b.clock_updates = None;
        }
        st.window_errors = 0;
        st.window_chat = 0;
        st.window_fired = 0;
        st.window_teleports = 0;
        st.timeline.push(sample);
    }

    fn bot_row(b: &Bot) -> Value {
        json!({
            "slot": b.slot,
            "account": b.account,
            "label": b.label,
            "client": b.instance,
            "state": b.state,
            "launched_at": b.launched_ms,
            "connected_at": b.connected_ms,
            "ended_at": b.ended_ms,
            "reason": b.reason,
            "code": b.code,
            "server": b.job,
            "ping_ms": b.ping.map(round1),
            "ping_avg": if b.ping_n > 0 { json!(round1(b.ping_sum / b.ping_n as f64)) } else { Value::Null },
            "ping_max": if b.ping_n > 0 { json!(round1(b.ping_max)) } else { Value::Null },
            "in_pps": b.net.map(|_| round1(b.rates.in_pps)),
            "out_pps": b.net.map(|_| round1(b.rates.out_pps)),
            "in_kbps": b.net.map(|_| round1(b.rates.in_kbps)),
            "out_kbps": b.net.map(|_| round1(b.rates.out_kbps)),
            "remotes_out": b.net.map(|_| round1(b.rates.remotes_out)),
            "remotes_in": b.net.map(|_| round1(b.rates.remotes_in)),
            "in_packets": b.net.map(|n| n.in_packets),
            "out_packets": b.net.map(|n| n.out_packets),
            "players": b.players,
            "fired": b.fired,
            "fired_failed": b.fired_failed,
            "chat": b.chat,
            "sampled": b.sampler,
            "script": b.ready,
        })
    }

    fn game_json(&self) -> Value {
        let g = &self.grant;
        json!({"place_id": g.place_id, "universe_id": g.universe_id, "name": g.name, "creator": g.creator_name,
            "creator_type": g.creator_type, "role": g.role, "role_text": g.role_text, "verified_as": g.user_name,
            "verified_at": g.checked_at, "private": g.private, "checks": g.checks})
    }

    fn config_json(&self) -> Value {
        let mut behaviour = serde_json::to_value(&self.cfg.behaviour).unwrap_or(Value::Null);
        if let Behaviour::Custom { source } = &self.cfg.behaviour {
            behaviour = json!({"kind": "custom", "source_lines": source.lines().count(), "source_bytes": source.len()});
        }
        json!({"bots": self.cfg.bots, "minutes": self.cfg.minutes, "behaviour": behaviour, "ramp": self.cfg.ramp,
            "server": self.cfg.server, "job_id": self.cfg.job_id, "server_clock": self.cfg.server_clock,
            "join_gap_ms": self.cfg.join_gap_ms, "accounts": self.cfg.accounts.len(), "excluded": self.excluded})
    }

    fn top_remotes(st: &RunState, n: usize) -> Vec<RemoteStat> {
        let mut list: Vec<RemoteStat> = st.remotes.values().cloned().collect();
        list.sort_by(|a, b| (b.spied_in + b.spied_out + b.fired).cmp(&(a.spied_in + a.spied_out + a.fired)).then(a.path.cmp(&b.path)));
        list.truncate(n);
        list
    }

    fn top_errors(st: &RunState, n: usize) -> Vec<ErrorGroup> {
        let mut list: Vec<ErrorGroup> = st.errors.values().cloned().collect();
        list.sort_by(|a, b| b.count.cmp(&a.count).then(a.first_s.cmp(&b.first_s)));
        list.truncate(n);
        list
    }

    fn counts(st: &RunState) -> Value {
        let count = |s: BotState| st.bots.iter().filter(|b| b.state == s).count();
        json!({"launched": st.bots.len(), "joining": count(BotState::Joining), "connected": count(BotState::Connected),
            "failed": count(BotState::Failed), "ended": count(BotState::Ended), "left": count(BotState::Left),
            "ever_connected": st.bots.iter().filter(|b| b.connected_ms.is_some()).count()})
    }

    /// Live status; `since` is how many timeline points the caller has.
    pub fn status(&self, since: usize) -> Value {
        let st = self.state.lock().unwrap();
        let now = util::now_ms();
        json!({
            "id": self.id,
            "phase": st.phase,
            "game": self.game_json(),
            "config": self.config_json(),
            "started_at": st.started_ms,
            "ended_at": st.ended_ms,
            "end": st.end,
            "elapsed_ms": st.ended_ms.unwrap_or(now).saturating_sub(st.started_ms),
            "duration_ms": self.cfg.minutes as u64 * 60_000,
            "target": st.target,
            "counts": Self::counts(&st),
            "server_job": st.job,
            "bots": st.bots.iter().map(Self::bot_row).collect::<Vec<_>>(),
            "timeline_from": since.min(st.timeline.len()),
            "timeline": st.timeline[since.min(st.timeline.len())..].to_vec(),
            "timeline_len": st.timeline.len(),
            "remotes": Self::top_remotes(&st, 15),
            "errors": Self::top_errors(&st, 15),
            "failures": st.failures.iter().map(|(code, (label, n))| json!({"code": code, "label": label, "count": n})).collect::<Vec<_>>(),
            "events": st.events.iter().rev().take(60).cloned().collect::<Vec<_>>(),
            "totals": {"chat": st.chat_total, "teleports": st.teleports, "kicks": st.kicks,
                "fired": st.bots.iter().map(|b| b.fired).sum::<u64>(), "fired_failed": st.bots.iter().map(|b| b.fired_failed).sum::<u64>()},
            "notes": st.notes,
        })
    }

    /// The finished report.
    fn report(&self) -> Value {
        let st = self.state.lock().unwrap();
        let peaks = peaks(&st.timeline);
        let counts = Self::counts(&st);
        let failures: Vec<Value> = st
            .failures
            .iter()
            .map(|(code, (label, n))| {
                let bots: Vec<u32> = st.bots.iter().filter(|b| b.code == Some(*code)).map(|b| b.slot).collect();
                json!({"code": code, "label": label, "count": n, "bots": bots})
            })
            .collect();
        let errors = Self::top_errors(&st, 50);
        let remotes = Self::top_remotes(&st, 30);
        let (verdict, summary) = summarize(&SummaryInput {
            bots: self.cfg.bots,
            connected_peak: peaks["connected"].as_u64().unwrap_or(0) as u32,
            ever_connected: counts["ever_connected"].as_u64().unwrap_or(0) as u32,
            failed: counts["failed"].as_u64().unwrap_or(0) as u32,
            kicks: st.kicks as u32,
            teleports: st.teleports as u32,
            timeline: &st.timeline,
            errors: errors.iter().filter(|e| e.level == "error").map(|e| e.count).sum(),
            error_groups: errors.iter().filter(|e| e.level == "error").count() as u32,
            top_failure: failures.iter().max_by_key(|f| f["count"].as_u64()).and_then(|f| f["label"].as_str()).map(str::to_owned),
            end: st.end.clone().unwrap_or_default(),
        });
        json!({
            "kind": "rove-load-test",
            "version": 1,
            "id": self.id,
            "game": self.game_json(),
            "config": self.config_json(),
            "started_at": st.started_ms,
            "ended_at": st.ended_ms,
            "end": st.end,
            "verdict": verdict,
            "summary": summary,
            "counts": counts,
            "peaks": peaks,
            "totals": {"chat": st.chat_total, "teleports": st.teleports, "kicks": st.kicks,
                "fired": st.bots.iter().map(|b| b.fired).sum::<u64>(), "fired_failed": st.bots.iter().map(|b| b.fired_failed).sum::<u64>(),
                "errors": errors.iter().filter(|e| e.level == "error").map(|e| e.count).sum::<u64>(),
                "warnings": errors.iter().filter(|e| e.level == "warn").map(|e| e.count).sum::<u64>()},
            "failures": failures,
            "timeline": st.timeline,
            "remotes": remotes,
            "errors": errors,
            "events": st.events,
            "bots": st.bots.iter().map(Self::bot_row).collect::<Vec<_>>(),
            "notes": st.notes,
        })
    }
}

/// Highest values over the run.
fn peaks(timeline: &[Value]) -> Value {
    let max = |k: &str| timeline.iter().filter_map(|s| s[k].as_f64()).fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v))));
    let min = |k: &str| timeline.iter().filter_map(|s| s[k].as_f64()).fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.min(v))));
    let at = |k: &str| {
        let m = max(k)?;
        timeline.iter().find(|s| s[k].as_f64() == Some(m)).and_then(|s| s["t"].as_u64())
    };
    json!({
        "connected": max("connected"), "connected_at": at("connected"),
        "players": max("players"), "players_at": at("players"),
        "servers": max("servers"),
        "ping_p95": max("ping_p95"), "ping_p95_at": at("ping_p95"),
        "ping_max": max("ping_max"),
        "ping_avg_low": min("ping_avg"),
        "in_pps": max("in_pps"), "out_pps": max("out_pps"),
        "in_kbps": max("in_kbps"), "out_kbps": max("out_kbps"),
        "remotes_in": max("remotes_in"), "remotes_out": max("remotes_out"),
        "fired": max("fired"),
        "physics_in_low": min("physics_in"), "physics_in": max("physics_in"),
        "clock_hz_low": min("clock_hz"), "clock_hz": max("clock_hz"),
        "clock_rate_low": min("clock_rate"),
        "invoke_ms": max("invoke_ms"),
        "errors_per_5s": max("errors"),
    })
}

pub struct SummaryInput<'a> {
    pub bots: u32,
    pub connected_peak: u32,
    pub ever_connected: u32,
    pub failed: u32,
    pub kicks: u32,
    pub teleports: u32,
    pub timeline: &'a [Value],
    pub errors: u64,
    pub error_groups: u32,
    pub top_failure: Option<String>,
    pub end: String,
}

/// A verdict ("held", "strained" or "failed") and plain sentences.
pub fn summarize(s: &SummaryInput) -> (&'static str, Vec<String>) {
    let mut lines = Vec::new();
    let mut strained = false;
    if s.ever_connected == 0 {
        lines.push(match &s.top_failure {
            Some(why) => format!("No bot got into the game. Most common reason: {}.", why.to_lowercase()),
            None => "No bot got into the game.".to_owned(),
        });
        return ("failed", lines);
    }
    lines.push(format!(
        "{} of {} bots joined; at most {} were in the game at once.",
        s.ever_connected, s.bots, s.connected_peak
    ));
    if s.failed > 0 {
        lines.push(format!(
            "{} join{} failed{}.",
            s.failed,
            if s.failed == 1 { "" } else { "s" },
            s.top_failure.as_ref().map(|w| format!(" (mostly: {})", w.to_lowercase())).unwrap_or_default()
        ));
    }
    let players: Vec<f64> = s.timeline.iter().filter_map(|t| t["players"].as_f64()).collect();
    if let Some(peak) = players.iter().cloned().fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v)))) {
        lines.push(format!("The server reported up to {peak:.0} players."));
    }
    // Ping: the quiet start against the busiest stretch.
    let pings: Vec<(u64, f64)> = s.timeline.iter().filter_map(|t| Some((t["connected"].as_u64()?, t["ping_p95"].as_f64()?))).collect();
    if pings.len() >= 2 {
        let quiet = (s.connected_peak as f64 * 0.25).max(1.0);
        let low: Vec<f64> = pings.iter().filter(|(c, _)| *c as f64 <= quiet).map(|p| p.1).collect();
        let base = if low.is_empty() { pings[0].1 } else { low.iter().sum::<f64>() / low.len() as f64 };
        let peak = pings.iter().map(|p| p.1).fold(0.0, f64::max);
        lines.push(format!("Ping (95th percentile) went from about {base:.0} ms with few bots to {peak:.0} ms at its worst."));
        if peak > 250.0 && peak > base * 2.0 {
            strained = true;
            lines.push("Ping more than doubled under load: the server (or its network) was falling behind.".to_owned());
        }
    }
    let invoke: Vec<f64> = s.timeline.iter().filter_map(|t| t["invoke_ms"].as_f64()).collect();
    if let (Some(first), Some(max)) = (invoke.first(), invoke.iter().cloned().reduce(f64::max)) {
        lines.push(format!("RemoteFunction replies took {first:.0} ms at first and up to {max:.0} ms."));
        if max > 500.0 && max > first * 3.0 {
            strained = true;
        }
    }
    let clock: Vec<f64> = s.timeline.iter().filter_map(|t| t["clock_hz"].as_f64()).collect();
    if let (Some(high), Some(low)) = (clock.iter().cloned().reduce(f64::max), clock.iter().cloned().reduce(f64::min)) {
        lines.push(format!("The game's server clock updated {low:.0} to {high:.0} times a second."));
        if high > 0.0 && low < high * 0.7 {
            strained = true;
            lines.push("The server clock slowed down under load.".to_owned());
        }
    }
    if s.kicks > 0 {
        lines.push(format!("The game kicked {} bot{}.", s.kicks, if s.kicks == 1 { "" } else { "s" }));
    }
    if s.teleports > 0 {
        lines.push(format!("The game teleported bots {} time{}.", s.teleports, if s.teleports == 1 { "" } else { "s" }));
    }
    if s.errors > 0 {
        lines.push(format!("Bots' consoles printed {} error{} ({} different).", s.errors, if s.errors == 1 { "" } else { "s" }, s.error_groups));
    } else {
        lines.push("Bots' consoles printed no errors.".to_owned());
    }
    if !s.end.is_empty() {
        lines.push(s.end.clone());
    }
    let mostly_kicked = s.kicks * 2 > s.ever_connected;
    let verdict = if mostly_kicked {
        "failed"
    } else if strained {
        "strained"
    } else {
        "held"
    };
    (verdict, lines)
}

// ---------- the run loop ----------

async fn drive(run: Arc<Run>, host: Arc<dyn Host>, tests: Arc<LoadTests>) {
    let manager = host.manager();
    let mut sched = Scheduler::new(run.cfg.accounts.clone(), run.cfg.bots, run.cfg.ramp.clone(), run.cfg.join_gap_ms.unwrap_or(DEFAULT_JOIN_GAP_MS));
    let started = Instant::now();
    let duration = Duration::from_secs(run.cfg.minutes as u64 * 60);
    run.state.lock().unwrap().phase = "running";
    let mut last_sample = Instant::now();
    let mut last_emit = Instant::now() - Duration::from_secs(5);
    let end: String = loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if run.cancel.load(Ordering::Relaxed) {
            break "Stopped early.".into();
        }
        if !host.alive() {
            break "The Rove session ended, so the test stopped.".into();
        }
        let elapsed = started.elapsed();
        if elapsed >= duration {
            break "Ran for the full time.".into();
        }
        for (client, text) in std::mem::take(&mut *run.inbox.lock().unwrap()) {
            run.take_mark(client, &text);
        }
        run.update_bots(&manager, &mut sched);
        // Launch the next bot when the ramp, the join rate and the free slots allow.
        let (active, waiting_for_server, job, mine) = {
            let mut st = run.state.lock().unwrap();
            st.target = sched.target(elapsed.as_millis() as u64);
            let active = st.bots.iter().filter(|b| matches!(b.state, BotState::Joining | BotState::Connected)).count() as u32;
            let job = run.cfg.job_id.clone().or(st.job.clone());
            let waiting = run.cfg.server == ServerMode::Same && job.is_none() && st.bots.iter().any(|b| b.state == BotState::Joining);
            let mine: HashSet<u32> = st.bots.iter().map(|b| b.instance).collect();
            (active, waiting, job, mine)
        };
        if !waiting_for_server {
            let elsewhere: HashSet<String> = manager
                .views()
                .into_iter()
                .filter(|v| v.ended_at.is_none() && !mine.contains(&v.id))
                .filter_map(|v| v.account_id)
                .collect();
            let now = util::now_ms();
            if let Some(account) = sched.next(elapsed.as_millis() as u64, now, active, host.room(), &elsewhere) {
                let job = if run.cfg.server == ServerMode::Same { job } else { run.cfg.job_id.clone() };
                if let Err(e) = run.launch(&manager, host.as_ref(), &account, job) {
                    let (code, label) = classify(&e);
                    let mut st = run.state.lock().unwrap();
                    st.failures.entry(code).or_insert((label, 0)).1 += 1;
                    Run::event(&mut st, "failed", None, format!("Couldn't start a bot: {e}"));
                    sched.release(&account, Release::Out);
                }
            }
        }
        if sched.exhausted() && active == 0 {
            let st = run.state.lock().unwrap();
            if st.bots.iter().all(|b| !matches!(b.state, BotState::Joining | BotState::Connected)) {
                break if st.bots.iter().any(|b| b.connected_ms.is_some()) {
                    "Every bot left and no account was left to replace them.".into()
                } else {
                    "No bot could join, and every account has been tried.".into()
                };
            }
        }
        if last_sample.elapsed() >= Duration::from_millis(SAMPLE_MS) {
            last_sample = Instant::now();
            run.sample(&manager).await;
        }
        if last_emit.elapsed() >= Duration::from_millis(1000) {
            last_emit = Instant::now();
            host.emit(run.status(usize::MAX));
        }
    };
    // Stop every bot and wait (up to 10 s) for them to leave.
    let ids: Vec<u32> = {
        let mut st = run.state.lock().unwrap();
        st.phase = "stopping";
        st.bots.iter().filter(|b| matches!(b.state, BotState::Joining | BotState::Connected)).map(|b| b.instance).collect()
    };
    run.sample(&manager).await;
    if !ids.is_empty() {
        manager.stop(&ids);
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            run.update_bots(&manager, &mut sched);
            let st = run.state.lock().unwrap();
            if st.bots.iter().all(|b| !matches!(b.state, BotState::Joining | BotState::Connected)) {
                break;
            }
        }
    }
    {
        let mut st = run.state.lock().unwrap();
        for b in st.bots.iter_mut().filter(|b| matches!(b.state, BotState::Joining | BotState::Connected)) {
            b.state = BotState::Left;
            b.ended_ms = Some(util::now_ms());
        }
        st.phase = "done";
        st.ended_ms = Some(util::now_ms());
        st.end = Some(end);
    }
    let report = run.report();
    tests.keep(report);
    host.emit(run.status(usize::MAX));
}

// ---------- the host's handle ----------

/// Load tests for one host (the desktop app, or one rove-web session).
pub struct LoadTests {
    current: Mutex<Option<Arc<Run>>>,
    reports: Mutex<VecDeque<Arc<Value>>>,
    grants: Mutex<HashMap<(String, u64), (Instant, Grant)>>,
    /// Reports on disk (desktop app and the owner's private server).
    dir: Option<PathBuf>,
}

impl LoadTests {
    pub fn new(dir: Option<PathBuf>) -> Arc<Self> {
        let mut reports = VecDeque::new();
        if let Some(dir) = &dir {
            let mut found: Vec<(u64, Value)> = std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                .filter_map(|e| util::read_json(&e.path()))
                .filter(|v| v["kind"] == "rove-load-test")
                .map(|v| (v["started_at"].as_u64().unwrap_or(0), v))
                .collect();
            found.sort_by_key(|(t, _)| *t);
            for (_, v) in found.into_iter().rev().take(KEEP_REPORTS).rev() {
                reports.push_back(Arc::new(v));
            }
        }
        Arc::new(Self { current: Mutex::new(None), reports: Mutex::new(reports), grants: Mutex::default(), dir })
    }

    /// A tagged line a client printed (rove://api-mark). Cheap for lines
    /// that aren't a load test's.
    pub fn feed_mark(&self, client: u32, text: &str) {
        if !text.starts_with(API_MARK) || !text[API_MARK.len()..].starts_with(MARK_TAG) {
            return;
        }
        if let Some(run) = self.current.lock().unwrap().as_ref().filter(|r| r.running()) {
            let mut inbox = run.inbox.lock().unwrap();
            if inbox.len() < 20_000 {
                inbox.push((client, text.to_owned()));
            }
        }
    }

    pub fn running(&self) -> Option<Arc<Run>> {
        self.current.lock().unwrap().clone().filter(|r| r.running())
    }

    /// Stops the running test, if any.
    pub fn stop(&self) -> bool {
        match self.running() {
            Some(run) => {
                run.cancel.store(true, Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    fn keep(&self, report: Value) {
        if let Some(dir) = &self.dir {
            if util::private_dir(dir).is_ok() {
                let id = report["id"].as_str().unwrap_or("report").to_owned();
                let _ = util::write_json(&dir.join(format!("{id}.json")), &report);
                let mut files: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                    .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
                    .collect();
                files.sort();
                while files.len() > KEEP_REPORTS * 2 {
                    let (_, p) = files.remove(0);
                    let _ = std::fs::remove_file(p);
                }
            }
        }
        let mut reports = self.reports.lock().unwrap();
        reports.push_back(Arc::new(report));
        while reports.len() > KEEP_REPORTS {
            reports.pop_front();
        }
    }

    fn report_list(&self) -> Vec<Value> {
        self.reports
            .lock()
            .unwrap()
            .iter()
            .rev()
            .map(|r| {
                json!({"id": r["id"], "game": {"name": r["game"]["name"], "place_id": r["game"]["place_id"]},
                    "started_at": r["started_at"], "ended_at": r["ended_at"], "verdict": r["verdict"],
                    "bots": r["config"]["bots"], "joined": r["counts"]["ever_connected"], "behaviour": r["config"]["behaviour"]["kind"]})
            })
            .collect()
    }

    pub fn report(&self, id: &str) -> Option<Arc<Value>> {
        self.reports.lock().unwrap().iter().find(|r| r["id"] == id).cloned()
    }

    async fn grant(&self, rbx: &Rbx, account_id: &str, cookie: &str, place_id: u64, fresh: bool) -> Result<Grant, owner::Refusal> {
        let key = (account_id.to_owned(), place_id);
        if !fresh {
            if let Some((at, g)) = self.grants.lock().unwrap().get(&key) {
                if at.elapsed() < GRANT_TTL {
                    return Ok(g.clone());
                }
            }
        }
        let result = owner::verify(rbx, cookie, place_id).await;
        let mut grants = self.grants.lock().unwrap();
        grants.retain(|_, (at, _)| at.elapsed() < GRANT_TTL);
        match &result {
            Ok(g) => {
                grants.insert(key, (Instant::now(), g.clone()));
            }
            Err(_) => {
                grants.remove(&key);
            }
        }
        result
    }

    /// The app's and the API's commands: loadtest_caps, loadtest_games,
    /// loadtest_verify, loadtest_start, loadtest_stop, loadtest_status,
    /// loadtest_report, loadtest_reports.
    pub async fn rpc(self: &Arc<Self>, host: Arc<dyn Host>, rbx: &Rbx, caps: &Caps, spawn: Spawner, cmd: &str, args: &Value) -> Result<Value, String> {
        let text = |k: &str| args[k].as_str().map(str::to_owned).ok_or_else(|| format!("{k} is missing"));
        match cmd {
            "loadtest_caps" => Ok(json!(caps)),
            "loadtest_games" => {
                let account = host.account(&text("account_id")?)?;
                let (user_id, user_name, games) = owner::editable_games(rbx, &account.cookie).await?;
                Ok(json!({"user_id": user_id, "user_name": user_name, "games": games}))
            }
            "loadtest_verify" => {
                let account_id = text("account_id")?;
                let place_id = args["place_id"].as_u64().ok_or("place_id is missing")?;
                let account = host.account(&account_id)?;
                Ok(match self.grant(rbx, &account_id, &account.cookie, place_id, true).await {
                    Ok(g) => json!({"ok": true, "grant": g}),
                    Err(r) => json!({"ok": false, "message": r.message, "checks": r.checks}),
                })
            }
            "loadtest_start" => {
                let cfg: Config = serde_json::from_value(args.get("config").cloned().unwrap_or_else(|| args.clone()))
                    .map_err(|e| format!("That load test isn't valid: {e}"))?;
                let cfg = validate(cfg, caps)?;
                if self.running().is_some() {
                    return Err("A load test is already running; stop it first".into());
                }
                let creator = host.account(&cfg.creator_account)?;
                // The guard: Roblox must confirm the creator account can edit this experience.
                let grant = self.grant(rbx, &cfg.creator_account, &creator.cookie, cfg.place_id, false).await.map_err(|r| r.message)?;
                // Never a bot: the creator account, the same Roblox user, or the experience's creator.
                let mut cfg = cfg;
                let mut excluded = Vec::new();
                let mut kept = Vec::new();
                for id in std::mem::take(&mut cfg.accounts) {
                    match host.account(&id) {
                        Ok(a) if a.user_id != 0 && (a.user_id == grant.user_id || (grant.creator_type == "User" && a.user_id == grant.creator_id)) => {
                            excluded.push(format!("{} (it can edit the game; creator accounts never play as bots)", a.label));
                        }
                        Ok(_) => kept.push(id),
                        Err(e) => excluded.push(format!("{id}: {e}")),
                    }
                }
                cfg.accounts = kept;
                if (cfg.accounts.len() as u32) < cfg.bots {
                    return Err(format!(
                        "{} bots need {} usable accounts; {} are left after taking out the creator's{}",
                        cfg.bots,
                        cfg.bots,
                        cfg.accounts.len(),
                        if excluded.is_empty() { String::new() } else { format!(" ({})", excluded.join("; ")) }
                    ));
                }
                let run = Arc::new(Run::new(cfg, grant, excluded));
                {
                    let mut current = self.current.lock().unwrap();
                    if current.as_ref().is_some_and(|r| r.running()) {
                        return Err("A load test is already running; stop it first".into());
                    }
                    *current = Some(run.clone());
                }
                let status = run.status(0);
                spawn(Box::pin(drive(run, host, self.clone())));
                Ok(status)
            }
            "loadtest_stop" => Ok(json!({"stopped": self.stop()})),
            "loadtest_status" => {
                let since = args["since"].as_u64().unwrap_or(0) as usize;
                let current = self.current.lock().unwrap().clone();
                Ok(json!({
                    "run": current.map(|r| r.status(since)),
                    "reports": self.report_list(),
                    "caps": caps,
                }))
            }
            "loadtest_report" => {
                let id = text("id")?;
                self.report(&id).map(|r| (*r).clone()).ok_or_else(|| "That report is gone (Rove keeps the last 10)".into())
            }
            "loadtest_reports" => Ok(json!(self.report_list())),
            _ => Err(format!("Unknown command {cmd}")),
        }
    }
}

#[cfg(test)]
#[path = "loadtest_tests.rs"]
mod tests;
