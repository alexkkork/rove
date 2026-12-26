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
/// Remote paths the spy's ignore list may hold.
pub const MAX_SPY_IGNORES: usize = 32;
/// Most Luau a replay may be; a bigger call is not offered for replay.
pub const MAX_REPLAY: usize = 64 * 1024;
/// Most bytes of typed arguments (`args_json`) a spy row keeps.
pub const MAX_ARGS_JSON: usize = 16 * 1024;
/// Received arguments up to this many times `MAX_ARGS_JSON` (as the wire's
/// typed JSON, which is bigger than the values it holds) are decoded to see
/// whether they fit; bigger ones are left out without a copy.
const INCOMING_DECODE_FACTOR: usize = 8;
/// Why a call can't be replayed, as the app shows it.
const NOT_REPLAYABLE_INCOMING: &str = "The server sent this call; only calls this client makes can be replayed";
const NOT_REPLAYABLE_REPLY: &str = "This is the client's answer to the server's own call";
const NOT_REPLAYABLE_BLOCKED: &str = "Rove's network controls blocked this call";
const NOT_REPLAYABLE_SIZE: &str = "This call is too large to replay (over 64 KiB as Luau)";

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
/// Some remote paths are on the spy's ignore list (`set {spy_ignore}`).
static SPY_IGNORES: AtomicBool = AtomicBool::new(false);
/// Calls the ignore list kept out of the spy.
static SPY_IGNORED: AtomicU64 = AtomicU64::new(0);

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
    /// Luau that sends this call again (outgoing FireServer/InvokeServer),
    /// written from the unclipped decoded values (see `RemoteCall::replay`).
    pub luau: Option<String>,
    /// The decoded arguments as typed JSON, when they fit in `MAX_ARGS_JSON`.
    pub args_json: Option<Vec<Value>>,
    /// Why this call can't be replayed; None for one that can.
    pub why: Option<String>,
}

impl Default for RemoteCall {
    fn default() -> Self {
        Self {
            dir: Dir::In,
            kind: "",
            class: String::new(),
            path: String::new(),
            args: Vec::new(),
            script: None,
            request_id: None,
            blocked: false,
            luau: None,
            args_json: None,
            why: None,
        }
    }
}

impl RemoteCall {
    /// Keep the call's decoded arguments (when they fit) for a tree view of
    /// its tables. The text in `args` stays clipped for the list.
    pub fn typed(mut self, arguments: &[Value]) -> Self {
        self.args_json = typed_args(arguments);
        self
    }

    /// An outgoing FireServer or InvokeServer: the Luau that sends it again
    /// (`luau`), or why it can't be (`why`). `node` is the remote's id.
    pub fn replay(mut self, view: &rove_client_core::world::WorldView, node: &str, arguments: &[Value]) -> Self {
        self.args_json = typed_args(arguments);
        match replay_source(&ViewTree(view), self.kind, node, arguments) {
            Ok(luau) => self.luau = Some(luau),
            Err(why) => self.why = Some(why),
        }
        self
    }

    /// A call this client didn't make (or its answer to the server's own
    /// call): never replayable. Its arguments are kept as scripts get them
    /// (the wire's typed values decoded).
    pub fn incoming(mut self, arguments: &[Value]) -> Self {
        // Typed arguments are kept only when they fit in MAX_ARGS_JSON, so a
        // call many times that size as received (a map or an inventory a
        // server sends) is neither copied nor decoded: a big message costs
        // the spy a size check, not a copy of it.
        self.args_json = if crate::json_bounds::array_within(arguments, MAX_ARGS_JSON * INCOMING_DECODE_FACTOR) {
            let decoded: Vec<Value> = arguments
                .iter()
                .map(|value| rove_client_core::runtime_delta::normalize_remote_variant(value, 0).unwrap_or_else(|_| value.clone()))
                .collect();
            typed_args(&decoded)
        } else {
            None
        };
        self.why = Some(if self.kind == "Reply" { NOT_REPLAYABLE_REPLY } else { NOT_REPLAYABLE_INCOMING }.into());
        self
    }

    fn replayable(&self) -> bool {
        self.luau.is_some() && self.why.is_none() && !self.blocked
    }
}

struct Call {
    seq: u64,
    t_ms: u64,
    call: RemoteCall,
    /// Bytes of `args_json` as JSON, for the ring's weight.
    typed_bytes: usize,
}

impl Call {
    fn weight(&self) -> usize {
        96 + self.call.path.len()
            + self.call.class.len()
            + self.call.args.iter().map(|a| a.len() + 8).sum::<usize>()
            + self.call.script.as_ref().map_or(0, String::len)
            + self.call.luau.as_ref().map_or(0, String::len)
            + self.call.why.as_ref().map_or(0, String::len)
            + self.typed_bytes
    }
    fn to_json(&self) -> Value {
        let c = &self.call;
        let mut row = json!({
            "seq": self.seq, "t": self.t_ms, "dir": c.dir.as_str(), "kind": c.kind,
            "class": c.class, "path": c.path, "args": c.args, "replayable": c.replayable(),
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
        if let Some(why) = &c.why {
            row["why"] = json!(why);
        } else if c.blocked {
            row["why"] = json!(NOT_REPLAYABLE_BLOCKED);
        }
        if let Some(values) = &c.args_json {
            row["args_json"] = json!(values);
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
    /// Remote paths (and folders) the spy doesn't record.
    spy_ignore: Vec<String>,
    hold: Hold,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| {
    Mutex::new(State {
        start: None,
        log: Ring::new(LOG_CAPACITY, LOG_BYTES),
        spy: Ring::new(SPY_CAPACITY, SPY_BYTES),
        rates: VecDeque::new(),
        block_remotes: Vec::new(),
        spy_ignore: Vec::new(),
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

/// Whether the spy records a call of the remote at `path` (on, and not on
/// its ignore list): callers ask before they format arguments or write a
/// replay, so an ignored chatty remote costs one check.
pub fn spy_wants(path: &str) -> bool {
    spy_on() && !(SPY_IGNORES.load(Ordering::Relaxed) && spy_ignores(&state(), path))
}

fn spy_ignores(s: &State, path: &str) -> bool {
    s.spy_ignore.iter().any(|ignored| path_within(path, ignored))
}

/// Record a remote call while the spy is on (callers check `spy_wants` first
/// so arguments are only formatted then).
pub fn remote_call(mut call: RemoteCall) {
    if !spy_on() {
        return;
    }
    if SPY_IGNORES.load(Ordering::Relaxed) && spy_ignores(&state(), &call.path) {
        SPY_IGNORED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    call.path = clip(call.path, MAX_ITEM);
    call.args = call.args.into_iter().take(MAX_ARGS).map(|a| clip(a, MAX_ARG)).collect();
    call.script = call.script.map(|s| clip(s, MAX_ITEM));
    if call.luau.as_ref().is_some_and(|luau| luau.len() > MAX_REPLAY) {
        call.luau = None;
        call.why = Some(NOT_REPLAYABLE_SIZE.into());
    }
    let typed_bytes = match &call.args_json {
        Some(values) => match serde_json::to_vec(values).map(|bytes| bytes.len()) {
            Ok(n) if n <= MAX_ARGS_JSON => n,
            _ => {
                call.args_json = None;
                0
            }
        },
        None => 0,
    };
    let mut s = state();
    if !spy_on() {
        return;
    }
    let t_ms = now_ms(&s);
    let seq = s.spy.next_seq;
    let entry = Call { seq, t_ms, call, typed_bytes };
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

/// Answer one `net` request from the app: stats, log, spy, spy_get, set,
/// clear, controls or control.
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
        // One call by its number, with the Luau that sends it again.
        "spy_get" => {
            let seq = request
                .get("seq")
                .and_then(Value::as_u64)
                .ok_or("spy_get needs the call's seq")?;
            let s = state();
            let call = s
                .spy
                .items
                .iter()
                .map(|(_, c)| c)
                .find(|c| c.seq == seq)
                .ok_or("That call is no longer in the remote spy's log")?;
            Ok(json!({"call": call.to_json(), "luau": call.call.luau}))
        }
        "set" => {
            // The ignore list is checked whole first, so a bad path changes nothing.
            let ignore = match request.get("spy_ignore") {
                None | Some(Value::Null) => None,
                Some(Value::Array(paths)) => {
                    if paths.len() > MAX_SPY_IGNORES {
                        return Err(format!("The remote spy ignores at most {MAX_SPY_IGNORES} remotes"));
                    }
                    let mut list: Vec<String> = Vec::with_capacity(paths.len());
                    for path in paths {
                        let path = normalize_path(path.as_str().ok_or("spy_ignore must list remote paths")?)?;
                        if !list.contains(&path) {
                            list.push(path);
                        }
                    }
                    Some(list)
                }
                Some(_) => return Err("spy_ignore must list remote paths".into()),
            };
            if let Some(list) = ignore {
                let mut s = state();
                SPY_IGNORES.store(!list.is_empty(), Ordering::Relaxed);
                s.spy_ignore = list;
            }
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
        "spy_ignore": s.spy_ignore,
        "spy_ignored": SPY_IGNORED.load(Ordering::Relaxed),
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

/// Names joined in the explorer's path form (`Workspace.Map["Spawn Point"]`).
pub(crate) fn join_path(names: &[String]) -> String {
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
pub(crate) fn split_path(path: &str) -> Result<Vec<String>, String> {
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
    values
        .iter()
        .map(|v| match v.as_f64() {
            Some(n) => number(n),
            // A component that isn't finite: NaN (with its bits, `$nan`) or an infinity.
            None if v.get("$nan").is_some() => "0/0".into(),
            None => payload_number(v).map_or_else(|| "?".into(), lua_number),
        })
        .collect()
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
            let name = e
                .get("name")
                .and_then(Value::as_str)
                .or_else(|| e.get("value").and_then(Value::as_i64).and_then(|v| enum_name(family, v)));
            match name {
                Some(name) if is_identifier(name) => format!("Enum.{family}.{name}"),
                // Only a name or FromValue finds an item; `Enum.X[3]` doesn't.
                _ if luau => format!("Enum.{family}:FromValue({value})"),
                _ => format!("Enum.{family}[{value}]"),
            }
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

// ---------- replaying a call: exact Luau ----------
//
// A replay must send what the game sent, so these writers differ from the
// display formatter above: nothing is clipped or rounded (numbers in their
// shortest exact form, strings byte for byte), every datatype is written as
// its constructor, and an instance as an expression that finds that very
// instance. A value with no exact Luau form makes the call not replayable,
// with why, instead of sending something else.

/// How the Luau writers see the instances a value names: the received world
/// (`ViewTree`, for the spy) or the client's own world (the explorer's).
pub(crate) trait Tree {
    /// Class, name and parent of an instance the client has (None: it has none).
    fn header(&self, id: &str) -> Option<(String, String, Option<String>)>;
    /// Whether an instance whose parent this world doesn't have is a child
    /// of the DataModel (true where the DataModel itself isn't held).
    fn parent_missing_is_game(&self) -> bool;
    /// Which of `parent`'s children named `name` `id` is, from 1, in child
    /// order (1 when it is the first, which `.Name` and FindFirstChild find).
    fn rank(&self, parent: &str, name: &str, id: &str) -> usize;
    /// Whether `game:GetService(class)` finds this child of the DataModel.
    fn service(&self, id: &str, class: &str) -> bool;
    /// Whether indexing an instance of `class` with `name` finds a member
    /// (property, method or event) before a child.
    fn shadows(&self, class: &str, name: &str) -> bool;
}

/// Why an instance has no expression that finds it from the game.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PathError {
    /// The client doesn't have it any more.
    Gone,
    /// It, or an ancestor, has no parent.
    Nil,
    /// Its ancestry loops or is deeper than any game builds.
    Deep,
}

/// Luau that finds the instance `id` (`workspace.Map["Spawn Point"]`,
/// `game:GetService("ReplicatedStorage").Remotes.Buy`, `game`). A name a member
/// of the parent's class would shadow (a child called "Name") is looked up with
/// FindFirstChild, and the second of two same-named siblings by its place among
/// them, so the expression finds this instance and not another. With `nil_root`
/// an instance outside the game is found through getnilinstances, else that is
/// `PathError::Nil`.
pub(crate) fn luau_of(tree: &dyn Tree, id: &str, nil_root: bool) -> Result<String, PathError> {
    // (id, class, name) from the instance up to the DataModel's child.
    let mut chain: Vec<(String, String, String)> = Vec::new();
    let mut current = id.to_owned();
    // `current` ends as the DataModel's id when the chain reaches it.
    let rooted = loop {
        if chain.len() > 256 {
            return Err(PathError::Deep);
        }
        let Some((class, name, parent)) = tree.header(&current) else {
            if chain.is_empty() {
                return Err(PathError::Gone);
            }
            // The received world never holds the DataModel: its services'
            // parent is an id it doesn't have. In a world that has its
            // DataModel, a missing parent is one that hasn't arrived.
            if tree.parent_missing_is_game() {
                break true;
            }
            return Err(PathError::Nil);
        };
        if class == "DataModel" {
            break true;
        }
        chain.push((std::mem::take(&mut current), class, name));
        match parent {
            Some(parent) => current = parent,
            None => break false,
        }
    };
    chain.reverse();
    let Some((top_id, top_class, top_name)) = chain.first() else {
        return Ok("game".into());
    };
    let mut out = if !rooted {
        if !nil_root {
            return Err(PathError::Nil);
        }
        format!(
            "(function() for _, i in getnilinstances() do if i.Name == {} and i.ClassName == {} then return i end end end)()",
            lua_string(top_name.as_bytes()),
            lua_string(top_class.as_bytes())
        )
    } else if top_class == "Workspace" && tree.service(top_id, top_class) {
        "workspace".to_owned()
    } else if tree.service(top_id, top_class) {
        format!("game:GetService({})", lua_string(top_class.as_bytes()))
    } else {
        child_expression("game".into(), "DataModel", top_name, tree.rank(&current, top_name, top_id), tree)
    };
    for pair in chain.windows(2) {
        let (parent_id, parent_class, _) = &pair[0];
        let (id, _, name) = &pair[1];
        out = child_expression(out, parent_class, name, tree.rank(parent_id, name, id), tree);
    }
    Ok(out)
}

/// `parent.Name`, `parent:FindFirstChild("Name")` or the `rank`th child of
/// that name.
fn child_expression(parent: String, parent_class: &str, name: &str, rank: usize, tree: &dyn Tree) -> String {
    if rank > 1 {
        return format!(
            "(function(p, n, k) for _, c in p:GetChildren() do if c.Name == n then k -= 1 if k == 0 then return c end end end end)({parent}, {}, {rank})",
            lua_string(name.as_bytes())
        );
    }
    if is_lua_name(name) && !tree.shadows(parent_class, name) {
        format!("{parent}.{name}")
    } else {
        format!("{parent}:FindFirstChild({})", lua_string(name.as_bytes()))
    }
}

/// A name usable after `.` and as a table key: an identifier and not one of
/// Luau's reserved words.
pub(crate) fn is_lua_name(name: &str) -> bool {
    const RESERVED: [&str; 22] = [
        "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "if", "in", "local", "nil",
        "not", "or", "repeat", "return", "then", "true", "until", "while", "continue",
    ];
    is_identifier(name) && !RESERVED.contains(&name)
}

/// A Luau string literal holding exactly these bytes: printable ASCII as is,
/// the usual escapes, and every other byte as a three-digit `\ddd` (so a digit
/// that follows can't join it). UTF-8 text keeps its characters.
pub(crate) fn lua_string(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() + 2);
    out.push('"');
    let text = std::str::from_utf8(bytes).ok();
    let push_byte = |out: &mut String, b: u8| match b {
        b'"' => out.push_str("\\\""),
        b'\\' => out.push_str("\\\\"),
        b'\n' => out.push_str("\\n"),
        b'\r' => out.push_str("\\r"),
        b'\t' => out.push_str("\\t"),
        0x20..=0x7e => out.push(b as char),
        _ => out.push_str(&format!("\\{b:03}")),
    };
    match text {
        Some(text) => {
            for c in text.chars() {
                if c.is_ascii() {
                    push_byte(&mut out, c as u8);
                } else {
                    out.push(c);
                }
            }
        }
        None => {
            for &b in bytes {
                push_byte(&mut out, b);
            }
        }
    }
    out.push('"');
    out
}

/// A double in the shortest form Luau reads back as the same double.
pub(crate) fn lua_number(n: f64) -> String {
    if n.is_nan() {
        return "0/0".into();
    }
    if n.is_infinite() {
        return if n > 0.0 { "math.huge".into() } else { "-math.huge".into() };
    }
    if n == 0.0 {
        return if n.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    let magnitude = n.abs();
    if (1e-5..1e16).contains(&magnitude) {
        format!("{n}")
    } else {
        format!("{n:e}")
    }
}

/// A component of a float32 datatype (Vector3, Color3, CFrame...): a value a
/// float32 holds exactly is written in float32's shorter form when reading
/// that back as a double and narrowing it gives the same float32; anything
/// else keeps its exact double form.
fn lua_float(n: f64) -> String {
    let narrow = n as f32;
    if n.is_finite() && narrow as f64 == n {
        let short = format!("{narrow}");
        if short.parse::<f64>().is_ok_and(|back| back as f32 == narrow) {
            return lua_number(short.parse::<f64>().unwrap_or(n));
        }
    }
    lua_number(n)
}

/// One number of a datatype payload: a JSON number or the `$number` tag
/// (nan, inf, -inf).
fn payload_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::Object(map) => match map.get("$number").and_then(Value::as_str)? {
            "nan" => Some(f64::NAN),
            "inf" => Some(f64::INFINITY),
            "-inf" => Some(f64::NEG_INFINITY),
            _ => None,
        },
        _ => None,
    }
}

fn payload_numbers(value: &Value, len: usize) -> Option<Vec<f64>> {
    let items = value.as_array().filter(|items| items.len() == len)?;
    items.iter().map(payload_number).collect()
}

/// A Vector3 (or Vector2) payload: `[x, y, z]` or `{"$vector3": [x, y, z]}`.
fn payload_vector(value: &Value, tag: &str, len: usize) -> Option<Vec<f64>> {
    payload_numbers(value.get(tag).unwrap_or(value), len)
}

fn constructor(name: &str, parts: &[String]) -> String {
    format!("{name}({})", parts.join(", "))
}

fn floats(values: &[f64]) -> Vec<String> {
    values.iter().map(|n| lua_float(*n)).collect()
}

/// Why a value has no exact Luau form.
fn unwritable(what: &str) -> String {
    format!("One of its arguments (a {what}) can't be written back as Luau")
}

fn not_written(tag: &str) -> String {
    let name = match tag {
        "$content" => "Content",
        "$cell_id" => "CellId",
        "$shared_table_ref" => "SharedTable",
        "$overlap_params" => "OverlapParams",
        "$raycast_params" => "RaycastParams",
        "$path_waypoint" => "PathWaypoint",
        "$float_curve_key" => "FloatCurveKey",
        "$rotation_curve_key" => "RotationCurveKey",
        "$datetime_us" => "DateTime with microseconds",
        "$unsupported_remote_type" => "value Rove can't decode",
        other => other.trim_start_matches('$'),
    };
    unwritable(name)
}

/// One decoded value as Luau that makes exactly it (tests check every
/// datatype's constructor this way).
#[cfg(test)]
pub(crate) fn exact_luau(value: &Value, tree: &dyn Tree) -> Result<String, String> {
    let mut out = String::new();
    write_exact(&mut out, value, tree, 0)?;
    Ok(out)
}

fn write_exact(out: &mut String, value: &Value, tree: &dyn Tree, depth: usize) -> Result<(), String> {
    if out.len() > MAX_REPLAY {
        return Err(NOT_REPLAYABLE_SIZE.into());
    }
    if depth > 300 {
        return Err(unwritable("table nested too deeply"));
    }
    match value {
        Value::Null => out.push_str("nil"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&lua_number(n.as_f64().ok_or_else(|| unwritable("number"))?)),
        Value::String(s) => {
            // A literal is at least as long as its text: one that can't fit is
            // refused before it is written (a game may send megabytes).
            if out.len() + s.len() + 2 > MAX_REPLAY {
                return Err(NOT_REPLAYABLE_SIZE.into());
            }
            out.push_str(&lua_string(s.as_bytes()))
        }
        Value::Array(items) => write_exact_list(out, items, tree, depth)?,
        Value::Object(map) => {
            if map.len() == 1 {
                let (tag, inner) = map.iter().next().expect("one entry");
                if tag.starts_with('$') {
                    return write_exact_tagged(out, tag, inner, value, tree, depth);
                }
            }
            if map.contains_key("position") && (map.contains_key("rotation") || map.contains_key("rotation_id")) {
                return write_exact_tagged(out, "$cframe", value, value, tree, depth);
            }
            out.push('{');
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_key(out, key.as_bytes())?;
                write_exact(out, item, tree, depth + 1)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

fn write_key(out: &mut String, key: &[u8]) -> Result<(), String> {
    if out.len() + key.len() + 2 > MAX_REPLAY {
        return Err(NOT_REPLAYABLE_SIZE.into());
    }
    match std::str::from_utf8(key) {
        Ok(name) if is_lua_name(name) => {
            out.push_str(name);
            out.push_str(" = ");
        }
        _ => {
            out.push('[');
            out.push_str(&lua_string(key));
            out.push_str("] = ");
        }
    }
    Ok(())
}

fn write_exact_list(out: &mut String, items: &[Value], tree: &dyn Tree, depth: usize) -> Result<(), String> {
    // A nil the table ends with would shorten it (`{1, nil}` has length 1):
    // such a slot held a function, thread or proxy, which a FireServer sends
    // as nil, so one is written there instead.
    let kept = items.iter().rposition(|item| !item.is_null()).map_or(0, |last| last + 1);
    out.push('{');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        if i >= kept {
            out.push_str(NIL_SLOT);
        } else {
            write_exact(out, item, tree, depth + 1)?;
        }
    }
    out.push('}');
    Ok(())
}

/// What a table slot that went out as nil is written as when `nil` would
/// drop it (a dictionary's value, the end of a list): a function, which a
/// FireServer sends as nil, as it sends the function, thread or proxy the
/// script put there.
const NIL_SLOT: &str = "function() end";

/// A NaN with its exact bits (`$nan`: 16 hex digits for a double, 8 for a
/// float32 component), read from its bytes so the replay sends those very
/// bits (`0/0` gives whatever NaN the machine makes).
fn nan_expression(inner: &Value) -> Option<String> {
    let hex = inner.as_str().filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))?;
    match hex.len() {
        16 => {
            let bits = u64::from_str_radix(hex, 16).ok().filter(|bits| f64::from_bits(*bits).is_nan())?;
            Some(format!("buffer.readf64(buffer.fromstring({}), 0)", lua_string(&bits.to_le_bytes())))
        }
        8 => {
            let bits = u32::from_str_radix(hex, 16).ok().filter(|bits| f32::from_bits(*bits).is_nan())?;
            Some(format!("buffer.readf32(buffer.fromstring({}), 0)", lua_string(&bits.to_le_bytes())))
        }
        _ => None,
    }
}

/// A float32 datatype component as Luau: a number, an infinity or NaN tag,
/// or a NaN with its exact bits.
fn float_component(value: &Value) -> Option<String> {
    match value.as_object().and_then(|map| map.get("$nan")) {
        Some(inner) => nan_expression(inner),
        None => payload_number(value).map(lua_float),
    }
}

fn hex_bytes(hex: &str) -> Option<Vec<u8>> {
    if hex.len() % 2 != 0 {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect()
}

/// An enum item's name from Rove's enum tables, for a value stored without one.
fn enum_name(family: &str, value: i64) -> Option<&'static str> {
    #[cfg(feature = "rust-host")]
    {
        crate::rust_host::enums::catalog_name(family, value)
    }
    #[cfg(not(feature = "rust-host"))]
    {
        let _ = (family, value);
        None
    }
}

/// The Enum.Font value Font.fromEnum makes exactly this Font with, face file
/// included.
fn font_from_enum(family: &str, weight: f64, style: f64, face: &str) -> Option<i64> {
    #[cfg(feature = "rust-host")]
    {
        crate::rust_host::misc_values::font_enum_value(family, weight, style, face)
    }
    #[cfg(not(feature = "rust-host"))]
    {
        let _ = (family, weight, style, face);
        None
    }
}

fn enum_item(family: &str, name: Option<&str>, value: Option<f64>) -> Option<String> {
    if !is_lua_name(family) {
        return None;
    }
    let looked_up = match (name, value) {
        (None, Some(value)) if value.fract() == 0.0 => enum_name(family, value as i64),
        _ => None,
    };
    let name = name.or(looked_up);
    match (name, value) {
        (Some(name), _) if is_lua_name(name) => Some(format!("Enum.{family}.{name}")),
        (Some(name), _) => Some(format!("Enum.{family}[{}]", lua_string(name.as_bytes()))),
        (None, Some(value)) if value.fract() == 0.0 => Some(format!("Enum.{family}:FromValue({})", lua_number(value))),
        _ => None,
    }
}

fn write_exact_tagged(
    out: &mut String,
    tag: &str,
    inner: &Value,
    whole: &Value,
    tree: &dyn Tree,
    depth: usize,
) -> Result<(), String> {
    let text = match tag {
        "$remote_variant" => {
            // A typed value as it came off the wire: decode it the way scripts get it.
            let decoded = rove_client_core::runtime_delta::normalize_remote_variant(whole, 0)
                .map_err(|_| unwritable("value Rove can't decode"))?;
            if decoded.get("$remote_variant").is_some() {
                return Err(unwritable("value Rove can't decode"));
            }
            return write_exact(out, &decoded, tree, depth + 1);
        }
        "$remote_array" => {
            let items = inner.as_array().ok_or_else(|| unwritable("table"))?;
            return write_exact_list(out, items, tree, depth);
        }
        "$remote_map" => {
            let entries = inner.as_array().ok_or_else(|| unwritable("table"))?;
            out.push('{');
            for (i, entry) in entries.iter().enumerate() {
                let pair = entry.as_array().filter(|pair| pair.len() == 2).ok_or_else(|| unwritable("table"))?;
                if i > 0 {
                    out.push_str(", ");
                }
                match &pair[0] {
                    Value::String(key) => write_key(out, key.as_bytes())?,
                    key => {
                        let hex = key.get("$bytes_hex").and_then(Value::as_str).ok_or_else(|| unwritable("table key"))?;
                        if out.len() + hex.len() / 2 + 2 > MAX_REPLAY {
                            return Err(NOT_REPLAYABLE_SIZE.into());
                        }
                        let bytes = hex_bytes(hex).ok_or_else(|| unwritable("table key"))?;
                        write_key(out, &bytes)?;
                    }
                }
                if pair[1].is_null() {
                    // `{k = nil}` holds nothing: the value was a function, thread or proxy.
                    out.push_str(NIL_SLOT);
                } else {
                    write_exact(out, &pair[1], tree, depth + 1)?;
                }
            }
            out.push('}');
            return Ok(());
        }
        "$nan" => nan_expression(inner).ok_or_else(|| unwritable("number"))?,
        "$number" => match payload_number(whole) {
            Some(n) => lua_number(n),
            None => return Err(unwritable("number")),
        },
        "$bytes_hex" | "$buffer_hex" => {
            // As for text: bytes that can't fit are refused before decoding.
            let hex = inner.as_str().ok_or_else(|| unwritable(if tag == "$buffer_hex" { "buffer" } else { "string" }))?;
            if out.len() + hex.len() / 2 + 2 > MAX_REPLAY {
                return Err(NOT_REPLAYABLE_SIZE.into());
            }
            let bytes = hex_bytes(hex).ok_or_else(|| unwritable(if tag == "$buffer_hex" { "buffer" } else { "string" }))?;
            if tag == "$buffer_hex" {
                format!("buffer.fromstring({})", lua_string(&bytes))
            } else {
                lua_string(&bytes)
            }
        }
        "$ref" => match inner {
            Value::Null => "nil".into(),
            Value::String(id) => luau_of(tree, id, false).map_err(|error| {
                match error {
                    PathError::Gone => "An instance in its arguments is no longer in the game",
                    PathError::Nil => "An instance in its arguments isn't in the game (its parent is nil)",
                    PathError::Deep => "An instance in its arguments can't be found from the game",
                }
                .to_owned()
            })?,
            _ => return Err(unwritable("Instance")),
        },
        "$vector3" => {
            // The VM keeps a Vector3's NaN components with their bits (`$nan`).
            let parts = inner
                .as_array()
                .filter(|parts| parts.len() == 3)
                .and_then(|parts| parts.iter().map(float_component).collect::<Option<Vec<_>>>())
                .ok_or_else(|| unwritable("Vector3"))?;
            constructor("Vector3.new", &parts)
        }
        "$vector2" => constructor("Vector2.new", &floats(&payload_numbers(inner, 2).ok_or_else(|| unwritable("Vector2"))?)),
        "$vector3int16" => {
            let v = payload_numbers(inner, 3).ok_or_else(|| unwritable("Vector3int16"))?;
            constructor("Vector3int16.new", &v.iter().map(|n| lua_number(*n)).collect::<Vec<_>>())
        }
        "$vector2int16" => {
            let v = payload_numbers(inner, 2).ok_or_else(|| unwritable("Vector2int16"))?;
            constructor("Vector2int16.new", &v.iter().map(|n| lua_number(*n)).collect::<Vec<_>>())
        }
        "$region3int16" => {
            let corners = inner.as_array().filter(|c| c.len() == 2).ok_or_else(|| unwritable("Region3int16"))?;
            let corner = |v: &Value| -> Result<String, String> {
                let v = payload_vector(v, "$vector3int16", 3).ok_or_else(|| unwritable("Region3int16"))?;
                Ok(constructor("Vector3int16.new", &v.iter().map(|n| lua_number(*n)).collect::<Vec<_>>()))
            };
            constructor("Region3int16.new", &[corner(&corners[0])?, corner(&corners[1])?])
        }
        "$color3" => constructor("Color3.new", &floats(&payload_numbers(inner, 3).ok_or_else(|| unwritable("Color3"))?)),
        "$udim" => {
            let v = payload_numbers(inner, 2).ok_or_else(|| unwritable("UDim"))?;
            constructor("UDim.new", &[lua_float(v[0]), lua_number(v[1])])
        }
        "$udim2" => {
            let axes = inner.as_array().filter(|a| a.len() == 2).ok_or_else(|| unwritable("UDim2"))?;
            let mut parts = Vec::with_capacity(4);
            for axis in axes {
                let v = payload_vector(axis, "$udim", 2).ok_or_else(|| unwritable("UDim2"))?;
                parts.push(lua_float(v[0]));
                parts.push(lua_number(v[1]));
            }
            constructor("UDim2.new", &parts)
        }
        "$cframe" => {
            let mut frame = inner.clone();
            if frame.get("rotation").is_none() {
                // A received compact form (axis-aligned id or packed quaternion).
                let decoded = rove_client_core::runtime_delta::normalize_remote_variant(
                    &json!({"$remote_variant": {"type": 27, "value": inner}}),
                    0,
                )
                .map_err(|_| unwritable("CFrame"))?;
                frame = decoded.get("$cframe").cloned().ok_or_else(|| unwritable("CFrame"))?;
            }
            let position = frame.get("position").and_then(|p| payload_numbers(p, 3)).ok_or_else(|| unwritable("CFrame"))?;
            let rotation = frame.get("rotation").and_then(|r| payload_numbers(r, 9)).ok_or_else(|| unwritable("CFrame"))?;
            let mut parts = floats(&position);
            parts.extend(floats(&rotation));
            constructor("CFrame.new", &parts)
        }
        "$enum" => {
            let family = inner.get("type").and_then(Value::as_str).ok_or_else(|| unwritable("EnumItem"))?;
            enum_item(family, inner.get("name").and_then(Value::as_str), inner.get("value").and_then(Value::as_f64))
                .ok_or_else(|| unwritable("EnumItem"))?
        }
        "$brickcolor" => match payload_number(inner) {
            Some(n) if n.fract() == 0.0 => format!("BrickColor.new({})", lua_number(n)),
            _ => return Err(unwritable("BrickColor")),
        },
        "$number_range" => constructor("NumberRange.new", &floats(&payload_numbers(inner, 2).ok_or_else(|| unwritable("NumberRange"))?)),
        "$number_keypoint" => {
            constructor("NumberSequenceKeypoint.new", &floats(&payload_numbers(inner, 3).ok_or_else(|| unwritable("NumberSequenceKeypoint"))?))
        }
        "$color_keypoint" => color_keypoint(inner).ok_or_else(|| unwritable("ColorSequenceKeypoint"))?,
        "$number_sequence" => {
            let points = inner.as_array().ok_or_else(|| unwritable("NumberSequence"))?;
            let mut keys = Vec::with_capacity(points.len());
            for point in points {
                let v = payload_vector(point, "$number_keypoint", 3).ok_or_else(|| unwritable("NumberSequence"))?;
                keys.push(constructor("NumberSequenceKeypoint.new", &floats(&v)));
            }
            format!("NumberSequence.new({{{}}})", keys.join(", "))
        }
        "$color_sequence" => {
            let points = inner.as_array().ok_or_else(|| unwritable("ColorSequence"))?;
            let mut keys = Vec::with_capacity(points.len());
            for point in points {
                keys.push(color_keypoint(point.get("$color_keypoint").unwrap_or(point)).ok_or_else(|| unwritable("ColorSequence"))?);
            }
            format!("ColorSequence.new({{{}}})", keys.join(", "))
        }
        "$rect" => {
            let corners = inner.as_array().filter(|c| c.len() == 2).ok_or_else(|| unwritable("Rect"))?;
            let mut parts = Vec::with_capacity(4);
            for corner in corners {
                parts.extend(floats(&payload_vector(corner, "$vector2", 2).ok_or_else(|| unwritable("Rect"))?));
            }
            constructor("Rect.new", &parts)
        }
        "$region3" | "$ray" => {
            let (name, what) = if tag == "$ray" { ("Ray.new", "Ray") } else { ("Region3.new", "Region3") };
            let ends = inner.as_array().filter(|c| c.len() == 2).ok_or_else(|| unwritable(what))?;
            let mut parts = Vec::with_capacity(2);
            for end in ends {
                parts.push(constructor("Vector3.new", &floats(&payload_vector(end, "$vector3", 3).ok_or_else(|| unwritable(what))?)));
            }
            constructor(name, &parts)
        }
        "$font" => {
            let family = inner.get("family").and_then(Value::as_str).ok_or_else(|| unwritable("Font"))?;
            let weight = inner.get("weight").and_then(Value::as_f64).ok_or_else(|| unwritable("Font"))?;
            let style = inner.get("style").and_then(Value::as_f64).ok_or_else(|| unwritable("Font"))?;
            match inner.get("cached_face_id") {
                None | Some(Value::Null) => {}
                Some(Value::String(face)) if face.is_empty() => {}
                // A Font goes out with its face file (CachedFaceId). Luau gives
                // a Font one only through Font.fromEnum; another face (one the
                // server sent) can't be made again.
                Some(Value::String(face)) => {
                    return match font_from_enum(family, weight, style, face).and_then(|value| enum_item("Font", None, Some(value as f64))) {
                        Some(item) => {
                            out.push_str(&format!("Font.fromEnum({item})"));
                            Ok(())
                        }
                        None => Err(unwritable("Font")),
                    };
                }
                Some(_) => return Err(unwritable("Font")),
            }
            format!(
                "Font.new({}, Enum.FontWeight:FromValue({}), Enum.FontStyle:FromValue({}))",
                lua_string(family.as_bytes()),
                lua_number(weight),
                lua_number(style)
            )
        }
        "$path_waypoint" => {
            let point = inner.as_object().ok_or_else(|| unwritable("PathWaypoint"))?;
            let position = point.get("position").and_then(|p| payload_numbers(p, 3)).ok_or_else(|| unwritable("PathWaypoint"))?;
            let action = point
                .get("action")
                .and_then(Value::as_f64)
                .and_then(|action| enum_item("PathWaypointAction", None, Some(action)))
                .ok_or_else(|| unwritable("PathWaypoint"))?;
            let label = match (point.get("label"), point.get("label_hex")) {
                (None | Some(Value::Null), None) => Vec::new(),
                (Some(Value::String(text)), None) => text.as_bytes().to_vec(),
                (None, Some(Value::String(hex))) => {
                    if out.len() + hex.len() / 2 + 2 > MAX_REPLAY {
                        return Err(NOT_REPLAYABLE_SIZE.into());
                    }
                    hex_bytes(hex).ok_or_else(|| unwritable("PathWaypoint"))?
                }
                _ => return Err(unwritable("PathWaypoint")),
            };
            if out.len() + label.len() + 2 > MAX_REPLAY {
                return Err(NOT_REPLAYABLE_SIZE.into());
            }
            format!(
                "PathWaypoint.new({}, {action}, {})",
                constructor("Vector3.new", &floats(&position)),
                lua_string(&label)
            )
        }
        "$faces" | "$axes" => {
            let bits = inner.as_u64().filter(|bits| *bits < 64).ok_or_else(|| unwritable("Faces"))?;
            let (name, family, names): (&str, &str, &[&str]) = if tag == "$faces" {
                ("Faces.new", "NormalId", &["Right", "Top", "Back", "Left", "Bottom", "Front"])
            } else {
                if bits >= 8 {
                    return Err(unwritable("Axes"));
                }
                ("Axes.new", "Axis", &["X", "Y", "Z"])
            };
            let items: Vec<String> = (0..names.len())
                .filter(|i| bits & (1 << i) != 0)
                .map(|i| format!("Enum.{family}.{}", names[i]))
                .collect();
            constructor(name, &items)
        }
        "$tween_info" => {
            let v = inner.as_array().filter(|v| v.len() == 6).ok_or_else(|| unwritable("TweenInfo"))?;
            let number = |i: usize| payload_number(&v[i]).ok_or_else(|| unwritable("TweenInfo"));
            let item = |i: usize, family: &str| -> Result<String, String> {
                match &v[i] {
                    Value::Object(e) if e.contains_key("$enum") => {
                        let e = &e["$enum"];
                        enum_item(family, e.get("name").and_then(Value::as_str), e.get("value").and_then(Value::as_f64))
                            .ok_or_else(|| unwritable("TweenInfo"))
                    }
                    other => payload_number(other)
                        .and_then(|n| enum_item(family, None, Some(n)))
                        .ok_or_else(|| unwritable("TweenInfo")),
                }
            };
            let reverses = v[4].as_bool().ok_or_else(|| unwritable("TweenInfo"))?;
            format!(
                "TweenInfo.new({}, {}, {}, {}, {}, {})",
                lua_float(number(0)?),
                item(1, "EasingStyle")?,
                item(2, "EasingDirection")?,
                lua_number(number(3)?),
                reverses,
                lua_float(number(5)?)
            )
        }
        "$physical_properties" => {
            let v = inner.as_array().filter(|v| matches!(v.len(), 5 | 6)).ok_or_else(|| unwritable("PhysicalProperties"))?;
            let values = v.iter().map(payload_number).collect::<Option<Vec<f64>>>().ok_or_else(|| unwritable("PhysicalProperties"))?;
            if values.iter().all(|n| n.to_bits() == 0) {
                // The empty value (PhysicalProperties.new given no Material),
                // which goes out as a material's own, not as custom numbers.
                "PhysicalProperties.new(nil)".to_owned()
            } else {
                constructor("PhysicalProperties.new", &floats(&values))
            }
        }
        "$datetime" => match payload_number(inner) {
            Some(ms) if ms.fract() == 0.0 => format!("DateTime.fromUnixTimestampMillis({})", lua_number(ms)),
            _ => return Err(unwritable("DateTime")),
        },
        other => return Err(not_written(other)),
    };
    out.push_str(&text);
    Ok(())
}

fn color_keypoint(value: &Value) -> Option<String> {
    let pair = value.as_array().filter(|pair| pair.len() == 2)?;
    let time = payload_number(&pair[0])?;
    let color = payload_vector(&pair[1], "$color3", 3)?;
    Some(constructor("ColorSequenceKeypoint.new", &[lua_float(time), constructor("Color3.new", &floats(&color))]))
}

/// The Luau that sends an outgoing call again: finds the remote, then fires
/// (or invokes, printing what it returns) with the same arguments.
pub(crate) fn replay_source(tree: &dyn Tree, kind: &str, node: &str, arguments: &[Value]) -> Result<String, String> {
    let call = match kind {
        "FireServer" => "r:FireServer",
        "InvokeServer" => "print(r:InvokeServer",
        _ => return Err(NOT_REPLAYABLE_INCOMING.into()),
    };
    let remote = luau_of(tree, node, false).map_err(|error| match error {
        PathError::Gone => "The remote is no longer in the game".to_owned(),
        PathError::Nil => "The remote isn't in the game (its parent is nil)".to_owned(),
        PathError::Deep => "The remote can't be found from the game".to_owned(),
    })?;
    let mut source = format!("local r = {remote}\n{call}(");
    for (i, argument) in arguments.iter().enumerate() {
        if i > 0 {
            source.push_str(", ");
        }
        write_exact(&mut source, argument, tree, 0)?;
    }
    source.push_str(if kind == "InvokeServer" { "))\n" } else { ")\n" });
    if source.len() > MAX_REPLAY {
        return Err(NOT_REPLAYABLE_SIZE.into());
    }
    Ok(source)
}

/// The spy's typed arguments: the decoded values when they fit.
fn typed_args(arguments: &[Value]) -> Option<Vec<Value>> {
    // `[` + items + commas + `]`, counted without writing anything out.
    let mut total = 2usize;
    for argument in arguments {
        if !crate::json_bounds::encoded_within(argument, MAX_ARGS_JSON.saturating_sub(total)) {
            return None;
        }
        total += crate::json_bounds::encoded_len(argument) + 1;
        if total > MAX_ARGS_JSON + 1 {
            return None;
        }
    }
    Some(arguments.to_vec())
}

/// The received world as the Luau writers see it. Same-named siblings are
/// told apart by their place among the parent's children; the places of all
/// of a parent's children are worked out in one listing and kept a few
/// seconds, so a remote fired every frame, or a call naming many twins in a
/// folder of 100 000, costs one child listing of that folder.
struct ViewTree<'a>(&'a rove_client_core::world::WorldView);

/// Per parent: when its children were listed, and each child's place among
/// its same-named siblings (1 for the first, which `.Name` finds).
static RANKS: LazyLock<Mutex<std::collections::HashMap<String, (Instant, std::sync::Arc<std::collections::HashMap<String, usize>>)>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));
const RANK_TTL: Duration = Duration::from_secs(3);
/// Children whose places are kept at once (over all parents).
const RANK_ENTRIES: usize = 200_000;

/// The name `ViewTree::header` gives a received instance, and so the name its
/// path says: its name, else its Name property (most replicated instances
/// hold their name only there), else its class (Roblox names an instance
/// after its class until it is renamed). Twins are counted by this name, as
/// the replay's `c.Name == n` counts them in the client.
fn received_name(node: &rove_client_core::world::ReadOnlyNode) -> String {
    match node.name() {
        rove_client_core::world::ReadOnlyField::Value(name) => name.to_owned(),
        _ => node
            .property_str("Name")
            .map(str::to_owned)
            .or_else(|| node.property("Name").and_then(|v| v.as_str().map(str::to_owned)))
            .unwrap_or_else(|| node.class_name().to_owned()),
    }
}

/// Tests build several worlds with the same ids.
#[cfg(test)]
pub(crate) fn forget_ranks() {
    RANKS.lock().unwrap_or_else(|p| p.into_inner()).clear();
}

impl Tree for ViewTree<'_> {
    fn header(&self, id: &str) -> Option<(String, String, Option<String>)> {
        let node = self.0.read_only_node(id)?;
        let parent = match node.parent() {
            rove_client_core::world::ReadOnlyField::Value(parent) => Some(parent.to_owned()),
            _ => None,
        };
        Some((node.class_name().to_owned(), received_name(&node), parent))
    }
    fn parent_missing_is_game(&self) -> bool {
        true
    }
    fn rank(&self, parent: &str, name: &str, id: &str) -> usize {
        let now = Instant::now();
        let table = {
            let ranks = RANKS.lock().unwrap_or_else(|p| p.into_inner());
            ranks.get(parent).filter(|(at, _)| now.duration_since(*at) < RANK_TTL).map(|(_, table)| table.clone())
        };
        let table = match table {
            Some(table) if table.contains_key(id) => table,
            // Not listed yet, too old, or the child arrived since: list the parent once.
            _ => {
                let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
                let mut table: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
                for child in self.0.child_nodes(parent) {
                    let child_name = received_name(&child);
                    let n = counts.entry(child_name).or_insert(0);
                    *n += 1;
                    table.insert(child.id().to_owned(), *n);
                }
                let table = std::sync::Arc::new(table);
                let mut ranks = RANKS.lock().unwrap_or_else(|p| p.into_inner());
                let held: usize = ranks.values().map(|(_, t)| t.len()).sum();
                if held + table.len() > RANK_ENTRIES {
                    ranks.clear();
                }
                ranks.insert(parent.to_owned(), (now, table.clone()));
                table
            }
        };
        // A child not under this parent any more: as FindFirstChild would see it, the first.
        let _ = name;
        table.get(id).copied().unwrap_or(1).max(1)
    }
    fn service(&self, _id: &str, _class: &str) -> bool {
        // Only services hang under the DataModel the server replicates.
        true
    }
    fn shadows(&self, class: &str, name: &str) -> bool {
        member_shadows(class, name)
    }
}

/// Whether `instance.<name>` on an instance of `class` gives a member rather
/// than a child of that name (Roblox looks members up first).
pub(crate) fn member_shadows(class: &str, name: &str) -> bool {
    // Instance's own members and events, on every class.
    const INSTANCE: &[&str] = &[
        "Archivable", "ClassName", "Name", "Parent", "AncestryChanged", "AttributeChanged", "Changed",
        "ChildAdded", "ChildRemoved", "DescendantAdded", "DescendantRemoving", "Destroying",
        "ClearAllChildren", "Clone", "Destroy", "FindFirstAncestor", "FindFirstAncestorOfClass",
        "FindFirstAncestorWhichIsA", "FindFirstChild", "FindFirstChildOfClass", "FindFirstChildWhichIsA",
        "FindFirstDescendant", "GetActor", "GetAttribute", "GetAttributeChangedSignal", "GetAttributes",
        "GetChildren", "GetDebugId", "GetDescendants", "GetFullName", "GetPropertyChangedSignal", "GetTags",
        "HasTag", "IsA", "IsAncestorOf", "IsDescendantOf", "AddTag", "RemoveTag", "SetAttribute",
        "WaitForChild", "Remove", "remove", "clone", "destroy", "children", "getChildren", "isA",
        "findFirstChild", "FindService", "GetService", "IsPropertyModified", "ResetPropertyToDefault",
        "Capabilities", "Sandboxed", "UniqueId", "HistoryId",
        // Events Roblox's API table here doesn't list, on the classes remotes and
        // their arguments usually hang under.
        "Touched", "TouchEnded", "OnClientEvent", "OnServerEvent", "OnClientInvoke", "OnServerInvoke",
        "Event", "Died", "Running", "Jumping", "StateChanged", "HealthChanged", "MoveToFinished",
        "Chatted", "CharacterAdded", "CharacterRemoving", "CharacterAppearanceLoaded", "Idled",
        "PlayerAdded", "PlayerRemoving", "Activated", "Deactivated", "Equipped", "Unequipped",
        "MouseButton1Click", "MouseButton1Down", "MouseButton1Up", "MouseEnter", "MouseLeave",
        "Triggered", "TriggerEnded", "PromptShown", "PromptHidden", "Ended", "Played", "Loaded",
        "Stopped", "Completed", "DidLoop", "KeyframeReached",
    ];
    if INSTANCE.contains(&name) {
        return true;
    }
    #[cfg(feature = "rust-host")]
    {
        crate::rust_host::live_explore::class_member(class, name)
    }
    #[cfg(not(feature = "rust-host"))]
    {
        let _ = class;
        false
    }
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
    SPY_IGNORES.store(false, Ordering::Relaxed);
    SPY_IGNORED.store(0, Ordering::Relaxed);
    forget_ranks();
    let mut s = state();
    s.log.clear();
    s.spy.clear();
    s.spy_ignore.clear();
    s.hold = Hold::default();
}

#[cfg(test)]
#[path = "net_inspector_tests.rs"]
mod tests;
