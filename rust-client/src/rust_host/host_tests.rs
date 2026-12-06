//! Focused tests for the standalone local Luau task scheduler.

use super::scheduler::{self, Scheduler, SchedulerRef, TaskOutcome, TaskPolicy, TaskStateKind};
use mlua::{IntoLua, Lua, MultiValue};
use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

fn runtime() -> (Lua, SchedulerRef) {
    let lua = Lua::new();
    let scheduler = Rc::new(RefCell::new(Scheduler::new()));
    scheduler::install(&lua, &scheduler).unwrap();
    (lua, scheduler)
}

#[test]
fn caller_origin_tracks_script_context_and_survives_identity_changes_and_children() {
    let (lua, scheduler) = runtime();
    assert!(lua.load("return checkcaller()").eval::<bool>().unwrap());
    let authored = lua.load("setthreadidentity(2); authored_caller=checkcaller(); task.defer(function() authored_child=checkcaller() end)").into_function().unwrap();
    scheduler::enqueue(&lua, authored, MultiValue::new()).unwrap();
    let game_script = lua
        .load(
            r#"
        game_caller=checkcaller()
        setthreadidentity(8)
        game_after_identity_change=checkcaller()
        task.spawn(function() game_child=checkcaller() end)
        task.delay(0, function() game_delayed=checkcaller() end)
        assert(coroutine.resume(coroutine.create(function() game_coroutine=checkcaller() end)))
    "#,
        )
        .into_function()
        .unwrap();
    scheduler::enqueue_owned(
        &lua,
        game_script,
        MultiValue::new(),
        "script:caller-origin".into(),
    )
    .unwrap();
    for _ in 0..10 {
        let report = scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(20));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }
    for name in ["authored_caller", "authored_child"] {
        assert!(lua.globals().get::<bool>(name).unwrap(), "{name}");
    }
    for name in [
        "game_caller",
        "game_after_identity_change",
        "game_child",
        "game_delayed",
        "game_coroutine",
    ] {
        assert!(!lua.globals().get::<bool>(name).unwrap(), "{name}");
    }
}

#[test]
fn thread_identity_uses_pinned_luau_integer_conversion() {
    let (lua, scheduler_ref) = runtime();
    let script = lua
        .load(
            r#"
            local old = getthreadidentity()
            setthreadidentity(6.75)
            assert(getthreadidentity() == 6)
            setthreadidentity(math.huge)
            assert(checkcaller())
            setthreadidentity(old)
            identity_conversion_verified = getthreadidentity() == old
        "#,
        )
        .into_function()
        .unwrap();
    let thread =
        scheduler::enqueue_with_policy(&lua, script, MultiValue::new(), TaskPolicy::default())
            .unwrap();
    for _ in 0..4 {
        let report = scheduler::step(
            &lua,
            &scheduler_ref,
            Instant::now(),
            Duration::from_millis(20),
        );
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }
    assert!(matches!(
        scheduler::take_outcome(&scheduler_ref, &thread),
        Some(TaskOutcome::Completed(_))
    ));
    assert!(lua
        .globals()
        .get::<bool>("identity_conversion_verified")
        .unwrap());
}

#[test]
fn spawned_tasks_can_reenter_scheduler_without_borrowing_it_across_lua() {
    let (lua, scheduler) = runtime();
    lua.load(
        r#"
        result = {}
        task.spawn(function(x, y)
            table.insert(result, x + y)
            child_thread = task.spawn(function(a, b) table.insert(result, a * b) end, 3, 4)
        end, 5, 6)
    "#,
    )
    .exec()
    .unwrap();

    let report = scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let values: Vec<i64> = lua
        .globals()
        .get::<mlua::Table>("result")
        .unwrap()
        .sequence_values()
        .map(Result::unwrap)
        .collect();
    assert_eq!(values, vec![11, 12]);
    let child: mlua::Thread = lua.globals().get("child_thread").unwrap();
    assert!(
        scheduler::take_outcome(&scheduler, &child).is_none(),
        "untracked callbacks should not retain result tuples"
    );
}

#[test]
fn tracked_job_keeps_its_complete_result_tuple_and_error() {
    let (lua, scheduler) = runtime();
    let policy =
        TaskPolicy::new(Duration::from_millis(5), Duration::from_millis(100), true).unwrap();
    let returns: mlua::Function = lua
        .load("return function() return 'ok', nil, 17 end")
        .eval()
        .unwrap();
    let thread = scheduler::enqueue_with_policy(&lua, returns, MultiValue::new(), policy).unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(20));
    match scheduler::take_outcome(&scheduler, &thread).unwrap() {
        scheduler::TaskOutcome::Completed(values) => {
            assert_eq!(values.len(), 3);
            assert_eq!(
                values
                    .front()
                    .unwrap()
                    .as_string()
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "ok"
            );
            assert!(matches!(values.get(1), Some(mlua::Value::Nil)));
            assert_eq!(values.get(2).unwrap().as_i64(), Some(17));
        }
        other => panic!("unexpected task result: {other:?}"),
    }

    let fails: mlua::Function = lua
        .load("return function() error('budget is just user text') end")
        .eval()
        .unwrap();
    let thread = scheduler::enqueue_with_policy(&lua, fails, MultiValue::new(), policy).unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(20));
    assert!(
        matches!(scheduler::take_outcome(&scheduler, &thread), Some(scheduler::TaskOutcome::Error(message)) if message.contains("budget is just user text"))
    );

    let infinite: mlua::Function = lua
        .load("return function() while true do end end")
        .eval()
        .unwrap();
    let short_policy =
        TaskPolicy::new(Duration::from_millis(1), Duration::from_millis(1), false).unwrap();
    let thread =
        scheduler::enqueue_with_policy(&lua, infinite, MultiValue::new(), short_policy).unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(20));
    assert!(matches!(
        scheduler::take_outcome(&scheduler, &thread),
        Some(scheduler::TaskOutcome::TimedOut(_))
    ));
}

#[test]
fn caught_non_yieldable_callback_timeout_is_terminal_and_does_not_poison_next_job() {
    let (lua, scheduler) = runtime();
    let policy =
        TaskPolicy::new(Duration::from_millis(2), Duration::from_millis(100), true).unwrap();
    let function = lua
        .load("pcall(function() table.sort({2,1}, function() while true do end end) end); return 'caught'")
        .into_function()
        .unwrap();
    let thread = scheduler::enqueue_with_policy(&lua, function, MultiValue::new(), policy).unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    assert!(matches!(
        scheduler::take_outcome(&scheduler, &thread),
        Some(scheduler::TaskOutcome::TimedOut(message)) if message.contains("non-yieldable callback")
    ));
    assert_eq!(scheduler::snapshot(&scheduler).pending_tasks, 0);

    let next = lua.load("return 42").into_function().unwrap();
    let thread = scheduler::enqueue_with_policy(&lua, next, MultiValue::new(), policy).unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(50));
    assert!(matches!(
        scheduler::take_outcome(&scheduler, &thread),
        Some(scheduler::TaskOutcome::Completed(values)) if values.front().and_then(mlua::Value::as_i64) == Some(42)
    ));
}

#[test]
fn short_host_polls_cannot_shorten_or_reset_a_strict_task_slice() {
    let (lua, scheduler) = runtime();
    let function = lua.load("while true do end").into_function().unwrap();
    let policy =
        TaskPolicy::new(Duration::from_millis(50), Duration::from_millis(500), false).unwrap();
    let thread = scheduler::enqueue_with_policy(&lua, function, MultiValue::new(), policy).unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(1));
    assert!(
        scheduler::take_outcome(&scheduler, &thread).is_none(),
        "the first 1 ms poll must not exhaust a 50 ms task slice"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(1));
        if let Some(outcome) = scheduler::take_outcome(&scheduler, &thread) {
            assert!(matches!(outcome, TaskOutcome::TimedOut(_)), "{outcome:?}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "strict slice was reset between host polls"
        );
    }
    let diagnostic = scheduler::diagnostics(&scheduler, &thread).unwrap();
    assert!(diagnostic.resumes > 1);
    assert!(
        diagnostic.execution_ms >= 50.0 && diagnostic.execution_ms < 500.0,
        "{diagnostic:?}"
    );
}

#[test]
fn task_wait_resumes_with_elapsed_time_on_a_later_step() {
    let (lua, scheduler) = runtime();
    lua.load(
        r#"
        waited = false
        task.spawn(function()
            local elapsed = task.wait(0.02)
            waited = elapsed >= 0.02
        end)
    "#,
    )
    .exec()
    .unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(20));
    assert!(!lua.globals().get::<bool>("waited").unwrap());
    std::thread::sleep(Duration::from_millis(25));
    let report = scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(20));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(lua.globals().get::<bool>("waited").unwrap());
}

#[test]
fn task_wait_accepts_luau_integer_zero_as_a_duration() {
    let (lua, scheduler) = runtime();
    let function: mlua::Function = lua
        .load("return function() local elapsed = task.wait(0); return elapsed >= 0 end")
        .eval()
        .unwrap();
    let policy =
        TaskPolicy::new(Duration::from_millis(5), Duration::from_millis(100), true).unwrap();
    let thread = scheduler::enqueue_with_policy(&lua, function, MultiValue::new(), policy).unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(10));
    assert!(
        scheduler::diagnostics(&scheduler, &thread).unwrap().state == Some(TaskStateKind::Sleeping)
    );
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(10));
    assert!(
        matches!(scheduler::take_outcome(&scheduler, &thread), Some(scheduler::TaskOutcome::Completed(values)) if values.front().and_then(mlua::Value::as_boolean) == Some(true))
    );
}

#[test]
fn delay_preserves_callback_arguments_without_prepending_elapsed_time() {
    let (lua, scheduler) = runtime();
    lua.load(
        r#"
        delayed_count = 0
        delayed_args = nil
        task.delay(0.01, function(...)
            delayed_count += 1
            delayed_args = table.pack(...)
        end, 73, "kept")
    "#,
    )
    .exec()
    .unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(10));
    assert_eq!(lua.globals().get::<i64>("delayed_count").unwrap(), 0);
    std::thread::sleep(Duration::from_millis(15));
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(10));
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(10));
    assert!(
        lua.load(
            "return delayed_count == 1 and delayed_args.n == 2 and delayed_args[1] == 73 and delayed_args[2] == 'kept'",
        )
        .eval::<bool>()
        .unwrap()
    );
}

#[test]
fn cancellation_prevents_queued_task_from_running() {
    let (lua, scheduler) = runtime();
    lua.load(
        r#"
        cancelled_ran = false
        local thread = task.defer(function() cancelled_ran = true end)
        task.cancel(thread)
    "#,
    )
    .exec()
    .unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(10));
    assert!(!lua.globals().get::<bool>("cancelled_ran").unwrap());
}

#[test]
fn task_cancel_closes_ready_sleeping_and_parked_coroutines() {
    let (lua, sched) = runtime();
    lua.load(
        r#"
        queued=task.spawn(function() error('queued ran') end)
        task.cancel(queued)
        sleeping=task.spawn(function() task.wait(60); error('sleeping ran') end)
        parked=task.spawn(function() coroutine.yield(); error('parked ran') end)
    "#,
    )
    .exec()
    .unwrap();
    assert!(
        scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(100))
            .errors
            .is_empty()
    );
    lua.load(
        r#"
        task.cancel(sleeping); task.cancel(parked)
        for _,thread in ipairs({queued,sleeping,parked}) do
            assert(coroutine.status(thread)=='dead')
            assert(coroutine.resume(thread)==false)
            task.cancel(thread)
        end
    "#,
    )
    .exec()
    .unwrap();
    let snapshot = scheduler::snapshot(&sched);
    assert_eq!(snapshot.active_tasks, 0);
    assert_eq!(snapshot.ready, 0);
    assert_eq!(snapshot.sleeping, 0);
    assert!(scheduler::step(
        &lua,
        &sched,
        Instant::now() + Duration::from_secs(61),
        Duration::from_millis(100)
    )
    .errors
    .is_empty());
}

#[test]
fn task_cancel_releases_stack_objects_even_when_the_thread_handle_is_retained() {
    let (lua, sched) = runtime();
    lua.load(
        r#"
        weak=setmetatable({}, {__mode='v'})
        retained_thread=task.spawn(function()
            local payload={string.rep('x',262144)}
            weak[1]=payload
            coroutine.yield()
            observed=#payload[1]
        end)
    "#,
    )
    .exec()
    .unwrap();
    assert!(
        scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(100))
            .errors
            .is_empty()
    );
    lua.gc_collect().unwrap();
    lua.load("assert(weak[1] ~= nil); task.cancel(retained_thread)")
        .exec()
        .unwrap();
    lua.gc_collect().unwrap();
    lua.gc_collect().unwrap();
    lua.load(
        "assert(weak[1] == nil and coroutine.status(retained_thread)=='dead' and observed==nil)",
    )
    .exec()
    .unwrap();
}

#[test]
fn task_cancel_closes_unmanaged_and_errored_threads_without_creating_scheduler_tasks() {
    let (lua, sched) = runtime();
    lua.load(
        r#"
        local unstarted=coroutine.create(function() error('must not run') end)
        local suspended=coroutine.create(function() coroutine.yield(); error('must not resume') end)
        assert(coroutine.resume(suspended))
        local errored=coroutine.create(function() error('original failure') end)
        assert(coroutine.resume(errored)==false)
        for _,thread in ipairs({unstarted,suspended,errored}) do
            task.cancel(thread)
            assert(coroutine.status(thread)=='dead' and coroutine.resume(thread)==false)
            task.cancel(thread)
        end
    "#,
    )
    .exec()
    .unwrap();
    assert_eq!(scheduler::snapshot(&sched).active_tasks, 0);
    assert_eq!(scheduler::snapshot(&sched).diagnostic_records, 0);
}

#[test]
fn task_cancel_rejects_running_or_normal_threads_without_mutating_their_task_state() {
    let (lua, sched) = runtime();
    lua.load(
        r#"
        task.spawn(function()
            local parent=coroutine.running()
            local ok=pcall(task.cancel,parent)
            assert(ok==false)
            local child=coroutine.create(function() return pcall(task.cancel,parent) end)
            local resumed,cancelled=coroutine.resume(child)
            assert(resumed==true and cancelled==false)
            finished=true
        end)
    "#,
    )
    .exec()
    .unwrap();
    let report = scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(100));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(lua.globals().get::<bool>("finished").unwrap());
    assert_eq!(scheduler::snapshot(&sched).done_completed, 1);
    assert_eq!(scheduler::snapshot(&sched).done_cancelled, 0);
}

#[test]
fn task_cancel_keeps_tracked_cancellation_outcomes_after_closing_the_vm_thread() {
    let (lua, sched) = runtime();
    let worker = lua
        .load("coroutine.yield(); return 'must not resume'")
        .into_function()
        .unwrap();
    let thread =
        scheduler::enqueue_with_policy(&lua, worker, MultiValue::new(), TaskPolicy::default())
            .unwrap();
    assert!(
        scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(100))
            .errors
            .is_empty()
    );
    lua.globals().set("tracked", thread.clone()).unwrap();
    lua.load("task.cancel(tracked); assert(coroutine.status(tracked)=='dead')")
        .exec()
        .unwrap();
    assert!(matches!(
        scheduler::take_outcome(&sched, &thread),
        Some(TaskOutcome::Cancelled)
    ));
    assert!(scheduler::take_outcome(&sched, &thread).is_none());
}

#[test]
fn queue_snapshot_reports_real_ready_sleeping_waiting_and_limit_counts() {
    let (lua, scheduler) = runtime();
    lua.load(
        r#"
        task.spawn(function() task.wait(10) end)
        task.spawn(function() coroutine.yield('host event') end)
    "#,
    )
    .exec()
    .unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(20));
    let snapshot = scheduler::snapshot(&scheduler);
    assert_eq!(snapshot.active_tasks, 2);
    assert_eq!(snapshot.pending_tasks, 2);
    assert_eq!(snapshot.ready, 0);
    assert_eq!(snapshot.sleeping, 1);
    assert_eq!(snapshot.waiting, 1);
    assert_eq!(snapshot.running, 0);
    assert_eq!(snapshot.queue_limit, 16_384);
    assert!(!snapshot.ready_owner_attribution_available);
}

#[test]
fn callback_resume_preserves_the_full_argument_tuple() {
    let (lua, scheduler) = runtime();
    let function: mlua::Function = lua
        .load("return function(...) callback_values = {...} end")
        .eval()
        .unwrap();
    let thread = lua.create_thread(function).unwrap();
    scheduler::resume(
        &lua,
        thread.clone(),
        MultiValue::from_vec(vec![
            1_i64.into_lua(&lua).unwrap(),
            "two".into_lua(&lua).unwrap(),
        ]),
    )
    .unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(10));
    let values: Vec<mlua::Value> = lua
        .globals()
        .get::<mlua::Table>("callback_values")
        .unwrap()
        .sequence_values()
        .map(Result::unwrap)
        .collect();
    assert_eq!(values[0].as_i64(), Some(1));
    assert_eq!(values[1].as_string().unwrap().to_str().unwrap(), "two");
}

#[test]
fn local_thread_identity_defaults_inherits_isolates_and_prints_to_console() {
    let (lua, scheduler) = runtime();
    let world = Rc::new(RefCell::new(
        super::world::World::from_snapshot(
            &serde_json::json!({"version":1,"sequence":0,"nodes":[]}),
            None,
        )
        .unwrap(),
    ));
    super::source_helpers::install(&lua, &world).unwrap();
    let function = lua.load(r#"
        local root = getthreadidentity()
        setthreadidentity(6)
        task.spawn(function()
            child_identity = getidentity()
            setidentity(4)
            task.spawn(function() grandchild_identity = getthreadcontext() end)
            local co = coroutine.create(function() direct_identity = getthreadidentity(); setthreadidentity(3) end)
            assert(coroutine.resume(co))
            printidentity()
        end)
        return root
    "#).into_function().unwrap();
    let policy =
        TaskPolicy::new(Duration::from_millis(5), Duration::from_millis(100), true).unwrap();
    let root = scheduler::enqueue_with_policy(&lua, function, MultiValue::new(), policy).unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(30));
    assert!(
        matches!(scheduler::take_outcome(&scheduler, &root), Some(scheduler::TaskOutcome::Completed(values)) if values.front().and_then(mlua::Value::as_i64) == Some(8))
    );
    assert_eq!(lua.globals().get::<i64>("child_identity").unwrap(), 6);
    assert_eq!(lua.globals().get::<i64>("grandchild_identity").unwrap(), 4);
    assert_eq!(lua.globals().get::<i64>("direct_identity").unwrap(), 4);
    let output = super::source_helpers::drain_console(&lua);
    assert!(
        output
            .iter()
            .any(|(level, text)| level == "info" && text == "Current identity is 4"),
        "{output:?}"
    );

    let game_script = lua
        .load("game_script_identity = getthreadidentity()")
        .into_function()
        .unwrap();
    let game_thread = scheduler::enqueue_owned(
        &lua,
        game_script,
        MultiValue::new(),
        "script:local-test".into(),
    )
    .unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(10));
    assert_eq!(lua.globals().get::<i64>("game_script_identity").unwrap(), 2);
    let _ = game_thread;
}

#[test]
fn threads_that_share_a_context_still_change_identity_alone() {
    // Children start with their parent's context table; a change in one of
    // them (or in the parent) must stay with that thread.
    let (lua, scheduler) = runtime();
    let function = lua.load(r#"
        setthreadidentity(6)
        local order = {}
        task.spawn(function()
            setthreadidentity(3)
            order.a = getthreadidentity()
            task.spawn(function() order.a_child = getthreadidentity() end)
        end)
        task.spawn(function() order.b = getthreadidentity() end)
        order.parent = getthreadidentity()
        task.defer(function() order.deferred = getthreadidentity() end)
        setthreadidentity(2)
        task.spawn(function() order.after = getthreadidentity() end)
        order.parent_after = getthreadidentity()
        results = order
    "#).into_function().unwrap();
    let policy =
        TaskPolicy::new(Duration::from_millis(5), Duration::from_millis(100), true).unwrap();
    scheduler::enqueue_with_policy(&lua, function, MultiValue::new(), policy).unwrap();
    for _ in 0..3 {
        scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(10));
    }
    let results: mlua::Table = lua.globals().get("results").unwrap();
    let get = |key: &str| results.get::<i64>(key).unwrap();
    assert_eq!(get("a"), 3);
    assert_eq!(get("a_child"), 3);
    assert_eq!(get("b"), 6);
    assert_eq!(get("parent"), 6);
    assert_eq!(get("deferred"), 6);
    assert_eq!(get("after"), 2);
    assert_eq!(get("parent_after"), 2);

    // Event handlers start from their creator's context; one handler changing
    // identity leaves the creator and the next handler alone.
    let function = lua.load("setthreadidentity(5)").into_function().unwrap();
    let creator =
        scheduler::enqueue_with_policy(&lua, function, MultiValue::new(), policy).unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(10));
    let callback = lua
        .load("return function(n) seen = (seen or '') .. getthreadidentity(); setthreadidentity(n) end")
        .eval::<mlua::Function>()
        .unwrap();
    for n in [1i64, 7, 4] {
        scheduler::enqueue_from(&lua, callback.clone(), MultiValue::from_vec(vec![mlua::Value::Integer(n)]), Some(&creator)).unwrap();
        scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(10));
    }
    assert_eq!(lua.globals().get::<String>("seen").unwrap(), "555");
}

#[test]
fn callback_keeps_creator_identity_after_creator_task_finishes() {
    let (lua, scheduler) = runtime();
    let function = lua.load("setthreadidentity(5)").into_function().unwrap();
    let policy =
        TaskPolicy::new(Duration::from_millis(5), Duration::from_millis(100), true).unwrap();
    let creator =
        scheduler::enqueue_with_policy(&lua, function, MultiValue::new(), policy).unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(10));
    assert!(matches!(
        scheduler::take_outcome(&scheduler, &creator),
        Some(scheduler::TaskOutcome::Completed(_))
    ));

    let callback = lua
        .load("return function() callback_identity = getthreadidentity() end")
        .eval::<mlua::Function>()
        .unwrap();
    let callback_thread =
        scheduler::enqueue_from(&lua, callback, MultiValue::new(), Some(&creator)).unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(10));
    assert_eq!(lua.globals().get::<i64>("callback_identity").unwrap(), 5);
    assert!(matches!(
        scheduler::take_outcome(&scheduler, &callback_thread),
        Some(scheduler::TaskOutcome::Yielded(_)) | None
    ));
}

#[test]
fn nested_coroutine_preemption_resumes_transparently_and_preserves_results() {
    let (lua, scheduler) = runtime();
    // Exercise short preemption slices without requiring six million VM loop
    // iterations to finish in 500 ms on a busy runner. The infinite-coroutine
    // test below separately checks that the total execution budget is enforced.
    let policy = TaskPolicy::new(Duration::from_millis(1), Duration::from_secs(2), true).unwrap();
    for source in [
        r#"local leaf=coroutine.create(function() local n=0; for i=1,6000000 do n+=i end; return 'resume-ok',nil,n end); local middle=coroutine.create(function() return coroutine.resume(leaf) end); return coroutine.resume(middle)"#,
        r#"local child=coroutine.wrap(function() local n=0; for i=1,6000000 do n+=i end; return 'wrap-ok',nil,n end); return child()"#,
    ] {
        let function = lua.load(source).into_function().unwrap();
        let thread =
            scheduler::enqueue_with_policy(&lua, function, MultiValue::new(), policy).unwrap();
        for _ in 0..600 {
            scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(5));
            if scheduler::diagnostics(&scheduler, &thread).is_some_and(|d| {
                matches!(
                    d.state,
                    Some(
                        TaskStateKind::Completed | TaskStateKind::Error | TaskStateKind::Cancelled
                    )
                )
            }) {
                break;
            }
        }
        let outcome = scheduler::take_outcome(&scheduler, &thread)
            .expect("nested coroutine job should finish");
        let TaskOutcome::Completed(values) = outcome else {
            panic!("nested coroutine did not complete: {outcome:?}")
        };
        let expected = if source.contains("resume-ok") {
            "resume-ok"
        } else {
            "wrap-ok"
        };
        let result_offset = if expected == "resume-ok" { 2 } else { 0 };
        assert_eq!(
            values.len(),
            result_offset + 3,
            "preserves nested result tuple and nil"
        );
        if result_offset == 2 {
            assert_eq!(values.get(0).and_then(mlua::Value::as_boolean), Some(true));
            assert_eq!(values.get(1).and_then(mlua::Value::as_boolean), Some(true));
        }
        assert_eq!(
            values
                .get(result_offset)
                .and_then(|v| v.as_string())
                .unwrap()
                .to_str()
                .unwrap(),
            expected
        );
        assert!(matches!(
            values.get(result_offset + 1),
            Some(mlua::Value::Nil)
        ));
        assert_eq!(
            values.get(result_offset + 2).and_then(mlua::Value::as_i64),
            Some(18_000_003_000_000)
        );
        assert!(
            scheduler::diagnostics(&scheduler, &thread)
                .unwrap()
                .slice_interruptions
                > 0
        );
    }
}

#[test]
fn infinite_nested_coroutine_times_out_without_becoming_success() {
    let (lua, scheduler) = runtime();
    let function = lua.load(r#"local co=coroutine.create(function() local n=0; while true do n+=1 end end); return coroutine.resume(co)"#).into_function().unwrap();
    let policy =
        TaskPolicy::new(Duration::from_millis(1), Duration::from_millis(30), true).unwrap();
    let thread = scheduler::enqueue_with_policy(&lua, function, MultiValue::new(), policy).unwrap();
    for _ in 0..100 {
        scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(5));
        if scheduler::diagnostics(&scheduler, &thread).is_some_and(|d| {
            matches!(
                d.state,
                Some(TaskStateKind::Completed | TaskStateKind::Error | TaskStateKind::Cancelled)
            )
        }) {
            break;
        }
    }
    assert!(matches!(
        scheduler::take_outcome(&scheduler, &thread),
        Some(TaskOutcome::TimedOut(_))
    ));
}

#[test]
fn finite_non_yieldable_callback_may_cross_soft_slice_but_not_hard_budget() {
    let (lua, scheduler) = runtime();
    lua.globals()
        .set(
            "soft_callback",
            lua.create_function(|_, ()| {
                std::thread::sleep(Duration::from_millis(15));
                Ok(())
            })
            .unwrap(),
        )
        .unwrap();
    let function = lua
        .load(
            r#"local values={2,1}
                table.sort(values, function(a,b)
                    soft_callback()
                    local inside=0; for i=1,50000 do inside+=i end
                    return a<b and inside>0
                end)
                local after=0; for i=1,50000 do after+=i end
                return #values, after"#,
        )
        .into_function()
        .unwrap();
    let policy =
        TaskPolicy::new(Duration::from_millis(1), Duration::from_millis(500), true).unwrap();
    let thread = scheduler::enqueue_with_policy(&lua, function, MultiValue::new(), policy).unwrap();
    for _ in 0..200 {
        scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(5));
        if scheduler::diagnostics(&scheduler, &thread).is_some_and(|d| {
            matches!(
                d.state,
                Some(TaskStateKind::Completed | TaskStateKind::Error | TaskStateKind::Cancelled)
            )
        }) {
            break;
        }
    }
    let outcome = scheduler::take_outcome(&scheduler, &thread);
    let values = match outcome {
        Some(TaskOutcome::Completed(values)) => values,
        other => panic!(
            "finite non-yieldable callback should complete before the hard deadline; diagnostics={:?}, outcome={other:?}",
            scheduler::diagnostics(&scheduler, &thread)
        ),
    };
    let observed = values.front().and_then(|value| {
        value
            .as_f64()
            .or_else(|| value.as_i64().map(|number| number as f64))
    });
    assert_eq!(observed, Some(2.0), "callback result tuple: {values:?}");
    assert_eq!(
        values
            .get(1)
            .and_then(|value| value.as_f64().or_else(|| value.as_i64().map(|n| n as f64))),
        Some(1_250_025_000.0),
        "post-callback Luau work completed: {values:?}"
    );
    assert!(
        scheduler::diagnostics(&scheduler, &thread)
            .unwrap()
            .slice_interruptions
            > 0
    );
}

#[test]
fn plain_coroutine_yield_parks_and_round_trips_both_tuples() {
    let (lua, scheduler) = runtime();
    let function: mlua::Function = lua
        .load(
            r#"return function()
            local a, b, c = coroutine.yield({}, nil, 4)
            resumed_values = {a, b, c, n = select('#', a, b, c)}
        end"#,
        )
        .eval()
        .unwrap();
    let policy =
        TaskPolicy::new(Duration::from_millis(5), Duration::from_millis(250), true).unwrap();
    let thread = scheduler::enqueue_with_policy(&lua, function, MultiValue::new(), policy).unwrap();

    let first = scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(20));
    assert_eq!(first.ready, 0);
    assert!(scheduler::is_parked(&scheduler, &thread));
    assert_eq!(
        scheduler::diagnostics(&scheduler, &thread).unwrap().state,
        Some(TaskStateKind::Waiting)
    );
    let values = scheduler::take_yielded(&scheduler, &thread).unwrap();
    assert_eq!(values.len(), 3);
    assert!(matches!(values.front(), Some(mlua::Value::Table(_))));
    assert!(matches!(values.get(1), Some(mlua::Value::Nil)));
    assert_eq!(values.get(2).unwrap().as_i64(), Some(4));
    scheduler::resume(
        &lua,
        thread.clone(),
        MultiValue::from_vec(vec![
            9_i64.into_lua(&lua).unwrap(),
            mlua::Value::Nil,
            8_i64.into_lua(&lua).unwrap(),
        ]),
    )
    .unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(20));
    let resumed: mlua::Table = lua.globals().get("resumed_values").unwrap();
    assert_eq!(resumed.get::<i64>(1).unwrap(), 9);
    assert_eq!(resumed.get::<mlua::Value>(2).unwrap(), mlua::Value::Nil);
    assert_eq!(resumed.get::<i64>(3).unwrap(), 8);
    assert_eq!(resumed.get::<i64>("n").unwrap(), 3);
    assert!(matches!(
        scheduler::take_outcome(&scheduler, &thread),
        Some(scheduler::TaskOutcome::Completed(_))
    ));
    let diagnostics = scheduler::diagnostics(&scheduler, &thread).unwrap();
    assert_eq!(diagnostics.state, Some(TaskStateKind::Completed));
    assert_eq!(diagnostics.resumes, 2);
    assert_eq!(diagnostics.yields, 1);
}

// A game script that runs long enough to be preempted while every namecall
// goes through an executor's hookmetamethod(game, "__namecall") hook. The
// deadline interrupt used to yield inside the forwarding namecall's Lua
// __index helper and crash the process (Steal An Egg, 2 Dec 2026). It must
// complete with the right result, preempted only at yieldable points.
#[test]
fn preemption_during_hooked_namecall_method_lookup_completes() {
    let (lua, scheduler) = runtime();
    super::closures::install(&lua).unwrap();
    let setup = lua
        .load(
            r#"
            local proxy = newproxy(true)
            local mt = getmetatable(proxy)
            mt.__index = function(_, key)
                local n = 0
                for i = 1, 2000 do n += i end
                return function(_, value) return value + n - 2001000 end
            end
            local old
            old = hookmetamethod(proxy, '__namecall', function(self, ...)
                local method = getnamecallmethod()
                assert(method == 'Add', method)
                return old(self, ...)
            end)
            hooked_proxy = proxy
        "#,
        )
        .into_function()
        .unwrap();
    setup.call::<()>(()).unwrap();
    let function = lua
        .load("local total = 0; for i = 1, 40000 do total += hooked_proxy:Add(1) end; return total")
        .into_function()
        .unwrap();
    let policy = TaskPolicy::new(Duration::from_millis(1), Duration::from_secs(20), true).unwrap();
    let thread = scheduler::enqueue_with_policy(&lua, function, MultiValue::new(), policy).unwrap();
    for _ in 0..20000 {
        scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(5));
        if scheduler::diagnostics(&scheduler, &thread).is_some_and(|d| {
            matches!(
                d.state,
                Some(TaskStateKind::Completed | TaskStateKind::Error | TaskStateKind::Cancelled)
            )
        }) {
            break;
        }
    }
    let interruptions = scheduler::diagnostics(&scheduler, &thread).unwrap().slice_interruptions;
    let outcome = scheduler::take_outcome(&scheduler, &thread).expect("hooked loop should finish");
    let TaskOutcome::Completed(values) = outcome else {
        panic!("hooked namecall loop did not complete: {outcome:?}")
    };
    assert_eq!(values.front().and_then(mlua::Value::as_i64), Some(40000));
    assert!(interruptions > 0, "the loop should have been preempted");
}

#[test]
fn runtime_executor_globals_are_marked_isolated_from_getrenv_and_excluded_from_filtergc() {
    let snapshot = serde_json::json!({
        "version": 1,
        "sequence": 0,
        "services": { "Workspace": "workspace" },
        "script_sources": {
            "actor_mod": { "source": "return function() return 'host_game_probe_const' end" }
        },
        "nodes": [
            { "id": "game", "class_name": "DataModel", "name": "game", "parent": null, "properties": {} },
            { "id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game", "properties": {} },
            { "id": "worker", "class_name": "Actor", "name": "worker", "parent": "workspace", "properties": {} },
            { "id": "actor_mod", "class_name": "ModuleScript", "name": "ProbeModule", "parent": "workspace", "properties": {} }
        ]
    });
    let world = Rc::new(RefCell::new(
        super::world::World::from_snapshot(&snapshot, None).unwrap(),
    ));
    let lua = Lua::new();
    let scheduler = Rc::new(RefCell::new(Scheduler::new()));
    scheduler::install(&lua, &scheduler).unwrap();
    super::install_bindings(&lua, &world).unwrap();
    let pool = super::shared_tables::SharedTableRegistry::default();
    super::shared_tables::install(&lua, &world, pool.clone()).unwrap();
    super::actors::install(&lua, &world, pool).unwrap();

    let check_script = r#"
        local expected_13 = {
            "checkcaller",
            "getcaller",
            "getcallingscript",
            "getexecutorname",
            "gethui",
            "getidentity",
            "getscriptfromthread",
            "getthreadcontext",
            "getthreadidentity",
            "identifyexecutor",
            "setidentity",
            "setthreadcontext",
            "setthreadidentity",
        }
        local expected_decompile_helpers = {
            "__rove_script_bytecode",
            "__rove_decompile_cached",
            "__rove_decompile_prefetch",
        }
        local genv = getgenv()
        local renv = getrenv()

        -- Require the snapshot ModuleScript so we get a genuinely unmarked game closure
        -- in both the main VM and inside run_on_actor (whose own chunk is marked executor).
        local game_probe_marker = require(workspace.ProbeModule)
        assert(not isexecutorclosure(game_probe_marker), "game ModuleScript closure must be unmarked")
        _G.__host_game_probe = { game_probe_marker }

        -- Every one of the 13 runtime executor globals + 3 __rove_* decompile helpers
        -- is marked, is a C closure, and is absent from getrenv().
        local marked_set = {}
        local function assert_marked_global(name)
            local fn_val = genv[name]
            assert(type(fn_val) == "function", "missing runtime executor global: " .. name)
            assert(iscclosure(fn_val), "expected C closure for: " .. name)
            assert(isexecutorclosure(fn_val), "unmarked runtime executor global: " .. name)
            assert(checkclosure(fn_val), "checkclosure false for: " .. name)
            assert(isourclosure(fn_val), "isourclosure false for: " .. name)
            assert(renv[name] == nil, "executor global leaked into getrenv(): " .. name)
            marked_set[fn_val] = name
        end
        for _, name in ipairs(expected_13) do
            assert_marked_global(name)
        end
        for _, name in ipairs(expected_decompile_helpers) do
            assert_marked_global(name)
        end

        assert(debug.info(getthreadidentity, "n") == "getthreadidentity")
        assert(debug.info(setthreadidentity, "n") == "setthreadidentity")
        assert(debug.info(identifyexecutor, "n") == "identifyexecutor")
        assert(debug.info(getcallingscript, "n") == "getcallingscript")

        -- Every engine function in getrenv() (including task/debug/coroutine) must NOT be
        -- marked as executor closure (printidentity is explicitly marked in source_helpers.rs
        -- and verified in source_helpers_tests.rs while exposed to scripts via lifecycle.rs).
        local function verify_engine_table(tbl, prefix)
            for key, val in pairs(tbl) do
                if type(val) == "function" and not (prefix == "" and key == "printidentity") then
                    assert(
                        not isexecutorclosure(val),
                        "engine function in getrenv() falsely marked executor closure: " .. prefix .. tostring(key)
                    )
                end
            end
        end
        verify_engine_table(renv, "")
        verify_engine_table(renv.debug, "debug.")
        verify_engine_table(renv.task, "task.")
        verify_engine_table(renv.coroutine, "coroutine.")

        -- Full getgenv() enumeration using generalized iteration (since getgenv() returns
        -- a proxy table with __iter): every top-level function outside getrenv() (other
        -- than engine functions Stats / PluginManager omitted from lifecycle.is_engine_global)
        -- must be marked as an executor closure.
        local engine_globals_not_in_renv = {
            Stats = true,
            PluginManager = true,
        }
        local checked_count = 0
        for key, val in genv do
            if type(val) == "function" and renv[key] == nil then
                if engine_globals_not_in_renv[key] then
                    assert(
                        not isexecutorclosure(val),
                        "engine global falsely marked executor closure: " .. tostring(key)
                    )
                else
                    checked_count += 1
                    assert(
                        isexecutorclosure(val),
                        "unmarked executor closure found in getgenv(): " .. tostring(key)
                    )
                end
            end
        end
        assert(checked_count > 30, "expected >30 executor globals in getgenv(), got " .. tostring(checked_count))

        -- filtergc("function", { IgnoreExecutor = true }) excludes all marked globals
        -- and still finds the unmarked game closure.
        local saw_game_probe = false
        for _, candidate in ipairs(filtergc("function", { IgnoreExecutor = true })) do
            assert(not isexecutorclosure(candidate), "filtergc IgnoreExecutor returned an executor closure")
            assert(marked_set[candidate] == nil, "filtergc returned marked executor global: " .. tostring(marked_set[candidate]))
            if candidate == game_probe_marker then
                saw_game_probe = true
            end
        end
        assert(saw_game_probe, "expected unmarked game closure in filtergc result")
        _G.__host_game_probe = nil
        return true
    "#;

    let main_ok: bool = lua
        .load(check_script)
        .eval()
        .expect("full-host executor global marking, getrenv isolation, and filtergc exclusion");
    assert!(main_ok);

    // Also verify all 13 + getgenv/getrenv/filtergc inside a real Actor VM.
    lua.globals().set("__actor_check_script", check_script).unwrap();
    let actor_ok: bool = lua
        .load(
            r#"
            local actor = getactors()[1]
            assert(actor ~= nil, "expected Actor instance")
            return run_on_actor(actor, __actor_check_script)
        "#,
        )
        .eval()
        .expect("Actor VM executor global marking, getrenv isolation, and filtergc exclusion");
    assert!(actor_ok);
}

#[test]
fn a_running_thread_may_defer_itself_without_arguments() {
    // Roblox (checked on a server): `task.defer(coroutine.running())` then a
    // yield resumes the thread later; with arguments, or a second defer while
    // queued, it errors; a thread that returns before the defer is dropped.
    let (lua, scheduler) = runtime();
    lua.load(
        r##"
        log = {}
        local t = coroutine.create(function()
            local ok = pcall(task.defer, coroutine.running())
            local ok2, e2 = pcall(task.defer, coroutine.running())
            local ok3, e3 = pcall(task.defer, coroutine.running(), 1)
            table.insert(log, tostring(ok) .. "|" .. tostring(e2) .. "|" .. tostring(e3))
            local n = select("#", coroutine.yield())
            table.insert(log, "resumed " .. n)
        end)
        coroutine.resume(t)
        local done = coroutine.create(function() task.defer(coroutine.running()) end)
        coroutine.resume(done)
    "##,
    )
    .exec()
    .unwrap();
    let report = scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(10));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(
        lua.load("return table.concat(log, ';')").eval::<String>().unwrap(),
        "true|Cannot call task.defer on a thread that is already 'deferred' in the task library|cannot defer non-suspended coroutine with arguments;resumed 0"
    );
}

#[test]
fn a_task_that_never_yields_times_out_with_roblox_message() {
    // Roblox stops a script that runs too long without yielding with
    // "Script timeout: exhausted allowed execution time".
    let (lua, scheduler) = runtime();
    let function = lua.load("while true do end").into_function().unwrap();
    let mut policy = TaskPolicy::default();
    policy.non_yielding_limit = Duration::from_millis(40);
    let thread = scheduler::enqueue_with_policy(&lua, function, MultiValue::new(), policy).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(5));
        if let Some(outcome) = scheduler::take_outcome(&scheduler, &thread) {
            assert!(
                matches!(&outcome, TaskOutcome::TimedOut(message) if message == scheduler::SCRIPT_TIMEOUT),
                "{outcome:?}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "the task never timed out");
    }
}
