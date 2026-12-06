//! Idle-time garbage collection for each Luau VM (root and Actor).
//!
//! Luau's incremental collector only advances when scripts allocate. A VM
//! whose scripts go quiet keeps every object that died since its last cycle,
//! up to the heap goal (twice the live heap), for as long as it stays quiet;
//! a busy one runs each cycle only once the heap has nearly doubled. Between
//! frames, when the frame left time over, this lends the collector a small,
//! bounded share of that spare time to finish a cycle already under way, to
//! start one once the heap has grown a quarter past what the last cycle kept,
//! or to run one when none has run for a while. It is the same incremental
//! work allocation triggers, done earlier; scripts see no difference (Roblox's collector timing is not observable
//! beyond `gcinfo`, which already varies from frame to frame).
//!
//! It also keeps the collector's goal inside the VM's Lua memory cap (see
//! `rove_vm_gc_fit`), so live data past half the cap no longer fails with
//! "not enough memory" while it still fits.
//!
//! Experiments: ROVE_LUAU_IDLE_GC=0, ROVE_LUAU_GC_FIT=0, ROVE_LUAU_GCGOAL,
//! ROVE_LUAU_GCSTEPMUL, ROVE_LUAU_IDLE_GC_START (percent),
//! ROVE_LUAU_IDLE_GC_SHARE (per mille of wall time).

use mlua::Lua;
use std::time::{Duration, Instant};

/// Start an early cycle once the heap is this percentage of what the last
/// cycle kept (Luau's own goal starts one near 200%).
const START_PERCENT: i32 = 125;
/// ...and at least this much above it, so a small VM is left alone.
const START_FLOOR_BYTES: usize = 1 << 20;
/// A VM with no cycle for this long gets one anyway (when it holds at least
/// `START_FLOOR_BYTES`): data can die without the heap growing.
const REVISIT: Duration = Duration::from_secs(20);
/// The collector may use at most this share of wall time (per mille) for
/// idle steps; unused share accrues up to `MAX_SLICE`.
const SHARE_PER_MILLE: u32 = 20;
const MAX_SLICE: Duration = Duration::from_millis(2);
/// Only frames that left at least this much of their budget unused lend time.
const MIN_SPARE: Duration = Duration::from_millis(2);

struct Pacing {
    last: Instant,
    credit: Duration,
}

struct Settings {
    idle: bool,
    fit: bool,
    goal: i32,
    stepmul: i32,
    start_percent: i32,
    share_per_mille: u32,
}

/// Luau's defaults (LUAI_GCGOAL, LUAI_GCSTEPMUL).
const DEFAULT_GOAL: i32 = 200;
const DEFAULT_STEPMUL: i32 = 200;

fn settings() -> &'static Settings {
    static SETTINGS: std::sync::OnceLock<Settings> = std::sync::OnceLock::new();
    SETTINGS.get_or_init(|| {
        let read = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<i64>().ok());
        Settings {
            idle: read("ROVE_LUAU_IDLE_GC") != Some(0),
            fit: read("ROVE_LUAU_GC_FIT") != Some(0),
            goal: read("ROVE_LUAU_GCGOAL").map_or(DEFAULT_GOAL, |v| v.clamp(110, 1000) as i32),
            stepmul: read("ROVE_LUAU_GCSTEPMUL")
                .map_or(DEFAULT_STEPMUL, |v| v.clamp(100, 2000) as i32),
            start_percent: read("ROVE_LUAU_IDLE_GC_START")
                .map_or(START_PERCENT, |v| v.clamp(100, 10_000) as i32),
            share_per_mille: read("ROVE_LUAU_IDLE_GC_SHARE")
                .map_or(SHARE_PER_MILLE, |v| v.clamp(0, 1000) as u32),
        }
    })
}

/// Apply the collector settings to a new VM (root or Actor).
pub(crate) fn configure(lua: &Lua) {
    let settings = settings();
    lua.set_app_data(Pacing {
        last: Instant::now(),
        credit: Duration::ZERO,
    });
    // SAFETY: plain collector parameters on this VM's own state.
    let _ = unsafe {
        lua.exec_raw::<()>((), |state| {
            mlua::ffi::lua_gc(state, mlua::ffi::LUA_GCSETGOAL, settings.goal);
            mlua::ffi::lua_gc(state, mlua::ffi::LUA_GCSETSTEPMUL, settings.stepmul);
        })
    };
}

unsafe extern "C-unwind" {
    fn rove_vm_gc_idle(
        state: *mut mlua::ffi::lua_State,
        budget_seconds: f64,
        start_percent: std::ffi::c_int,
        start_floor_bytes: usize,
        revisit_seconds: f64,
    ) -> std::ffi::c_int;
    fn rove_vm_gc_fit(
        state: *mut mlua::ffi::lua_State,
        limit_bytes: usize,
        allocated_bytes: usize,
        base_goal: std::ffi::c_int,
        base_stepmul: std::ffi::c_int,
    );
}

/// This VM's allocator cap (0: none). mlua has no getter, and setting the
/// cap allocates nothing, so read it by setting it back unchanged.
fn memory_limit(lua: &Lua) -> usize {
    match lua.set_memory_limit(0) {
        Ok(limit) => {
            let _ = lua.set_memory_limit(limit);
            limit
        }
        Err(_) => 0,
    }
}

/// Call between frames with the frame's budget and the time its scripts used.
pub(crate) fn after_frame(lua: &Lua, budget: Duration, used: Duration) {
    let settings = settings();
    if settings.fit {
        fit(lua, settings.goal, settings.stepmul);
    }
    if !settings.idle || settings.share_per_mille == 0 {
        return;
    }
    let now = Instant::now();
    let slice = {
        let Some(mut pacing) = lua.app_data_mut::<Pacing>() else {
            return;
        };
        let earned = now.saturating_duration_since(pacing.last) * settings.share_per_mille / 1000;
        pacing.last = now;
        pacing.credit = (pacing.credit + earned).min(MAX_SLICE);
        let spare = budget.saturating_sub(used);
        if spare < MIN_SPARE {
            return;
        }
        pacing.credit.min(spare / 4)
    };
    if slice.is_zero() {
        return;
    }
    let spent = idle_step(lua, slice, settings.start_percent);
    if let Some(mut pacing) = lua.app_data_mut::<Pacing>() {
        pacing.credit = pacing.credit.saturating_sub(spent);
    }
}

/// Lend the collector up to `slice`; returns the time used.
fn idle_step(lua: &Lua, slice: Duration, start_percent: i32) -> Duration {
    let started = Instant::now();
    // SAFETY: incremental collector steps on this VM's own thread, between
    // frames, with no Lua frames of the host borrowed.
    let _ = unsafe {
        lua.exec_raw::<()>((), |state| {
            rove_vm_gc_idle(
                state,
                slice.as_secs_f64(),
                start_percent,
                START_FLOOR_BYTES,
                REVISIT.as_secs_f64(),
            );
        })
    };
    started.elapsed()
}

/// Fit the collector's goal to this VM's allocator cap (see `rove_vm_gc_fit`).
fn fit(lua: &Lua, goal: i32, stepmul: i32) {
    let limit = memory_limit(lua);
    let allocated = lua.used_memory();
    // SAFETY: plain collector parameters on this VM's own state.
    let _ = unsafe {
        lua.exec_raw::<()>((), |state| {
            rove_vm_gc_fit(state, limit, allocated, goal, stepmul);
        })
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gc_param(lua: &Lua, what: std::ffi::c_int) -> i32 {
        // Setting returns the previous value; put it back.
        unsafe {
            lua.exec_raw::<i32>((), |state| {
                let old = mlua::ffi::lua_gc(state, what, 0);
                mlua::ffi::lua_gc(state, what, old);
                mlua::ffi::lua_pushinteger(state, old as _);
            })
            .unwrap()
        }
    }

    /// Run the incremental collector until a whole cycle has finished (a full
    /// collection does not update the cycle statistics the pacing reads).
    fn finish_cycle(lua: &Lua) {
        unsafe {
            lua.exec_raw::<()>((), |state| {
                // Finish any cycle under way, then run one more from the start.
                for _ in 0..2 {
                    while mlua::ffi::lua_gc(state, mlua::ffi::LUA_GCSTEP, 1024) == 0 {}
                }
            })
            .unwrap();
        }
    }

    #[test]
    fn a_quiet_vm_gets_its_dead_data_back_between_frames() {
        let lua = Lua::new();
        configure(&lua);
        // Finish one cycle with a big live table, then drop it and go quiet.
        lua.load("_G.big = {} for i = 1, 200000 do big[i] = {i} end")
            .exec()
            .unwrap();
        finish_cycle(&lua);
        lua.load("_G.big = nil").exec().unwrap();
        let before = lua.used_memory();
        assert!(before > 8 << 20, "{before}");
        // Nothing allocates, so the allocator never paces the collector.
        // Until the revisit time passes nothing happens...
        idle_step(&lua, Duration::from_millis(50), START_PERCENT);
        assert!(lua.used_memory() > before / 2);
        // ...then idle slices run a whole cycle.
        unsafe {
            lua.exec_raw::<()>((), |state| {
                rewind_cycle_end(state, REVISIT.as_secs_f64() + 1.0)
            })
            .unwrap();
        }
        for _ in 0..1000 {
            idle_step(&lua, Duration::from_millis(5), START_PERCENT);
            if lua.used_memory() < before / 4 {
                break;
            }
        }
        assert!(
            lua.used_memory() < before / 4,
            "{} of {before}",
            lua.used_memory()
        );
        // Live data is untouched.
        assert_eq!(
            lua.load("return _G.big").eval::<mlua::Value>().unwrap(),
            mlua::Value::Nil
        );
    }

    #[test]
    fn heap_growth_past_the_start_percentage_starts_a_cycle_early() {
        let lua = Lua::new();
        configure(&lua);
        lua.load("_G.keep = {} for i = 1, 50000 do keep[i] = {i} end")
            .exec()
            .unwrap();
        finish_cycle(&lua);
        let kept = lua.used_memory();
        // Garbage past the start percentage, below Luau's own trigger.
        lua.load("local junk = {} for i = 1, 40000 do junk[i] = {i} end")
            .exec()
            .unwrap();
        let grown = lua.used_memory();
        assert!(
            grown > kept / 100 * START_PERCENT as usize + START_FLOOR_BYTES,
            "{grown} vs {kept}"
        );
        assert!(grown < kept * 2, "{grown} vs {kept}");
        for _ in 0..1000 {
            idle_step(&lua, Duration::from_millis(5), START_PERCENT);
            if lua.used_memory() < kept + kept / 4 {
                break;
            }
        }
        assert!(
            lua.used_memory() < kept + kept / 4,
            "{} vs kept {kept}",
            lua.used_memory()
        );
        assert_eq!(lua.load("return #_G.keep").eval::<i64>().unwrap(), 50000);
    }

    #[test]
    fn the_goal_fits_the_memory_cap_and_scripts_keep_running() {
        let lua = Lua::new();
        configure(&lua);
        lua.set_memory_limit(24 << 20).unwrap();
        // Far from the cap: the configured settings.
        fit(&lua, DEFAULT_GOAL, DEFAULT_STEPMUL);
        assert_eq!(gc_param(&lua, mlua::ffi::LUA_GCSETGOAL), DEFAULT_GOAL);
        // About 14 MB live: Luau's 200% goal would be past the 24 MB cap.
        lua.load("_G.keep = {} for i = 1, 130000 do keep[i] = {i, i} end")
            .exec()
            .unwrap();
        finish_cycle(&lua);
        let kept = lua.used_memory();
        assert!(kept > 12 << 20 && kept < 17 << 20, "{kept}");
        fit(&lua, DEFAULT_GOAL, DEFAULT_STEPMUL);
        let goal = gc_param(&lua, mlua::ffi::LUA_GCSETGOAL);
        let stepmul = gc_param(&lua, mlua::ffi::LUA_GCSETSTEPMUL);
        assert!(goal >= 110 && goal < DEFAULT_GOAL, "{goal}");
        assert!(stepmul > DEFAULT_STEPMUL, "{stepmul}");
        // The goal leaves the heap within 85% of the cap.
        let room = (24u64 << 20) / 100 * 85;
        assert!(
            (kept as u64) * goal as u64 / 100 <= room + (room / 50),
            "kept {kept} goal {goal}"
        );
        // Churn a lot of short-lived data, refitting between "frames".
        let churn = "for i = 1, 20000 do local t = {i, tostring(i)} end";
        for _ in 0..40 {
            lua.load(churn).exec().unwrap();
            fit(&lua, DEFAULT_GOAL, DEFAULT_STEPMUL);
        }
        assert_eq!(lua.load("return #_G.keep").eval::<i64>().unwrap(), 130000);
        // Without the fit, the same churn runs out of memory.
        let unfitted = Lua::new();
        configure(&unfitted);
        unfitted.set_memory_limit(24 << 20).unwrap();
        unfitted
            .load("_G.keep = {} for i = 1, 130000 do keep[i] = {i, i} end")
            .exec()
            .unwrap();
        finish_cycle(&unfitted);
        let ran_out = (0..40).any(|_| unfitted.load(churn).exec().is_err());
        assert!(
            ran_out,
            "Luau's own goal fits under this cap; the test proves nothing"
        );
        // The data dies: the defaults come back.
        lua.load("_G.keep = nil").exec().unwrap();
        finish_cycle(&lua);
        fit(&lua, DEFAULT_GOAL, DEFAULT_STEPMUL);
        assert_eq!(gc_param(&lua, mlua::ffi::LUA_GCSETGOAL), DEFAULT_GOAL);
        assert_eq!(gc_param(&lua, mlua::ffi::LUA_GCSETSTEPMUL), DEFAULT_STEPMUL);
    }

    #[test]
    fn a_stopped_collector_stays_stopped() {
        let lua = Lua::new();
        configure(&lua);
        lua.load("_G.big = {} for i = 1, 100000 do big[i] = {i} end")
            .exec()
            .unwrap();
        finish_cycle(&lua);
        lua.load("_G.big = nil").exec().unwrap();
        unsafe {
            lua.exec_raw::<()>((), |state| {
                mlua::ffi::lua_gc(state, mlua::ffi::LUA_GCSTOP, 0);
                rewind_cycle_end(state, REVISIT.as_secs_f64() + 1.0);
            })
            .unwrap();
        }
        let before = lua.used_memory();
        for _ in 0..50 {
            idle_step(&lua, Duration::from_millis(5), START_PERCENT);
        }
        assert_eq!(lua.used_memory(), before);
        unsafe {
            lua.exec_raw::<()>((), |state| {
                mlua::ffi::lua_gc(state, mlua::ffi::LUA_GCRESTART, 0);
            })
            .unwrap();
        }
    }

    #[test]
    fn finished_threads_that_stay_referenced_give_back_their_stacks() {
        let lua = Lua::new();
        let run = |n: usize| -> usize {
            lua.load(format!(
                "_G.threads = {{}}
                 local function deep(k, ...) if k == 0 then return select('#', ...) end return deep(k - 1, k, ...) end
                 for i = 1, {n} do
                     local co = coroutine.create(function() return deep(30) end)
                     assert(coroutine.resume(co))
                     threads[i] = co
                 end"
            ))
            .exec()
            .unwrap();
            lua.gc_collect().unwrap();
            lua.gc_collect().unwrap();
            lua.used_memory()
        };
        let base = run(0);
        let with = run(4000);
        let per_thread = (with - base) / 4000;
        // A thread with Luau's basic stack and CallInfo arrays (or the larger
        // ones this function grew) costs well over a kilobyte.
        assert!(per_thread < 800, "{per_thread} bytes per finished thread");
        // They behave exactly as finished coroutines.
        lua.load(
            "for _, co in threads do
                 assert(coroutine.status(co) == 'dead')
                 local ok, err = coroutine.resume(co)
                 assert(not ok and err == 'cannot resume dead coroutine', err)
             end
             assert(coroutine.close(threads[1]))
             -- Threads that are still suspended keep working, deep calls included.
             local function deep(k) if k == 0 then return coroutine.yield(1) end return 1 + deep(k - 1) end
             local co = coroutine.create(function() return deep(200) end)
             assert(coroutine.resume(co))
             collectgarbage()
             local ok, v = coroutine.resume(co, 5)
             assert(ok and v == 205, v)",
        )
        .exec()
        .unwrap();
        // A finished mlua thread can be reset and run again after shrinking.
        let thread = lua
            .create_thread(lua.load("return 1").into_function().unwrap())
            .unwrap();
        assert_eq!(thread.resume::<i32>(()).unwrap(), 1);
        lua.gc_collect().unwrap();
        lua.gc_collect().unwrap();
        thread
            .reset(lua.load("local t = {} for i = 1, 100 do t[i] = i end return select('#', table.unpack(t))").into_function().unwrap())
            .unwrap();
        assert_eq!(thread.resume::<i32>(()).unwrap(), 100);
    }

    unsafe extern "C-unwind" {
        /// Test hook: pretend the last cycle ended `seconds` ago.
        fn rove_vm_gc_rewind_cycle_end(state: *mut mlua::ffi::lua_State, seconds: f64);
    }
    unsafe fn rewind_cycle_end(state: *mut mlua::ffi::lua_State, seconds: f64) {
        unsafe { rove_vm_gc_rewind_cycle_end(state, seconds) }
    }
}
