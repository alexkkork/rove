//! A client's network inspector, remote spy and packet controls.
//!
//! One worker process runs one session, so this state is process-wide. Three
//! layers, each costing nothing until it is asked for:
//!
//! - Counters (always on): packets and bytes per direction and message ID,
//!   and per category. Two relaxed atomic adds per packet.
//! - The detail log and the remote spy (off by default): bounded rings of the
//!   newest packets with a short human summary, and of remote calls with
//!   their paths and decoded arguments. A summary is only formatted while its
//!   ring is on.
//! - Controls (off by default): freeze the character, block outgoing traffic
//!   by category or remote path, hold or delay outgoing traffic, and ignore
//!   some incoming traffic. Only `Category::is_controllable` traffic is ever
//!   blocked or held; the connection's own traffic (keepalive and ping
//!   replies, acknowledgements, login, time sync, channel control, markers,
//!   streaming focus) always goes out at once and in order.
//!
//! Where each control acts, and why that keeps the stream valid:
//! - Movement and owned-part physics are dropped or held in the send loop
//!   before a datagram sequence number is used (dropping), or with their
//!   sequence kept (holding, released strictly first-in first-out). They are
//!   unreliable datagrams the server already expects to lose, or contact
//!   batches on their own reliable channel.
//! - Remote calls, chat, animation and touch requests are dropped on the
//!   world thread before they are encoded, so the RPC session never counts a
//!   request that was not sent. A blocked InvokeServer completes at once with
//!   an error instead of waiting forever. Replies to the server's own
//!   InvokeClient calls are never blocked: the server keeps them pending and
//!   would end the session when too many are outstanding.
//! - Held traffic is released in submission order with non-decreasing
//!   release times; a full hold queue drops its oldest unreliable datagrams
//!   first and releases everything if only reliable messages remain.
//! - Ignoring incoming traffic only skips work Rove does for other players
//!   (their physics poses and animation tracks). Every packet is still read
//!   and acknowledged, so the replication stream is unchanged.
use serde_json::{json, Map, Value};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        LazyLock, Mutex,
    },
    time::{Duration, Instant},
};

/// The detail log keeps at most this many packets and bytes of text.
pub const LOG_CAPACITY: usize = 5000;
pub const LOG_BYTES: usize = 4 * 1024 * 1024;
pub const SPY_CAPACITY: usize = 2000;
pub const SPY_BYTES: usize = 2 * 1024 * 1024;
/// The hold queue's limits; past them its oldest datagrams are dropped.
pub const HOLD_MAX_PACKETS: usize = 20_000;
pub const HOLD_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Longest hold and delay the controls accept.
pub const MAX_HOLD_SECONDS: f64 = 120.0;
pub const MAX_DELAY_MS: u64 = 5000;
const MAX_SUMMARY: usize = 300;
const MAX_ITEM: usize = 200;
pub const MAX_ITEMS: usize = 16;
const MAX_ARG: usize = 400;
const MAX_ARGS: usize = 16;
const MAX_BLOCKED_REMOTES: usize = 64;
const RATE_WINDOW: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    In,
    Out,
}

impl Dir {
    fn index(self) -> usize {
        match self {
            Dir::In => 0,
            Dir::Out => 1,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Dir::In => "in",
            Dir::Out => "out",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Category {
    /// Keepalive, pings, acknowledgements, login, time sync, channel control.
    Connection,
    Replication,
    Remotes,
    Movement,
    Physics,
    Animation,
    Chat,
    Touches,
    Other,
}

pub const CATEGORIES: [Category; 9] = [
    Category::Connection,
    Category::Replication,
    Category::Remotes,
    Category::Movement,
    Category::Physics,
    Category::Animation,
    Category::Chat,
    Category::Touches,
    Category::Other,
];
/// The categories the controls can block or hold, in their bit order.
pub const CONTROLLABLE: [Category; 6] = [
    Category::Movement,
    Category::Physics,
    Category::Animation,
    Category::Chat,
    Category::Remotes,
    Category::Touches,
];

impl Category {
    pub fn as_str(self) -> &'static str {
        match self {
            Category::Connection => "connection",
            Category::Replication => "replication",
            Category::Remotes => "remotes",
            Category::Movement => "movement",
            Category::Physics => "physics",
            Category::Animation => "animation",
            Category::Chat => "chat",
            Category::Touches => "touches",
            Category::Other => "other",
        }
    }
    pub fn parse(text: &str) -> Option<Self> {
        CATEGORIES.into_iter().find(|c| c.as_str() == text)
    }
    fn index(self) -> usize {
        CATEGORIES.iter().position(|c| *c == self).unwrap_or(8)
    }
    /// Whether controls may ever block or hold it. Everything else is the
    /// connection's own traffic or the world's acknowledgements.
    pub fn is_controllable(self) -> bool {
        CONTROLLABLE.contains(&self)
    }
    fn bit(self) -> u8 {
        CONTROLLABLE
            .iter()
            .position(|c| *c == self)
            .map_or(0, |i| 1u8 << i)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Blocked,
    Held,
    Ignored,
}

impl Action {
    fn as_str(self) -> &'static str {
        match self {
            Action::Blocked => "blocked",
            Action::Held => "held",
            Action::Ignored => "ignored",
        }
    }
}

/// What incoming work the controls can skip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ignore {
    OtherPhysics,
    OtherAnimation,
}

impl Ignore {
    fn bit(self) -> u8 {
        match self {
            Ignore::OtherPhysics => 1,
            Ignore::OtherAnimation => 2,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Ignore::OtherPhysics => "other_physics",
            Ignore::OtherAnimation => "other_animation",
        }
    }
}
const IGNORES: [Ignore; 2] = [Ignore::OtherPhysics, Ignore::OtherAnimation];

// ---------- always-on counters ----------

static PACKETS: [AtomicU64; 512] = [const { AtomicU64::new(0) }; 512];
static BYTES: [AtomicU64; 512] = [const { AtomicU64::new(0) }; 512];
static CAT_PACKETS: [AtomicU64; 18] = [const { AtomicU64::new(0) }; 18];
static CAT_BYTES: [AtomicU64; 18] = [const { AtomicU64::new(0) }; 18];

// ---------- switches read on hot paths ----------

static LOG_ON: AtomicBool = AtomicBool::new(false);
static SPY_ON: AtomicBool = AtomicBool::new(false);
static CONNECTED: AtomicBool = AtomicBool::new(false);
static FREEZE: AtomicBool = AtomicBool::new(false);
static BLOCK: AtomicU8 = AtomicU8::new(0);
static IGNORE: AtomicU8 = AtomicU8::new(0);
static HOLDING: AtomicBool = AtomicBool::new(false);
static REMOTE_BLOCKS: AtomicBool = AtomicBool::new(false);

static BLOCKED: AtomicU64 = AtomicU64::new(0);
static HELD: AtomicU64 = AtomicU64::new(0);
static RELEASED: AtomicU64 = AtomicU64::new(0);
static IGNORED: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);

struct Packet {
    seq: u64,
    t_ms: u64,
    dir: Dir,
    id: u8,
    category: Category,
    size: u32,
    summary: String,
    items: Vec<String>,
    action: Option<Action>,
}

impl Packet {
    fn weight(&self) -> usize {
        64 + self.summary.len() + self.items.iter().map(|i| i.len() + 24).sum::<usize>()
    }
    fn to_json(&self) -> Value {
        let mut row = json!({
            "seq": self.seq, "t": self.t_ms, "dir": self.dir.as_str(), "id": self.id,
            "name": packet_name(self.id), "category": self.category.as_str(),
            "size": self.size, "summary": self.summary,
        });
        if !self.items.is_empty() {
            row["items"] = json!(self.items);
        }
        if let Some(action) = self.action {
            row["action"] = json!(action.as_str());
        }
        row
    }
    fn matches(&self, filter: &Filter) -> bool {
        if filter.dir.is_some_and(|d| d != self.dir) {
            return false;
        }
        if filter.category.is_some_and(|c| c != self.category) {
            return false;
        }
        match &filter.text {
            None => true,
            Some(text) => {
                contains_ci(&self.summary, text)
                    || contains_ci(packet_name(self.id), text)
                    || self.items.iter().any(|i| contains_ci(i, text))
            }
        }
    }
}

/// One remote call, either way.
pub struct RemoteCall {
    pub dir: Dir,
    /// FireServer, InvokeServer, OnClientEvent, OnClientInvoke, Return, Error, Reply.
    pub kind: &'static str,
    pub class: String,
    pub path: String,
    pub args: Vec<String>,
    pub script: Option<String>,
    pub request_id: Option<u64>,
    pub blocked: bool,
}

struct Call {
    seq: u64,
    t_ms: u64,
    call: RemoteCall,
}

impl Call {
    fn weight(&self) -> usize {
        96 + self.call.path.len()
            + self.call.class.len()
            + self.call.args.iter().map(|a| a.len() + 8).sum::<usize>()
            + self.call.script.as_ref().map_or(0, String::len)
    }
    fn to_json(&self) -> Value {
        let c = &self.call;
        let mut row = json!({
            "seq": self.seq, "t": self.t_ms, "dir": c.dir.as_str(), "kind": c.kind,
            "class": c.class, "path": c.path, "args": c.args,
        });
        if let Some(script) = &c.script {
            row["script"] = json!(script);
        }
        if let Some(id) = c.request_id {
            row["request_id"] = json!(id);
        }
        if c.blocked {
            row["blocked"] = json!(true);
        }
        row
    }
}

/// A ring bounded by entries and by approximate bytes.
struct Ring<T> {
    items: VecDeque<(usize, T)>,
    bytes: usize,
    cap: usize,
    cap_bytes: usize,
    next_seq: u64,
}

impl<T> Ring<T> {
    const fn new(cap: usize, cap_bytes: usize) -> Self {
        Self { items: VecDeque::new(), bytes: 0, cap, cap_bytes, next_seq: 1 }
    }
    fn push(&mut self, weight: usize, item: T) {
        while !self.items.is_empty()
            && (self.items.len() >= self.cap || self.bytes + weight > self.cap_bytes)
        {
            if let Some((w, _)) = self.items.pop_front() {
                self.bytes -= w;
            }
        }
        self.bytes += weight;
        self.items.push_back((weight, item));
        self.next_seq += 1;
    }
    /// Empty the ring and give its storage back (sequence numbers go on).
    fn clear(&mut self) {
        self.items = VecDeque::new();
        self.bytes = 0;
    }
}

#[derive(Default)]
struct Hold {
    until: Option<Instant>,
    delay: Duration,
    queued: usize,
    queued_bytes: usize,
}

struct State {
    start: Option<Instant>,
    log: Ring<Packet>,
    spy: Ring<Call>,
    rates: VecDeque<(Instant, [u64; 4])>,
    block_remotes: Vec<String>,
    hold: Hold,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| {
    Mutex::new(State {
        start: None,
        log: Ring::new(LOG_CAPACITY, LOG_BYTES),
        spy: Ring::new(SPY_CAPACITY, SPY_BYTES),
        rates: VecDeque::new(),
        block_remotes: Vec::new(),
        hold: Hold::default(),
    })
});

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn now_ms(state: &State) -> u64 {
    state.start.map_or(0, |s| s.elapsed().as_millis() as u64)
}

// ---------- session lifecycle ----------

/// The game connection is up: times count from here.
pub fn session_connected() {
    let mut s = state();
    if s.start.is_none() {
        s.start = Some(Instant::now());
    }
    CONNECTED.store(true, Ordering::Release);
}

pub fn session_ended() {
    CONNECTED.store(false, Ordering::Release);
    let mut s = state();
    s.hold.queued = 0;
    s.hold.queued_bytes = 0;
}

pub fn log_on() -> bool {
    LOG_ON.load(Ordering::Relaxed)
}

pub fn spy_on() -> bool {
    SPY_ON.load(Ordering::Relaxed)
}

/// Count a packet and, while the log is on, record it with the summary
/// `describe` gives (called only then).
pub fn packet(
    dir: Dir,
    id: u8,
    category: Category,
    size: usize,
    action: Option<Action>,
    describe: impl FnOnce() -> (String, Vec<String>),
) {
    let slot = dir.index() * 256 + id as usize;
    PACKETS[slot].fetch_add(1, Ordering::Relaxed);
    BYTES[slot].fetch_add(size as u64, Ordering::Relaxed);
    let c = dir.index() * 9 + category.index();
    CAT_PACKETS[c].fetch_add(1, Ordering::Relaxed);
    CAT_BYTES[c].fetch_add(size as u64, Ordering::Relaxed);
    if !log_on() {
        return;
    }
    let (summary, items) = describe();
    let summary = clip(summary, MAX_SUMMARY);
    let items: Vec<String> = items.into_iter().take(MAX_ITEMS).map(|i| clip(i, MAX_ITEM)).collect();
    let mut s = state();
    // Switched off meanwhile: the ring was released and stays empty.
    if !log_on() {
        return;
    }
    let t_ms = now_ms(&s);
    let seq = s.log.next_seq;
    let packet = Packet {
        seq,
        t_ms,
        dir,
        id,
        category,
        size: size.min(u32::MAX as usize) as u32,
        summary,
        items,
        action,
    };
    let weight = packet.weight();
    s.log.push(weight, packet);
}

/// Record a remote call while the spy is on (callers check `spy_on` first
/// so arguments are only formatted then).
pub fn remote_call(mut call: RemoteCall) {
    if !spy_on() {
        return;
    }
    call.path = clip(call.path, MAX_ITEM);
    call.args = call.args.into_iter().take(MAX_ARGS).map(|a| clip(a, MAX_ARG)).collect();
    call.script = call.script.map(|s| clip(s, MAX_ITEM));
    let mut s = state();
    if !spy_on() {
        return;
    }
    let t_ms = now_ms(&s);
    let seq = s.spy.next_seq;
    let entry = Call { seq, t_ms, call };
    let weight = entry.weight();
    s.spy.push(weight, entry);
}

/// Sample the totals for the rates (the send loop calls this every ~250 ms).
pub fn tick() {
    let totals = totals();
    let now = Instant::now();
    let mut s = state();
    if s.rates.back().is_some_and(|(at, _)| now.duration_since(*at) < Duration::from_millis(200)) {
        return;
    }
    s.rates.push_back((now, totals));
    while s.rates.len() > 2
        && s.rates.front().is_some_and(|(at, _)| now.duration_since(*at) > RATE_WINDOW)
    {
        s.rates.pop_front();
    }
}

fn totals() -> [u64; 4] {
    let sum = |array: &[AtomicU64], from: usize| -> u64 {
        array[from..from + 9].iter().map(|a| a.load(Ordering::Relaxed)).sum()
    };
    [sum(&CAT_PACKETS, 0), sum(&CAT_BYTES, 0), sum(&CAT_PACKETS, 9), sum(&CAT_BYTES, 9)]
}

// ---------- controls ----------

/// Whether outgoing traffic of this category must be dropped now: frozen
/// movement, or a blocked category. Never true for the connection's own
/// traffic.
pub fn blocks(category: Category) -> bool {
    if !category.is_controllable() {
        return false;
    }
    (category == Category::Movement && FREEZE.load(Ordering::Relaxed))
        || BLOCK.load(Ordering::Relaxed) & category.bit() != 0
}

pub fn frozen() -> bool {
    FREEZE.load(Ordering::Relaxed)
}

/// The hold in force: (hold everything until, delay every message by), or
/// None when nothing is held and anything still queued goes out now.
pub fn hold_policy() -> Option<HoldPolicy> {
    if !HOLDING.load(Ordering::Relaxed) {
        return None;
    }
    let now = Instant::now();
    let mut s = state();
    let hold = &mut s.hold;
    if hold.until.is_some_and(|u| u <= now) {
        hold.until = None;
    }
    if hold.until.is_none() && hold.delay.is_zero() {
        HOLDING.store(false, Ordering::Relaxed);
        return None;
    }
    Some(HoldPolicy { until: hold.until, delay: hold.delay })
}

/// Whether outgoing traffic of this category must join the hold queue:
/// a hold is in force, or earlier messages still wait (so nothing overtakes
/// them).
pub fn must_hold<T>(category: Category, queue: &HoldQueue<T>) -> bool {
    category.is_controllable() && (!queue.is_empty() || hold_policy().is_some())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HoldPolicy {
    pub until: Option<Instant>,
    pub delay: Duration,
}

impl HoldPolicy {
    fn releases(&self, submitted: Instant, now: Instant) -> bool {
        self.until.is_none_or(|u| now >= u) && now >= submitted + self.delay
    }
}

/// Whether a remote at this path (or inside a blocked folder) is blocked.
pub fn remote_blocked(path: &str) -> bool {
    if !REMOTE_BLOCKS.load(Ordering::Relaxed) {
        return false;
    }
    let s = state();
    s.block_remotes.iter().any(|blocked| path_within(path, blocked))
}

/// Whether any remote path is blocked (so callers only make paths then).
pub fn remote_blocks_set() -> bool {
    REMOTE_BLOCKS.load(Ordering::Relaxed)
}

fn path_within(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('.') || rest.starts_with('['))
}

pub fn ignores(what: Ignore) -> bool {
    IGNORE.load(Ordering::Relaxed) & what.bit() != 0
}

pub fn note_blocked(n: u64) {
    BLOCKED.fetch_add(n, Ordering::Relaxed);
}
pub fn note_held(n: u64) {
    HELD.fetch_add(n, Ordering::Relaxed);
}
pub fn note_released(n: u64) {
    RELEASED.fetch_add(n, Ordering::Relaxed);
}
pub fn note_ignored(n: u64) {
    IGNORED.fetch_add(n, Ordering::Relaxed);
}
pub fn note_dropped(n: u64) {
    DROPPED.fetch_add(n, Ordering::Relaxed);
}

/// The send loop reports its hold queue after each change.
pub fn set_hold_queue(packets: usize, bytes: usize) {
    let mut s = state();
    s.hold.queued = packets;
    s.hold.queued_bytes = bytes;
}

/// Outgoing messages held back by the controls, oldest first. A message is
/// due once the hold policy releases its submission time; submission times
/// only grow, so releasing from the front keeps the order they were
/// submitted in, also when the policy changes while messages wait.
pub struct HoldQueue<T> {
    items: VecDeque<Held<T>>,
    bytes: usize,
}

struct Held<T> {
    submitted: Instant,
    size: usize,
    reliable: bool,
    item: T,
}

impl<T> Default for HoldQueue<T> {
    fn default() -> Self {
        Self { items: VecDeque::new(), bytes: 0 }
    }
}

impl<T> HoldQueue<T> {
    pub fn len(&self) -> usize {
        self.items.len()
    }
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    /// Queue one message. Returns what must go out now to stay within the
    /// limits: nothing normally; past them, the oldest unreliable datagrams
    /// are dropped (returned in the second list) and, if only reliable
    /// messages are left, everything is released (first list).
    pub fn push(&mut self, submitted: Instant, size: usize, reliable: bool, item: T) -> (Vec<T>, Vec<T>) {
        let submitted = self.items.back().map_or(submitted, |last| last.submitted.max(submitted));
        self.bytes += size;
        self.items.push_back(Held { submitted, size, reliable, item });
        let mut dropped = Vec::new();
        while self.items.len() > HOLD_MAX_PACKETS || self.bytes > HOLD_MAX_BYTES {
            match self.items.iter().position(|h| !h.reliable) {
                Some(index) => {
                    let held = self.items.remove(index).expect("index in range");
                    self.bytes -= held.size;
                    dropped.push(held.item);
                }
                None => return (self.drain_all(), dropped),
            }
        }
        (Vec::new(), dropped)
    }
    /// Messages due by `now` under `policy` (all of them without one), oldest first.
    pub fn due(&mut self, now: Instant, policy: Option<HoldPolicy>) -> Vec<T> {
        let mut out = Vec::new();
        while self
            .items
            .front()
            .is_some_and(|h| policy.is_none_or(|p| p.releases(h.submitted, now)))
        {
            let held = self.items.pop_front().expect("front exists");
            self.bytes -= held.size;
            out.push(held.item);
        }
        self.release_if_empty();
        out
    }
    pub fn drain_all(&mut self) -> Vec<T> {
        self.bytes = 0;
        let out = self.items.drain(..).map(|h| h.item).collect();
        self.release_if_empty();
        out
    }
    /// A hold can queue thousands of messages; give that storage back once
    /// they are all out instead of keeping the peak for the session.
    fn release_if_empty(&mut self) {
        if self.items.is_empty() && self.items.capacity() > 64 {
            self.items = VecDeque::new();
        }
    }
    #[cfg(test)]
    fn capacity(&self) -> usize {
        self.items.capacity()
    }
}

// ---------- requests from the app ----------

struct Filter {
    dir: Option<Dir>,
    category: Option<Category>,
    text: Option<String>,
}

fn filter_of(request: &Value) -> Result<Filter, String> {
    let dir = match request.get("dir").and_then(Value::as_str) {
        None | Some("" | "all") => None,
        Some("in") => Some(Dir::In),
        Some("out") => Some(Dir::Out),
        Some(other) => return Err(format!("Unknown direction {other}")),
    };
    let category = match request.get("category").and_then(Value::as_str) {
        None | Some("" | "all") => None,
        Some(name) => Some(Category::parse(name).ok_or_else(|| format!("Unknown category {name}"))?),
    };
    let text = request
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| t.chars().take(200).collect::<String>().to_lowercase());
    Ok(Filter { dir, category, text })
}

fn after_and_limit(request: &Value, default: usize, max: usize) -> (u64, usize) {
    let after = request.get("after").and_then(Value::as_u64).unwrap_or(0);
    let limit = request
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(default, |l| (l as usize).clamp(1, max));
    (after, limit)
}

/// Answer one `net` request from the app: stats, log, spy, set, clear,
/// controls or control.
pub fn handle(action: &str, request: &Value) -> Result<Value, String> {
    match action {
        "stats" => Ok(stats()),
        "log" => {
            let filter = filter_of(request)?;
            let (after, limit) = after_and_limit(request, 500, 2000);
            let s = state();
            let mut rows: Vec<Value> = s
                .log
                .items
                .iter()
                .rev()
                .map(|(_, p)| p)
                .take_while(|p| p.seq > after)
                .filter(|p| p.matches(&filter))
                .take(limit)
                .map(Packet::to_json)
                .collect();
            rows.reverse();
            Ok(json!({"enabled": log_on(), "seq": s.log.next_seq - 1, "packets": rows}))
        }
        "spy" => {
            let (after, limit) = after_and_limit(request, 300, 2000);
            let text = request
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_lowercase);
            let s = state();
            let mut rows: Vec<Value> = s
                .spy
                .items
                .iter()
                .rev()
                .map(|(_, c)| c)
                .take_while(|c| c.seq > after)
                .filter(|c| {
                    text.as_deref().is_none_or(|t| {
                        contains_ci(&c.call.path, t)
                            || contains_ci(c.call.kind, t)
                            || c.call.args.iter().any(|a| contains_ci(a, t))
                            || c.call.script.as_deref().is_some_and(|s| contains_ci(s, t))
                    })
                })
                .take(limit)
                .map(Call::to_json)
                .collect();
            rows.reverse();
            Ok(json!({"enabled": spy_on(), "seq": s.spy.next_seq - 1, "calls": rows}))
        }
        "set" => {
            // Off holds nothing: switching a ring off releases what it kept
            // (the app reads it while capture is on and keeps its own rows).
            if let Some(on) = request.get("log").and_then(Value::as_bool) {
                LOG_ON.store(on, Ordering::Relaxed);
                if !on {
                    state().log.clear();
                }
            }
            if let Some(on) = request.get("spy").and_then(Value::as_bool) {
                SPY_ON.store(on, Ordering::Relaxed);
                if !on {
                    state().spy.clear();
                }
            }
            Ok(stats())
        }
        "clear" => {
            {
                let mut s = state();
                s.log.clear();
                s.spy.clear();
            }
            Ok(stats())
        }
        "controls" => Ok(controls()),
        "control" => {
            control(request)?;
            Ok(controls())
        }
        _ => Err(format!("Unknown network request: {action}")),
    }
}

fn control(request: &Value) -> Result<(), String> {
    let object = request.as_object().ok_or("Invalid network control")?;
    if object.get("reset").and_then(Value::as_bool) == Some(true) {
        FREEZE.store(false, Ordering::Relaxed);
        BLOCK.store(0, Ordering::Relaxed);
        IGNORE.store(0, Ordering::Relaxed);
        REMOTE_BLOCKS.store(false, Ordering::Relaxed);
        let mut s = state();
        s.block_remotes.clear();
        s.hold.until = None;
        s.hold.delay = Duration::ZERO;
        // HOLDING stays set until the send loop has released the queue.
        return Ok(());
    }
    // Validate everything first, so a bad field changes nothing.
    let mut block = BLOCK.load(Ordering::Relaxed);
    if let Some(value) = object.get("block") {
        let map = value.as_object().ok_or("block must name categories")?;
        for (name, on) in map {
            let category = Category::parse(name)
                .filter(|c| c.is_controllable())
                .ok_or_else(|| format!("{name} can't be blocked (movement, physics, animation, chat, remotes or touches)"))?;
            let on = on.as_bool().ok_or("block values must be true or false")?;
            if on {
                block |= category.bit();
            } else {
                block &= !category.bit();
            }
        }
    }
    let mut ignore = IGNORE.load(Ordering::Relaxed);
    if let Some(value) = object.get("ignore") {
        let map = value.as_object().ok_or("ignore must name categories")?;
        for (name, on) in map {
            let what = IGNORES
                .into_iter()
                .find(|i| i.name() == name)
                .ok_or_else(|| format!("{name} can't be ignored (other_physics or other_animation)"))?;
            let on = on.as_bool().ok_or("ignore values must be true or false")?;
            if on {
                ignore |= what.bit();
            } else {
                ignore &= !what.bit();
            }
        }
    }
    let freeze = match object.get("freeze") {
        None => None,
        Some(v) => Some(v.as_bool().ok_or("freeze must be true or false")?),
    };
    let block_remote = match object.get("block_remote") {
        None | Some(Value::Null) => None,
        Some(v) => Some(normalize_path(v.as_str().ok_or("block_remote must be a path")?)?),
    };
    let unblock_remote = match object.get("unblock_remote") {
        None | Some(Value::Null) => None,
        Some(v) => Some(normalize_path(v.as_str().ok_or("unblock_remote must be a path")?)?),
    };
    let hold_seconds = match object.get("hold_seconds") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let secs = v.as_f64().filter(|s| s.is_finite() && *s >= 0.0).ok_or("hold_seconds must be a number of seconds")?;
            if secs > MAX_HOLD_SECONDS {
                return Err(format!("Hold at most {MAX_HOLD_SECONDS} seconds"));
            }
            Some(secs)
        }
    };
    let delay_ms = match object.get("delay_ms") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let ms = v.as_f64().filter(|s| s.is_finite() && *s >= 0.0).ok_or("delay_ms must be a number of milliseconds")?;
            if ms > MAX_DELAY_MS as f64 {
                return Err(format!("Delay at most {MAX_DELAY_MS} ms"));
            }
            Some(ms as u64)
        }
    };
    let mut s = state();
    if let Some(path) = block_remote {
        if !s.block_remotes.contains(&path) {
            if s.block_remotes.len() >= MAX_BLOCKED_REMOTES {
                return Err(format!("At most {MAX_BLOCKED_REMOTES} blocked remotes"));
            }
            s.block_remotes.push(path);
        }
    }
    if let Some(path) = unblock_remote {
        s.block_remotes.retain(|p| *p != path);
    }
    REMOTE_BLOCKS.store(!s.block_remotes.is_empty(), Ordering::Relaxed);
    if let Some(secs) = hold_seconds {
        s.hold.until = (secs > 0.0).then(|| Instant::now() + Duration::from_secs_f64(secs));
    }
    if let Some(ms) = delay_ms {
        s.hold.delay = Duration::from_millis(ms);
    }
    if s.hold.until.is_some() || !s.hold.delay.is_zero() {
        HOLDING.store(true, Ordering::Relaxed);
    }
    drop(s);
    BLOCK.store(block, Ordering::Relaxed);
    IGNORE.store(ignore, Ordering::Relaxed);
    if let Some(freeze) = freeze {
        FREEZE.store(freeze, Ordering::Relaxed);
    }
    Ok(())
}

pub fn controls() -> Value {
    let block_bits = BLOCK.load(Ordering::Relaxed);
    let ignore_bits = IGNORE.load(Ordering::Relaxed);
    let mut block = Map::new();
    for c in CONTROLLABLE {
        block.insert(c.as_str().into(), json!(block_bits & c.bit() != 0));
    }
    let mut ignore = Map::new();
    for i in IGNORES {
        ignore.insert(i.name().into(), json!(ignore_bits & i.bit() != 0));
    }
    let s = state();
    let now = Instant::now();
    let remaining = s.hold.until.map_or(0, |u| u.saturating_duration_since(now).as_millis() as u64);
    json!({
        "freeze": frozen(),
        "block": block,
        "block_remotes": s.block_remotes,
        "hold": {
            "active": remaining > 0 || !s.hold.delay.is_zero() || s.hold.queued > 0,
            "remaining_ms": remaining,
            "delay_ms": s.hold.delay.as_millis() as u64,
            "queued": s.hold.queued,
            "queued_bytes": s.hold.queued_bytes,
        },
        "ignore": ignore,
        "counters": {
            "blocked": BLOCKED.load(Ordering::Relaxed),
            "held": HELD.load(Ordering::Relaxed),
            "released": RELEASED.load(Ordering::Relaxed),
            "ignored": IGNORED.load(Ordering::Relaxed),
            "dropped": DROPPED.load(Ordering::Relaxed),
        },
    })
}

pub fn stats() -> Value {
    let mut types = Vec::new();
    for dir in [Dir::In, Dir::Out] {
        for id in 0..256usize {
            let slot = dir.index() * 256 + id;
            let packets = PACKETS[slot].load(Ordering::Relaxed);
            if packets > 0 {
                types.push(json!({"dir": dir.as_str(), "id": id, "name": packet_name(id as u8),
                    "packets": packets, "bytes": BYTES[slot].load(Ordering::Relaxed)}));
            }
        }
    }
    let mut categories = Vec::new();
    for dir in [Dir::In, Dir::Out] {
        for c in CATEGORIES {
            let slot = dir.index() * 9 + c.index();
            let packets = CAT_PACKETS[slot].load(Ordering::Relaxed);
            if packets > 0 {
                categories.push(json!({"dir": dir.as_str(), "category": c.as_str(),
                    "packets": packets, "bytes": CAT_BYTES[slot].load(Ordering::Relaxed)}));
            }
        }
    }
    let totals = totals();
    let controls = controls();
    let s = state();
    let rates = match (s.rates.front(), s.rates.back()) {
        (Some((t0, a)), Some((t1, b))) if t1 > t0 => {
            let dt = t1.duration_since(*t0).as_secs_f64();
            let r = |i: usize| ((b[i] - a[i]) as f64 / dt * 10.0).round() / 10.0;
            json!({"in_pps": r(0), "in_bps": r(1), "out_pps": r(2), "out_bps": r(3)})
        }
        _ => json!({"in_pps": 0, "in_bps": 0, "out_pps": 0, "out_bps": 0}),
    };
    json!({
        "connected": CONNECTED.load(Ordering::Relaxed),
        "uptime_ms": now_ms(&s),
        "log": log_on(),
        "spy": spy_on(),
        "totals": {
            "in": {"packets": totals[0], "bytes": totals[1]},
            "out": {"packets": totals[2], "bytes": totals[3]},
        },
        "rates": rates,
        "types": types,
        "categories": categories,
        "controls": controls,
        "log_size": s.log.items.len(),
        "spy_size": s.spy.items.len(),
        "memory_bytes": s.log.bytes + s.spy.bytes,
    })
}

// ---------- names, paths and values ----------

/// The name of a message ID (Roblox's RakNet-style IDs as Rove handles them).
pub fn packet_name(id: u8) -> &'static str {
    match id {
        0 => "ID_CONNECTED_PING",
        3 => "ID_CONNECTED_PONG",
        14 => "ID_PING_PROBE_A",
        15 => "ID_PING_PROBE_B",
        16 => "ID_CONNECTION_REQUEST_ACCEPTED",
        21 => "ID_DISCONNECTION_NOTIFICATION",
        22 => "ID_CONNECTION_LOST",
        27 => "ID_TIMESTAMP",
        129 => "ID_SET_GLOBALS",
        130 => "ID_TEACH_DESCRIPTOR_DICTIONARIES",
        131 => "ID_DATA",
        132 => "ID_MARKER",
        133 => "ID_PHYSICS",
        134 => "ID_TOUCHES",
        135 => "ID_CHAT_ALL",
        136 => "ID_CHAT_TEAM",
        137 => "ID_REPORT_ABUSE",
        138 => "ID_SUBMIT_TICKET",
        139 => "ID_CHAT_GAME",
        140 => "ID_CHAT_PLAYER",
        141 => "ID_CLUSTER",
        142 => "ID_PROTOCOL_MISMATCH",
        143 => "ID_SPAWN_NAME",
        144 => "ID_PROTOCOL_SYNC",
        145 => "ID_SCHEMA_SYNC",
        146 => "ID_PLACEID_VERIFICATION",
        147 => "ID_DICTIONARY_FORMAT",
        151 => "ID_NEW_SCHEMA",
        152 => "ID_KICK_MESSAGE",
        154 => "ID_MICROPROFILER",
        155 => "ID_PROGRAM_CHALLENGE",
        161 => "ID_INSTANCE_STATE",
        162..=164 | 203..=205 => "ID_CHANNEL_CONTROL",
        165 => "ID_LARGE_REPLICATOR",
        166 => "ID_INPUT",
        168 => "ID_EARLY_AUTH",
        176 => "ID_MARKER_2",
        181 => "ID_SHUFFLED_DATA",
        189 => "ID_TOUCHES_2",
        191 => "ID_INPUT_2",
        207 => "ID_CHALLENGE_SHUFFLED",
        231 => "ID_PHYSICS_2",
        250 => "ID_KICK",
        _ => "ID_UNKNOWN",
    }
}

/// The message ID of a payload: its first byte, or the wrapped one after a
/// timestamp (27).
pub fn payload_id(payload: &[u8]) -> u8 {
    match payload.first() {
        Some(&27) if payload.len() >= 18 => {
            if matches!(payload[17], 129 | 131 | 132 | 133 | 134 | 141 | 151 | 161 | 176 | 181 | 189 | 231) {
                payload[17]
            } else {
                payload[9]
            }
        }
        Some(&id) => id,
        None => 0,
    }
}

fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\{}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// An instance's path in the explorer's form: `Workspace.Map["Spawn Point"]`
/// (services first, names that aren't identifiers in brackets). Unknown
/// instances show their id.
pub fn instance_path(view: &rove_client_core::world::WorldView, id: &str) -> String {
    let mut names = Vec::new();
    let mut current = Some(id.to_owned());
    for _ in 0..48 {
        let Some(node) = current.take() else { break };
        if !view.contains(&node) {
            if names.is_empty() {
                return format!("<{node}>");
            }
            // The DataModel itself is never replicated: its services are roots.
            break;
        }
        if view.class_name(&node) == Some("DataModel") {
            break;
        }
        // Roblox names an instance after its class until it is renamed.
        let name = view
            .name(&node)
            .map(str::to_owned)
            .or_else(|| view.get_property(&node, "Name").and_then(|v| v.as_str().map(str::to_owned)))
            .or_else(|| view.class_name(&node).map(str::to_owned))
            .unwrap_or_else(|| "?".into());
        names.push(name);
        current = view.parent(&node).map(str::to_owned);
    }
    if names.is_empty() {
        return "game".into();
    }
    names.reverse();
    join_path(&names)
}

fn join_path(names: &[String]) -> String {
    let mut out = String::new();
    for (i, name) in names.iter().enumerate() {
        if name.starts_with('<') {
            out.push_str(name);
        } else if is_identifier(name) {
            if i > 0 {
                out.push('.');
            }
            out.push_str(name);
        } else if i == 0 {
            out.push_str(&format!("game[{}]", quote(name)));
        } else {
            out.push_str(&format!("[{}]", quote(name)));
        }
    }
    out
}

/// Split an explorer path into names (`A.B["c d"]`).
fn split_path(path: &str) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    let mut chars = path.chars().peekable();
    let mut current = String::new();
    while let Some(c) = chars.next() {
        match c {
            '.' => {
                if !current.is_empty() {
                    names.push(std::mem::take(&mut current));
                }
            }
            '[' => {
                if !current.is_empty() {
                    names.push(std::mem::take(&mut current));
                }
                let open = chars.next();
                if !matches!(open, Some('"' | '\'')) {
                    return Err(format!("Bad path {path}: brackets need a quoted name"));
                }
                let mut name = String::new();
                let mut closed = false;
                while let Some(c) = chars.next() {
                    if Some(c) == open {
                        closed = true;
                        break;
                    }
                    if c == '\\' {
                        if let Some(next) = chars.next() {
                            name.push(next);
                        }
                    } else {
                        name.push(c);
                    }
                }
                if !closed || chars.next() != Some(']') {
                    return Err(format!("Bad path {path}"));
                }
                names.push(name);
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        names.push(current);
    }
    Ok(names)
}

/// The explorer's form of a remote path someone typed: accepts
/// `game.ReplicatedStorage.X`, `game:GetService("ReplicatedStorage").X`,
/// `workspace.X` and bracketed names.
pub fn normalize_path(input: &str) -> Result<String, String> {
    let mut text = input.trim().to_owned();
    if text.is_empty() || text.len() > 500 {
        return Err("A remote path is 1 to 500 characters".into());
    }
    // game:GetService("X") / game:service('X') -> X
    loop {
        let lower = text.to_lowercase();
        let Some(start) = lower.find(":getservice(").or_else(|| lower.find(":service(")) else { break };
        let open = text[start..].find('(').map(|i| start + i).expect("found above");
        let Some(close) = text[open..].find(')').map(|i| open + i) else {
            return Err(format!("Bad path {input}"));
        };
        let inner = text[open + 1..close].trim().trim_matches(|c| c == '"' || c == '\'').to_owned();
        let head = &text[..start];
        let head = head.trim_end_matches("game").trim_end_matches("Game");
        text = format!("{head}{inner}{}", &text[close + 1..]);
    }
    let mut names = split_path(&text)?;
    if names.first().is_some_and(|n| n == "game" || n == "Game") {
        names.remove(0);
    }
    if names.first().is_some_and(|n| n == "workspace") {
        names[0] = "Workspace".into();
    }
    if names.is_empty() || names.iter().any(String::is_empty) {
        return Err(format!("Bad path {input}"));
    }
    Ok(join_path(&names))
}

/// Luau that finds the instance at an explorer path.
pub fn luau_path(path: &str) -> String {
    let Ok(names) = split_path(path) else {
        return "nil".into();
    };
    let mut out = String::new();
    for (i, name) in names.iter().enumerate() {
        if i == 0 {
            if name == "Workspace" {
                out.push_str("workspace");
            } else {
                out.push_str(&format!("game:GetService({})", quote(name)));
            }
        } else if is_identifier(name) {
            out.push('.');
            out.push_str(name);
        } else {
            out.push_str(&format!("[{}]", quote(name)));
        }
    }
    out
}

fn number(n: f64) -> String {
    if !n.is_finite() {
        return if n.is_nan() { "0/0".into() } else if n > 0.0 { "math.huge".into() } else { "-math.huge".into() };
    }
    if n.fract() == 0.0 && n.abs() < 1e15 {
        return format!("{}", n as i64);
    }
    let text = format!("{n:.4}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text == "-0" { "0".into() } else { text.into() }
}

fn numbers(values: &[Value]) -> Vec<String> {
    values.iter().map(|v| v.as_f64().map_or_else(|| "?".into(), number)).collect()
}

/// A decoded value as Luau-like text. `luau` writes datatypes as their
/// constructors (`Vector3.new(1, 2, 3)`) and instances as Luau that finds
/// them; otherwise they are compact (`(1, 2, 3)`, `Workspace.Part`).
/// `resolve` names a referenced instance ("1:23") as an explorer path.
pub fn format_value(value: &Value, resolve: &dyn Fn(&str) -> Option<String>, luau: bool) -> String {
    let mut out = String::new();
    write_value(&mut out, value, resolve, luau, 0);
    out
}

fn write_value(out: &mut String, value: &Value, resolve: &dyn Fn(&str) -> Option<String>, luau: bool, depth: usize) {
    if out.len() > MAX_ARG + 40 {
        return;
    }
    if depth > 6 {
        out.push_str("{…}");
        return;
    }
    match value {
        Value::Null => out.push_str("nil"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.as_f64().map_or_else(|| n.to_string(), number)),
        Value::String(s) => {
            let shown: String = s.chars().take(120).collect();
            out.push_str(&quote(&shown));
            if shown.len() < s.len() {
                out.push('…');
            }
        }
        Value::Array(items) => write_list(out, items.iter().map(|v| (None, v)), items.len(), resolve, luau, depth),
        Value::Object(map) => {
            if map.len() == 1 {
                let (tag, inner) = map.iter().next().expect("one entry");
                if tag.starts_with('$') && write_tagged(out, tag, inner, resolve, luau, depth) {
                    return;
                }
            }
            // Property values keep CFrames untagged: {position, rotation | rotation_id, ...}.
            if map.get("position").is_some_and(Value::is_array)
                && (map.contains_key("rotation") || map.contains_key("rotation_id"))
            {
                let tagged = Value::Object(map.iter().filter(|(k, _)| *k == "position" || *k == "rotation")
                    .map(|(k, v)| (k.clone(), v.clone())).collect());
                write_tagged(out, "$cframe", &tagged, resolve, luau, depth);
                return;
            }
            let entries: Vec<(Option<&str>, &Value)> = map.iter().map(|(k, v)| (Some(k.as_str()), v)).collect();
            let len = entries.len();
            write_list(out, entries.into_iter(), len, resolve, luau, depth);
        }
    }
}

fn write_list<'a>(
    out: &mut String,
    items: impl Iterator<Item = (Option<&'a str>, &'a Value)>,
    len: usize,
    resolve: &dyn Fn(&str) -> Option<String>,
    luau: bool,
    depth: usize,
) {
    out.push('{');
    for (i, (key, item)) in items.enumerate() {
        if i >= 8 {
            out.push_str(&format!(", … {} more", len - 8));
            break;
        }
        if i > 0 {
            out.push_str(", ");
        }
        if let Some(key) = key {
            if is_identifier(key) {
                out.push_str(key);
            } else {
                out.push_str(&format!("[{}]", quote(key)));
            }
            out.push_str(" = ");
        }
        write_value(out, item, resolve, luau, depth + 1);
    }
    out.push('}');
}

fn write_tagged(
    out: &mut String,
    tag: &str,
    inner: &Value,
    resolve: &dyn Fn(&str) -> Option<String>,
    luau: bool,
    depth: usize,
) -> bool {
    let tuple = |name: &str, values: &[Value]| -> String {
        let parts = numbers(values).join(", ");
        if luau { format!("{name}.new({parts})") } else { format!("({parts})") }
    };
    let text = match (tag, inner) {
        ("$remote_variant", Value::Object(v)) => {
            write_value(out, v.get("value").unwrap_or(&Value::Null), resolve, luau, depth);
            return true;
        }
        ("$remote_array", Value::Array(items)) => {
            write_list(out, items.iter().map(|v| (None, v)), items.len(), resolve, luau, depth);
            return true;
        }
        ("$remote_map", Value::Array(entries)) => {
            out.push('{');
            for (i, entry) in entries.iter().enumerate() {
                if i >= 8 {
                    out.push_str(&format!(", … {} more", entries.len() - 8));
                    break;
                }
                if i > 0 {
                    out.push_str(", ");
                }
                let pair = entry.as_array().filter(|p| p.len() == 2);
                match pair {
                    Some(pair) => {
                        match pair[0].as_str() {
                            Some(k) if is_identifier(k) => out.push_str(k),
                            Some(k) => out.push_str(&format!("[{}]", quote(k))),
                            None => {
                                out.push('[');
                                write_value(out, &pair[0], resolve, luau, depth + 1);
                                out.push(']');
                            }
                        }
                        out.push_str(" = ");
                        write_value(out, &pair[1], resolve, luau, depth + 1);
                    }
                    None => out.push('?'),
                }
            }
            out.push('}');
            return true;
        }
        ("$vector3", Value::Array(v)) => tuple("Vector3", v),
        ("$vector2", Value::Array(v)) => tuple("Vector2", v),
        ("$vector3int16", Value::Array(v)) => tuple("Vector3int16", v),
        ("$vector2int16", Value::Array(v)) => tuple("Vector2int16", v),
        ("$color3", Value::Array(v)) => tuple("Color3", v),
        ("$udim", Value::Array(v)) => tuple("UDim", v),
        ("$number", Value::String(s)) => match s.as_str() {
            "nan" => "0/0".into(),
            "inf" => "math.huge".into(),
            _ => "-math.huge".into(),
        },
        // A NaN with its exact bits (a FireServer's argument).
        ("$nan", Value::String(_)) => "0/0".into(),
        ("$udim2", Value::Array(v)) => {
            let mut parts = Vec::new();
            for axis in v {
                match axis {
                    Value::Array(pair) => parts.extend(numbers(pair)),
                    Value::Object(o) => match o.get("$udim").and_then(Value::as_array) {
                        Some(pair) => parts.extend(numbers(pair)),
                        None => parts.push("?".into()),
                    },
                    _ => parts.push("?".into()),
                }
            }
            if luau { format!("UDim2.new({})", parts.join(", ")) } else { format!("({})", parts.join(", ")) }
        }
        ("$cframe", Value::Object(cf)) => {
            let pos = cf.get("position").and_then(Value::as_array).map(|p| numbers(p)).unwrap_or_default();
            let rot = cf.get("rotation").and_then(Value::as_array).map(|r| numbers(r)).unwrap_or_default();
            let identity = rot.is_empty() || rot == ["1", "0", "0", "0", "1", "0", "0", "0", "1"];
            if luau {
                if identity || rot.len() != 9 {
                    format!("CFrame.new({})", pos.join(", "))
                } else {
                    format!("CFrame.new({}, {})", pos.join(", "), rot.join(", "))
                }
            } else if identity {
                format!("CFrame({})", pos.join(", "))
            } else {
                format!("CFrame({}, rotated)", pos.join(", "))
            }
        }
        ("$enum", Value::Object(e)) => {
            let family = e.get("type").and_then(Value::as_str).unwrap_or("?");
            let value = e.get("value").map_or_else(|| "?".into(), |v| v.to_string());
            format!("Enum.{family}[{value}]")
        }
        ("$brickcolor", v) => {
            if luau { format!("BrickColor.new({v})") } else { format!("BrickColor({v})") }
        }
        ("$ref", Value::String(id)) => match resolve(id) {
            Some(path) if luau => luau_path(&path),
            Some(path) => path,
            None => if luau { "nil --[[ unknown instance ]]".into() } else { format!("<{id}>") },
        },
        ("$ref", Value::Null) => "nil".into(),
        ("$bytes_hex" | "$buffer_hex", Value::String(hex)) => {
            let shown: String = hex.chars().take(32).collect();
            format!("<{} bytes {shown}{}>", hex.len() / 2, if hex.len() > 32 { "…" } else { "" })
        }
        ("$content", v) => v.as_str().map_or_else(|| v.to_string(), quote),
        (tag, v) => {
            let mut inner = String::new();
            write_value(&mut inner, v, resolve, luau, depth + 1);
            format!("{}({inner})", tag.trim_start_matches('$'))
        }
    };
    out.push_str(&text);
    true
}

fn contains_ci(haystack: &str, lower_needle: &str) -> bool {
    if lower_needle.is_empty() {
        return true;
    }
    if haystack.is_ascii() && lower_needle.is_ascii() {
        return haystack
            .as_bytes()
            .windows(lower_needle.len())
            .any(|w| w.eq_ignore_ascii_case(lower_needle.as_bytes()));
    }
    haystack.to_lowercase().contains(lower_needle)
}

fn clip(mut text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let mut cut = max;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    text.push('…');
    text
}

/// Join item summaries into one line: the first, plus how many more.
pub fn headline(items: &[String], total: usize) -> String {
    match items.first() {
        None => String::new(),
        Some(first) if total <= 1 => first.clone(),
        Some(first) => format!("{first} (+{} more)", total - 1),
    }
}

/// Clears every buffer, counter and control: one test at a time.
#[cfg(test)]
pub(crate) fn reset_for_test() {
    LOG_ON.store(false, Ordering::Relaxed);
    SPY_ON.store(false, Ordering::Relaxed);
    let _ = handle("control", &json!({"reset": true}));
    for a in PACKETS.iter().chain(BYTES.iter()).chain(CAT_PACKETS.iter()).chain(CAT_BYTES.iter()) {
        a.store(0, Ordering::Relaxed);
    }
    for a in [&BLOCKED, &HELD, &RELEASED, &IGNORED, &DROPPED] {
        a.store(0, Ordering::Relaxed);
    }
    set_hold_queue(0, 0);
    HOLDING.store(false, Ordering::Relaxed);
    let mut s = state();
    s.log.clear();
    s.spy.clear();
    s.hold = Hold::default();
}

#[cfg(test)]
#[path = "net_inspector_tests.rs"]
mod tests;
