//! Runs Luau tasks in small slices so one busy script doesn't hog the VM.

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    rc::Rc,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use mlua::{thread::ThreadStatus, Function, Lua, MultiValue, Result, Table, Thread, Value};

#[path = "deadline_interrupt.rs"]
mod deadline_interrupt;

pub type SchedulerRef = Rc<RefCell<Scheduler>>;

/// How many finished tasks' diagnostics and results are kept, and how many
/// tasks one scheduler step may resume. There is no limit on queued tasks:
/// Roblox (checked: 200,000 task.defer calls and 300,000 deferred event
/// handlers all run at the next resumption point) has none, and ending the
/// session over a burst of deferred callbacks stopped every game script.
/// Memory stays bounded by the VM's heap limit and by `BACKLOG_HIGH`.
const MAX_PENDING: usize = 16_384;
const MIN_RETAINED_CAPACITY: usize = 32;
const MAX_WAIT_SECONDS: f64 = 86_400.0;
// Roblox lets a script run about 10 s without yielding before "Script
// timeout: exhausted allowed execution time". Long work is still split into
// 5 ms slices across frames, so the client stays responsive meanwhile.
const NONYIELDING_LIMIT: Duration = Duration::from_secs(10);
/// Roblox's message for a script stopped at that limit.
pub(crate) const SCRIPT_TIMEOUT: &str = "Script timeout: exhausted allowed execution time";
/// CPU a task may use between yields (game scripts, callbacks, spawns).
pub(super) const DEFAULT_TASK_TOTAL: Duration = Duration::from_secs(10);

#[inline]
fn empty_owner() -> Arc<str> {
    static EMPTY: OnceLock<Arc<str>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::from("")))
}

#[inline]
fn arc_owner_from_str(owner: &str) -> Arc<str> {
    if owner.is_empty() {
        empty_owner()
    } else {
        Arc::from(owner)
    }
}

#[inline]
fn arc_owner_from_string(owner: String) -> Arc<str> {
    if owner.is_empty() {
        empty_owner()
    } else {
        Arc::from(owner)
    }
}

#[inline]
fn shrink_vec<T>(items: &mut Vec<T>) {
    if items.capacity() > MIN_RETAINED_CAPACITY
        && items.len().saturating_mul(4) < items.capacity()
    {
        items.shrink_to(items.len().saturating_mul(2).max(MIN_RETAINED_CAPACITY));
    }
}

#[inline]
fn shrink_vec_deque<T>(items: &mut VecDeque<T>) {
    if items.capacity() > MIN_RETAINED_CAPACITY
        && items.len().saturating_mul(4) < items.capacity()
    {
        items.shrink_to(items.len().saturating_mul(2).max(MIN_RETAINED_CAPACITY));
    }
}

#[inline]
fn shrink_hash_map<K: Eq + std::hash::Hash, V>(items: &mut HashMap<K, V>) {
    if items.capacity() > MIN_RETAINED_CAPACITY
        && items.len().saturating_mul(4) < items.capacity()
    {
        items.shrink_to(items.len().saturating_mul(2).max(MIN_RETAINED_CAPACITY));
    }
}

#[inline]
fn shrink_hash_set<T: Eq + std::hash::Hash>(items: &mut HashSet<T>) {
    if items.capacity() > MIN_RETAINED_CAPACITY
        && items.len().saturating_mul(4) < items.capacity()
    {
        items.shrink_to(items.len().saturating_mul(2).max(MIN_RETAINED_CAPACITY));
    }
}

/// Per-coroutine CPU budget. `total` accumulates active VM time across frames;
/// waits do not consume CPU budget. `slice` bounds each scheduler resumption.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskPolicy {
    pub slice: Duration,
    pub total: Duration,
    pub resume_across_frames: bool,
    pub non_yielding_limit: Duration,
}

impl TaskPolicy {
    pub fn new(slice: Duration, total: Duration, resume_across_frames: bool) -> Result<Self> {
        if slice.is_zero() || total.is_zero() {
            return Err(mlua::Error::RuntimeError(
                "task budgets must be positive".into(),
            ));
        }
        Ok(Self {
            slice: slice.min(total),
            total,
            resume_across_frames,
            non_yielding_limit: NONYIELDING_LIMIT,
        })
    }
}

impl Default for TaskPolicy {
    fn default() -> Self {
        Self {
            slice: Duration::from_millis(5),
            total: DEFAULT_TASK_TOTAL,
            resume_across_frames: true,
            non_yielding_limit: NONYIELDING_LIMIT,
        }
    }
}

/// Per-thread result envelope; tuples remain MLua values and keep trailing
/// nils, tables, functions, and userdata intact until the host consumes them.
#[derive(Debug, Clone)]
pub enum TaskOutcome {
    Completed(MultiValue),
    Yielded(MultiValue),
    Error(String),
    TimedOut(String),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStateKind {
    Ready,
    Running,
    Sleeping,
    Waiting,
    Completed,
    Error,
    Cancelled,
}

impl TaskStateKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Running => "running",
            Self::Sleeping => "sleeping",
            Self::Waiting => "waiting",
            Self::Completed => "completed",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TaskDiagnostics {
    pub state: Option<TaskStateKind>,
    pub resumes: u64,
    pub yields: u64,
    pub slice_interruptions: u64,
    pub execution_ms: f64,
    /// When the task finished (`Scheduler::finished_stamp`); 0 while it runs.
    finished: u64,
}

/// Point-in-time queue census. This scheduler does not assign work to script
/// owners, so owner attribution is reported as unavailable rather than guessed.
#[derive(Debug, Clone, Default)]
pub struct SchedulerSnapshot {
    pub active_tasks: usize,
    pub pending_tasks: usize,
    pub ready: usize,
    pub sleeping: usize,
    pub waiting: usize,
    pub running: usize,
    pub cancelled: usize,
    pub done: usize,
    pub done_completed: usize,
    pub done_errors: usize,
    pub done_cancelled: usize,
    pub ready_queue_entries: usize,
    pub sleeping_queue_entries: usize,
    pub queue_limit: usize,
    pub active_task_limit: usize,
    pub outcome_records: usize,
    pub outcome_limit: usize,
    pub diagnostic_records: usize,
    pub diagnostic_history_limit: usize,
    pub ready_owner_attribution_available: bool,
}

#[derive(Default)]
pub struct Scheduler {
    /// Milliseconds of resumes per owning script ("script:<id>" or another
    /// owner), for the session's diagnostics: which game scripts use the
    /// client's time. At most 8192 owners are counted.
    owner_cpu: HashMap<Arc<str>, f64>,
    ready: VecDeque<Pending>,
    /// Threads that resume only once `ready` has run dry, after every
    /// deferred thread queued in the same cycle (Roblox's WaitForChild).
    late: VecDeque<Pending>,
    sleeping: Vec<Pending>,
    next_wake_at: Option<Instant>,
    tasks: HashMap<usize, TaskState>,
    outcomes: HashMap<usize, TaskOutcome>,
    outcome_order: VecDeque<usize>,
    diagnostics: HashMap<usize, TaskDiagnostics>,
    /// Finished tasks whose diagnostics are kept, oldest first, with their
    /// finish stamp; an entry whose task has since been replaced is skipped.
    diagnostic_order: VecDeque<(usize, u64)>,
    finished_stamp: u64,
    running: std::collections::HashSet<usize>,
    waiting_count: usize,
    done_completed: usize,
    done_errors: usize,
    done_cancelled: usize,
    next_sequence: u64,
    last_interactive_sequence: Option<u64>,
    marker: Option<Table>,
    preempt_marker: Option<Table>,
    errors: VecDeque<String>,
    /// Uncaught errors from this step, reported once the step is over.
    error_reports: Vec<(Thread, ScriptError)>,
    total_resumes: u64,
    total_preemptions: u64,
    active_policy: Option<TaskPolicy>,
    /// Re-entrancy depth of the resumption running now (0 outside one).
    current_depth: u8,
    contexts: Option<Table>,
    #[cfg(test)]
    wake_scans: u64,
}

struct Pending {
    thread: Thread,
    args: MultiValue,
    due: Option<Instant>,
    wake: Option<Wake>,
    sequence: u64,
    /// An event handler's delivery: it is dropped unstarted once its
    /// connection is disconnected (Roblox checks the connection when the
    /// deferred handler is about to run, not when the event fires).
    gate: Option<Rc<Cell<bool>>>,
    /// Re-entrancy depth this resumption runs at (see `MAX_REENTRY_DEPTH`).
    depth: u8,
}

enum Wake {
    Wait { started: Instant },
    Delay,
}

struct TaskState {
    uninterrupted: Duration,
    cpu_elapsed: Duration,
    policy: TaskPolicy,
    identity: i64,
    owner: Arc<str>,
    cancelled: bool,
    parked: bool,
    retain_outcome: bool,
    interactive_eligible: bool,
    context_cached: bool,
    parallel: bool,
    /// Queue entries (ready, late or sleeping) this task has. Removing a task
    /// from the queues only scans them when it has one: resuming a parked
    /// thread used to scan the whole ready queue, which made a backlog of
    /// deferred callbacks quadratic.
    queued: u16,
}

impl Default for TaskState {
    fn default() -> Self {
        Self {
            uninterrupted: Duration::ZERO,
            cpu_elapsed: Duration::ZERO,
            policy: TaskPolicy::default(),
            identity: 8,
            owner: empty_owner(),
            cancelled: false,
            parked: false,
            retain_outcome: false,
            interactive_eligible: false,
            context_cached: false,
            parallel: false,
            queued: 0,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct StepReport {
    pub execution_time: Duration,
    pub resumed: usize,
    pub completed: usize,
    pub preempted: usize,
    pub sleeping: usize,
    pub waiting: usize,
    pub ready: usize,
    pub errors: Vec<String>,
}

impl Scheduler {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    fn note_queued(&mut self, key: usize) {
        if let Some(task) = self.tasks.get_mut(&key) {
            task.queued = task.queued.saturating_add(1);
        }
    }

    #[inline]
    fn note_dequeued(&mut self, key: usize) {
        if let Some(task) = self.tasks.get_mut(&key) {
            task.queued = task.queued.saturating_sub(1);
        }
    }

    #[inline]
    fn push_sleeper(&mut self, item: Pending) {
        self.note_queued(thread_key(&item.thread));
        if let Some(due) = item.due {
            self.next_wake_at = Some(self.next_wake_at.map_or(due, |earliest| earliest.min(due)));
        }
        self.sleeping.push(item);
    }

    fn recompute_next_wake_at(&mut self) {
        self.next_wake_at = self.sleeping.iter().filter_map(|item| item.due).min();
    }

    fn remove_queued_thread(&mut self, key: usize) {
        // Every queue entry belongs to a registered task (see `enqueue`).
        match self.tasks.get_mut(&key) {
            Some(task) if task.queued > 0 => task.queued = 0,
            _ => return,
        }
        if !self.ready.is_empty() {
            self.ready.retain(|item| thread_key(&item.thread) != key);
        }
        if !self.late.is_empty() {
            self.late.retain(|item| thread_key(&item.thread) != key);
        }
        if !self.sleeping.is_empty() {
            let earliest = self.next_wake_at;
            let mut removed_earliest = false;
            self.sleeping.retain(|item| {
                if thread_key(&item.thread) == key {
                    if item.due == earliest {
                        removed_earliest = true;
                    }
                    false
                } else {
                    true
                }
            });
            if self.sleeping.is_empty() {
                self.next_wake_at = None;
            } else if removed_earliest {
                self.recompute_next_wake_at();
            }
        }
    }

    #[inline]
    fn set_task_parked(&mut self, key: usize, parked: bool) -> &mut TaskState {
        let task = self.tasks.entry(key).or_default();
        let was_waiting = task.parked && !task.cancelled;
        task.parked = parked;
        let now_waiting = task.parked && !task.cancelled;
        if !was_waiting && now_waiting {
            self.waiting_count += 1;
        } else if was_waiting && !now_waiting {
            self.waiting_count = self.waiting_count.saturating_sub(1);
        }
        task
    }

    #[inline]
    fn remove_task(&mut self, key: usize) -> Option<TaskState> {
        let removed = self.tasks.remove(&key);
        if let Some(ref task) = removed {
            if task.parked && !task.cancelled {
                self.waiting_count = self.waiting_count.saturating_sub(1);
            }
            self.keep_finished_diagnostic(key);
        }
        removed
    }

    /// Keep the diagnostics of the last `MAX_PENDING` finished tasks.
    fn keep_finished_diagnostic(&mut self, key: usize) {
        let Some(row) = self.diagnostics.get_mut(&key) else {
            return;
        };
        self.finished_stamp = self.finished_stamp.wrapping_add(1).max(1);
        row.finished = self.finished_stamp;
        self.diagnostic_order.push_back((key, self.finished_stamp));
        while self.diagnostic_order.len() > MAX_PENDING {
            let Some((oldest, stamp)) = self.diagnostic_order.pop_front() else {
                break;
            };
            if !self.tasks.contains_key(&oldest)
                && self.diagnostics.get(&oldest).is_some_and(|row| row.finished == stamp)
            {
                self.remove_diagnostic(&oldest);
            }
        }
    }

    #[inline]
    fn waiting_count(&self) -> usize {
        self.waiting_count
    }

    #[inline]
    fn inc_done(&mut self, state: Option<TaskStateKind>) {
        match state {
            Some(TaskStateKind::Completed) => self.done_completed += 1,
            Some(TaskStateKind::Error) => self.done_errors += 1,
            Some(TaskStateKind::Cancelled) => self.done_cancelled += 1,
            _ => {}
        }
    }

    #[inline]
    fn dec_done(&mut self, state: Option<TaskStateKind>) {
        match state {
            Some(TaskStateKind::Completed) => {
                self.done_completed = self.done_completed.saturating_sub(1);
            }
            Some(TaskStateKind::Error) => {
                self.done_errors = self.done_errors.saturating_sub(1);
            }
            Some(TaskStateKind::Cancelled) => {
                self.done_cancelled = self.done_cancelled.saturating_sub(1);
            }
            _ => {}
        }
    }

    #[inline]
    fn remove_diagnostic(&mut self, key: &usize) -> Option<TaskDiagnostics> {
        let removed = self.diagnostics.remove(key);
        if let Some(ref row) = removed {
            self.dec_done(row.state);
        }
        removed
    }

    #[inline]
    fn maybe_shrink_outcomes(&mut self) {
        shrink_hash_map(&mut self.outcomes);
        shrink_vec_deque(&mut self.outcome_order);
    }

    #[inline]
    fn maybe_shrink_diagnostics(&mut self) {
        // Drop order entries whose row is gone (a reused thread key) once they
        // outnumber the rows, so the order stays proportional to what it tracks.
        if self.diagnostic_order.len() > self.diagnostics.len().saturating_mul(2) + MIN_RETAINED_CAPACITY {
            let diagnostics = &self.diagnostics;
            self.diagnostic_order
                .retain(|(key, stamp)| diagnostics.get(key).is_some_and(|row| row.finished == *stamp));
        }
        shrink_hash_map(&mut self.diagnostics);
        shrink_vec_deque(&mut self.diagnostic_order);
    }

    #[inline]
    fn maybe_shrink_buffers(&mut self) {
        shrink_vec_deque(&mut self.ready);
        shrink_vec(&mut self.sleeping);
        shrink_hash_map(&mut self.tasks);
        self.maybe_shrink_outcomes();
        self.maybe_shrink_diagnostics();
        shrink_hash_set(&mut self.running);
    }

    fn ensure_marker(&mut self, lua: &Lua) -> Result<Table> {
        if let Some(marker) = &self.marker {
            return Ok(marker.clone());
        }
        let marker = lua.create_table()?;
        self.marker = Some(marker.clone());
        Ok(marker)
    }

    fn ensure_contexts(&mut self, lua: &Lua) -> Result<Table> {
        if let Some(contexts) = &self.contexts {
            return Ok(contexts.clone());
        }
        let metatable = lua.create_table_with_capacity(0, 1)?;
        metatable.set("__mode", "k")?;
        let contexts = lua.create_table()?;
        contexts.set_metatable(Some(metatable))?;
        self.contexts = Some(contexts.clone());
        Ok(contexts)
    }

    fn enqueue(
        &mut self,
        thread: Thread,
        args: MultiValue,
        due: Option<Instant>,
        policy: TaskPolicy,
        depth: u8,
    ) -> Result<()> {
        let key = thread_key(&thread);
        let is_active = self.tasks.contains_key(&key);
        if !is_active {
            // Thread pointers are reused after a coroutine is collected. A new
            // task with that pointer must not inherit the old task's counters
            // or retained result.
            self.clear_stale_task_records(key);
        }
        let task = self.tasks.entry(key).or_insert_with(|| TaskState {
            policy,
            ..TaskState::default()
        });
        task.queued = task.queued.saturating_add(1);
        if let Some(row) = self.diagnostics.get_mut(&key) {
            // Running again: no longer a finished task's record.
            row.finished = 0;
        }
        self.set_diagnostic_state(
            key,
            if due.is_some() {
                TaskStateKind::Sleeping
            } else {
                TaskStateKind::Ready
            },
        );
        let item = Pending {
            thread,
            args,
            due,
            wake: None,
            sequence: self.next_sequence,
            gate: None,
            depth,
        };
        self.next_sequence = self.next_sequence.wrapping_add(1);
        if let Some(due) = item.due {
            self.next_wake_at = Some(self.next_wake_at.map_or(due, |earliest| earliest.min(due)));
            self.sleeping.push(item);
        } else {
            self.ready.push_back(item);
        }
        Ok(())
    }

    fn clear_stale_task_records(&mut self, key: usize) {
        if self.tasks.contains_key(&key) {
            return;
        }
        // Its `diagnostic_order` entry, if any, is skipped once it comes up.
        if self.remove_diagnostic(&key).is_some() {
            self.maybe_shrink_diagnostics();
        }
        if self.outcomes.remove(&key).is_some() {
            remove_queued(&mut self.outcome_order, key);
            self.maybe_shrink_outcomes();
        }
    }

    fn record_error(&mut self, error: String) {
        if self.errors.len() == 64 {
            self.errors.pop_front();
        }
        self.errors.push_back(error);
    }

    fn record_outcome(&mut self, key: usize, outcome: TaskOutcome) {
        if !self.tasks.get(&key).is_some_and(|task| task.retain_outcome) {
            return;
        }
        if !self.outcomes.contains_key(&key) {
            while self.outcome_order.len() >= MAX_PENDING {
                if let Some(oldest) = self.outcome_order.pop_front() {
                    self.outcomes.remove(&oldest);
                }
            }
            self.outcome_order.push_back(key);
        }
        self.outcomes.insert(key, outcome);
    }

    fn publish_outcome(&mut self, key: usize, outcome: TaskOutcome) {
        if self.tasks.get(&key).is_some_and(|task| task.retain_outcome) {
            self.record_outcome(key, outcome);
        }
    }

    fn set_diagnostic_state(&mut self, key: usize, state: TaskStateKind) {
        let previous = {
            let entry = self.diagnostics.entry(key).or_default();
            entry.state.replace(state)
        };
        self.dec_done(previous);
        self.inc_done(Some(state));
    }

    fn snapshot(&self) -> SchedulerSnapshot {
        let ready = self.ready.len() + self.late.len();
        let sleeping = self.sleeping.len();
        let running = self.running.len();
        let waiting = self.waiting_count;
        let done_completed = self.done_completed;
        let done_errors = self.done_errors;
        let done_cancelled = self.done_cancelled;
        SchedulerSnapshot {
            active_tasks: self.tasks.len(),
            pending_tasks: ready + sleeping + waiting + running,
            ready,
            sleeping,
            waiting,
            running,
            cancelled: 0,
            done: done_completed + done_errors + done_cancelled,
            done_completed,
            done_errors,
            done_cancelled,
            ready_queue_entries: ready,
            sleeping_queue_entries: sleeping,
            queue_limit: MAX_PENDING,
            active_task_limit: MAX_PENDING,
            outcome_records: self.outcomes.len(),
            outcome_limit: MAX_PENDING,
            diagnostic_records: self.diagnostics.len(),
            diagnostic_history_limit: MAX_PENDING,
            ready_owner_attribution_available: false,
        }
    }
}

/// Roblox's re-entrancy limit (checked on a server): a deferred resumption
/// runs one level deeper than the resumption that queued it, whether it was
/// queued by task.defer or by firing an event; task.spawn and coroutines run
/// at their caller's depth, and a thread woken by task.wait/task.delay (or
/// any other wait) starts again at 0. Past 80, a deferred event handler is
/// dropped and task.defer logs an error and leaves its thread unscheduled.
pub(crate) const MAX_REENTRY_DEPTH: u32 = 80;

/// Re-entrancy depth of the resumption running now (0 outside the scheduler).
pub(crate) fn current_depth(lua: &Lua) -> u32 {
    lua.app_data_ref::<SchedulerRef>()
        .and_then(|s| s.try_borrow().ok().map(|s| s.current_depth as u32))
        .unwrap_or(0)
}

#[inline]
fn depth_u8(depth: u32) -> u8 {
    depth.min(u8::MAX as u32) as u8
}

/// Set the depth of `thread`'s ready entry, just queued by `resume`.
fn set_queued_depth(lua: &Lua, thread: &Thread, depth: u32) {
    if let Some(scheduler) = lua.app_data_ref::<SchedulerRef>() {
        if let Ok(mut state) = scheduler.try_borrow_mut() {
            if let Some(item) = state.ready.back_mut().filter(|item| item.thread == *thread) {
                item.depth = depth_u8(depth);
            }
        }
    }
}

fn thread_key(thread: &Thread) -> usize {
    thread.to_pointer() as usize
}

fn lua_number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_integer().map(|number| number as f64))
}

pub(super) fn current_policy(lua: &Lua) -> TaskPolicy {
    lua.app_data_ref::<SchedulerRef>()
        .map(|scheduler| scheduler.borrow().active_policy.unwrap_or_default())
        .unwrap_or_default()
}

/// Schedule a local function using the active parent policy or the default.
pub fn enqueue(lua: &Lua, function: Function, args: MultiValue) -> Result<Thread> {
    enqueue_inner(lua, function, args, current_policy(lua), false, None, None, None)
}

/// Schedule a local function with a per-thread execution budget.
pub fn enqueue_with_policy(
    lua: &Lua,
    function: Function,
    args: MultiValue,
    policy: TaskPolicy,
) -> Result<Thread> {
    enqueue_inner(lua, function, args, policy, true, None, None, None)
}

/// Enqueue a source-owned script. Native host semantics assign identity 2 when
/// a thread first receives a `script:` owner; this is metadata only and grants
/// no engine or server permission.
pub fn enqueue_owned(
    lua: &Lua,
    function: Function,
    args: MultiValue,
    owner: String,
) -> Result<Thread> {
    enqueue_owned_shared(lua, function, args, arc_owner_from_string(owner))
}

pub(super) fn enqueue_owned_shared(
    lua: &Lua,
    function: Function,
    args: MultiValue,
    owner: Arc<str>,
) -> Result<Thread> {
    enqueue_inner(
        lua,
        function,
        args,
        current_policy(lua),
        false,
        Some(owner),
        None,
        None,
    )
}

/// Enqueue a callback while inheriting its creator coroutine's local metadata.
pub fn enqueue_from(
    lua: &Lua,
    function: Function,
    args: MultiValue,
    creator: Option<&Thread>,
) -> Result<Thread> {
    enqueue_inner(
        lua,
        function,
        args,
        current_policy(lua),
        false,
        None,
        creator,
        None,
    )
}

/// Queue an event handler like `enqueue_from`, at re-entrancy `depth`; it
/// only starts if `gate` is still set when its turn comes (a disconnected
/// connection's queued deliveries are dropped, checked on Roblox).
pub(crate) fn enqueue_gated(
    lua: &Lua,
    function: Function,
    args: MultiValue,
    creator: Option<&Thread>,
    gate: Rc<Cell<bool>>,
    depth: u32,
) -> Result<Thread> {
    let thread = enqueue_inner(
        lua,
        function,
        args,
        current_policy(lua),
        false,
        None,
        creator,
        Some(depth),
    )?;
    if let Some(scheduler) = lua.app_data_ref::<SchedulerRef>() {
        let mut state = scheduler.borrow_mut();
        if let Some(item) = state.ready.back_mut().filter(|item| item.thread == thread) {
            item.gate = Some(gate);
        }
    }
    Ok(thread)
}

/// Invoke a connection callback immediately, like RBXScriptConnection:Fire.
/// It still runs in its own tracked child coroutine so callback identity,
/// ownership, budgets, and yield handling match ordinary scheduled work.
/// Other ready callbacks remain queued while this one gets its first resume.
pub(crate) fn callback_now_from(
    lua: &Lua,
    function: Function,
    args: MultiValue,
    creator: Option<&Thread>,
) -> Result<()> {
    let thread = enqueue_from(lua, function, args, creator)?;
    let scheduler = lua
        .app_data_ref::<SchedulerRef>()
        .ok_or_else(|| mlua::Error::RuntimeError("scheduler is not installed".into()))?
        .clone();
    let _ = step_specific_thread(lua, &scheduler, Instant::now(), Duration::from_millis(100), &thread);
    Ok(())
}

/// Run a just-enqueued thread now, up to its first yield, as `task.spawn`
/// does. Other ready work stays queued behind it.
pub(super) fn run_now(lua: &Lua, thread: &Thread) {
    let Some(scheduler) = lua.app_data_ref::<SchedulerRef>().map(|value| value.clone()) else {
        return;
    };
    let _ = step_specific_thread(lua, &scheduler, Instant::now(), Duration::from_millis(100), thread);
}

/// Start a required ModuleScript in its own source context while preserving
/// the caller's scheduler identity. Module code has a real `script` Instance,
/// but requiring it does not grant or raise engine capabilities.
pub(super) fn enqueue_module(
    lua: &Lua,
    function: Function,
    args: MultiValue,
    module_id: &str,
    module_instance: Value,
) -> Result<Thread> {
    if module_id.is_empty() || module_instance.is_nil() {
        return Err(mlua::Error::RuntimeError(
            "ModuleScript owner metadata is unavailable".into(),
        ));
    }
    let thread = enqueue(lua, function, args)?;
    let owner: Arc<str> = Arc::from(format!("script:{module_id}"));
    let context = current_context(lua, &thread).ok_or_else(|| {
        mlua::Error::RuntimeError("scheduled ModuleScript context is unavailable".into())
    })?;
    let contexts = lua
        .app_data_ref::<SchedulerRef>()
        .and_then(|scheduler| scheduler.borrow().contexts.clone())
        .ok_or_else(|| mlua::Error::RuntimeError("scheduled ModuleScript context is unavailable".into()))?;
    let context = private_context(lua, &contexts, &thread, &context)?;
    // Keep the identity assigned by enqueue() from the requiring coroutine.
    // Only replace source ownership with the ModuleScript whose environment
    // the compiled function actually uses.
    context.set("owner", owner.as_ref())?;
    context.set("script", module_instance)?;
    if let Some(scheduler) = lua.app_data_ref::<SchedulerRef>().map(|value| value.clone()) {
        if let Some(task) = scheduler.borrow_mut().tasks.get_mut(&thread_key(&thread)) {
            task.owner = owner;
            task.context_cached = true;
        }
    }
    super::script_threads::retain(lua, &thread)?;
    Ok(thread)
}

fn context_owner_arc(context: &Table) -> Arc<str> {
    context
        .get::<Option<mlua::LuaString>>("owner")
        .ok()
        .flatten()
        .and_then(|value| value.to_str().ok().map(|text| arc_owner_from_str(&text)))
        .unwrap_or_else(empty_owner)
}

/// Whether a parent's context table holds exactly this identity, owner and
/// script and nothing else that a child must not inherit (`parallel`).
fn context_matches(context: &Table, identity: i64, owner: &str, script: Option<&Value>) -> Result<bool> {
    if context.raw_get::<Option<i64>>("identity")? != Some(identity) {
        return Ok(false);
    }
    if !context.raw_get::<Value>("parallel")?.is_nil() {
        return Ok(false);
    }
    let same_owner = match context.raw_get::<Option<mlua::LuaString>>("owner")? {
        Some(value) => value.as_bytes() == owner.as_bytes(),
        None => owner.is_empty(),
    };
    if !same_owner {
        return Ok(false);
    }
    let parent_script = context.raw_get::<Value>("script")?;
    Ok(match script {
        Some(script) => parent_script == *script,
        None => parent_script.is_nil(),
    })
}

/// The thread's own context table, ready to change: context tables can be
/// shared between a thread and the threads it started, so a change goes to a
/// fresh copy that only this thread uses.
fn private_context(lua: &Lua, contexts: &Table, thread: &Thread, context: &Table) -> Result<Table> {
    let copy = lua.create_table_with_capacity(0, 4)?;
    for key in ["identity", "owner", "script", "parallel"] {
        let value = context.raw_get::<Value>(key)?;
        if !value.is_nil() {
            copy.raw_set(key, value)?;
        }
    }
    contexts.raw_set(thread.clone(), copy.clone())?;
    Ok(copy)
}

fn inherit_parent_metadata(
    state: &Scheduler,
    parent: &Thread,
    need_script: bool,
) -> (i64, Arc<str>, Option<Value>) {
    if let Some((identity, owner)) = state
        .tasks
        .get(&thread_key(parent))
        .filter(|task| task.context_cached)
        .map(|task| (task.identity, Arc::clone(&task.owner)))
    {
        let script = if need_script && owner.starts_with("script:") {
            state
                .contexts
                .as_ref()
                .and_then(|contexts| contexts.get::<Option<Table>>(parent.clone()).ok().flatten())
                .and_then(|ctx| ctx.get::<Value>("script").ok())
                .filter(|value| !value.is_nil())
        } else {
            None
        };
        return (identity, owner, script);
    }
    let Some(parent_context) = state
        .contexts
        .as_ref()
        .and_then(|contexts| contexts.get::<Option<Table>>(parent.clone()).ok().flatten())
    else {
        return (8, empty_owner(), None);
    };
    let identity = parent_context.get::<i64>("identity").unwrap_or(8);
    let owner = context_owner_arc(&parent_context);
    let script = if need_script && owner.starts_with("script:") {
        parent_context
            .get::<Value>("script")
            .ok()
            .filter(|value| !value.is_nil())
    } else {
        None
    };
    (identity, owner, script)
}

fn enqueue_inner(
    lua: &Lua,
    function: Function,
    args: MultiValue,
    policy: TaskPolicy,
    retain_outcome: bool,
    owner: Option<Arc<str>>,
    creator: Option<&Thread>,
    depth: Option<u32>,
) -> Result<Thread> {
    if policy.slice.is_zero() || policy.total.is_zero() || policy.non_yielding_limit.is_zero() {
        return Err(mlua::Error::RuntimeError(
            "task budgets must be positive".into(),
        ));
    }
    let policy = TaskPolicy {
        slice: policy.slice.min(policy.total),
        ..policy
    };
    let thread = lua.create_thread(function.clone())?;
    if let Some(creator) = creator {
        // A new thread takes the running thread's globals; a callback thread
        // takes its creator's instead (on Roblox an event handler's
        // getfenv(0) is the connecting script's environment).
        inherit_thread_globals(lua, creator, &thread)?;
    }
    let scheduler = lua
        .app_data_ref::<SchedulerRef>()
        .ok_or_else(|| mlua::Error::RuntimeError("scheduler is not installed".into()))?
        .clone();
    {
        let mut state = scheduler.borrow_mut();
        let parent_thread = creator.cloned().unwrap_or_else(|| lua.current_thread());
        let source_owned = owner
            .as_deref()
            .is_some_and(|value| value.starts_with("script:"));
        let (inherited_identity, inherited_owner, inherited_script) =
            inherit_parent_metadata(&state, &parent_thread, !source_owned);
        let child_identity = match &owner {
            Some(explicit)
                if explicit.starts_with("script:")
                    && explicit.as_ref() != inherited_owner.as_ref() =>
            {
                2
            }
            _ => inherited_identity,
        };
        let child_owner = owner.unwrap_or(inherited_owner);
        let script = if source_owned {
            function
                .environment()
                .and_then(|environment| environment.get::<Value>("script").ok())
                .filter(|value| !value.is_nil())
        } else if child_owner.starts_with("script:") {
            inherited_script
        } else {
            None
        };
        // A new thread runs at its creator's depth unless told otherwise.
        let depth = depth_u8(depth.unwrap_or(state.current_depth as u32));
        state.enqueue(thread.clone(), args, None, policy, depth)?;
        let contexts = state.ensure_contexts(lua)?;
        // Most new threads (every event handler call, task.spawn, task.defer)
        // carry exactly their parent's context: share the parent's table
        // instead of making one per thread. Contexts are copied before any
        // change (`private_context`), so sharing is never visible.
        let context = match contexts.raw_get::<Option<Table>>(parent_thread.clone())? {
            Some(parent) if context_matches(&parent, child_identity, &child_owner, script.as_ref())? => parent,
            _ => {
                let hash_slots =
                    1 + usize::from(!child_owner.is_empty()) + usize::from(script.is_some());
                let context = lua.create_table_with_capacity(0, hash_slots)?;
                context.raw_set("identity", child_identity)?;
                if !child_owner.is_empty() {
                    context.raw_set("owner", child_owner.as_ref())?;
                }
                if let Some(script) = &script {
                    context.raw_set("script", script.clone())?;
                }
                context
            }
        };
        contexts.raw_set(thread.clone(), context)?;
        if let Some(task) = state.tasks.get_mut(&thread_key(&thread)) {
            task.retain_outcome = retain_outcome;
            task.interactive_eligible = retain_outcome;
            task.identity = child_identity;
            task.owner = child_owner;
            task.context_cached = true;
        }
        if script.is_some() {
            super::script_threads::retain(lua, &thread)?;
        }
    }
    Ok(thread)
}

/// Returns the current scheduler-tracked coroutine's identity. Untracked host
/// and direct `coroutine.create` threads use the native default identity 8.
/// See `deadline_interrupt::hot_lines`.
pub(crate) fn hot_lines(n: usize) -> Vec<(String, u32)> {
    deadline_interrupt::hot_lines(n)
}

/// The `n` owners whose tasks have run longest, with their milliseconds.
pub(crate) fn top_owner_cpu(scheduler: &SchedulerRef, n: usize) -> Vec<(Arc<str>, f64)> {
    let state = scheduler.borrow();
    let mut all: Vec<(Arc<str>, f64)> = state.owner_cpu.iter().map(|(o, ms)| (Arc::clone(o), *ms)).collect();
    all.sort_by(|a, b| b.1.total_cmp(&a.1));
    all.truncate(n);
    all
}

/// See `deadline_interrupt::request_preemption`.
pub(crate) fn request_preemption() {
    deadline_interrupt::request_preemption();
}

pub fn thread_identity(lua: &Lua) -> i64 {
    let current = lua.current_thread();
    if let Some(scheduler) = lua.app_data_ref::<SchedulerRef>() {
        let state = scheduler.borrow();
        if let Some(identity) = state
            .tasks
            .get(&thread_key(&current))
            .filter(|task| task.context_cached)
            .map(|task| task.identity)
        {
            return identity;
        }
        return state
            .contexts
            .as_ref()
            .and_then(|contexts| contexts.get::<Option<Table>>(current).ok().flatten())
            .and_then(|context| context.get::<i64>("identity").ok())
            .unwrap_or(8);
    }
    8
}

pub fn set_thread_identity(lua: &Lua, identity: i64) -> Result<()> {
    let current = lua.current_thread();
    let scheduler = lua
        .app_data_ref::<SchedulerRef>()
        .ok_or_else(|| mlua::Error::RuntimeError("thread security context unavailable".into()))?
        .clone();
    let mut state = scheduler.borrow_mut();
    let contexts = state
        .contexts
        .clone()
        .ok_or_else(|| mlua::Error::RuntimeError("thread security context unavailable".into()))?;
    let context: Option<Table> = contexts.get(current.clone())?;
    let context = context
        .ok_or_else(|| mlua::Error::RuntimeError("thread security context unavailable".into()))?;
    let context = private_context(lua, &contexts, &current, &context)?;
    context.set("identity", identity)?;
    if let Some(task) = state.tasks.get_mut(&thread_key(&current)) {
        task.identity = identity;
    }
    Ok(())
}

/// Whether the current coroutine is in the desynchronized (parallel) execution state.
pub fn is_parallel(lua: &Lua) -> bool {
    let current = lua.current_thread();
    let Some(scheduler) = lua.app_data_ref::<SchedulerRef>() else {
        return false;
    };
    let state = scheduler.borrow();
    if let Some(task) = state.tasks.get(&thread_key(&current)) {
        return task.parallel;
    }
    state
        .contexts
        .as_ref()
        .and_then(|contexts| contexts.get::<Option<Table>>(current).ok().flatten())
        .and_then(|ctx| ctx.get::<bool>("parallel").ok())
        .unwrap_or(false)
}

/// Switch the current coroutine between desynchronized (`true`) and synchronized (`false`) state.
/// Roblox runs `task.desynchronize` / `task.synchronize` only for scripts under an Actor;
/// elsewhere (scripts, coroutines, executor threads) both fail with
/// `task.desynchronize() may only be called from a script that is a descendant of an Actor`
/// (checked on a Roblox server). Rove runs Actor scripts only in Actor VMs, whose world
/// carries an Actor namespace.
fn require_actor_vm(lua: &Lua, name: &str) -> Result<()> {
    let Some(world) = lua
        .app_data_ref::<std::rc::Weak<RefCell<super::world::World>>>()
        .and_then(|weak| weak.upgrade())
    else {
        return Ok(());
    };
    if super::world::uses_actor_namespace(&world) {
        return Ok(());
    }
    Err(mlua::Error::RuntimeError(format!(
        "task.{name}() may only be called from a script that is a descendant of an Actor"
    )))
}

pub fn set_parallel(lua: &Lua, parallel: bool) -> Result<()> {
    let current = lua.current_thread();
    let scheduler = lua
        .app_data_ref::<SchedulerRef>()
        .ok_or_else(|| mlua::Error::RuntimeError("scheduler is not installed".into()))?
        .clone();
    let mut state = scheduler.borrow_mut();
    let key = thread_key(&current);
    let in_tasks = if let Some(task) = state.tasks.get_mut(&key) {
        task.parallel = parallel;
        true
    } else {
        false
    };
    if let Some(contexts) = state.contexts.clone() {
        if let Some(ctx) = contexts.get::<Option<Table>>(current.clone())? {
            let ctx = private_context(lua, &contexts, &current, &ctx)?;
            ctx.set("parallel", parallel)?;
            return Ok(());
        }
    }
    if parallel && !in_tasks {
        let contexts = state.ensure_contexts(lua)?;
        let ctx = lua.create_table_with_capacity(0, 2)?;
        ctx.set("identity", 8i64)?;
        ctx.set("parallel", true)?;
        contexts.set(current, ctx)?;
    }
    Ok(())
}

/// Capability membership follows the native scheduler's identity map. Unknown
/// identity numbers deliberately receive no engine capabilities.
pub fn has_capability(lua: &Lua, capability: &str) -> bool {
    let identity = thread_identity(lua);
    match capability {
        "None" => true,
        "Plugin" => matches!(identity, 1 | 3 | 4 | 5 | 6 | 7 | 8),
        "LocalUser" => matches!(identity, 1 | 3 | 4 | 6 | 7 | 8),
        "RobloxScript" => matches!(identity, 3 | 6 | 7 | 8),
        // InternalTest: Roblox's test-only members (RunService.FrameNumber, Stats
        // memory-category methods); game scripts lack it (checked on a server).
        "WritePlayer" | "RobloxEngine" | "NotAccessible" | "InternalTest" => matches!(identity, 7 | 8),
        _ => false,
    }
}

pub(super) fn current_context(lua: &Lua, thread: &Thread) -> Option<Table> {
    let scheduler = lua.app_data_ref::<SchedulerRef>()?.clone();
    let contexts = scheduler.borrow().contexts.clone()?;
    contexts.get(thread.clone()).ok().flatten()
}

pub(super) fn script_for_thread(lua: &Lua, thread: &Thread) -> Option<Value> {
    let scheduler = lua.app_data_ref::<SchedulerRef>()?;
    let contexts = {
        let state = scheduler.borrow();
        if state
            .tasks
            .get(&thread_key(thread))
            .is_some_and(|task| task.context_cached && !task.owner.starts_with("script:"))
        {
            return None;
        }
        state.contexts.clone()?
    };
    drop(scheduler);
    let context: Table = contexts.get(thread.clone()).ok().flatten()?;
    let owner = context.get::<Option<mlua::LuaString>>("owner").ok().flatten()?;
    if !owner.to_str().ok()?.starts_with("script:") {
        return None;
    }
    context
        .get::<Value>("script")
        .ok()
        .filter(|value| !value.is_nil())
}

/// The owner tag of a thread's scheduler context: `script:<id>` for a
/// script's threads and the event handlers they connected.
pub(super) fn thread_owner(lua: &Lua, thread: &Thread) -> Option<String> {
    let contexts = lua.app_data_ref::<SchedulerRef>()?.borrow().contexts.clone()?;
    let context: Table = contexts.get(thread.clone()).ok().flatten()?;
    let owner = context.get::<Option<mlua::LuaString>>("owner").ok().flatten()?;
    owner.to_str().ok().map(|owner| owner.to_owned())
}

/// Cancel outstanding scheduled work owned by scripts in a destroyed subtree.
/// The currently executing thread is retained only when it is itself running
/// under one of the destroyed script owners; callers use the returned ids to
/// keep that self-destroying script alive through its current coroutine.
pub(super) fn destroy_script_owners(lua: &Lua, ids: &[String]) -> Result<std::collections::HashSet<String>> {
    let owners = ids
        .iter()
        .map(|id| format!("script:{id}"))
        .collect::<std::collections::HashSet<_>>();
    if owners.is_empty() {
        return Ok(Default::default());
    }
    let current = lua.current_thread();
    let current_key = thread_key(&current);
    let scheduler = lua
        .app_data_ref::<SchedulerRef>()
        .map(|scheduler| scheduler.clone());
    let Some(scheduler) = scheduler else {
        return Ok(Default::default());
    };
    let contexts = scheduler.borrow().contexts.clone();
    let Some(contexts) = contexts else {
        return Ok(Default::default());
    };
    let mut cancel = Vec::new();
    let mut preserved = std::collections::HashSet::new();
    for row in contexts.pairs::<Thread, Table>() {
        let (thread, context) = row?;
        let Ok(Some(owner_str)) = context.get::<Option<mlua::LuaString>>("owner") else {
            continue;
        };
        let Ok(owner) = owner_str.to_str() else {
            continue;
        };
        if !owners.contains(owner.as_ref()) {
            continue;
        }
        if thread_key(&thread) == current_key {
            preserved.insert(owner.trim_start_matches("script:").to_owned());
        } else if thread.is_resumable() {
            cancel.push(thread);
        }
    }
    // Do not hold scheduler/context borrows while the official VM closes the
    // child coroutine and its to-be-closed values.
    let cancel_fn: Function = lua.globals().get::<Table>("task")?.get("cancel")?;
    for thread in cancel {
        cancel_fn.call::<()>(thread)?;
    }
    Ok(preserved)
}

fn install_thread_context(
    lua: &Lua,
    scheduler: &SchedulerRef,
    thread: &Thread,
    identity: i64,
    owner: &str,
    script: Option<Value>,
) -> Result<()> {
    let contexts = scheduler.borrow_mut().ensure_contexts(lua)?;
    let hash_slots = 1 + usize::from(!owner.is_empty()) + usize::from(script.is_some());
    let context = lua.create_table_with_capacity(0, hash_slots)?;
    context.set("identity", identity)?;
    if !owner.is_empty() {
        context.set("owner", owner)?;
    }
    if let Some(script) = script {
        context.set("script", script)?;
    }
    contexts.set(thread.clone(), context)?;
    Ok(())
}

/// Resume a suspended thread with the exact supplied tuple. No scheduler
/// borrow is held while Lua executes.
pub fn resume(lua: &Lua, thread: Thread, args: MultiValue) -> Result<()> {
    if !thread.is_resumable() {
        return Ok(());
    }
    let scheduler = lua
        .app_data_ref::<SchedulerRef>()
        .ok_or_else(|| mlua::Error::RuntimeError("scheduler is not installed".into()))?
        .clone();
    let key = thread_key(&thread);
    let policy = {
        let mut state = scheduler.borrow_mut();
        state.remove_queued_thread(key);
        if let Some(policy) = state.tasks.get(&key).map(|task| task.policy) {
            state.set_task_parked(key, false);
            policy
        } else {
            state.active_policy.unwrap_or_default()
        }
    };
    let result = scheduler.borrow_mut().enqueue(thread, args, None, policy, 0);
    result
}

/// Resume a parked thread once the ready queue has run dry, after every
/// deferred thread, including ones queued while the queue drains. Roblox
/// (checked) resumes a thread blocked in WaitForChild this way: a defer
/// queued after the child arrived still runs first.
pub fn resume_late(lua: &Lua, thread: Thread, args: MultiValue) -> Result<()> {
    if !thread.is_resumable() {
        return Ok(());
    }
    let scheduler = lua
        .app_data_ref::<SchedulerRef>()
        .ok_or_else(|| mlua::Error::RuntimeError("scheduler is not installed".into()))?
        .clone();
    let mut state = scheduler.borrow_mut();
    let key = thread_key(&thread);
    state.remove_queued_thread(key);
    let policy = if let Some(policy) = state.tasks.get(&key).map(|task| task.policy) {
        state.set_task_parked(key, false);
        policy
    } else {
        state.active_policy.unwrap_or_default()
    };
    state.enqueue(thread, args, None, policy, 0)?;
    if let Some(item) = state.ready.pop_back() {
        state.late.push_back(item);
    }
    Ok(())
}

/// Park a suspended coroutine until an external local event calls `resume`.
pub fn park(lua: &Lua, thread: &Thread) -> Result<()> {
    let scheduler = lua
        .app_data_ref::<SchedulerRef>()
        .ok_or_else(|| mlua::Error::RuntimeError("scheduler is not installed".into()))?
        .clone();
    let mut state = scheduler.borrow_mut();
    let key = thread_key(thread);
    state.remove_queued_thread(key);
    state.set_task_parked(key, true);
    state.set_diagnostic_state(key, TaskStateKind::Waiting);
    Ok(())
}

pub fn is_parked(scheduler: &SchedulerRef, thread: &Thread) -> bool {
    scheduler
        .borrow()
        .tasks
        .get(&thread_key(thread))
        .is_some_and(|task| task.parked)
}

/// External completions must not resurrect cancelled or manually resumed tasks.
pub fn is_waiting(lua: &Lua, thread: &Thread) -> bool {
    thread.is_resumable()
        && lua.app_data_ref::<SchedulerRef>().is_some_and(|scheduler| {
            scheduler
                .borrow()
                .tasks
                .get(&thread_key(thread))
                .is_some_and(|task| task.parked && !task.cancelled)
        })
}

pub fn take_yielded(scheduler: &SchedulerRef, thread: &Thread) -> Option<MultiValue> {
    match take_outcome(scheduler, thread)? {
        TaskOutcome::Yielded(values) => Some(values),
        other => {
            scheduler
                .borrow_mut()
                .record_outcome(thread_key(thread), other);
            None
        }
    }
}

/// Remove `key` from a diagnostics or outcome queue. Each key is queued at most once, and a
/// reused thread address is usually one that finished recently, so look from the back.
fn remove_queued(order: &mut VecDeque<usize>, key: usize) {
    if let Some(index) = order.iter().rposition(|queued| *queued == key) {
        order.remove(index);
    }
}

pub fn take_outcome(scheduler: &SchedulerRef, thread: &Thread) -> Option<TaskOutcome> {
    let key = thread_key(thread);
    let mut state = scheduler.borrow_mut();
    let outcome = state.outcomes.remove(&key);
    if outcome.is_some() {
        remove_queued(&mut state.outcome_order, key);
        state.maybe_shrink_outcomes();
    }
    outcome
}

pub fn diagnostics(scheduler: &SchedulerRef, thread: &Thread) -> Option<TaskDiagnostics> {
    scheduler
        .borrow()
        .diagnostics
        .get(&thread_key(thread))
        .cloned()
}

pub fn snapshot(scheduler: &SchedulerRef) -> SchedulerSnapshot {
    scheduler.borrow().snapshot()
}

/// When the earliest sleeping task (task.wait, task.delay) is due, if any.
pub(crate) fn next_wake_at(scheduler: &SchedulerRef) -> Option<Instant> {
    scheduler.borrow().next_wake_at
}

pub fn drain_errors(scheduler: &SchedulerRef) -> Vec<String> {
    scheduler.borrow_mut().errors.drain(..).collect()
}

/// Install the standard task helpers in this local Luau state.
pub fn install(lua: &Lua, scheduler: &SchedulerRef) -> Result<()> {
    lua.set_app_data(scheduler.clone());
    {
        let mut state = scheduler.borrow_mut();
        state.ensure_contexts(lua)?;
        state.preempt_marker = Some(deadline_interrupt::marker(lua)?);
    }
    let task = lua.create_table()?;
    let marker = scheduler.borrow_mut().ensure_marker(lua)?;

    // Roblox's task.spawn/defer/delay take a function or a coroutine; a
    // coroutine is resumed in place (GoodSignal's reusable runner threads).
    fn schedule(lua: &Lua, target: Value, args: MultiValue, name: &str) -> Result<Thread> {
        match target {
            Value::Function(function) => enqueue(lua, function, args),
            Value::Thread(thread) => {
                // Roblox (checked): task.spawn of a dead coroutine returns it
                // and logs nothing.
                if matches!(thread.status(), ThreadStatus::Finished | ThreadStatus::Error) {
                    return Ok(thread);
                }
                if !thread.is_resumable() {
                    // Roblox's text (checked), even without arguments.
                    return Err(mlua::Error::RuntimeError(format!(
                        "cannot {name} non-suspended coroutine with arguments"
                    )));
                }
                resume(lua, thread.clone(), args)?;
                Ok(thread)
            }
            // Roblox's wording has no "got <type>" here.
            _ => Err(mlua::Error::RuntimeError(format!(
                "invalid argument #1 to '{name}' (function or thread expected)"
            ))),
        }
    }
    // task.spawn runs the thread now, up to its first yield, before
    // returning (libraries such as GoodSignal reuse one runner coroutine and
    // depend on it). task.defer waits for the end of the current step.
    let spawn = lua.create_function(|lua, (target, args): (Value, MultiValue)| {
        let thread = schedule(lua, target, args, "spawn")?;
        let scheduler = lua
            .app_data_ref::<SchedulerRef>()
            .ok_or_else(|| mlua::Error::RuntimeError("scheduler is not installed".into()))?
            .clone();
        let _ = step_specific_thread(lua, &scheduler, Instant::now(), Duration::from_millis(100), &thread);
        Ok(thread)
    })?;
    let defer = lua.create_function(|lua, (target, args): (Value, MultiValue)| {
        let depth = current_depth(lua);
        if depth >= MAX_REENTRY_DEPTH {
            // Roblox (checked): no error is raised; one MessageError with the
            // caller's stack is logged and the thread is returned unscheduled.
            let thread = match target {
                Value::Function(function) => lua.create_thread(function)?,
                Value::Thread(thread) => thread,
                _ => {
                    return Err(mlua::Error::RuntimeError(
                        "invalid argument #1 to 'defer' (function or thread expected)".into(),
                    ))
                }
            };
            super::source_helpers::engine_error_with_stack(
                lua,
                &format!("Maximum re-entrancy depth ({MAX_REENTRY_DEPTH}) exceeded calling task.defer"),
            )?;
            return Ok(thread);
        }
        // A deferred thread runs one level deeper than its caller.
        match target {
            Value::Function(function) => enqueue_inner(
                lua,
                function,
                args,
                current_policy(lua),
                false,
                None,
                None,
                Some(depth + 1),
            ),
            // Roblox (checked): a running or normal thread may defer itself
            // when no arguments are passed (`task.defer(coroutine.running())`
            // then `coroutine.yield()`); it resumes at the end of the step if
            // it is suspended by then and is dropped silently if it finished.
            Value::Thread(thread)
                if args.is_empty()
                    && matches!(thread.status(), ThreadStatus::Running | ThreadStatus::Normal) =>
            {
                let scheduler = lua
                    .app_data_ref::<SchedulerRef>()
                    .ok_or_else(|| mlua::Error::RuntimeError("scheduler is not installed".into()))?
                    .clone();
                let mut state = scheduler.borrow_mut();
                let key = thread_key(&thread);
                if state.tasks.get(&key).is_some_and(|task| task.queued > 0) {
                    return Err(mlua::Error::RuntimeError(
                        "Cannot call task.defer on a thread that is already 'deferred' in the task library"
                            .into(),
                    ));
                }
                let policy = state
                    .tasks
                    .get(&key)
                    .map(|task| task.policy)
                    .unwrap_or_else(|| state.active_policy.unwrap_or_default());
                state.enqueue(thread.clone(), args, None, policy, depth_u8(depth + 1))?;
                Ok(thread)
            }
            target => {
                let thread = schedule(lua, target, args, "defer")?;
                set_queued_depth(lua, &thread, depth + 1);
                Ok(thread)
            }
        }
    })?;
    task.set("spawn", spawn)?;
    task.set("defer", defer)?;

    let delay = lua.create_function(
        |lua, (seconds, target, args): (Option<f64>, Value, MultiValue)| {
            // Roblox: the duration is optional (nil means the next step) and
            // is clamped rather than rejected; the target is checked first.
            let seconds = match seconds {
                None => 0.0,
                Some(s) if s.is_nan() || s < 0.0 => 0.0,
                Some(s) => s.min(MAX_WAIT_SECONDS),
            };
            let (thread, fresh) = match target {
                Value::Function(function) => (lua.create_thread(function)?, true),
                Value::Thread(thread) if thread.is_resumable() => (thread, false),
                Value::Thread(_) => {
                    return Err(mlua::Error::RuntimeError("cannot resume dead coroutine".into()))
                }
                _ => {
                    return Err(mlua::Error::RuntimeError(
                        "invalid argument #2 to 'delay' (function or thread expected)".into(),
                    ))
                }
            };
            let scheduler = lua
                .app_data_ref::<SchedulerRef>()
                .ok_or_else(|| mlua::Error::RuntimeError("scheduler is not installed".into()))?
                .clone();
            let started = Instant::now();
            let policy = current_policy(lua);
            let parent = lua.current_thread();
            let (identity, owner, script) = {
                let state = scheduler.borrow();
                inherit_parent_metadata(&state, &parent, true)
            };
            if fresh {
                install_thread_context(
                    lua,
                    &scheduler,
                    &thread,
                    identity,
                    owner.as_ref(),
                    script.clone(),
                )?;
            }
            let retain_script = owner.starts_with("script:") && script.is_some();
            {
                let mut state = scheduler.borrow_mut();
                state.enqueue(
                    thread.clone(),
                    args,
                    Some(started + Duration::from_secs_f64(seconds)),
                    policy,
                    0,
                )?;
                if let Some(item) = state.sleeping.last_mut() {
                    item.wake = Some(Wake::Delay);
                }
                if let Some(task) = state.tasks.get_mut(&thread_key(&thread)) {
                    task.identity = identity;
                    task.owner = owner;
                    task.context_cached = true;
                }
            }
            if retain_script {
                super::script_threads::retain(lua, &thread)?;
            }
            Ok(thread)
        },
    )?;
    task.set("delay", delay)?;

    // task.wait yields (marker, seconds); the scheduler resumes the thread
    // with the elapsed time (native, see rust-runtime-sys vm_closures.cpp).
    task.set("wait", super::closures::make_task_wait(lua, Value::Table(marker.clone()))?)?;
    // A task.wait yielded to a script's coroutine.resume (native, vm_closures.cpp) instead of
    // to the scheduler is handed over here: the thread sleeps and wakes like any other.
    lua.set_named_registry_value("Rove.TaskWaitMarker", marker.clone())?;
    let adopt_wait = lua.create_function(|lua, (thread, seconds): (Thread, Value)| {
        let seconds = lua_number(&seconds)
            .filter(|seconds| seconds.is_finite() && (0.0..=MAX_WAIT_SECONDS).contains(seconds))
            .ok_or_else(|| mlua::Error::RuntimeError("invalid task.wait duration".into()))?;
        let scheduler = lua
            .app_data_ref::<SchedulerRef>()
            .ok_or_else(|| mlua::Error::RuntimeError("scheduler is not installed".into()))?
            .clone();
        let started = Instant::now();
        let policy = current_policy(lua);
        let key = thread_key(&thread);
        let mut state = scheduler.borrow_mut();
        if state.tasks.contains_key(&key) {
            state.set_task_parked(key, false);
        }
        state.remove_queued_thread(key);
        state.enqueue(
            thread,
            MultiValue::new(),
            Some(started + Duration::from_secs_f64(seconds)),
            policy,
            0,
        )?;
        if let Some(item) = state.sleeping.last_mut() {
            item.wake = Some(Wake::Wait { started });
        }
        Ok(())
    })?;
    lua.set_named_registry_value("Rove.AdoptWait", adopt_wait)?;

    let close_thread: Function = lua.globals().get::<Table>("coroutine")?.get("close")?;
    let cancel = lua.create_function(move |lua, thread: Thread| {
        // Let the official VM validate and close the coroutine before changing
        // scheduler state. A suspended stack can otherwise be resumed manually
        // and keep its locals alive after cancellation. A running/normal thread
        // is rejected here with its scheduler state untouched.
        // Roblox (checked): cancelling the running thread (or one that
        // resumed it) is "cannot cancel thread", with the script position.
        if thread.status() == ThreadStatus::Running {
            return Err(mlua::Error::RuntimeError("cannot cancel thread".into()));
        }
        close_thread.call::<()>(thread.clone()).map_err(|error| {
            // A thread that resumed this one ("normal"): same Roblox text.
            if error.to_string().contains("cannot close") {
                mlua::Error::RuntimeError("cannot cancel thread".into())
            } else {
                error
            }
        })?;
        if let Some(scheduler) = lua.app_data_ref::<SchedulerRef>() {
            let scheduler = scheduler.clone();
            let key = thread_key(&thread);
            let mut state = scheduler.borrow_mut();
            state.remove_queued_thread(key);
            if state.tasks.contains_key(&key) {
                state.publish_outcome(key, TaskOutcome::Cancelled);
                state.remove_task(key);
                state.set_diagnostic_state(key, TaskStateKind::Cancelled);
            }
            state.maybe_shrink_buffers();
        }
        super::script_threads::cleanup_resumed(lua, &[thread_key(&thread)])?;
        Ok(())
    })?;
    task.set("cancel", cancel)?;
    let desynchronize = lua.create_function(|lua, ()| {
        require_actor_vm(lua, "desynchronize")?;
        set_parallel(lua, true)
    })?;
    let synchronize = lua.create_function(|lua, ()| {
        require_actor_vm(lua, "synchronize")?;
        set_parallel(lua, false)
    })?;
    task.set("desynchronize", desynchronize)?;
    task.set("synchronize", synchronize)?;
    lua.globals().set("task", task.clone())?;

    let is_parallel_fn = lua.create_function(|lua, ()| Ok(is_parallel(lua)))?;
    super::closures::mark_executor_closure(lua, &is_parallel_fn)?;
    lua.globals().set("isparallel", is_parallel_fn)?;
    super::actors::install_executor_globals(lua)?;

    // Legacy Roblox globals have a different return contract from task APIs:
    // wait returns both the measured wait duration and an absolute elapsed
    // runtime value, while spawn/delay do not return the scheduled thread.
    // Keep the wrappers in Lua so wait can yield through task.wait.
    let started = Instant::now();
    let runtime_clock = lua.create_function(move |_, ()| Ok(started.elapsed().as_secs_f64()))?;
    // Roblox (checked): wait("x") and wait({}) wait the default time like
    // wait(); a numeric string is its number.
    let legacy_wait_factory: Function = lua
        .load(
            "return function(task_wait, clock, tonumber) return function(seconds)\n\
                local elapsed = task_wait(tonumber(seconds))\n\
                return elapsed, clock()\n\
            end end",
        )
        .set_name("=[C]")
        .eval()?;
    let legacy_wait: Function = legacy_wait_factory.call((
        task.get::<Function>("wait")?,
        runtime_clock.clone(),
        lua.globals().get::<Function>("tonumber")?,
    ))?;
    lua.globals().set("wait", legacy_wait)?;

    // Roblox (checked): spawn/delay are native functions that only check
    // the argument count ("Spawn function requires 1 argument", "delay
    // function requires 2 arguments"). The callback is called later with the
    // elapsed wait time and the runtime clock, not with extra arguments; a
    // non-function fails only in its own thread ("attempt to call a nil
    // value"). delay takes a number or numeric string; anything else, or a
    // negative time, waits one step. Spawn/Delay are separate functions.
    let task_defer: Function = task.get("defer")?;
    let task_delay: Function = task.get("delay")?;
    for (spawn_name, delay_name) in [("spawn", "delay"), ("Spawn", "Delay")] {
        let defer = task_defer.clone();
        let clock = runtime_clock.clone();
        let spawn = lua.create_function(move |lua, args: MultiValue| {
            let Some(callback) = args.into_iter().next() else {
                return Err(mlua::Error::RuntimeError("Spawn function requires 1 argument".into()));
            };
            let now = clock.call::<f64>(())?;
            defer.call::<MultiValue>((legacy_callback(lua, callback)?, 0.0, now))?;
            Ok(())
        })?;
        let delay = task_delay.clone();
        let clock = runtime_clock.clone();
        let delay_fn = lua.create_function(move |lua, args: MultiValue| {
            if args.len() < 2 {
                return Err(mlua::Error::RuntimeError("delay function requires 2 arguments".into()));
            }
            let mut args = args.into_iter();
            let seconds = match args.next() {
                Some(Value::Integer(n)) => n as f64,
                Some(Value::Number(n)) => n,
                Some(Value::String(text)) => text.to_str().ok().and_then(|t| t.trim().parse::<f64>().ok()).unwrap_or(0.0),
                _ => 0.0,
            };
            let seconds = if seconds.is_nan() || seconds < 0.0 { 0.0 } else { seconds };
            let callback = legacy_callback(lua, args.next().unwrap_or(Value::Nil))?;
            let now = clock.call::<f64>(())?;
            delay.call::<MultiValue>((seconds, callback, seconds, now + seconds))?;
            Ok(())
        })?;
        lua.globals().set(spawn_name, spawn)?;
        lua.globals().set(delay_name, delay_fn)?;
    }

    // Caller origin is independent of the editable identity number. Game
    // script tasks and their descendants retain their source-owned context.
    let check_caller = lua.create_function(|lua, ()| {
        let current = lua.current_thread();
        if let Some(scheduler) = lua.app_data_ref::<SchedulerRef>() {
            let state = scheduler.borrow();
            if let Some(is_caller) = state
                .tasks
                .get(&thread_key(&current))
                .filter(|task| task.context_cached)
                .map(|task| !task.owner.starts_with("script:"))
            {
                return Ok(is_caller);
            }
            let is_script_owned = state
                .contexts
                .as_ref()
                .and_then(|contexts| contexts.get::<Option<Table>>(current).ok().flatten())
                .and_then(|ctx| ctx.get::<Option<mlua::LuaString>>("owner").ok().flatten())
                .is_some_and(|owner| owner.to_str().is_ok_and(|s| s.starts_with("script:")));
            return Ok(!is_script_owned);
        }
        Ok(true)
    })?;
    super::closures::mark_executor_closure(lua, &check_caller)?;
    lua.globals().set("checkcaller", check_caller)?;

    let get_identity = lua.create_function(|lua, ()| Ok(thread_identity(lua)))?;
    super::closures::mark_executor_closure(lua, &get_identity)?;
    super::closures::set_cname(lua, &get_identity, "getthreadidentity")?;
    for name in ["getthreadidentity", "getidentity", "getthreadcontext"] {
        lua.globals().set(name, get_identity.clone())?;
    }
    let set_identity = lua.create_function(|lua, value: Value| {
        // The pinned Luau API's luaL_checkinteger converts through
        // lua_tointegerx (a C int cast). mlua's i64 argument decoder
        // instead rejects large numbers such as +infinity before
        // matching native identity semantics. Reuse the VM's own
        // conversion so fractional and out-of-range numbers follow
        // the same path as the pinned C++ binding.
        let mut was_number = 0;
        let identity: i32 = unsafe {
            lua.exec_raw((value.clone(),), |state| {
                let top = mlua::ffi::lua_gettop(state);
                let converted = mlua::ffi::lua_tointegerx_(state, top, &mut was_number);
                mlua::ffi::lua_settop(state, top - 1);
                mlua::ffi::lua_pushnumber(state, converted as f64);
            })?
        };
        if was_number == 0 {
            return Err(mlua::Error::BadArgument {
                to: Some("function 'setthreadidentity'".into()),
                pos: 1,
                name: None,
                cause: std::sync::Arc::new(mlua::Error::FromLuaConversionError {
                    from: value.type_name(),
                    to: "integer".into(),
                    message: None,
                }),
            });
        }
        set_thread_identity(lua, identity as i64)
    })?;
    super::closures::mark_executor_closure(lua, &set_identity)?;
    super::closures::set_cname(lua, &set_identity, "setthreadidentity")?;
    for name in ["setthreadidentity", "setidentity", "setthreadcontext"] {
        lua.globals().set(name, set_identity.clone())?;
    }
    let inherit = lua.create_function(|lua, child: Thread| {
        let scheduler = lua
            .app_data_ref::<SchedulerRef>()
            .ok_or_else(|| mlua::Error::RuntimeError("scheduler is not installed".into()))?
            .clone();
        let parent = lua.current_thread();
        let (identity, owner, script) = {
            let state = scheduler.borrow();
            inherit_parent_metadata(&state, &parent, true)
        };
        install_thread_context(lua, &scheduler, &child, identity, owner.as_ref(), script)
    })?;
    // coroutine.create/wrap (native, see rust-runtime-sys vm_closures.cpp)
    // give each new coroutine its parent's identity and script, and pass a
    // host preemption up to the scheduler boundary.
    super::closures::add_coroutine_hook(lua, super::closures::CoroutineHook::Create, inherit)?;
    Ok(())
}

/// Execute at most one host budget of VM work. Per-task slices can preempt at
/// 5ms and resume on a later call when their policy permits it.
/// Ready queue length past which a step may run up to `BACKLOG_EXTENSION`
/// longer than its budget (see `step_with_limits_for`).
const BACKLOG_HIGH: usize = 32_768;
const BACKLOG_EXTENSION: Duration = Duration::from_millis(50);

/// Uncaught errors reported per step at most; the rest only reach `errors`.
const MAX_ERROR_REPORTS: usize = 256;

/// An uncaught error as the VM saw it when the thread died.
pub(crate) struct ScriptError {
    /// The message Roblox shows: the error string, or Roblox's text for a
    /// value that is not a string.
    pub message: Vec<u8>,
    /// Lua frames, innermost first: (source, line, function name).
    pub frames: Vec<(String, i64, String)>,
}

fn captured_script_error(thread: &Thread) -> Option<ScriptError> {
    unsafe extern "C" {
        fn rove_resume_error(
            co: *mut mlua::ffi::lua_State,
            message: *mut *const std::os::raw::c_char,
            message_len: *mut usize,
            is_string: *mut std::os::raw::c_int,
            frames: *mut *const std::os::raw::c_char,
            frames_len: *mut usize,
        ) -> std::os::raw::c_int;
    }
    let (mut message, mut message_len, mut is_string) = (std::ptr::null(), 0usize, 0);
    let (mut frames, mut frames_len) = (std::ptr::null(), 0usize);
    // A thread's pointer is its lua_State.
    let co = thread.to_pointer() as *mut mlua::ffi::lua_State;
    let found = unsafe {
        rove_resume_error(co, &mut message, &mut message_len, &mut is_string, &mut frames, &mut frames_len)
    };
    if found == 0 {
        return None;
    }
    let (message, frames) = unsafe {
        (
            std::slice::from_raw_parts(message as *const u8, message_len).to_vec(),
            std::slice::from_raw_parts(frames as *const u8, frames_len).to_vec(),
        )
    };
    let message = if is_string != 0 {
        message
    } else {
        // Checked on Roblox: error({}), error(nil), error(Vector3.one) and
        // tables with __tostring all log this.
        b"Error occurred, no output from Luau.".to_vec()
    };
    let frames = String::from_utf8_lossy(&frames)
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\x1f');
            let source = parts.next()?.to_owned();
            let line = parts.next()?.parse().ok()?;
            let name = parts.next().unwrap_or("").to_owned();
            // mlua's member helpers and Rove's own glue chunks ("=[C]") are
            // not frames a Roblox script sees.
            (!source.starts_with("__mlua_") && source != "[C]").then_some((source, line, name))
        })
        .collect();
    Some(ScriptError { message, frames })
}

/// Report an uncaught error of a game script's thread (or one a host
/// callback caught, as if its thread had died with it): LogService gets the
/// `MessageError` line now, in order with the prints around it, and
/// `ScriptContext.Error` fires once the queue runs dry, before LogService
/// delivers (Roblox order, checked). Executor threads are left alone (they
/// have no owning script).
pub(crate) fn queue_error_report(lua: &Lua, thread: Thread, error: ScriptError) {
    let Some(scheduler) = lua.app_data_ref::<SchedulerRef>().map(|s| s.clone()) else {
        return;
    };
    if super::script_threads::script_for_thread(lua, &thread).is_none() {
        return;
    }
    {
        let Ok(state) = scheduler.try_borrow() else {
            return;
        };
        if state.error_reports.len() >= MAX_ERROR_REPORTS {
            return;
        }
    }
    if let Err(error) = super::source_helpers::log_script_error(lua, &error) {
        scheduler.borrow_mut().record_error(error.to_string());
    }
    if let Ok(mut state) = scheduler.try_borrow_mut() {
        state.error_reports.push((thread, error));
    };
}

/// Fire `ScriptContext.Error` for the uncaught errors queued so far.
pub(crate) fn flush_error_reports(lua: &Lua, scheduler: &SchedulerRef) {
    let reports = {
        let Ok(mut state) = scheduler.try_borrow_mut() else {
            return;
        };
        if state.error_reports.is_empty() {
            return;
        }
        std::mem::take(&mut state.error_reports)
    };
    for (thread, error) in reports {
        let Some(script) = super::script_threads::script_for_thread(lua, &thread) else {
            continue;
        };
        let result = super::source_helpers::report_script_error(lua, &error, script);
        if let Err(error) = result {
            scheduler.borrow_mut().record_error(error.to_string());
        }
    }
}

/// How many times one step may deliver errors and log messages after its
/// queue runs dry (a handler that keeps logging cannot hold the frame).
const MAX_DRAIN_ROUNDS: usize = 8;

/// The end of a resumption cycle: fire ScriptContext.Error for this cycle's
/// errors, then deliver LogService messages. True when anything ran.
fn drain_point(lua: &Lua, scheduler: &SchedulerRef) -> bool {
    let has_errors = scheduler.try_borrow().is_ok_and(|state| !state.error_reports.is_empty());
    let has_messages = super::source_helpers::has_pending_messages(lua);
    if !has_errors && !has_messages {
        return false;
    }
    // ScriptContext.Error handlers run before any MessageOut handler.
    if let Ok(handlers) = frame_callback_batch(scheduler, || {
        flush_error_reports(lua, scheduler);
        Ok(())
    }) {
        for (thread, _) in handlers {
            run_now(lua, &thread);
        }
    }
    if let Err(error) = super::source_helpers::deliver_pending_messages(lua) {
        scheduler.borrow_mut().record_error(error.to_string());
    }
    true
}

pub fn step(lua: &Lua, scheduler: &SchedulerRef, now: Instant, budget: Duration) -> StepReport {
    step_with_limits(lua, scheduler, now, budget)
}

/// Give one ready result-bearing job a reserved interactive slice. Selecting
/// from the FIFO queue keeps multiple submitted jobs in round-robin order.
/// Background callbacks retain the rest of the host budget.
pub(crate) fn step_interactive(lua: &Lua, scheduler: &SchedulerRef, budget: Duration) -> StepReport {
    let thread = {
        let mut state = scheduler.borrow_mut();
        let mut oldest: Option<(u64, Thread)> = None;
        let mut after_cursor: Option<(u64, Thread)> = None;
        for item in &state.ready {
            if !state.tasks.get(&thread_key(&item.thread)).is_some_and(|task| {
                task.retain_outcome && task.interactive_eligible && !task.cancelled
            }) {
                continue;
            }
            let candidate = (item.sequence, item.thread.clone());
            if oldest.as_ref().is_none_or(|(sequence, _)| item.sequence < *sequence) {
                oldest = Some(candidate.clone());
            }
            if state
                .last_interactive_sequence
                .is_none_or(|last| item.sequence > last)
                && after_cursor
                    .as_ref()
                    .is_none_or(|(sequence, _)| item.sequence < *sequence)
            {
                after_cursor = Some(candidate);
            }
        }
        let selected = after_cursor.or(oldest);
        if let Some((sequence, _)) = &selected {
            state.last_interactive_sequence = Some(*sequence);
        }
        selected.map(|(_, thread)| thread)
    };
    thread.map_or_else(StepReport::default, |thread| {
        step_specific_thread(lua, scheduler, Instant::now(), budget, &thread)
    })
}

/// Capture admitted callbacks while keeping the thread alive, so a recycled VM
/// pointer cannot make an unrelated task hold a later frame open.
pub(crate) fn frame_callback_batch(
    scheduler: &SchedulerRef,
    fire: impl FnOnce() -> Result<()>,
) -> Result<Vec<(Thread, u64)>> {
    let sequence = scheduler.borrow().next_sequence;
    fire()?;
    let state = scheduler.borrow();
    Ok(state.ready.iter().filter(|item| item.sequence >= sequence).map(|item| {
        let yields = state.diagnostics.get(&thread_key(&item.thread)).map_or(0, |d| d.yields);
        (item.thread.clone(), yields)
    }).collect())
}

pub(crate) fn frame_callback_unfinished(scheduler: &SchedulerRef, thread: &Thread, yields: u64) -> bool {
    let state = scheduler.borrow();
    let key = thread_key(thread);
    state.tasks.get(&key).is_some_and(|task| !task.cancelled)
        && state.diagnostics.get(&key).is_none_or(|d| d.yields <= yields)
}

/// Run newly fired frame callbacks without waking ordinary task.wait sleepers.
/// The task registry stays intact, including limits, ownership and CPU budgets.
pub(crate) fn step_phase(
    lua: &Lua,
    scheduler: &SchedulerRef,
    budget: Duration,
    fire: impl FnOnce() -> Result<()>,
) -> Result<StepReport> {
    let (mut ready, mut late, mut sleeping, saved_next_wake) = {
        let mut state = scheduler.borrow_mut();
        let next_wake = state.next_wake_at.take();
        (
            std::mem::take(&mut state.ready),
            std::mem::take(&mut state.late),
            std::mem::take(&mut state.sleeping),
            next_wake,
        )
    };
    let fire_result = fire();
    let has_phase_work = {
        let state = scheduler.borrow();
        !state.ready.is_empty() || state.next_wake_at.is_some()
    };
    let result = fire_result.map(|()| {
        if has_phase_work {
            step(lua, scheduler, Instant::now(), budget)
        } else {
            StepReport {
                waiting: scheduler.borrow().waiting_count(),
                ..StepReport::default()
            }
        }
    });
    // Restore on enqueue errors too; unrelated jobs must never disappear.
    let mut state = scheduler.borrow_mut();
    ready.append(&mut state.ready);
    late.append(&mut state.late);
    sleeping.append(&mut state.sleeping);
    state.ready = ready;
    state.late = late;
    state.sleeping = sleeping;
    state.next_wake_at = match (saved_next_wake, state.next_wake_at) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    result
}

pub fn step_with_limits(
    lua: &Lua,
    scheduler: &SchedulerRef,
    now: Instant,
    budget: Duration,
) -> StepReport {
    let report = step_with_limits_for(lua, scheduler, now, budget, None);
    super::signals::end_frame(lua);
    report
}

fn step_specific_thread(
    lua: &Lua,
    scheduler: &SchedulerRef,
    now: Instant,
    budget: Duration,
    thread: &Thread,
) -> StepReport {
    step_with_limits_for(lua, scheduler, now, budget, Some(thread_key(thread)))
}

/// Reinsert a preempted continuation ahead of tasks queued after it. VM
/// preemption is invisible to the script; only an authored yield should give
/// later callbacks a turn before this continuation resumes.
fn requeue_preempted(state: &mut Scheduler, item: Pending) {
    let sequence = item.sequence;
    let index = state
        .ready
        .iter()
        .position(|queued| queued.sequence > sequence)
        .unwrap_or(state.ready.len());
    state.note_queued(thread_key(&item.thread));
    state.ready.insert(index, item);
}

fn step_with_limits_for(
    lua: &Lua,
    scheduler: &SchedulerRef,
    now: Instant,
    budget: Duration,
    only_thread: Option<usize>,
) -> StepReport {
    let budget = budget.min(NONYIELDING_LIMIT);
    let mut report = StepReport::default();
    let mut resumed_keys = Vec::new();

    // A targeted resume (interactive job or immediate callback) deliberately
    // runs only one already-ready coroutine. Scanning and rebuilding the full
    // sleeper queue here cannot help that coroutine, and can dominate the
    // reserved slice when many unrelated tasks are waiting. The next ordinary
    // scheduler step performs the normal due-task wakeup in FIFO order.
    if only_thread.is_none() {
        let should_wake = scheduler
            .borrow()
            .next_wake_at
            .is_some_and(|earliest| earliest <= now);
        if should_wake {
            let mut state = scheduler.borrow_mut();
            #[cfg(test)]
            {
                state.wake_scans = state.wake_scans.saturating_add(1);
            }
            let mut ready_sleepers = Vec::new();
            let mut next_wake: Option<Instant> = None;
            let mut index = 0;
            while index < state.sleeping.len() {
                if state.sleeping[index].due.is_some_and(|due| due <= now) {
                    ready_sleepers.push(state.sleeping.swap_remove(index));
                } else {
                    if let Some(due) = state.sleeping[index].due {
                        next_wake = Some(next_wake.map_or(due, |cur| cur.min(due)));
                    }
                    index += 1;
                }
            }
            state.next_wake_at = next_wake;
            ready_sleepers.sort_unstable_by_key(|item| (item.due, item.sequence));
            for mut item in ready_sleepers {
                if let Some(wake) = item.wake.take() {
                    match wake {
                        Wake::Wait { started } => {
                            let elapsed = now.saturating_duration_since(started).as_secs_f64();
                            let mut wake_args = MultiValue::new();
                            wake_args.push_back(Value::Number(elapsed));
                            item.args = wake_args;
                        }
                        Wake::Delay => {}
                    }
                }
                state.set_diagnostic_state(thread_key(&item.thread), TaskStateKind::Ready);
                // A sleeper becomes ready now, after tasks already in the queue.
                item.sequence = state.next_sequence;
                state.next_sequence = state.next_sequence.wrapping_add(1);
                state.ready.push_back(item);
            }
        }
    }

    let has_ready_target = {
        let state = scheduler.borrow();
        match only_thread {
            Some(wanted) => {
                state.tasks.get(&wanted).is_some_and(|task| task.queued > 0)
                    && state.ready.iter().rev().any(|item| thread_key(&item.thread) == wanted)
            }
            None => {
                !state.ready.is_empty()
                    || !state.late.is_empty()
                    || !state.error_reports.is_empty()
                    || super::source_helpers::has_pending_messages(lua)
            }
        }
    };
    if !has_ready_target {
        let mut state = scheduler.borrow_mut();
        state.maybe_shrink_buffers();
        report.ready = state.ready.len() + state.late.len();
        report.sleeping = state.sleeping.len();
        report.waiting = state.waiting_count();
        return report;
    }

    let mut host_deadline = Instant::now() + budget;
    let mut extended = false;
    let mut drain_rounds = 0;
    loop {
        // Roblox runs every deferred thread at the resumption point, however many
        // there are. Rove keeps steps short so the client stays responsive, but
        // when deferred callbacks pile up faster than steps drain them (a busy game
        // still loading) a step keeps going a while longer: that slows how fast
        // new replication (which fires more events) is taken in, as Roblox's frame
        // rate drops, instead of letting the queue grow without bound.
        if Instant::now() >= host_deadline {
            if extended
                || only_thread.is_some()
                || scheduler.borrow().ready.len() < BACKLOG_HIGH
            {
                break;
            }
            extended = true;
            host_deadline = Instant::now() + BACKLOG_EXTENSION;
        } else if extended && scheduler.borrow().ready.len() < BACKLOG_HIGH / 2 {
            break;
        }
        let next = {
            let mut state = scheduler.borrow_mut();
            // A targeted thread (task.spawn, an immediate callback) was
            // usually queued last: look from the back.
            let popped = match only_thread {
                // Once it has run (and not been queued again by a preemption)
                // there is nothing to look for: the scan would walk the whole
                // backlog on every task.spawn.
                Some(wanted) if !state.tasks.get(&wanted).is_some_and(|task| task.queued > 0) => None,
                Some(wanted) => state
                    .ready
                    .iter()
                    .rposition(|item| thread_key(&item.thread) == wanted)
                    .and_then(|index| state.ready.remove(index)),
                None => match state.ready.pop_front() {
                    Some(item) => Some(item),
                    None => {
                        // The queue ran dry: late resumes go now, and anything
                        // they queue runs after them.
                        let mut late = std::mem::take(&mut state.late);
                        state.ready.append(&mut late);
                        state.late = late;
                        state.ready.pop_front()
                    }
                },
            };
            if let Some(item) = &popped {
                state.note_dequeued(thread_key(&item.thread));
            }
            popped
        };
        let Some(mut item) = next else {
            // Then ScriptContext.Error and LogService delivery, whose
            // handlers may queue more work for this step.
            if only_thread.is_none() && drain_rounds < MAX_DRAIN_ROUNDS && drain_point(lua, scheduler) {
                drain_rounds += 1;
                continue;
            }
            break;
        };
        let key = thread_key(&item.thread);
        let disconnected = item.gate.take().is_some_and(|gate| !gate.get());
        let (policy, cpu_elapsed, uninterrupted, cancelled) = {
            let mut state = scheduler.borrow_mut();
            if only_thread.is_none() {
                if let Some(task) = state.tasks.get_mut(&key) {
                    if task.retain_outcome {
                        // Once an authored yield resumes in normal FIFO order,
                        // the job may use its reserved slice again if VM work
                        // preempts it before its next authored yield.
                        task.interactive_eligible = true;
                    }
                }
            }
            state
                .tasks
                .get(&key)
                .map(|task| {
                    (
                        task.policy,
                        task.cpu_elapsed,
                        task.uninterrupted,
                        task.cancelled,
                    )
                })
                .unwrap_or((TaskPolicy::default(), Duration::ZERO, Duration::ZERO, false))
        };
        if cancelled || disconnected {
            let mut state = scheduler.borrow_mut();
            state.set_diagnostic_state(key, TaskStateKind::Cancelled);
            state.publish_outcome(key, TaskOutcome::Cancelled);
            state.remove_task(key);
            report.completed += 1;
            continue;
        }
        let remaining = policy.total.saturating_sub(cpu_elapsed);
        if remaining.is_zero() {
            let mut state = scheduler.borrow_mut();
            let message = "local Luau task exceeded its execution budget".to_owned();
            state.set_diagnostic_state(key, TaskStateKind::Error);
            state.record_error(message.clone());
            state.publish_outcome(key, TaskOutcome::TimedOut(message.clone()));
            state.remove_task(key);
            report.errors.push(message);
            report.completed += 1;
            continue;
        }

        let started = Instant::now();
        // A short host poll is a scheduling boundary, not a smaller authored
        // task budget. Strict tasks may finish their configured slice across
        // several polls, but cannot reset it by being preempted each frame.
        let slice_remaining = if policy.resume_across_frames {
            policy.slice.min(remaining)
        } else {
            policy.slice.saturating_sub(uninterrupted).min(remaining)
        };
        let task_deadline = started + slice_remaining;
        let resume_deadline = host_deadline.min(task_deadline);
        let hard_limit = if policy.resume_across_frames {
            remaining.min(policy.non_yielding_limit.saturating_sub(uninterrupted))
        } else {
            slice_remaining
        };
        let hard_deadline = started + hard_limit;
        let interrupt =
            match deadline_interrupt::DeadlineInterrupt::new(lua, resume_deadline, hard_deadline) {
                Ok(interrupt) => interrupt,
                Err(error) => {
                    let message = error.to_string();
                    let mut state = scheduler.borrow_mut();
                    state.set_diagnostic_state(key, TaskStateKind::Error);
                    state.record_error(message.clone());
                    state.publish_outcome(key, TaskOutcome::Error(message.clone()));
                    state.remove_task(key);
                    report.errors.push(message);
                    report.completed += 1;
                    continue;
                }
            };

        // A queued resume of a thread that finished (or was closed) meanwhile, or that is
        // running right now, does nothing on Roblox (checked: a deferred or delayed thread
        // resumed to death by coroutine.resume, a closed thread, a task.wait thread resumed
        // early): no error is raised or logged.
        if !item.thread.is_resumable() {
            let mut state = scheduler.borrow_mut();
            if matches!(item.thread.status(), ThreadStatus::Finished | ThreadStatus::Error) {
                state.set_diagnostic_state(key, TaskStateKind::Completed);
                state.publish_outcome(key, TaskOutcome::Completed(MultiValue::new()));
                state.remove_task(key);
                report.completed += 1;
            }
            continue;
        }
        let (previous_policy, previous_depth) = {
            let state = scheduler.borrow();
            (state.active_policy, state.current_depth)
        };
        {
            let mut state = scheduler.borrow_mut();
            state.running.insert(key);
            state.active_policy = Some(policy);
            state.current_depth = item.depth;
            state.set_diagnostic_state(key, TaskStateKind::Running);
            let diagnostic = state.diagnostics.entry(key).or_default();
            diagnostic.resumes = diagnostic.resumes.saturating_add(1);
        }
        let result = item.thread.resume::<MultiValue>(item.args);
        let was_preempted = interrupt.preempted();
        let was_aborted = interrupt.aborted();
        drop(interrupt);
        {
            let mut state = scheduler.borrow_mut();
            state.running.remove(&key);
            state.active_policy = previous_policy;
            state.current_depth = previous_depth;
        }
        let elapsed = started.elapsed();
        report.execution_time += elapsed;
        report.resumed += 1;
        resumed_keys.push(key);

        let mut state = scheduler.borrow_mut();
        state.total_resumes = state.total_resumes.saturating_add(1);
        if let Some(owner) = state.tasks.get(&key).map(|task| Arc::clone(&task.owner)).filter(|o| !o.is_empty()) {
            let ms = elapsed.as_secs_f64() * 1000.0;
            let counted = state.owner_cpu.len();
            match state.owner_cpu.get_mut(&owner) {
                Some(total) => *total += ms,
                None if counted < 8192 => {
                    state.owner_cpu.insert(owner, ms);
                }
                None => {}
            }
        }
        if state.tasks.get(&key).is_some_and(|task| task.cancelled) {
            state.set_diagnostic_state(key, TaskStateKind::Cancelled);
            state.diagnostics.entry(key).or_default().execution_ms +=
                elapsed.as_secs_f64() * 1000.0;
            state.publish_outcome(key, TaskOutcome::Cancelled);
            state.remove_task(key);
            report.completed += 1;
            continue;
        }
        if was_aborted {
            // Even if the script caught the native callback's timeout, this
            // resume exhausted its budget and cannot be safely replayed.
            let message =
                "local Luau task exceeded its execution budget in a non-yieldable callback"
                    .to_owned();
            state.record_error(message.clone());
            let diagnostic = state.diagnostics.entry(key).or_default();
            diagnostic.execution_ms += elapsed.as_secs_f64() * 1000.0;
            diagnostic.slice_interruptions = diagnostic.slice_interruptions.saturating_add(1);
            state.total_preemptions = state.total_preemptions.saturating_add(1);
            state.set_diagnostic_state(key, TaskStateKind::Error);
            state.publish_outcome(key, TaskOutcome::TimedOut(message.clone()));
            state.remove_task(key);
            report.errors.push(message);
            report.preempted += 1;
            report.completed += 1;
            continue;
        }
        let output = match result {
            Ok(values) => values,
            Err(error) => {
                let captured = captured_script_error(&item.thread);
                drop(state);
                // Roblox (checked) reports a game script's error as the
                // message alone, with no "stack traceback:" (and "Error
                // occurred, no output from Luau." for a value that is no
                // string); executor threads keep mlua's full text.
                let message = match &captured {
                    Some(captured) if super::script_threads::script_for_thread(lua, &item.thread).is_some() => {
                        String::from_utf8_lossy(&captured.message).into_owned()
                    }
                    _ => error.to_string(),
                };
                let mut state = scheduler.borrow_mut();
                state.record_error(message.clone());
                state.diagnostics.entry(key).or_default().execution_ms +=
                    elapsed.as_secs_f64() * 1000.0;
                state.set_diagnostic_state(key, TaskStateKind::Error);
                state.publish_outcome(key, TaskOutcome::Error(message.clone()));
                report.errors.push(message);
                state.remove_task(key);
                report.completed += 1;
                drop(state);
                if let Some(captured) = captured {
                    queue_error_report(lua, item.thread.clone(), captured);
                }
                continue;
            }
        };
        if item.thread.status() == ThreadStatus::Finished {
            state.set_diagnostic_state(key, TaskStateKind::Completed);
            state.diagnostics.entry(key).or_default().execution_ms +=
                elapsed.as_secs_f64() * 1000.0;
            state.publish_outcome(key, TaskOutcome::Completed(output));
            state.remove_task(key);
            report.completed += 1;
            continue;
        }

        let propagated_preemption = output.front().is_some_and(|value| {
            matches!(value, Value::Table(table) if state.preempt_marker.as_ref().is_some_and(|marker| marker.to_pointer() == table.to_pointer()))
        });
        if was_preempted || propagated_preemption {
            let (uninterrupted, cpu_elapsed) = {
                let task = state.tasks.entry(key).or_default();
                task.uninterrupted = task.uninterrupted.saturating_add(elapsed);
                task.cpu_elapsed = task.cpu_elapsed.saturating_add(elapsed);
                (task.uninterrupted, task.cpu_elapsed)
            };
            {
                let diagnostic = state.diagnostics.entry(key).or_default();
                diagnostic.execution_ms += elapsed.as_secs_f64() * 1000.0;
                diagnostic.slice_interruptions = diagnostic.slice_interruptions.saturating_add(1);
            }
            state.total_preemptions = state.total_preemptions.saturating_add(1);
            report.preempted += 1;
            if uninterrupted >= policy.non_yielding_limit
                || cpu_elapsed >= policy.total
                || (!policy.resume_across_frames && uninterrupted >= policy.slice)
            {
                let non_yielding = uninterrupted >= policy.non_yielding_limit;
                // Roblox's text for a script that runs too long without
                // yielding; the total CPU budget is Rove's own limit.
                let message = if non_yielding {
                    SCRIPT_TIMEOUT
                } else {
                    "local Luau task exceeded its execution budget"
                }
                .to_owned();
                // Name the script whose thread it was: a bare timeout gives
                // no way to tell which game script is too slow.
                let message = match state
                    .tasks
                    .get(&key)
                    .and_then(|task| task.owner.strip_prefix("script:").map(str::to_owned))
                    .and_then(|id| {
                        let weak = lua.app_data_ref::<std::rc::Weak<std::cell::RefCell<super::world::World>>>()?;
                        let ctx = weak.upgrade()?;
                        let world = ctx.try_borrow().ok()?;
                        super::world::instance_full_name(&world, &id).ok()
                    }) {
                    Some(script) => format!("{message} ({script})"),
                    None => message,
                };
                state.record_error(message.clone());
                state.set_diagnostic_state(key, TaskStateKind::Error);
                state.publish_outcome(key, TaskOutcome::TimedOut(message.clone()));
                report.errors.push(message);
                state.remove_task(key);
                report.completed += 1;
                // A game script's timeout reaches LogService and
                // ScriptContext.Error as Roblox logs it: the message with
                // the stack where the thread was stopped.
                drop(state);
                if non_yielding && super::script_threads::script_for_thread(lua, &item.thread).is_some() {
                    let frames = super::source_helpers::thread_frames(
                        item.thread.to_pointer() as *mut mlua::ffi::lua_State,
                    );
                    let error = ScriptError { message: SCRIPT_TIMEOUT.as_bytes().to_vec(), frames };
                    queue_error_report(lua, item.thread.clone(), error);
                }
                continue;
            }
            state.set_diagnostic_state(key, TaskStateKind::Ready);
            item.args = MultiValue::new();
            item.due = None;
            requeue_preempted(&mut state, item);
            continue;
        }

        let parked = {
            let task = state.tasks.entry(key).or_default();
            task.uninterrupted = Duration::ZERO;
            task.cpu_elapsed = task.cpu_elapsed.saturating_add(elapsed);
            task.parked
        };
        state.diagnostics.entry(key).or_default().execution_ms += elapsed.as_secs_f64() * 1000.0;
        if parked {
            let task = state.tasks.entry(key).or_default();
            task.interactive_eligible = false;
            task.cpu_elapsed = Duration::ZERO;
            let diagnostic = state.diagnostics.entry(key).or_default();
            diagnostic.yields = diagnostic.yields.saturating_add(1);
            state.set_diagnostic_state(key, TaskStateKind::Waiting);
            continue;
        }

        let marker = state.marker.as_ref().map(Table::to_pointer);
        let is_wait_marker = matches!(
            (output.get(0), marker),
            (Some(Value::Table(value)), Some(marker)) if value.to_pointer() == marker
        );
        let wait_seconds = if is_wait_marker {
            output.get(1).and_then(lua_number)
        } else {
            None
        };
        if let Some(seconds) = wait_seconds {
            if seconds.is_finite() && (0.0..=MAX_WAIT_SECONDS).contains(&seconds) {
                let started = Instant::now();
                item.args = MultiValue::new();
                item.due = Some(started + Duration::from_secs_f64(seconds));
                item.wake = Some(Wake::Wait { started });
                item.depth = 0;
                item.sequence = state.next_sequence;
                state.next_sequence = state.next_sequence.wrapping_add(1);
                let diagnostic = state.diagnostics.entry(key).or_default();
                diagnostic.yields = diagnostic.yields.saturating_add(1);
                let task = state.tasks.entry(key).or_default();
                task.cpu_elapsed = Duration::ZERO;
                task.interactive_eligible = false;
                state.set_diagnostic_state(key, TaskStateKind::Sleeping);
                state.push_sleeper(item);
            } else {
                let message = "invalid task.wait duration".to_owned();
                state.record_error(message.clone());
                state.set_diagnostic_state(key, TaskStateKind::Error);
                state.publish_outcome(key, TaskOutcome::Error(message.clone()));
                report.errors.push(message);
                state.remove_task(key);
                report.completed += 1;
            }
        } else if is_wait_marker {
            let message = "invalid task.wait duration".to_owned();
            state.record_error(message.clone());
            state.set_diagnostic_state(key, TaskStateKind::Error);
            state.publish_outcome(key, TaskOutcome::Error(message.clone()));
            report.errors.push(message);
            state.remove_task(key);
            report.completed += 1;
        } else {
            {
                let task = state.set_task_parked(key, true);
                task.cpu_elapsed = Duration::ZERO;
                task.interactive_eligible = false;
            }
            state.publish_outcome(key, TaskOutcome::Yielded(output));
            let diagnostic = state.diagnostics.entry(key).or_default();
            diagnostic.yields = diagnostic.yields.saturating_add(1);
            state.set_diagnostic_state(key, TaskStateKind::Waiting);
        }
        if report.resumed >= MAX_PENDING {
            break;
        }
    }

    if report.resumed > 0 {
        super::script_threads::cleanup_resumed(lua, &resumed_keys).unwrap_or_else(|error| {
            scheduler.borrow_mut().record_error(error.to_string());
        });
    }
    if only_thread.is_none() {
        flush_error_reports(lua, scheduler);
    }
    let mut state = scheduler.borrow_mut();
    state.maybe_shrink_buffers();
    report.ready = state.ready.len() + state.late.len();
    report.sleeping = state.sleeping.len();
    report.waiting = state.waiting_count();
    report
}

#[cfg(test)]
mod queue_diagnostic_tests {
    use super::*;

    #[test]
    fn failed_resume_keeps_the_error_value_and_lua_frames() {
        let lua = Lua::new();
        let body = lua
            .load("local function inner() error('boom') end\nreturn function() inner() end")
            .set_name("=Workspace.Script")
            .eval::<Function>()
            .unwrap();
        let thread = lua.create_thread(body).unwrap();
        assert!(thread.resume::<()>(()).is_err());
        let error = captured_script_error(&thread).expect("captured");
        assert_eq!(error.message, b"Workspace.Script:1: boom");
        assert_eq!(error.frames[0], ("Workspace.Script".to_owned(), 1, "inner".to_owned()));
        assert_eq!(error.frames[1].1, 2);
        // Roblox (checked): a value that is no string logs this text.
        let table_error = lua.create_thread(lua.load("error({})").into_function().unwrap()).unwrap();
        assert!(table_error.resume::<()>(()).is_err());
        assert_eq!(
            captured_script_error(&table_error).expect("captured").message,
            b"Error occurred, no output from Luau."
        );
        // Only the most recent failure is kept.
        assert!(captured_script_error(&thread).is_none());
    }

    fn callback_thread(lua: &Lua) -> Thread {
        let function = lua.load("return function() end").eval::<Function>().unwrap();
        lua.create_thread(function).unwrap()
    }

    #[test]
    fn late_resumes_wait_for_every_deferred_thread() {
        // Roblox (checked, WaitForChild): a late resume runs after the whole
        // queue, including defers queued after it, and what it defers runs
        // after the other late resumes.
        let lua = Lua::new();
        let scheduler = Rc::new(RefCell::new(Scheduler::new()));
        install(&lua, &scheduler).unwrap();
        let waiter = |name: &'static str| {
            lua.load(format!("return function() coroutine.yield() table.insert(order, '{name}') task.defer(function() table.insert(order, '{name} defer') end) end"))
                .eval::<Function>()
                .unwrap()
        };
        lua.load("order = {}").exec().unwrap();
        let w1 = enqueue(&lua, waiter("W1"), MultiValue::new()).unwrap();
        let w2 = enqueue(&lua, waiter("W2"), MultiValue::new()).unwrap();
        step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
        park(&lua, &w1).unwrap();
        park(&lua, &w2).unwrap();
        lua.load("task.defer(function() table.insert(order, 'D1') task.defer(function() table.insert(order, 'D1 inner') end) end)").exec().unwrap();
        resume_late(&lua, w1, MultiValue::new()).unwrap();
        resume_late(&lua, w2, MultiValue::new()).unwrap();
        lua.load("task.defer(function() table.insert(order, 'D2') end)").exec().unwrap();
        let report = step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let order: String = lua.load("return table.concat(order, ' | ')").eval().unwrap();
        assert_eq!(order, "D1 | D2 | D1 inner | W1 | W2 | W1 defer | W2 defer");
    }

    #[test]
    fn interactive_slice_advances_result_jobs_without_consuming_background_queue() {
        let lua = Lua::new();
        let scheduler = Rc::new(RefCell::new(Scheduler::new()));
        install(&lua, &scheduler).unwrap();
        lua.load("background=0; for i=1,20 do task.defer(function() background+=1 end) end").exec().unwrap();
        let first=enqueue_with_policy(&lua,lua.load("return 41").into_function().unwrap(),MultiValue::new(),TaskPolicy::default()).unwrap();
        let second=enqueue_with_policy(&lua,lua.load("return 42").into_function().unwrap(),MultiValue::new(),TaskPolicy::default()).unwrap();
        let report=step_interactive(&lua,&scheduler,Duration::from_millis(20));
        assert!(report.errors.is_empty());
        assert!(matches!(take_outcome(&scheduler,&first),Some(TaskOutcome::Completed(_))));
        assert!(take_outcome(&scheduler,&second).is_none());
        lua.load("assert(background==0)").exec().unwrap();
        let report=step_interactive(&lua,&scheduler,Duration::from_millis(20));
        assert!(report.errors.is_empty());
        assert!(matches!(take_outcome(&scheduler,&second),Some(TaskOutcome::Completed(_))));
        let report=step(&lua,&scheduler,Instant::now(),Duration::from_millis(20));
        assert!(report.errors.is_empty());
        lua.load("assert(background==20)").exec().unwrap();
    }

    #[test]
    fn interactive_cpu_jobs_rotate_across_repeated_preemptions() {
        let lua = Lua::new();
        let scheduler = Rc::new(RefCell::new(Scheduler::new()));
        install(&lua, &scheduler).unwrap();
        lua.globals()
            .set(
                "slow_tick",
                lua.create_function(|_, ()| {
                    std::thread::sleep(Duration::from_millis(1));
                    Ok(())
                })
                .unwrap(),
            )
            .unwrap();
        let first = enqueue_with_policy(
            &lua,
            lua.load("for _=1,40 do slow_tick() end; return 'first'")
                .into_function()
                .unwrap(),
            MultiValue::new(),
            TaskPolicy::default(),
        )
        .unwrap();
        let second = enqueue_with_policy(
            &lua,
            lua.load("for _=1,40 do slow_tick() end; return 'second'")
                .into_function()
                .unwrap(),
            MultiValue::new(),
            TaskPolicy::default(),
        )
        .unwrap();

        let first_slice = step_interactive(&lua, &scheduler, Duration::from_millis(5));
        assert!(first_slice.errors.is_empty(), "{:?}", first_slice.errors);
        assert!(first_slice.preempted > 0);
        let first_key = thread_key(&first);
        let second_key = thread_key(&second);
        assert_eq!(scheduler.borrow().diagnostics[&first_key].resumes, 1);
        assert_eq!(scheduler.borrow().diagnostics[&second_key].resumes, 0);

        let second_slice = step_interactive(&lua, &scheduler, Duration::from_millis(5));
        assert!(second_slice.errors.is_empty(), "{:?}", second_slice.errors);
        assert!(second_slice.preempted > 0);
        let state = scheduler.borrow();
        assert_eq!(state.diagnostics[&first_key].resumes, 1);
        assert_eq!(state.diagnostics[&second_key].resumes, 1);
        assert!(!state.outcomes.contains_key(&first_key));
        assert!(!state.outcomes.contains_key(&second_key));
    }

    #[test]
    fn targeted_resume_defers_due_sleepers_to_the_next_ordinary_step_in_order() {
        let lua = Lua::new();
        let scheduler = Rc::new(RefCell::new(Scheduler::new()));
        install(&lua, &scheduler).unwrap();
        lua.load("order={}").exec().unwrap();

        for label in ["first", "second"] {
            let source = format!(
                "task.wait(60); table.insert(order, '{label}')"
            );
            enqueue_with_policy(
                &lua,
                lua.load(source).into_function().unwrap(),
                MultiValue::new(),
                TaskPolicy::default(),
            )
            .unwrap();
        }

        let first_step = step(&lua, &scheduler, Instant::now(), Duration::from_millis(20));
        assert!(first_step.errors.is_empty(), "{:?}", first_step.errors);
        assert_eq!(first_step.sleeping, 2);

        // Make both sleepers due without waiting. They stay in their original
        // sequence so the ordinary pump must resume them in that order.
        let due = Instant::now() - Duration::from_millis(1);
        {
            let mut state = scheduler.borrow_mut();
            for item in &mut state.sleeping {
                item.due = Some(due);
            }
            state.recompute_next_wake_at();
        }

        let interactive = enqueue_with_policy(
            &lua,
            lua.load("table.insert(order, 'interactive')").into_function().unwrap(),
            MultiValue::new(),
            TaskPolicy::default(),
        )
        .unwrap();
        let targeted = step_interactive(&lua, &scheduler, Duration::from_millis(20));
        assert!(targeted.errors.is_empty(), "{:?}", targeted.errors);
        assert!(matches!(
            take_outcome(&scheduler, &interactive),
            Some(TaskOutcome::Completed(_))
        ));
        assert_eq!(targeted.sleeping, 2, "targeted resume must leave sleepers queued");
        assert_eq!(lua.load("table.concat(order, ',')").eval::<String>().unwrap(), "interactive");

        let ordinary = step(
            &lua,
            &scheduler,
            Instant::now() + Duration::from_secs(1),
            Duration::from_millis(20),
        );
        assert!(ordinary.errors.is_empty(), "{:?}", ordinary.errors);
        assert_eq!(ordinary.sleeping, 0);
        assert_eq!(
            lua.load("table.concat(order, ',')").eval::<String>().unwrap(),
            "interactive,first,second"
        );
    }

    #[test]
    fn preempted_callback_continuation_keeps_its_fifo_position() {
        let lua = Lua::new();
        let scheduler = Rc::new(RefCell::new(Scheduler::new()));
        install(&lua, &scheduler).unwrap();
        lua.load("order={}").exec().unwrap();
        lua.globals()
            .set(
                "slow_tick",
                lua.create_function(|_, ()| {
                    std::thread::sleep(Duration::from_millis(1));
                    Ok(())
                })
                .unwrap(),
            )
            .unwrap();

        enqueue_with_policy(
            &lua,
            lua.load("for _=1,12 do slow_tick() end; table.insert(order,'first')")
                .into_function()
                .unwrap(),
            MultiValue::new(),
            TaskPolicy::new(Duration::from_millis(5), Duration::from_secs(2), true).unwrap(),
        )
        .unwrap();
        enqueue_with_policy(
            &lua,
            lua.load("table.insert(order,'second')").into_function().unwrap(),
            MultiValue::new(),
            TaskPolicy::default(),
        )
        .unwrap();

        let mut preemptions = 0;
        for _ in 0..40 {
            let report = step(&lua, &scheduler, Instant::now(), Duration::from_millis(5));
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            preemptions += report.preempted;
            if lua
                .load("#order")
                .eval::<usize>()
                .unwrap()
                == 2
            {
                break;
            }
        }
        assert!(preemptions > 0, "the slow callback must cross a VM preemption");
        assert_eq!(
            lua.load("table.concat(order, ',')").eval::<String>().unwrap(),
            "first,second"
        );
    }

    #[test]
    fn interactive_pump_keeps_emitted_callback_ahead_of_job_resumed_after_wait() {
        let lua = Lua::new();
        let scheduler = Rc::new(RefCell::new(Scheduler::new()));
        install(&lua, &scheduler).unwrap();
        lua.load("events={}").exec().unwrap();
        lua.globals()
            .set(
                "slow_tick",
                lua.create_function(|_, ()| {
                    std::thread::sleep(Duration::from_millis(1));
                    Ok(())
                })
                .unwrap(),
            )
            .unwrap();
        let job = enqueue_with_policy(
            &lua,
            lua.load(
                "task.defer(function() table.insert(events,'callback') end); task.wait(0); for _=1,40 do slow_tick() end; return table.concat(events,',')",
            )
            .into_function()
            .unwrap(),
            MultiValue::new(),
            TaskPolicy::default(),
        )
        .unwrap();

        let first = step_interactive(&lua, &scheduler, Duration::from_millis(20));
        assert!(first.errors.is_empty(), "{:?}", first.errors);
        assert_eq!(first.sleeping, 1);
        assert_eq!(first.ready, 1, "the emitted callback remains queued");

        // Let an earlier ordinary phase wake the job without running it, as
        // happens when a frame's execution budget is exhausted.
        let wake = step(
            &lua,
            &scheduler,
            Instant::now() + Duration::from_millis(1),
            Duration::ZERO,
        );
        assert_eq!(wake.ready, 2);
        let reserved = step_interactive(&lua, &scheduler, Duration::from_millis(20));
        assert_eq!(reserved.resumed, 0, "a post-wait job must not jump its callback");
        assert_eq!(lua.load("#events").eval::<usize>().unwrap(), 0);

        let ordinary = step(&lua, &scheduler, Instant::now(), Duration::from_millis(20));
        assert!(ordinary.errors.is_empty(), "{:?}", ordinary.errors);
        assert!(ordinary.preempted > 0, "the resumed result job must hit a VM deadline");
        assert!(take_outcome(&scheduler, &job).is_none());
        assert!(scheduler.borrow().tasks[&thread_key(&job)].interactive_eligible);

        let mut completed = false;
        for _ in 0..20 {
            let reserved = step_interactive(&lua, &scheduler, Duration::from_millis(20));
            assert!(reserved.errors.is_empty(), "{:?}", reserved.errors);
            if matches!(take_outcome(&scheduler, &job), Some(TaskOutcome::Completed(_))) {
                completed = true;
                break;
            }
        }
        assert!(completed, "the job should finish through reserved preemption slices");
        assert_eq!(
            lua.load("table.concat(events, ',')").eval::<String>().unwrap(),
            "callback"
        );
    }

    #[test]
    fn diagnostic_churn_evicts_completed_rows_before_active_jobs() {
        let lua = Lua::new();
        let scheduler = Rc::new(RefCell::new(Scheduler::new()));
        install(&lua, &scheduler).unwrap();
        let long_running = enqueue_with_policy(
            &lua,
            lua.load("task.wait(60)").into_function().unwrap(),
            MultiValue::new(),
            TaskPolicy::default(),
        )
        .unwrap();
        let started = step(&lua, &scheduler, Instant::now(), Duration::from_millis(20));
        assert!(started.errors.is_empty(), "{:?}", started.errors);
        assert_eq!(started.sleeping, 1);
        let long_key = thread_key(&long_running);

        let callback = lua.load("return 1").into_function().unwrap();
        let mut retained_threads = Vec::new();
        for batch_size in [MAX_PENDING / 2, MAX_PENDING / 2, 64] {
            for _ in 0..batch_size {
                retained_threads.push(
                    enqueue(&lua, callback.clone(), MultiValue::new()).unwrap(),
                );
            }
            for _ in 0..16 {
                if scheduler.borrow().ready.is_empty() {
                    break;
                }
                let report = step(&lua, &scheduler, Instant::now(), Duration::from_millis(250));
                assert!(report.errors.is_empty(), "{:?}", report.errors);
            }
            assert!(scheduler.borrow().ready.is_empty(), "queued callbacks should drain");
            let state = scheduler.borrow();
            assert_eq!(state.tasks.len(), 1, "only the waiting long job stays active");
            assert_eq!(state.diagnostics[&long_key].resumes, 1);
        }

        let state = scheduler.borrow();
        // The last MAX_PENDING finished tasks' rows, plus every active task's.
        assert_eq!(state.diagnostic_order.len(), MAX_PENDING);
        assert_eq!(state.diagnostics.len(), MAX_PENDING + 1);
        assert!(state.diagnostics.contains_key(&long_key));
        assert_eq!(state.diagnostics[&long_key].yields, 1);
        assert!(retained_threads.len() > MAX_PENDING, "keep thread pointers unique during churn");
    }

    #[test]
    fn reusing_a_completed_thread_key_discards_stale_diagnostics_and_outcomes() {
        let lua = Lua::new();
        let thread = callback_thread(&lua);
        let key = thread_key(&thread);
        let mut scheduler = Scheduler::new();
        scheduler.diagnostics.insert(key, TaskDiagnostics {
            state: Some(TaskStateKind::Completed),
            resumes: 9,
            yields: 3,
            slice_interruptions: 5,
            execution_ms: 41.0,
            finished: 7,
        });
        scheduler.diagnostic_order.push_back((key, 7));
        scheduler.outcomes.insert(key, TaskOutcome::Cancelled);
        scheduler.outcome_order.push_back(key);

        scheduler.clear_stale_task_records(key);

        assert!(!scheduler.diagnostics.contains_key(&key));
        // Its order entry is left behind and skipped when it comes up.
        assert!(!scheduler.outcomes.contains_key(&key));
        assert!(!scheduler.outcome_order.contains(&key));
    }

    #[test]
    fn idle_steps_skip_scanning_future_sleepers_in_o1_until_next_wake_at() {
        let lua = Lua::new();
        let scheduler = Rc::new(RefCell::new(Scheduler::new()));
        install(&lua, &scheduler).unwrap();
        lua.load(
            r#"
            order = {}
            early = task.delay(30, function() table.insert(order, 'delay30') end)
            cancelled = task.delay(10, function() table.insert(order, 'cancelled10') end)
            late = task.spawn(function() task.wait(60); table.insert(order, 'wait60') end)
        "#,
        )
        .exec()
        .unwrap();

        let started = Instant::now();
        let boot = step(&lua, &scheduler, started, Duration::from_millis(20));
        assert!(boot.errors.is_empty());
        assert_eq!(boot.sleeping, 3);
        assert_eq!(scheduler.borrow().wake_scans, 0);

        // Cancelling the earliest sleeper must advance next_wake_at to the 30s sleeper.
        let earliest_before = scheduler.borrow().next_wake_at.unwrap();
        lua.load("task.cancel(cancelled)").exec().unwrap();
        let earliest_after = scheduler.borrow().next_wake_at.unwrap();
        assert!(earliest_after > earliest_before);
        assert_eq!(scheduler.borrow().sleeping.len(), 2);

        for tick in 1..=64 {
            let report = step(
                &lua,
                &scheduler,
                started + Duration::from_millis(tick * 100),
                Duration::from_millis(20),
            );
            assert!(report.errors.is_empty());
            assert_eq!(report.resumed, 0);
            assert_eq!(report.sleeping, 2);
        }
        assert_eq!(
            scheduler.borrow().wake_scans,
            0,
            "idle steps before next_wake_at must skip scanning sleepers in O(1)"
        );

        let wake_30 = step(
            &lua,
            &scheduler,
            started + Duration::from_secs(35),
            Duration::from_millis(20),
        );
        assert!(wake_30.errors.is_empty());
        assert_eq!(wake_30.sleeping, 1);
        assert_eq!(scheduler.borrow().wake_scans, 1);
        assert_eq!(
            lua.load("table.concat(order, ',')").eval::<String>().unwrap(),
            "delay30"
        );

        for tick in 1..=16 {
            let report = step(
                &lua,
                &scheduler,
                started + Duration::from_secs(35) + Duration::from_millis(tick * 100),
                Duration::from_millis(20),
            );
            assert!(report.errors.is_empty());
            assert_eq!(report.resumed, 0);
        }
        assert_eq!(
            scheduler.borrow().wake_scans,
            1,
            "updated next_wake_at must skip scanning remaining 60s sleeper"
        );

        let wake_60 = step(
            &lua,
            &scheduler,
            started + Duration::from_secs(65),
            Duration::from_millis(20),
        );
        assert!(wake_60.errors.is_empty());
        assert_eq!(wake_60.sleeping, 0);
        assert_eq!(scheduler.borrow().next_wake_at, None);
        assert_eq!(scheduler.borrow().wake_scans, 2);
        assert_eq!(
            lua.load("table.concat(order, ',')").eval::<String>().unwrap(),
            "delay30,wait60"
        );
    }

    #[test]
    fn task_owner_arc_str_is_shared_across_empty_and_child_tasks() {
        assert!(
            std::mem::size_of::<TaskState>() <= 120,
            "TaskState grew unexpectedly to {} bytes",
            std::mem::size_of::<TaskState>()
        );
        let lua = Lua::new();
        let scheduler = Rc::new(RefCell::new(Scheduler::new()));
        install(&lua, &scheduler).unwrap();

        let unowned_a = enqueue(
            &lua,
            lua.load("task.wait(60)").into_function().unwrap(),
            MultiValue::new(),
        )
        .unwrap();
        let unowned_b = enqueue(
            &lua,
            lua.load("task.wait(60)").into_function().unwrap(),
            MultiValue::new(),
        )
        .unwrap();
        let parent = enqueue_owned(
            &lua,
            lua.load(
                r#"
                child_spawn = task.spawn(function() task.wait(60) end)
                child_delay = task.delay(60, function() end)
                task.wait(60)
            "#,
            )
            .into_function()
            .unwrap(),
            MultiValue::new(),
            "script:shared-owner".into(),
        )
        .unwrap();

        let report = step(&lua, &scheduler, Instant::now(), Duration::from_millis(20));
        assert!(report.errors.is_empty());
        let child_spawn: Thread = lua.globals().get("child_spawn").unwrap();
        let child_delay: Thread = lua.globals().get("child_delay").unwrap();

        let state = scheduler.borrow();
        let empty = empty_owner();
        assert!(Arc::ptr_eq(&state.tasks[&thread_key(&unowned_a)].owner, &empty));
        assert!(Arc::ptr_eq(&state.tasks[&thread_key(&unowned_b)].owner, &empty));
        let parent_owner = &state.tasks[&thread_key(&parent)].owner;
        assert_eq!(parent_owner.as_ref(), "script:shared-owner");
        assert!(Arc::ptr_eq(
            parent_owner,
            &state.tasks[&thread_key(&child_spawn)].owner
        ));
        assert!(Arc::ptr_eq(
            parent_owner,
            &state.tasks[&thread_key(&child_delay)].owner
        ));
    }

    #[test]
    fn completed_task_burst_shrinks_scheduler_queue_and_map_capacities() {
        let lua = Lua::new();
        let scheduler = Rc::new(RefCell::new(Scheduler::new()));
        install(&lua, &scheduler).unwrap();

        let quick = lua.load("return 7").into_function().unwrap();
        let sleeper = lua.load("task.wait(0)").into_function().unwrap();
        let mut outcome_threads = Vec::with_capacity(512);
        let mut burst_keys = Vec::with_capacity(1536);

        for _ in 0..512 {
            let t = enqueue_with_policy(&lua, quick.clone(), MultiValue::new(), TaskPolicy::default())
                .unwrap();
            burst_keys.push(thread_key(&t));
            outcome_threads.push(t);
        }
        for _ in 0..1024 {
            let t = enqueue(&lua, sleeper.clone(), MultiValue::new()).unwrap();
            burst_keys.push(thread_key(&t));
        }
        {
            let state = scheduler.borrow();
            assert!(state.tasks.capacity() >= 1536);
            assert!(state.ready.capacity() >= 1536);
            assert!(state.diagnostics.capacity() >= 1536);
        }

        let started = Instant::now();
        let first = step(&lua, &scheduler, started, Duration::from_millis(250));
        assert!(first.errors.is_empty());
        assert_eq!(first.sleeping, 1024);
        assert!(scheduler.borrow().sleeping.capacity() >= 1024);
        assert!(scheduler.borrow().outcomes.capacity() >= 512);

        let second = step(
            &lua,
            &scheduler,
            Instant::now() + Duration::from_millis(10),
            Duration::from_millis(250),
        );
        assert!(second.errors.is_empty());
        assert_eq!(second.ready, 0);
        assert_eq!(second.sleeping, 0);

        for thread in &outcome_threads {
            assert!(matches!(
                take_outcome(&scheduler, thread),
                Some(TaskOutcome::Completed(_))
            ));
        }

        {
            let mut state = scheduler.borrow_mut();
            for key in burst_keys {
                state.clear_stale_task_records(key);
            }
        }

        let state = scheduler.borrow();
        assert_eq!(state.tasks.len(), 0);
        assert!(state.tasks.capacity() <= 128, "tasks cap={}", state.tasks.capacity());
        assert!(state.ready.capacity() <= 128, "ready cap={}", state.ready.capacity());
        assert!(
            state.sleeping.capacity() <= 128,
            "sleeping cap={}",
            state.sleeping.capacity()
        );
        assert!(
            state.outcomes.capacity() <= 128,
            "outcomes cap={}",
            state.outcomes.capacity()
        );
        assert!(
            state.outcome_order.capacity() <= 128,
            "outcome_order cap={}",
            state.outcome_order.capacity()
        );
        assert!(
            state.diagnostics.capacity() <= 128,
            "diagnostics cap={}",
            state.diagnostics.capacity()
        );
        assert!(
            state.diagnostic_order.capacity() <= 128,
            "diagnostic_order cap={}",
            state.diagnostic_order.capacity()
        );
    }
}

#[cfg(test)]
mod repeated_preemption_progress_tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc, sync::{Arc, atomic::{AtomicUsize, Ordering}}, thread, time::Duration};

    fn preempt_until_complete(lua: &Lua, scheduler: &SchedulerRef, source: &str) -> (usize, MultiValue) {
        let function = lua.load(source).into_function().unwrap();
        let thread = enqueue_with_policy(
            lua, function, MultiValue::new(),
            TaskPolicy::new(Duration::from_millis(5), Duration::from_secs(2), true).unwrap(),
        ).unwrap();
        let mut preemptions = 0;
        for _ in 0..100 {
            let report = step(lua, scheduler, Instant::now(), Duration::from_millis(5));
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            preemptions += report.preempted;
            if let Some(TaskOutcome::Completed(values)) = take_outcome(scheduler, &thread) {
                return (preemptions, values);
            }
            assert!(thread.is_resumable(), "task stopped without a retained outcome");
        }
        panic!("deterministic callback loop did not finish after repeated scheduler slices")
    }

    fn setup() -> (Lua, SchedulerRef, Arc<AtomicUsize>) {
        let lua = Lua::new();
        let scheduler = Rc::new(RefCell::new(Scheduler::new()));
        install(&lua, &scheduler).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        lua.globals().set("native_tick", lua.create_function(move |_, ()| {
            thread::sleep(Duration::from_millis(1));
            observed.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }).unwrap()).unwrap();
        (lua, scheduler, calls)
    }

    #[test]
    fn repeated_deadlines_resume_the_same_loop_and_preserve_native_side_effects() {
        let (lua, scheduler, calls) = setup();
        let (preemptions, values) = preempt_until_complete(&lua, &scheduler, r#"
            local sum=0
            for i=1,16 do native_tick(); sum+=i end
            return sum
        "#);
        assert!(preemptions >= 2, "loop only experienced {preemptions} preemptions");
        assert_eq!(calls.load(Ordering::Relaxed), 16);
        assert_eq!(values.front().and_then(Value::as_integer), Some(136));
    }

    #[test]
    fn repeated_deadlines_propagate_through_coroutine_wrap_without_replaying_callbacks() {
        let (lua, scheduler, calls) = setup();
        let (preemptions, values) = preempt_until_complete(&lua, &scheduler, r#"
            local wrapped=coroutine.wrap(function()
                local sum=0
                for i=1,16 do native_tick(); sum+=i end
                return sum
            end)
            return wrapped()
        "#);
        assert!(preemptions >= 2, "wrapped loop only experienced {preemptions} preemptions");
        assert_eq!(calls.load(Ordering::Relaxed), 16);
        assert_eq!(values.front().and_then(Value::as_integer), Some(136));
    }
}

fn inherit_thread_globals(lua: &Lua, creator: &Thread, thread: &Thread) -> Result<()> {
    unsafe {
        lua.exec_raw::<()>((creator, thread), |state| {
            let thread_slot = mlua::ffi::lua_gettop(state);
            mlua::ffi::lua_getfenv(state, thread_slot - 1);
            if mlua::ffi::lua_istable(state, -1) != 0 {
                mlua::ffi::lua_setfenv(state, thread_slot);
            }
            mlua::ffi::lua_settop(state, thread_slot - 2);
        })
    }
}

/// The function a legacy spawn/delay thread runs: the callback itself, or for
/// any other value a function that fails the way calling that value does.
fn legacy_callback(lua: &Lua, callback: Value) -> Result<Function> {
    if let Value::Function(function) = callback {
        return Ok(function);
    }
    let message = format!("attempt to call a {} value", super::world::luau_typeof(lua, &callback));
    lua.create_function(move |_, _: MultiValue| -> Result<()> {
        Err(mlua::Error::RuntimeError(message.clone()))
    })
}

#[cfg(test)]
mod parallel_luau_tests {
    use super::*;

    #[test]
    fn desynchronize_synchronize_and_isparallel_track_per_thread_state() {
        let lua = Lua::new();
        let scheduler = Rc::new(RefCell::new(Scheduler::new()));
        install(&lua, &scheduler).unwrap();
        super::super::closures::install(&lua).unwrap();

        // Main / untracked coroutine and closure marker checks
        let initial_ok: bool = lua
            .load(
                r#"
                assert(isexecutorclosure(isparallel))
                assert(not isexecutorclosure(task.desynchronize))
                assert(not isexecutorclosure(task.synchronize))
                assert(isparallel() == false)
                task.desynchronize()
                assert(isparallel() == true)
                task.synchronize()
                assert(isparallel() == false)

                local co = coroutine.create(function()
                    local s0 = isparallel()
                    task.desynchronize()
                    local s1 = isparallel()
                    coroutine.yield(s0, s1)
                    local s2 = isparallel()
                    task.synchronize()
                    return s2, isparallel()
                end)
                local ok1, c0, c1 = coroutine.resume(co)
                assert(ok1 and c0 == false and c1 == true)
                -- Main thread stays synchronized while child coroutine is desynchronized
                assert(isparallel() == false)
                local ok2, c2, c3 = coroutine.resume(co)
                assert(ok2 and c2 == true and c3 == false)
                return true
            "#,
            )
            .eval()
            .unwrap();
        assert!(initial_ok);

        // Managed task.spawn coroutines preserve parallel state across task.wait() independently
        lua.load(
            r#"
            parallel_trace = {}
            task.spawn(function()
                table.insert(parallel_trace, "a0:" .. tostring(isparallel()))
                task.desynchronize()
                table.insert(parallel_trace, "a1:" .. tostring(isparallel()))
                task.wait(0)
                table.insert(parallel_trace, "a2:" .. tostring(isparallel()))
                task.synchronize()
                table.insert(parallel_trace, "a3:" .. tostring(isparallel()))
            end)
            task.spawn(function()
                table.insert(parallel_trace, "b0:" .. tostring(isparallel()))
                task.wait(0)
                table.insert(parallel_trace, "b1:" .. tostring(isparallel()))
            end)
        "#,
        )
        .exec()
        .unwrap();

        let r1 = step(&lua, &scheduler, Instant::now(), Duration::from_millis(20));
        assert!(r1.errors.is_empty(), "{:?}", r1.errors);
        let r2 = step(
            &lua,
            &scheduler,
            Instant::now() + Duration::from_millis(10),
            Duration::from_millis(20),
        );
        assert!(r2.errors.is_empty(), "{:?}", r2.errors);
        assert_eq!(
            lua.load("return table.concat(parallel_trace, ',')")
                .eval::<String>()
                .unwrap(),
            "a0:false,a1:true,b0:false,a2:true,a3:false,b1:false"
        );
    }
}
