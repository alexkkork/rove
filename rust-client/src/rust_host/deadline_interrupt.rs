//! A scoped deadline hook through the official Luau callback API.
//!
//! No Lua values or user callbacks run here. Keeping the hot path this small
//! avoids mlua's general callback/error machinery on every loop backedge.

use mlua::{ffi, Lua, Result, Table};
use std::{cell::Cell, ptr, time::Instant};

type Interrupt = Option<unsafe extern "C-unwind" fn(*mut ffi::lua_State, i32)>;

unsafe extern "C" {
    /// Nonzero while a coroutine runs under a thread that cannot yield.
    fn rove_vm_preempt_held() -> std::os::raw::c_int;
    /// Interrupt points the VM itself skips before calling the hook again.
    fn rove_vm_set_interrupt_countdown(state: *mut ffi::lua_State, count: std::os::raw::c_int);
    /// "chunk:line" of the innermost running Lua function.
    fn rove_vm_sample_location(
        state: *mut ffi::lua_State,
        out: *mut std::os::raw::c_char,
        cap: std::os::raw::c_int,
    ) -> std::os::raw::c_int;
}

thread_local! {
    /// Where running scripts were found, sampled about once per millisecond
    /// of script time: the session reports the hottest lines.
    static HOT_LINES: std::cell::RefCell<std::collections::HashMap<String, u32>> = Default::default();
    static LAST_SAMPLE: Cell<Option<Instant>> = const { Cell::new(None) };
}

fn sample(state: *mut ffi::lua_State, now: Instant) {
    if LAST_SAMPLE.with(Cell::get).is_some_and(|last| now.duration_since(last) < std::time::Duration::from_millis(1)) {
        return;
    }
    LAST_SAMPLE.with(|last| last.set(Some(now)));
    let mut buf = [0 as std::os::raw::c_char; 160];
    if unsafe { rove_vm_sample_location(state, buf.as_mut_ptr(), buf.len() as _) } == 0 {
        return;
    }
    let text = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().into_owned();
    HOT_LINES.with(|lines| {
        let mut lines = lines.borrow_mut();
        let known = lines.len();
        match lines.get_mut(&text) {
            Some(count) => *count += 1,
            None if known < 4096 => {
                lines.insert(text, 1);
            }
            None => {}
        }
    });
}

/// The `n` most sampled script lines on this thread, with their sample counts
/// (about one per millisecond of script time).
pub(super) fn hot_lines(n: usize) -> Vec<(String, u32)> {
    HOT_LINES.with(|lines| {
        let mut all: Vec<(String, u32)> = lines.borrow().iter().map(|(k, v)| (k.clone(), *v)).collect();
        all.sort_by(|a, b| b.1.cmp(&a.1));
        all.truncate(n);
        all
    })
}

pub(super) const MARKER_KEY: &str = "__rove_host_deadline_interrupt";
const MARKER_KEY_C: &[u8] = b"__rove_host_deadline_interrupt";

struct Budget {
    callbacks: *mut ffi::lua_Callbacks,
    /// The VM's main thread, for the interrupt countdown.
    main_state: *mut ffi::lua_State,
    deadline: Cell<Instant>,
    hard_deadline: Instant,
    preempted: Cell<bool>,
    aborted: Cell<bool>,
    /// Current interval between clock reads, and when the clock was last read.
    stride: Cell<u32>,
    last_read: Cell<Instant>,
}

/// Luau calls the interrupt on every loop iteration and call. Reading the
/// clock each time made tight loops ~20x slower than Luau (Luraph's unpacker
/// ran past the 10 s budget). The interval adapts: it doubles (up to 256)
/// while checks come faster than 50 us apart and halves when they don't, so
/// loops around slow native calls still see every deadline.
const MAX_STRIDE: u32 = 256;
const FAST_GAP: std::time::Duration = std::time::Duration::from_micros(50);

thread_local! {
    // A scheduler resume is synchronous on its VM's owner thread. Nested
    // resumes save/restore this slot, and the Box keeps its address stable.
    static ACTIVE: Cell<*const Budget> = const { Cell::new(ptr::null()) };
}

unsafe extern "C-unwind" fn interrupt(state: *mut ffi::lua_State, gc: i32) {
    if gc >= 0 {
        return; // Luau GC callbacks cannot yield.
    }
    let budget = ACTIVE.with(Cell::get);
    if budget.is_null() {
        return;
    }
    // Match this exact VM, including its child coroutines; another VM on the
    // same OS thread must never consume the active VM's budget.
    let budget = unsafe { &*budget };
    if unsafe { ffi::lua_callbacks(state) } != budget.callbacks {
        return;
    }
    // The VM counts the interval itself (it calls here only when the count
    // set below runs out), so a loop iteration costs no call in between.
    let now = Instant::now();
    sample(state, now);
    let stride = budget.stride.get();
    let stride = if now.duration_since(budget.last_read.get()) < FAST_GAP {
        (stride * 2).min(MAX_STRIDE)
    } else {
        (stride / 2).max(1)
    };
    budget.stride.set(stride);
    unsafe { rove_vm_set_interrupt_countdown(state, stride as _) };
    budget.last_read.set(now);
    if now >= budget.deadline.get() {
        if unsafe { ffi::lua_isyieldable(state) } != 0
            && unsafe { rove_vm_preempt_held() } == 0
            && unsafe { ffi::lua_checkstack(state, 2) } != 0
        {
            budget.preempted.set(true);
            unsafe {
                // A normal Lua yield is deliberately distinguishable from
                // Luau's debug-break status through public coroutine APIs.
                // The host wrapper recognizes this private table marker and
                // propagates the preemption to the scheduler boundary.
                ffi::lua_pushlstring(state, MARKER_KEY_C.as_ptr().cast(), MARKER_KEY_C.len());
                ffi::lua_rawget(state, ffi::LUA_REGISTRYINDEX);
                ffi::lua_yield(state, 1);
            }
        } else if now < budget.hard_deadline {
            // Not at a yieldable point (an __index helper under a method
            // lookup, a native callback): check again at the very next
            // interrupt, so the thread is preempted at the first point that
            // can yield. A whole stride later (up to 256 interrupts) the hard
            // deadline, a few milliseconds on, may have passed and the thread
            // would be ended instead.
            unsafe { rove_vm_set_interrupt_countdown(state, 1) };
        } else {
            // A Lua callback inside a non-yieldable native operation (such as
            // table.sort) cannot be resumed later. End it through Luau's
            // protected error boundary instead of letting it hang the owner.
            budget.aborted.set(true);
            unsafe {
                ffi::lua_pushliteral(
                    state,
                    c"local Luau task exceeded its execution budget in a non-yieldable callback",
                );
                ffi::lua_error(state);
            }
        }
    }
}

/// Ends the running task's slice at its next interrupt point, as if its time
/// budget had run out: the task yields to the scheduler (when it can) and
/// resumes in a later frame. For a host that needs the frame to finish before
/// it can take more work (a full mutation journal).
pub(super) fn request_preemption() {
    let budget = ACTIVE.with(Cell::get);
    if budget.is_null() {
        return;
    }
    let budget = unsafe { &*budget };
    budget.deadline.set(Instant::now());
    unsafe { rove_vm_set_interrupt_countdown(budget.main_state, 1) };
}

pub(super) struct DeadlineInterrupt {
    budget: Box<Budget>,
    previous: Interrupt,
    previous_active: *const Budget,
    /// The VM's main thread, which lives as long as the VM.
    main_state: *mut ffi::lua_State,
}

pub(super) fn marker(lua: &Lua) -> Result<Table> {
    if let Ok(marker) = lua.named_registry_value::<Table>(MARKER_KEY) {
        return Ok(marker);
    }
    let marker = lua.create_table()?;
    lua.set_named_registry_value(MARKER_KEY, marker.clone())?;
    Ok(marker)
}

impl DeadlineInterrupt {
    pub(super) fn new(lua: &Lua, deadline: Instant, hard_deadline: Instant) -> Result<Self> {
        let _marker = marker(lua)?;
        let mut callbacks = ptr::null_mut();
        let mut main_state = ptr::null_mut();
        // exec_raw enters mlua's protected boundary only once per resume.
        unsafe {
            lua.exec_raw::<()>((), |state| {
                callbacks = ffi::lua_callbacks(state);
                main_state = ffi::lua_mainthread(state);
                // The first interrupt point reads the clock.
                rove_vm_set_interrupt_countdown(state, 0);
            })?;
        }
        let budget = Box::new(Budget {
            callbacks,
            main_state,
            deadline: Cell::new(deadline),
            hard_deadline: hard_deadline.max(deadline),
            preempted: Cell::new(false),
            aborted: Cell::new(false),
            stride: Cell::new(1),
            last_read: Cell::new(Instant::now()),
        });
        let previous = unsafe { (*callbacks).interrupt };
        let previous_active = ACTIVE.with(|active| active.replace(&*budget));
        unsafe {
            (*callbacks).interrupt = Some(interrupt);
        }
        Ok(Self {
            budget,
            previous,
            previous_active,
            main_state,
        })
    }

    pub(super) fn preempted(&self) -> bool {
        self.budget.preempted.get()
    }

    pub(super) fn aborted(&self) -> bool {
        self.budget.aborted.get()
    }
}

impl Drop for DeadlineInterrupt {
    fn drop(&mut self) {
        // The caller keeps the Lua owner alive for the whole resume scope.
        // Restore before dropping the Box so no callback retains its address.
        unsafe {
            (*self.budget.callbacks).interrupt = self.previous;
        }
        ACTIVE.with(|active| active.set(self.previous_active));
        // Whatever hook runs next (an outer budget, another interrupt user)
        // is called at the very next interrupt point.
        unsafe { rove_vm_set_interrupt_countdown(self.main_state, 0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlua::{MultiValue, VmState};
    use std::{
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        time::Duration,
    };

    #[test]
    fn deadline_yields_real_coroutine_and_restores_previous_hook() {
        let lua = Lua::new();
        let observed = Arc::new(AtomicUsize::new(0));
        let count = observed.clone();
        lua.set_interrupt(move |_| {
            count.fetch_add(1, Ordering::Relaxed);
            Ok(VmState::Continue)
        });
        let function = lua.load("while true do end").into_function().unwrap();
        let thread = lua.create_thread(function).unwrap();
        let deadline = Instant::now() + Duration::from_millis(2);
        let hook = DeadlineInterrupt::new(&lua, deadline, deadline).unwrap();
        thread.resume::<MultiValue>(()).unwrap();
        assert!(hook.preempted() && thread.is_resumable());
        drop(hook);
        let before = observed.load(Ordering::Relaxed);
        lua.load("local n=0; for i=1,100 do n+=i end; return n")
            .exec()
            .unwrap();
        assert!(observed.load(Ordering::Relaxed) > before);
    }

    #[test]
    fn nested_vm_deadlines_restore_the_outer_vm_hook_context() {
        let outer = Lua::new();
        let inner = Lua::new();
        let deadline = Instant::now();
        let outer_hook = DeadlineInterrupt::new(&outer, deadline, deadline).unwrap();
        {
            let deadline = Instant::now() + Duration::from_secs(1);
            let _inner_hook = DeadlineInterrupt::new(&inner, deadline, deadline).unwrap();
            assert_eq!(inner.load("return 42").eval::<i32>().unwrap(), 42);
        }
        let thread = outer
            .create_thread(outer.load("while true do end").into_function().unwrap())
            .unwrap();
        thread.resume::<MultiValue>(()).unwrap();
        assert!(outer_hook.preempted());
    }

    #[test]
    fn non_yieldable_lua_comparator_times_out_and_leaves_vm_usable() {
        let lua = Lua::new();
        let function = lua
            .load("table.sort({2,1}, function() while true do end end)")
            .into_function()
            .unwrap();
        let thread = lua.create_thread(function).unwrap();
        let deadline = Instant::now() + Duration::from_millis(2);
        let hook = DeadlineInterrupt::new(&lua, deadline, deadline).unwrap();
        let error = thread.resume::<MultiValue>(()).unwrap_err();
        assert!(hook.aborted());
        assert!(
            !hook.preempted(),
            "non-yieldable hard abort is not a soft preemption"
        );
        assert!(
            error.to_string().contains("non-yieldable callback"),
            "{error}"
        );
        drop(hook);
        assert_eq!(lua.load("return 6 * 7").eval::<i32>().unwrap(), 42);
    }
}
