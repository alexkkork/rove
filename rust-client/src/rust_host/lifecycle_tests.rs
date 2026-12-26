use super::*;
use crate::rust_host::{scheduler, world::World};
use serde_json::json;

fn session(snapshot: &Json) -> (Lua, WorldRef) {
    let mut snapshot = snapshot.clone();
    let fields = snapshot
        .as_object_mut()
        .expect("world test snapshot must be an object");
    fields.entry("version").or_insert(json!(1));
    fields.entry("sequence").or_insert(json!(0));
    let world = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
    let lua = Lua::new();
    super::super::integrity::install(&lua).unwrap();
    scheduler::install(&lua, &Rc::new(RefCell::new(scheduler::Scheduler::new()))).unwrap();
    super::super::world::install(&lua, &world).unwrap();
    super::super::source_helpers::install(&lua, &world).unwrap();
    install(&lua, &world).unwrap();
    (lua, world)
}

#[test]
fn game_require_and_experience_follow_the_active_root() {
    let (lua, ctx) = session(&json!({"nodes":[]}));
    let resolve = || {
        let target = resolve_require_path(&lua, &ctx, "@game/Pkg/./Module", &Value::Nil).unwrap();
        world::instance_id(&target).unwrap()
    };
    for (base, root, name) in [(0, world::SNAPSHOT_ROOT, "early"), (3, "received", "late")] {
        let mut actions = vec![];
        if base != 0 {
            actions.push(json!({"kind":"create","sequence":base+1,"node":{
                "id":root,"class_name":"DataModel","name":"received","properties":{"GameId":321}}}));
        }
        actions.push(json!({"kind":"create","sequence":base+2,"node":{
            "id":format!("{name}-pkg"),"class_name":"Folder","name":"Pkg","parent":root}}));
        actions.push(json!({"kind":"create","sequence":base+3,"node":{
            "id":name,"class_name":"ModuleScript","name":"Module","parent":format!("{name}-pkg")}}));
        world::apply_delta_with_lua(&lua, &ctx, &json!({
            "version":1,"delta":true,"sequence":base+3,"actions":actions
        }), None).unwrap();
        assert_eq!(resolve(), name);
    }
    assert_eq!(crate::rust_host::scoped_user::experience(&ctx), 321);
    world::apply_delta_with_lua(&lua, &ctx, &json!({
        "version":1,"delta":true,"sequence":7,
        "actions":[{"kind":"destroy","sequence":7,"id":"received"}]
    }), None).unwrap();
    assert_eq!(resolve(), "early");
    assert_eq!(crate::rust_host::scoped_user::experience(&ctx), 0);
}

#[test]
fn pinned_builtin_single_entry_validation_accepts_exact_member_only() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let bundle = crate::runtime_sources::load_builtin_player_scripts(root).unwrap();
    let item = bundle
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry.get("bytecode_provenance").is_some())
        .expect("pinned bundle should include a compiled player script");

    // Compilation validates one selected item against the complete trusted
    // bundle. Passing a singleton bundle to whole-bundle validation used to
    // reject every otherwise-valid pinned script.
    super::validate_builtin_entry(item).unwrap();

    let mut changed = item.clone();
    changed["source"] = json!("-- altered source");
    assert!(super::validate_builtin_entry(&changed).is_err());
}

fn run_scheduler(lua: &Lua) -> Vec<String> {
    let scheduler = lua
        .app_data_ref::<scheduler::SchedulerRef>()
        .unwrap()
        .clone();
    let mut errors = Vec::new();
    for _ in 0..3 {
        let report = scheduler::step(
            lua,
            &scheduler,
            std::time::Instant::now() + std::time::Duration::from_secs(1),
            std::time::Duration::from_millis(30),
        );
        errors.extend(report.errors);
    }
    errors.extend(scheduler::drain_errors(&scheduler));
    errors
}

#[test]
fn cancelled_require_callers_do_not_resume_and_shared_module_cache_still_completes() {
    for fail in [false, true] {
        // require starts the module at once (as on Roblox), so the module
        // waits long enough to still be pending after the first step.
        let source = if fail {
            "task.wait(0.5); shared.module_runs=(shared.module_runs or 0)+1; error('expected module failure')"
        } else {
            "task.wait(0.5); shared.module_runs=(shared.module_runs or 0)+1; return {answer=42}"
        };
        let (lua, world) = session(&json!({
            "nodes":[
                {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
                {"id":"slow","class_name":"ModuleScript","name":"Slow","parent":"root","server_owned":true}
            ],"script_sources":{"slow":{"source":source}}
        }));
        lua.globals().set("slow", world::instance(&lua, &world, "slow").unwrap()).unwrap();
        lua.load(r#"
            resumed = 0; active_result = nil
            first = task.spawn(function() pcall(require, slow); resumed += 1 end)
            second = task.spawn(function() pcall(require, slow); resumed += 1 end)
            task.spawn(function() active_result = table.pack(pcall(require, slow)) end)
        "#).exec().unwrap();
        let sched = lua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
        let report = scheduler::step(&lua, &sched, std::time::Instant::now(), std::time::Duration::from_millis(100));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        lua.load("assert(active_result == nil); task.cancel(first); task.cancel(second)").exec().unwrap();
        let errors = run_scheduler(&lua);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(lua.globals().get::<i64>("resumed").unwrap(), 0, "fail={fail}");
        lua.load("task.spawn(function() cached_result = table.pack(pcall(require, slow)) end)").exec().unwrap();
        assert!(run_scheduler(&lua).is_empty());
        lua.load("assert(shared.module_runs == 1 and active_result[1] == cached_result[1])").exec().unwrap();
        if fail {
            lua.load("assert(active_result[1] == false and active_result[2] == 'Requested module experienced an error while loading' and cached_result[2] == active_result[2])").exec().unwrap();
        } else {
            lua.load("assert(active_result[1] == true and active_result[2].answer == 42 and active_result[2] == cached_result[2])").exec().unwrap();
        }
    }
}

#[test]
fn cancelled_require_waiters_do_not_accumulate_while_module_execution_is_pending() {
    let (lua, world) = session(&json!({
        "nodes":[
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"slow","class_name":"ModuleScript","name":"Slow","parent":"root","server_owned":true}
        ],"script_sources":{"slow":{"source":"task.wait(60); return 42"}}
    }));
    lua.globals().set("slow", world::instance(&lua, &world, "slow").unwrap()).unwrap();
    lua.load("resumed=0; function start() caller=task.spawn(function() assert(require(slow) == 42); resumed+=1 end) end; function cancel() task.cancel(caller) end")
        .exec().unwrap();
    let start: Function = lua.globals().get("start").unwrap();
    let cancel: Function = lua.globals().get("cancel").unwrap();
    let sched = lua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    for _ in 0..128 {
        start.call::<()>(()).unwrap();
        let report = scheduler::step(&lua, &sched, std::time::Instant::now(), std::time::Duration::from_millis(100));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        cancel.call::<()>(()).unwrap();
    }
    let lifecycle = lua.app_data_ref::<Rc<RefCell<Lifecycle>>>().unwrap().clone();
    assert_eq!(lifecycle.borrow().modules["slow"].waiters.len(), 1);
    start.call::<()>(()).unwrap();
    assert!(scheduler::step(&lua, &sched, std::time::Instant::now(), std::time::Duration::from_millis(100)).errors.is_empty());
    let report = scheduler::step(&lua, &sched, std::time::Instant::now() + std::time::Duration::from_secs(61), std::time::Duration::from_millis(100));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(lua.globals().get::<i64>("resumed").unwrap(), 1);
    assert!(lifecycle.borrow().modules["slow"].waiters.is_empty());
}

#[test]
fn require_runs_a_non_yielding_module_before_returning() {
    // Checked on a Roblox server: require runs the module at once, so a
    // defer queued before the require runs after it, a defer the module
    // queues runs after the requirer's following code, and require works in
    // a metamethod. HD Admin's loader depends on this order.
    let snapshot = json!({
        "nodes": [
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"m1","class_name":"ModuleScript","name":"A","parent":"root","server_owned":true},
            {"id":"m2","class_name":"ModuleScript","name":"B","parent":"root","server_owned":true}
        ],
        "script_sources": {
            "m1":{"source":"table.insert(shared.log,'body'); task.defer(function() table.insert(shared.log,'module defer') end); return {x=1}"},
            "m2":{"source":"return {x=2}"}
        }
    });
    let (lua, world) = session(&snapshot);
    lua.globals().set("module_a", world::instance(&lua, &world, "m1").unwrap()).unwrap();
    lua.globals().set("module_b", world::instance(&lua, &world, "m2").unwrap()).unwrap();
    let task: Function = lua
        .load("return function() shared.log={}; task.defer(function() table.insert(shared.log,'earlier defer') end); local a=require(module_a); table.insert(shared.log,'after '..a.x); local t=setmetatable({}, {__index=function() return require(module_b).x end}); table.insert(shared.log,'meta '..t.y) end")
        .eval()
        .unwrap();
    scheduler::enqueue(&lua, task, MultiValue::new()).unwrap();
    let errors = run_scheduler(&lua);
    let log = lua
        .load("return table.concat(shared.log, ',')")
        .eval::<String>()
        .unwrap();
    assert_eq!(log, "body,after 1,meta 2,earlier defer,module defer", "errors={errors:?}");
}

#[test]
fn module_require_caches_local_module_results() {
    let snapshot = json!({
        "nodes": [
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"module1","class_name":"ModuleScript","name":"Config","parent":"root","server_owned":true}
        ],
        "script_sources": {"module1":{"source":"shared.module_runs=(shared.module_runs or 0)+1; return {answer=42}"}}
    });
    let (lua, world) = session(&snapshot);
    let module = world::instance(&lua, &world, "module1").unwrap();
    lua.globals().set("config_module", module).unwrap();
    let task: Function = lua
        .load("return function() local a=require(config_module); local b=require(config_module); shared.module_answer=a==b and a.answer end")
        .eval()
        .unwrap();
    scheduler::enqueue(&lua, task, MultiValue::new()).unwrap();
    let scheduler_errors = run_scheduler(&lua);
    let answer = lua
        .load("return shared.module_answer")
        .eval::<Value>()
        .unwrap();
    let status = lua
        .load("local s=client.scriptStatus(); return s.modules_loaded, s.modules_loading, s.modules_failed, s.details[1] and s.details[1].error")
        .eval::<MultiValue>()
        .unwrap();
    assert!(
        matches!(answer, Value::Integer(42)),
        "answer={answer:?}, status={status:?}, scheduler_errors={scheduler_errors:?}"
    );
    assert_eq!(
        lua.load("return shared.module_runs")
            .eval::<i64>()
            .unwrap(),
        1
    );
    assert_eq!(
        lua.load("return #getloadedmodules()")
            .eval::<i64>()
            .unwrap(),
        1
    );
    assert_eq!(
        lua.load("return #getrunningscripts()")
            .eval::<i64>()
            .unwrap(),
        0,
        "a finished ModuleScript is loaded but no longer running"
    );
}

#[test]
fn executor_and_engine_environments_are_distinct_and_script_scopes_are_clean() {
    let snapshot = json!({
        "nodes": [
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"env-module","class_name":"ModuleScript","name":"EnvProbe","parent":"root","server_owned":true},
            {"id":"env-module-reader","class_name":"ModuleScript","name":"EnvReader","parent":"root","server_owned":true}
        ],
        "script_sources": {
            "env-module":{"source":r#"
                _G.from_first = 'engine shared _G'
                shared.from_first = 'engine shared table'
                return {
                    script = script,
                    has_executor = getgenv ~= nil or pcall(loadstring, 'return 1') or request ~= nil,
                    marker = __environmentProbeMarker,
                    engine_debug = debug.getinfo == nil and type(debug.info) == 'function',
                    shared = shared,
                    globals = _G,
                }
            "#},
            "env-module-reader":{"source":r#"
                return {g = _G.from_first, shared = shared.from_first, env = _G}
            "#}
        }
    });
    let (lua, world) = session(&snapshot);
    let module = world::instance(&lua, &world, "env-module").unwrap();
    lua.globals().set("env_probe_module", module.clone()).unwrap();
    let task: Function = lua.load(r#"return function()
        local executor = getgenv()
        local engine = getrenv()
        assert(getgenv() == executor and getrenv() == engine)
        assert(executor ~= engine and executor._G == executor)
        assert(engine._G == getrenv()._G and engine._G ~= engine and engine._G ~= executor._G)
        assert(_G == executor)
        assert(engine.getgenv == nil and engine.getrenv == nil)
        -- Game scripts get Roblox's own loadstring, which is never enabled on a
        -- client; it is not the executor's.
        assert(engine.loadstring ~= loadstring and not pcall(engine.loadstring, 'return 1'))
        assert(engine.request == nil and engine.debug.getinfo == nil)
        assert(type(engine.debug.info) == 'function' and engine.debug.traceback == debug.traceback)
        assert(engine.shared == shared and engine.task == task and engine.require == require)
        executor.__environmentProbeMarker = 'executor only'
        assert(getgenv().__environmentProbeMarker == 'executor only')
        local values = require(env_probe_module)
        local scope = getsenv(env_probe_module)
        local reader = require(game:FindFirstChild('EnvReader'))
        assert(values.script == env_probe_module and scope.script == env_probe_module)
        assert(not values.has_executor and values.marker == nil)
        assert(values.engine_debug and values.shared == shared and values.globals == engine._G)
        assert(reader.g == 'engine shared _G' and reader.shared == 'engine shared table')
        assert(reader.env == engine._G)
        return true
    end"#).eval().unwrap();
    scheduler::enqueue(&lua, task, MultiValue::new()).unwrap();
    let errors = run_scheduler(&lua);
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn script_environment_has_roblox_proxy_and_metatable_globals() {
    let snapshot = json!({"nodes":[{"id":"root","class_name":"DataModel","name":"game","server_owned":true}]});
    let (lua, _world) = session(&snapshot);
    // Janitor (in HD Admin and many games) does this at load time.
    let ok = lua
        .load(r#"
            local engine = getrenv()
            local p = engine.newproxy(true)
            engine.getmetatable(p).__tostring = function() return "IndicesReference" end
            return tostring(p), engine.getmetatable(setmetatable({}, {__metatable = "locked"}))
        "#)
        .eval::<(String, String)>()
        .unwrap();
    assert_eq!(ok, ("IndicesReference".into(), "locked".into()));
}

#[test]
fn client_scripts_have_scoped_user_constructors() {
    // Use full engine bindings. The tiny session() fixture in this file
    // deliberately does not install the datatype constructors.
    let (lua, world) = crate::rust_host::editable_tests::setup().unwrap();
    crate::rust_host::world::set_engine_property(&world, "game", "GameId", json!(71), None).unwrap();
    let env = super::script_environment(&lua, mlua::Value::Nil).unwrap();
    lua.load(r#"
        local user = User.fromId(619)
        assert(typeof(user) == "User" and user.Id == 619 and user.DomainId == game.GameId)
        assert(User.fromString(user:ToString()) == user)
        assert(not pcall(function() User.fromId = nil end))
    "#).set_environment(env).exec().unwrap();
}

#[test]
fn engine_globals_read_through_a_native_index_and_any_missing_name_is_nil() {
    let snapshot = json!({"nodes":[{"id":"root","class_name":"DataModel","name":"game","server_owned":true}]});
    let (lua, _world) = session(&snapshot);
    let engine: Table = lua.load("return getrenv()").eval().unwrap();
    let index: Function = engine.metatable().unwrap().raw_get("__index").unwrap();
    assert_eq!(index.info().what, "C");
    // `game` comes from the live globals, where the DataModel may arrive late.
    let game: Value = lua.globals().raw_get("game").unwrap();
    assert!(matches!(game, Value::UserData(_)));
    assert_eq!(engine.get::<Value>("game").unwrap(), game);
    // Every other missing name is nil: a name that is not UTF-8 (it used to
    // raise "string expected, got string"), an ordinary one, a non-string key.
    assert_eq!(engine.get::<Value>(lua.create_string(b"\xff\xfe").unwrap()).unwrap(), Value::Nil);
    assert_eq!(engine.get::<Value>("nothingHere").unwrap(), Value::Nil);
    assert_eq!(engine.get::<Value>(1).unwrap(), Value::Nil);
    // Executor globals stay out of the engine table.
    assert_eq!(engine.get::<Value>("getgenv").unwrap(), Value::Nil);
}

#[test]
fn a_game_scripts_imports_are_resolved_once_when_it_loads() {
    let snapshot = json!({
        "nodes": [
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"imports","class_name":"ModuleScript","name":"Imports","parent":"root","server_owned":true}
        ],
        "script_sources": {"imports":{"source":r#"
            return {
                import = function() return ImportProbe.value end,
                live = function() return shared.import_probe end,
                own = function() return script end,
                root = function() return game end,
            }
        "#}}
    });
    let (lua, world) = session(&snapshot);
    lua.globals().set("imports_module", world::instance(&lua, &world, "imports").unwrap()).unwrap();
    let task: Function = lua.load(r#"return function()
        local engine = getrenv()
        engine.ImportProbe = { value = "at load" }
        shared.import_probe = "first"
        local m = require(imports_module)
        local seen = { m.import() }
        -- As on Roblox, an import is a constant of the loaded script: a
        -- global replaced afterwards is not read again...
        engine.ImportProbe = { value = "replaced" }
        table.insert(seen, m.import())
        -- ...while game, workspace, script and shared (Roblox's mutable
        -- globals) and everything reached through them are read each time.
        table.insert(seen, m.live())
        shared.import_probe = "second"
        table.insert(seen, m.live())
        table.insert(seen, tostring(m.own() == imports_module and m.root() == game))
        -- getsenv hands the environment to the executor, which may put
        -- anything in it: the script's globals are read from it again.
        getsenv(imports_module)
        table.insert(seen, m.import())
        shared.import_seen = table.concat(seen, ",")
    end"#).eval().unwrap();
    scheduler::enqueue(&lua, task, MultiValue::new()).unwrap();
    let errors = run_scheduler(&lua);
    assert!(errors.is_empty(), "{errors:?}");
    let seen: String = lua.load("return shared.import_seen").eval().unwrap();
    assert_eq!(seen, "at load,at load,first,second,true,replaced");
}

#[test]
fn bytecode_compiled_without_mutable_globals_keeps_chains_from_them_live() {
    let snapshot = json!({"nodes":[{"id":"root","class_name":"DataModel","name":"game","server_owned":true}]});
    let (lua, _world) = session(&snapshot);
    let env = super::script_environment(&lua, Value::Nil).unwrap();
    let engine: Table = lua.load("return getrenv()").eval().unwrap();
    let probe = |text: &str| lua.load(format!("return {{ value = '{text}' }}")).eval::<Table>().unwrap();
    engine.raw_set("ImportProbe", probe("at load")).unwrap();
    let shared: Table = lua.globals().get("shared").unwrap();
    shared.set("import_probe", "first").unwrap();
    // Any Luau compiler without Roblox's list of mutable globals makes both
    // chains imports (Rove's pinned player scripts are compiled this way).
    let bytecode = mlua::chunk::Compiler::new()
        .compile("return function() return ImportProbe.value, shared.import_probe, _G.import_probe end")
        .unwrap();
    let chunk = super::super::integrity::load_bytecode_in(&lua, "=probe", &[], &bytecode, Some(&env)).unwrap();
    let read: Function = chunk.call(()).unwrap();
    let first: (String, String, Value) = read.call(()).unwrap();
    assert_eq!((first.0.as_str(), first.1.as_str(), &first.2), ("at load", "first", &Value::Nil));
    engine.raw_set("ImportProbe", probe("replaced")).unwrap();
    shared.set("import_probe", "second").unwrap();
    engine.get::<Table>("_G").unwrap().set("import_probe", 3).unwrap();
    let second: (String, String, i64) = read.call(()).unwrap();
    assert_eq!((second.0.as_str(), second.1.as_str(), second.2), ("at load", "second", 3));
    // The same bytecode loaded as executor code resolves nothing at load.
    let loose = super::super::integrity::load_bytecode(&lua, "=probe", &[], &bytecode).unwrap();
    loose.set_environment(env.clone()).unwrap();
    let read: Function = loose.call(()).unwrap();
    assert_eq!(read.call::<(String, String, i64)>(()).unwrap().0, "replaced");
}

#[test]
fn engine_service_globals_follow_late_world_refreshes() {
    let snapshot = json!({
        "nodes":[
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true}
        ]
    });
    let (lua, world) = session(&snapshot);
    let before: bool = lua
        .load("local engine=getrenv(); return engine.game==game and engine.workspace==nil")
        .eval()
        .unwrap();
    assert!(before);

    super::super::world::apply_delta_with_lua(
        &lua,
        &world,
        &json!({
            "version":1,"delta":true,"sequence":1,"services":{"Workspace":"workspace"},"actions":[{
                "kind":"create","sequence":1,"node":{
                    "id":"workspace","class_name":"Workspace","name":"Workspace",
                    "parent":"root","server_owned":true,"properties":{}
                }
            }]
        }),
        None,
    )
    .unwrap();

    let after: bool = lua
        .load("local engine=getrenv(); return engine.workspace==workspace and engine.workspace:IsA('Workspace')")
        .eval()
        .unwrap();
    assert!(after);
}

#[test]
fn clone_source_lookup_follows_catalog_origin_without_exposing_protected_text() {
    let snapshot = json!({
        "nodes": [
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"authored","class_name":"ModuleScript","name":"Authored","parent":"root","server_owned":true,"properties":{"Source":"return 'not the admitted source'"}},
            {"id":"protected","class_name":"ModuleScript","name":"Protected","parent":"root","server_owned":true,"properties":{"Source":"server text must stay hidden"}}
        ],
        "script_sources": {
            "authored":{"source":"return 'admitted source'"},
            "protected":{"reason":"code_unavailable"}
        }
    });
    let (lua, world) = session(&snapshot);
    let authored_direct = world::instance(&lua, &world, "authored").unwrap();
    assert_eq!(
        script_code(&lua, &world, authored_direct).unwrap()["source"],
        "return 'admitted source'"
    );
    let authored_clone = world::clone_instance(&lua, &world, "authored").unwrap();
    let authored_code = script_code(&lua, &world, authored_clone).unwrap();
    assert_eq!(authored_code["source"], "return 'admitted source'");

    let protected_clone = world::clone_instance(&lua, &world, "protected").unwrap();
    let protected_id = world::instance_id(&protected_clone).unwrap();
    std::sync::Arc::make_mut(&mut world.borrow_mut().script_catalog)
        .insert(protected_id, std::sync::Arc::new(crate::rust_host::world::CatalogEntry::from_json(json!({"reason":"code_unavailable"})).unwrap()));
    assert!(script_code(&lua, &world, protected_clone)
        .unwrap_err()
        .to_string()
        .contains("code_unavailable"));
}

#[test]
fn a_module_copy_keeps_its_code_after_the_server_destroys_the_module_it_copies() {
    // Steal An Egg: the server sends each late controller through PlayerGui,
    // the client copies it into ReplicatedStorage and the server then destroys
    // the one it sent. On Roblox the copy holds its own bytecode and loads.
    let snapshot = json!({
        "nodes": [
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"controllers","class_name":"Folder","name":"Controllers","parent":"root","server_owned":true},
            {"id":"transit","class_name":"Folder","name":"AssetStreamTransit","parent":"root","server_owned":true},
            {"id":"sent","class_name":"ModuleScript","name":"LateController","parent":"transit","server_owned":true}
        ],
        "script_sources": {"sent":{"source":"return 'late controller'"}}
    });
    let (lua, world) = session(&snapshot);
    // A session's world bindings make the world the VM's (Clone() records
    // its copies there).
    lua.set_app_data(world.clone());
    lua.globals().set("sent", world::instance(&lua, &world, "sent").unwrap()).unwrap();
    lua.globals().set("controllers", world::instance(&lua, &world, "controllers").unwrap()).unwrap();
    let copy: Value = lua
        .load("local copy = sent:Clone(); copy.Parent = controllers; local copy2 = copy:Clone(); copy2.Parent = controllers; shared.copy2 = copy2; return copy")
        .eval()
        .unwrap();
    let copy_id = world::instance_id(&copy).unwrap();
    assert!(!world.borrow().nodes[&copy_id].server_owned);
    world.borrow_mut().apply_delta(&json!({
        "version":1,"delta":true,"sequence":1,
        "actions":[{"kind":"remove","sequence":1,"id":"sent"}],
        "script_sources":{"$catalog_delta":true,"upsert":{},"remove":["sent"]}
    }), None).unwrap();
    assert!(world.borrow().script_catalog.get("sent").is_none());
    assert_eq!(script_code(&lua, &world, copy.clone()).unwrap()["source"], "return 'late controller'");
    // Once nothing holds the destroyed module, the world forgets it.
    lua.globals().set("sent", Value::Nil).unwrap();
    assert_eq!(world.borrow_mut().forget_destroyed(&["sent".to_owned()]), 1);
    assert!(!world.borrow().nodes.contains_key("sent"));
    assert_eq!(script_code(&lua, &world, copy.clone()).unwrap()["source"], "return 'late controller'");
    lua.globals().set("copy", copy).unwrap();
    let task: Function = lua
        .load("return function() shared.got = require(copy); shared.got2 = require(shared.copy2) end")
        .eval()
        .unwrap();
    scheduler::enqueue(&lua, task, MultiValue::new()).unwrap();
    let errors = run_scheduler(&lua);
    assert!(errors.is_empty(), "{errors:?}");
    let got: (String, String) = lua.load("return shared.got, shared.got2").eval().unwrap();
    assert_eq!(got, ("late controller".to_owned(), "late controller".to_owned()));
    // The copies' code goes with them: forgetting a destroyed copy drops it.
    lua.load("copy:Destroy()").exec().unwrap();
    lua.globals().set("copy", Value::Nil).unwrap();
    assert!(world.borrow().clone_code.contains_key(&copy_id));
    assert_eq!(world.borrow_mut().forget_destroyed(&[copy_id.clone()]), 1);
    assert!(!world.borrow().clone_code.contains_key(&copy_id));
    assert_eq!(world.borrow().clone_code.len(), 1);
}

#[test]
fn a_module_copy_keeps_the_received_bytecode_of_a_module_whose_catalog_entry_is_blocked() {
    // Steal An Egg's TundraBossController.Fight: its catalog entry is blocked
    // (an unrecognized signature envelope), so its only code is its received
    // Source, which Clone() copies. The copy still runs it after the server
    // destroys the module and the world forgets it; a protected module's
    // received text still stays hidden.
    let bytecode = mlua::chunk::Compiler::new().compile("return 'fight'").unwrap();
    let hex: String = bytecode.iter().map(|byte| format!("{byte:02x}")).collect();
    let snapshot = json!({
        "nodes": [
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"controllers","class_name":"Folder","name":"Controllers","parent":"root","server_owned":true},
            {"id":"sent","class_name":"ModuleScript","name":"Fight","parent":"root","server_owned":true,
             "properties":{"Source":{"$bytes_hex":hex}}},
            {"id":"protected","class_name":"ModuleScript","name":"Protected","parent":"root","server_owned":true,
             "properties":{"Source":"return 'server text must stay hidden'"}}
        ],
        "script_sources": {
            "sent":{"reason":"unrecognized-signature-envelope"},
            "protected":{"reason":"code_unavailable"}
        }
    });
    let (lua, world) = session(&snapshot);
    lua.set_app_data(world.clone());
    for id in ["sent", "protected", "controllers"] {
        lua.globals().set(id, world::instance(&lua, &world, id).unwrap()).unwrap();
    }
    let copy: Value = lua
        .load("local copy = sent:Clone(); copy.Parent = controllers; shared.hidden = protected:Clone(); return copy")
        .eval()
        .unwrap();
    let copy_id = world::instance_id(&copy).unwrap();
    // Nothing catalogued to pin: the copy reads the module's received bytecode.
    assert!(!world.borrow().clone_code.contains_key(&copy_id));
    let has_bytecode = |item: Json| item["bytecode_hex"].as_str().is_some_and(|hex| !hex.is_empty());
    assert!(has_bytecode(script_code(&lua, &world, copy.clone()).unwrap()));
    world.borrow_mut().apply_delta(&json!({
        "version":1,"delta":true,"sequence":2,
        "actions":[{"kind":"remove","sequence":1,"id":"sent"},{"kind":"remove","sequence":2,"id":"protected"}],
        "script_sources":{"$catalog_delta":true,"upsert":{},"remove":["sent","protected"]}
    }), None).unwrap();
    lua.globals().set("sent", Value::Nil).unwrap();
    lua.globals().set("protected", Value::Nil).unwrap();
    assert_eq!(world.borrow_mut().forget_destroyed(&["sent".to_owned(), "protected".to_owned()]), 2);
    assert!(has_bytecode(script_code(&lua, &world, copy.clone()).unwrap()));
    let hidden: Value = lua.load("return shared.hidden").eval().unwrap();
    assert!(script_code(&lua, &world, hidden).unwrap_err().to_string().contains("code_unavailable"));
    lua.globals().set("copy", copy).unwrap();
    let task: Function = lua
        .load("return function() shared.got = require(copy) end")
        .eval()
        .unwrap();
    scheduler::enqueue(&lua, task, MultiValue::new()).unwrap();
    let errors = run_scheduler(&lua);
    assert!(errors.is_empty(), "{errors:?}");
    let got: String = lua.load("return shared.got").eval().unwrap();
    assert_eq!(got, "fight");
}

#[test]
fn local_player_scripts_container_is_created_once_after_late_initial_world() {
    let snapshot = json!({
        "initial_replication_complete":false,
        "nodes":[
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"players","class_name":"Players","name":"Players","parent":"root","server_owned":true}
        ]
    });
    let (lua, world) = session(&snapshot);
    assert_eq!(reconcile(&lua, &world).unwrap()["running"], 0);
    world.borrow_mut().apply_delta(&json!({
        "version":1,"delta":true,"sequence":1,"actions":[{
            "kind":"create","sequence":1,"id":"player","node":{"id":"player","class_name":"Player","name":"Local","parent":"players","server_owned":true,"properties":{}}
        }],
        "local_player":"player","initial_replication_complete":true
    }), None).unwrap();
    reconcile(&lua, &world).unwrap();
    let created: Vec<String> = world::children(&world, "player").into_iter().filter(|id| {
        world.borrow().nodes.get(id).is_some_and(|node| node.class_name == "PlayerScripts")
    }).collect();
    assert_eq!(created.len(), 1);
    assert!(!world.borrow().nodes[&created[0]].server_owned);
    reconcile(&lua, &world).unwrap();
    let count = world::children(&world, "player").into_iter().filter(|id| {
        world.borrow().nodes.get(id).is_some_and(|node| node.class_name == "PlayerScripts")
    }).count();
    assert_eq!(count, 1);
}

#[test]
fn existing_server_player_scripts_instance_is_preserved() {
    let snapshot = json!({
        "initial_replication_complete":true,
        "local_player":"player",
        "nodes":[
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"players","class_name":"Players","name":"Players","parent":"root","server_owned":true},
            {"id":"player","class_name":"Player","name":"Local","parent":"players","server_owned":true},
            {"id":"existing","class_name":"PlayerScripts","name":"PlayerScripts","parent":"player","server_owned":true}
        ]
    });
    let (lua, world) = session(&snapshot);
    reconcile(&lua, &world).unwrap();
    let containers: Vec<String> = world::children(&world, "player").into_iter().filter(|id| {
        world.borrow().nodes.get(id).is_some_and(|node| node.class_name == "PlayerScripts")
    }).collect();
    assert_eq!(containers, vec!["existing"]);
    assert!(world.borrow().nodes["existing"].server_owned);
}

#[test]
fn actor_lifecycle_does_not_create_player_scripts_container() {
    let snapshot = json!({
        "nodes":[
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"player","class_name":"Player","name":"Local","parent":"root","server_owned":true}
        ],
        "local_player":"player"
    });
    let (lua, world) = session(&snapshot);
    set_actor_id(&lua, Some("actor-1".into())).unwrap();
    reconcile(&lua, &world).unwrap();
    assert!(world::children(&world, "player").into_iter().all(|id| {
        world.borrow().nodes.get(&id).is_none_or(|node| node.class_name != "PlayerScripts")
    }));
}

#[test]
fn require_waits_across_scheduler_polls_and_wakes_concurrent_callers() {
    let snapshot = json!({
        "nodes": [
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"module1","class_name":"ModuleScript","name":"Slow","parent":"root","server_owned":true}
        ],
        "script_sources": {"module1":{"source":"task.wait(0); shared.module_runs=(shared.module_runs or 0)+1; return {answer=99}"}}
    });
    let (lua, world) = session(&snapshot);
    lua.globals()
        .set(
            "slow_module",
            world::instance(&lua, &world, "module1").unwrap(),
        )
        .unwrap();
    let caller: Function = lua
        .load(
            "return function() local value=require(slow_module); getgenv().answer=value.answer end",
        )
        .eval()
        .unwrap();
    scheduler::enqueue(&lua, caller.clone(), MultiValue::new()).unwrap();
    scheduler::enqueue(&lua, caller, MultiValue::new()).unwrap();
    let scheduler_ref = lua
        .app_data_ref::<scheduler::SchedulerRef>()
        .unwrap()
        .clone();
    scheduler::step(
        &lua,
        &scheduler_ref,
        std::time::Instant::now(),
        std::time::Duration::from_millis(30),
    );
    assert_eq!(
        lua.load("return getgenv().answer").eval::<Value>().unwrap(),
        Value::Nil
    );
    let scheduler_errors = run_scheduler(&lua);
    let answer = lua.load("return getgenv().answer").eval::<Value>().unwrap();
    let status = lua
        .load("local s=client.scriptStatus(); return s.modules_loaded, s.modules_loading, s.modules_failed, s.details[1] and s.details[1].error")
        .eval::<MultiValue>()
        .unwrap();
    assert!(
        matches!(answer, Value::Integer(99)),
        "answer={answer:?}, status={status:?}, scheduler_errors={scheduler_errors:?}"
    );
    assert_eq!(
        lua.load("return shared.module_runs")
            .eval::<i64>()
            .unwrap(),
        1
    );
}

#[test]
fn required_module_runs_with_its_instance_owner_and_inherits_caller_identity() {
    let (lua, world) = session(&json!({
        "nodes": [
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"module8","class_name":"ModuleScript","name":"Module8","parent":"root","server_owned":true},
            {"id":"module2","class_name":"ModuleScript","name":"Module2","parent":"root","server_owned":true},
            {"id":"caller2","class_name":"LocalScript","name":"Caller2","parent":"root","server_owned":true}
        ],
        "script_sources": {
            "module8":{"source":"shared.record_module_context('module8'); task.spawn(function() shared.record_module_context('module8_child') end); task.wait(0); return {answer=42}"},
            "module2":{"source":"shared.record_module_context('module2'); task.spawn(function() shared.record_module_context('module2_child') end); task.wait(0); return {answer=24}"}
        }
    }));
    super::super::script_threads::install(&lua).unwrap();
    // Game modules expose only engine globals. A test-owned observer called
    // through shared records the real calling coroutine's executor metadata.
    lua.load(r#"function shared.record_module_context(prefix)
        local root = getgenv()
        root[prefix..'_owner'] = getcallingscript()
        root[prefix..'_identity'] = getthreadidentity()
        root[prefix..'_executor'] = checkcaller()
    end"#).exec().unwrap();

    lua.globals()
        .set("module8", world::instance(&lua, &world, "module8").unwrap())
        .unwrap();
    lua.globals()
        .set("module2", world::instance(&lua, &world, "module2").unwrap())
        .unwrap();

    // An executor-owned caller remains identity 8 while its required module
    // gets the ModuleScript that supplied its actual environment.
    let caller8: Function = lua
        .load("local first=require(module8); local second=require(module8); getgenv().module8_cached=first==second")
        .into_function()
        .unwrap();
    scheduler::enqueue(&lua, caller8, MultiValue::new()).unwrap();

    // A game-script caller remains at its existing identity 2 through require.
    let caller_script = world::instance(&lua, &world, "caller2").unwrap();
    let environment = lua.create_table().unwrap();
    environment.set("script", caller_script).unwrap();
    let metatable = lua.create_table().unwrap();
    metatable.set("__index", lua.globals()).unwrap();
    environment.set_metatable(Some(metatable)).unwrap();
    let caller2: Function = lua
        .load("require(module2)")
        .set_environment(environment)
        .into_function()
        .unwrap();
    scheduler::enqueue_owned(&lua, caller2, MultiValue::new(), "script:caller2".into()).unwrap();

    let errors = run_scheduler(&lua);
    assert!(errors.is_empty(), "{errors:?}");
    let getgenv: Function = lua.globals().get("getgenv").unwrap();
    let executor_globals: Table = getgenv.call(()).unwrap();

    for (name, id, identity) in [
        ("module8", "module8", 8),
        ("module2", "module2", 2),
    ] {
        let owner: Value = executor_globals.get(format!("{name}_owner")).unwrap();
        let expected = world::instance(&lua, &world, id).unwrap();
        assert!(world::compare_instance_references(&owner, &expected).unwrap(), "{name}");
        assert_eq!(
            executor_globals.get::<i64>(format!("{name}_identity")).unwrap(),
            identity,
            "{name} must retain the caller's security identity"
        );
        let child_owner: Value = executor_globals.get(format!("{name}_child_owner")).unwrap();
        assert!(world::compare_instance_references(&child_owner, &expected).unwrap(), "{name} child");
        assert_eq!(
            executor_globals.get::<i64>(format!("{name}_child_identity")).unwrap(),
            identity,
            "{name} child must retain the caller's security identity"
        );
    }
    assert!(executor_globals.get::<bool>("module8_cached").unwrap());
    assert!(!executor_globals.get::<bool>("module8_executor").unwrap());
}

#[test]
fn require_reports_nested_circular_module_dependencies() {
    let snapshot = json!({
        "nodes": [
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"module_a","class_name":"ModuleScript","name":"A","parent":"root","server_owned":true},
            {"id":"module_b","class_name":"ModuleScript","name":"B","parent":"root","server_owned":true}
        ],
        "script_sources": {
            "module_a":{"source":"require(shared.module_b_value); return true"},
            "module_b":{"source":"require(shared.module_a_value); return true"}
        }
    });
    let (lua, world) = session(&snapshot);
    let a = world::instance(&lua, &world, "module_a").unwrap();
    let b = world::instance(&lua, &world, "module_b").unwrap();
    lua.globals().set("module_a_value", a).unwrap();
    lua.globals().set("module_b_value", b).unwrap();
    lua.load("shared.module_a_value=module_a_value; shared.module_b_value=module_b_value").exec().unwrap();
    let task: Function = lua.load("return function() local ok, message=pcall(require, module_a_value); getgenv().cycle_message=tostring(message); getgenv().cycle_result=not ok and tostring(message) == 'Requested module experienced an error while loading' end").eval().unwrap();
    scheduler::enqueue(&lua, task, MultiValue::new()).unwrap();
    let scheduler_errors = run_scheduler(&lua);
    let cycle_result = lua
        .load("return getgenv().cycle_result")
        .eval::<Value>()
        .unwrap();
    let cycle_message = lua
        .load("return getgenv().cycle_message")
        .eval::<String>()
        .unwrap_or_default();
    let status = lua
        .load("local s=client.scriptStatus(); return s.modules_loaded, s.modules_loading, s.modules_failed, s.details[1] and s.details[1].error")
        .eval::<MultiValue>()
        .unwrap();
    assert!(
        matches!(cycle_result, Value::Boolean(true)),
        "cycle_message={cycle_message}, status={status:?}, scheduler_errors={scheduler_errors:?}"
    );
}

#[test]
fn source_admission_rejects_unverified_bytecode() {
    let snapshot = json!({"nodes": []});
    let (lua, _) = session(&snapshot);
    let candidate = json!({"script1":{"bytecode_hex":"0d030000"}});
    assert!(update_sources(&lua, &candidate).is_err());
}

#[test]
fn reconcile_schedules_only_ready_local_scripts_and_reports_completion() {
    let snapshot = json!({
        "initial_replication_complete":true,
        "nodes":[
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"rf","class_name":"ReplicatedFirst","name":"ReplicatedFirst","parent":"root","server_owned":true},
            {"id":"ls","class_name":"LocalScript","name":"test","parent":"rf","server_owned":true}
        ],
        "script_sources":{"ls":{"source":"shared.ran_local_script=true"}}
    });
    let (lua, world) = session(&snapshot);
    assert_eq!(reconcile(&lua, &world).unwrap()["running"], 1);
    let scheduler_ref = lua
        .app_data_ref::<scheduler::SchedulerRef>()
        .unwrap()
        .clone();
    scheduler::step(
        &lua,
        &scheduler_ref,
        std::time::Instant::now(),
        std::time::Duration::from_millis(20),
    );
    assert_eq!(
        lua.load("return shared.ran_local_script")
            .eval::<bool>()
            .unwrap(),
        true
    );
    assert_eq!(reconcile(&lua, &world).unwrap()["completed"], 1);
}

#[test]
fn self_destroy_keeps_current_thread_owned_and_cancels_other_owner_tasks() {
    let snapshot = json!({
        "initial_replication_complete":true,
        "nodes":[
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"rf","class_name":"ReplicatedFirst","name":"ReplicatedFirst","parent":"root","server_owned":true},
            {"id":"ls","class_name":"LocalScript","name":"SelfDestroy","parent":"rf","server_owned":true}
        ],
        "script_sources":{"ls":{"source":r#"
            local state={instance=script, after_wait=false}
            shared.self_destroy_state=state
            state.main_thread=coroutine.running()
            state.child_thread=task.spawn(function()
                task.wait(60)
                state.child_after=true
            end)
            script:Destroy()
            state.destroy_returned=true
            task.wait(60)
            state.after_wait=true
        "#}}
    });
    let (lua, world) = session(&snapshot);
    super::super::script_threads::install(&lua).unwrap();
    reconcile(&lua, &world).unwrap();
    let scheduler_ref = lua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    let first = scheduler::step(&lua, &scheduler_ref, std::time::Instant::now(), std::time::Duration::from_millis(40));
    assert!(first.errors.is_empty(), "{:?}", first.errors);
    reconcile(&lua, &world).unwrap();
    lua.load(r#"
        local state=shared.self_destroy_state
        assert(state.destroy_returned and not state.child_after)
        assert(coroutine.status(state.main_thread)=='suspended')
        assert(coroutine.status(state.child_thread)=='dead')
        assert(table.find(getrunningscripts(),state.instance))
        assert(getscriptfromthread(state.main_thread)==state.instance)
    "#).exec().unwrap();

    let later = std::time::Instant::now() + std::time::Duration::from_secs(61);
    let resumed = scheduler::step(&lua, &scheduler_ref, later, std::time::Duration::from_millis(40));
    assert!(resumed.errors.is_empty(), "{:?}", resumed.errors);
    reconcile(&lua, &world).unwrap();
    lua.load(r#"
        local state=shared.self_destroy_state
        assert(state.after_wait and not state.child_after)
        assert(not table.find(getrunningscripts(),state.instance))
    "#).exec().unwrap();
}

#[test]
fn destroying_the_actor_a_script_started_under_stops_it_after_it_moved_out() {
    // The sUNC game's ReplicatedFirst.ALIVE.NopeFaker: it leaves its Actor,
    // destroys it and then reports every second; a real client never sends
    // the report. A script that only leaves its Actor keeps running.
    let body = |key: &str, destroy: bool| format!(r#"
        local state={{count=0, thread=coroutine.running()}}
        shared.{key}=state
        state.child=task.spawn(function() task.wait(60) state.child_after=true end)
        local parent=script.Parent
        script.Parent=nil
        {}
        script.Name=""
        state.after_destroy=true
        while task.wait(1) do state.count+=1 end
    "#, if destroy { "parent:Destroy()" } else { "" });
    let snapshot = json!({
        "initial_replication_complete":true,
        "nodes":[
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"rf","class_name":"ReplicatedFirst","name":"ReplicatedFirst","parent":"root","server_owned":true},
            {"id":"alive","class_name":"Actor","name":"ALIVE","parent":"rf","server_owned":true},
            {"id":"faker","class_name":"LocalScript","name":"NopeFaker","parent":"alive","server_owned":true},
            {"id":"kept","class_name":"Actor","name":"Kept","parent":"rf","server_owned":true},
            {"id":"leaver","class_name":"LocalScript","name":"Leaver","parent":"kept","server_owned":true}
        ],
        "script_sources":{
            "faker":{"source":body("faker_state", true)},
            "leaver":{"source":body("leaver_state", false)}
        }
    });
    let (lua, world) = session(&snapshot);
    super::super::script_threads::install(&lua).unwrap();
    assert_eq!(reconcile(&lua, &world).unwrap()["running"], 2);
    let scheduler_ref = lua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    let start = std::time::Instant::now();
    let first = scheduler::step(&lua, &scheduler_ref, start, std::time::Duration::from_millis(40));
    assert!(first.errors.is_empty(), "{:?}", first.errors);
    reconcile(&lua, &world).unwrap();
    for seconds in [2, 4, 61] {
        let later = start + std::time::Duration::from_secs(seconds);
        let report = scheduler::step(&lua, &scheduler_ref, later, std::time::Duration::from_millis(40));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        reconcile(&lua, &world).unwrap();
    }
    lua.load(r#"
        local faker, leaver = shared.faker_state, shared.leaver_state
        assert(faker.after_destroy and faker.count == 0 and not faker.child_after, "faker kept running")
        assert(coroutine.status(faker.thread) == "dead" and coroutine.status(faker.child) == "dead")
        assert(leaver.after_destroy and leaver.count >= 2 and leaver.child_after, "leaver stopped")
        assert(coroutine.status(leaver.thread) == "suspended")
    "#).exec().unwrap();
}

#[test]
fn externally_destroyed_waiting_script_is_cancelled() {
    let snapshot = json!({
        "initial_replication_complete":true,
        "nodes":[
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"rf","class_name":"ReplicatedFirst","name":"ReplicatedFirst","parent":"root","server_owned":true},
            {"id":"ls","class_name":"LocalScript","name":"ExternalDestroy","parent":"rf","server_owned":true}
        ],
        "script_sources":{"ls":{"source":"shared.external_state={instance=script,thread=coroutine.running()}; task.wait(60); shared.external_state.after=true"}}
    });
    let (lua, world) = session(&snapshot);
    super::super::script_threads::install(&lua).unwrap();
    reconcile(&lua, &world).unwrap();
    let scheduler_ref = lua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    let first = scheduler::step(&lua, &scheduler_ref, std::time::Instant::now(), std::time::Duration::from_millis(40));
    assert!(first.errors.is_empty(), "{:?}", first.errors);
    lua.load("shared.external_state.instance:Destroy()").exec().unwrap();
    reconcile(&lua, &world).unwrap();
    lua.load(r#"
        local state=shared.external_state
        assert(not state.after)
        assert(coroutine.status(state.thread)=='dead')
        assert(not table.find(getrunningscripts(),state.instance))
    "#).exec().unwrap();
}

#[test]
fn actor_scope_rejects_scripts_from_other_actor_instances() {
    let snapshot = json!({
        "nodes":[
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"actor1","class_name":"Actor","name":"A","parent":"root","server_owned":true},
            {"id":"actor2","class_name":"Actor","name":"B","parent":"root","server_owned":true},
            {"id":"script2","class_name":"LocalScript","name":"Client","parent":"actor2","server_owned":true}
        ],
        "script_sources":{"script2":{"source":"shared.wrong_actor=true"}}
    });
    let (lua, world) = session(&snapshot);
    set_actor_id(&lua, Some("actor1".into())).unwrap();
    let status = reconcile(&lua, &world).unwrap();
    assert_eq!(status["running"], 0);
    assert_eq!(
        lua.load("return shared.wrong_actor")
            .eval::<Value>()
            .unwrap(),
        Value::Nil
    );
}

#[test]
fn reconcile_over_projected_world_keeps_untouched_records_unmaterialized() {
    use crate::{engine_world_projection::ProjectionContext, engine_world_view::SharedWorldView};
    use rove_client_core::{schema::Schema, world::WorldStore};
    let mut nodes = vec![
        json!({"id":"game","class_name":"DataModel","name":"game"}),
        json!({"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game"}),
        json!({"id":"script","class_name":"ModuleScript","name":"Module","parent":"ws","properties":{}}),
    ];
    for index in 0..500 {
        nodes.push(json!({"id":format!("p{index}"),"class_name":"Part","name":"Part","parent":"ws",
            "properties":{"Anchored":true}}));
    }
    let store = WorldStore::from_snapshot(&json!({"version":1,"sequence":1,"nodes":nodes})).unwrap();
    let schema = Schema { version: 3, flags: 0, enums: vec![], classes: vec![], properties: vec![], events: vec![],
        strings: vec![], names: vec![], lr_types: vec![], parent_property_id: 0, decoded_bytes: 0 };
    let view = SharedWorldView::projected(store.view(), ProjectionContext::new(&schema, Default::default()).unwrap());
    let world = Rc::new(RefCell::new(
        World::from_snapshot(&json!({"version":1,"sequence":1,"services":{"Workspace":"ws"},"nodes":[]}), Some(&view)).unwrap(),
    ));
    let lua = Lua::new();
    super::super::integrity::install(&lua).unwrap();
    scheduler::install(&lua, &Rc::new(RefCell::new(scheduler::Scheduler::new()))).unwrap();
    super::super::world::install(&lua, &world).unwrap();
    super::super::source_helpers::install(&lua, &world).unwrap();
    install(&lua, &world).unwrap();
    let before = world.borrow().nodes.materialized_count();
    for _ in 0..3 {
        reconcile(&lua, &world).unwrap();
    }
    let after = world.borrow().nodes.materialized_count();
    // Reconcile only inspects script records through the node index.
    assert!(after <= before + 1, "reconcile materialized {before} -> {after} of {} nodes", world.borrow().nodes.len());
}

#[test]
fn catalog_bytecode_is_compressed_at_rest_and_round_trips_exactly() {
    use crate::rust_host::world::CatalogEntry;
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    // Repetitive, like real bytecode (repeated opcodes, constants, names).
    let big: Vec<u8> = (0..20_000u32).map(|i| (i % 7) as u8 * 3 + (i % 5) as u8).collect();
    let entry = json!({"class_name":"ModuleScript","bytecode_hex":hex(&big),"provenance":"verified_bytecode"});
    let stored = CatalogEntry::from_json(entry.clone()).unwrap();
    assert!(stored.has_code());
    assert!(stored.stored_bytecode_len() * 4 <= big.len(), "{} of {}", stored.stored_bytecode_len(), big.len());
    assert_eq!(stored.to_json(), entry);

    // Small or incompressible bytecode stays as it arrived.
    let small: Vec<u8> = (0..100u8).collect();
    let entry = json!({"bytecode_hex":hex(&small)});
    let stored = CatalogEntry::from_json(entry.clone()).unwrap();
    assert_eq!(stored.stored_bytecode_len(), small.len());
    assert_eq!(stored.to_json(), entry);
    let mut seed = 1u64;
    let noise: Vec<u8> = (0..4096).map(|_| { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1); (seed >> 56) as u8 }).collect();
    let entry = json!({"bytecode_hex":hex(&noise)});
    let stored = CatalogEntry::from_json(entry.clone()).unwrap();
    assert_eq!(stored.stored_bytecode_len(), noise.len());
    assert_eq!(stored.to_json(), entry);
    // Kept in the session's private backing file (paging is on with the
    // runtime), and read back exactly, more than once.
    if std::env::var_os("ROVE_PROPERTY_CACHE_MIB").is_none() {
        assert!(stored.bytecode_is_paged());
    }
    assert_eq!(stored.to_json(), entry);

    // Empty bytecode is no code.
    assert!(!CatalogEntry::from_json(json!({"bytecode_hex":""})).unwrap().has_code());
}

#[test]
fn catalog_metadata_kept_as_text_reads_back_as_the_same_json() {
    use crate::rust_host::world::CatalogEntry;
    let entries = [
        json!({"provenance":"source","origin":"Source","source":"print('héllo')\n\treturn {1.5, -2, 3e300}",
            "input_sha256":"ab".repeat(32),"source_sha256":"cd".repeat(32)}),
        json!({"signature_verified":true,"bytecode_version":6,"type_version":3,"opcode_decode_multiplier":227,
            "ratio":0.1,"negative":-1,"big":u64::MAX,"tiny":5e-324,"nested":{"z":[null,false,{"a":1.0}],"a":"x"},
            "bytecode_hex":"00ff10"}),
        json!({"reason":"code_unavailable"}),
        json!({}),
    ];
    for entry in entries {
        let stored = CatalogEntry::from_json(entry.clone()).unwrap();
        assert_eq!(stored.to_json(), entry);
        assert_eq!(
            stored.has_code(),
            entry.get("source").is_some_and(Json::is_string) || entry.get("bytecode_hex").is_some()
        );
    }
    // A non-string source is not code.
    assert!(!CatalogEntry::from_json(json!({"source":7})).unwrap().has_code());
}

#[test]
fn deprecated_aliases_and_compat_members_resolve_like_roblox() {
    let snapshot = json!({"nodes":[{"id":"root","class_name":"DataModel","name":"game","server_owned":true}]});
    let (lua, world) = session(&snapshot);
    super::super::compat_members::install(&world);
    let ok: bool = lua
        .load(r#"
            local p = Instance.new("Part")
            local v = Instance.new("Vector3Value")
            v.Parent = p
            assert(type(p.clone) == "function" and typeof(p:clone()) == "Instance")
            assert(#p:children() == 1 and #p:getChildren() == 1)
            assert(p:findFirstChild("Value") == v)
            v:remove()
            assert(v.Parent == nil)
            p:Clone():destroy()
            local team = Instance.new("Team")
            assert(#team:GetPlayers() == 0)
            local frame = Instance.new("Frame")
            assert(type(frame.TweenPosition) == "function")
            return true
        "#)
        .eval()
        .unwrap();
    assert!(ok);
}

#[test]
fn diag_host_error_shape_in_pcall() {
    let snapshot = json!({"nodes":[{"id":"root","class_name":"DataModel","name":"game","server_owned":true}]});
    let (lua, _world) = session(&snapshot);
    let out: String = lua
        .load(r#"
            local ok, e = pcall(Instance.new, "NotAClass")
            return type(e) .. "|" .. tostring(e)
        "#)
        .eval()
        .unwrap();
    println!("DIAGSHAPE {out}");
}

#[test]
fn ancestor_memo_matches_walking_each_start() {
    fn walk(world: &World, id: &str, class: &str) -> bool {
        let mut cursor = world.nodes.parent(id).flatten();
        let mut steps = 0usize;
        while let Some(current) = cursor {
            let Some(node_class) = world.nodes.class_name(&current) else { break };
            if node_class == class {
                return true;
            }
            steps += 1;
            if steps > world.nodes.len() {
                break;
            }
            cursor = world.nodes.parent(&current).flatten();
        }
        false
    }
    let node = |id: &str, class: &str, parent: Option<&str>| {
        json!({"id": id, "class_name": class, "name": id, "parent": parent, "properties": {}})
    };
    let snapshot = json!({"version": 1, "sequence": 0, "nodes": [
        node("game", "DataModel", None),
        node("ws", "Workspace", Some("game")),
        node("actor", "Actor", Some("ws")),
        node("m1", "Model", Some("actor")),
        node("s1", "LocalScript", Some("m1")),
        node("m2", "Model", Some("ws")),
        node("s2", "LocalScript", Some("m2")),
        node("loose", "Folder", None),
        node("s3", "Script", Some("loose")),
        node("orphan", "LocalScript", Some("missing")),
        node("c1", "Folder", Some("c2")),
        node("c2", "Folder", Some("c1")),
        node("s4", "LocalScript", Some("c1")),
    ]});
    let world = World::from_snapshot(&snapshot, None).unwrap();
    let ids = ["game", "ws", "actor", "m1", "s1", "m2", "s2", "loose", "s3", "orphan", "c1", "c2", "s4", "nope"];
    for order in [ids.to_vec(), ids.iter().rev().copied().collect()] {
        let mut memo = AncestorMemo::default();
        for _ in 0..2 {
            for id in &order {
                for class in ["DataModel", "Actor"] {
                    assert_eq!(memo.has_ancestor_class(&world, id, class), walk(&world, id, class), "{id} {class}");
                }
            }
        }
    }
}

/// Roblox docs: StarterGui, StarterPack and StarterCharacterScripts are copied when the
/// character spawns (by the server, then replicated); only StarterPlayerScripts is
/// copied by the client when it joins. A server-sent Player's PlayerGui and Backpack
/// stay as the server fills them; a local-only Player still gets local copies.
#[test]
fn starter_gui_and_pack_are_copied_locally_only_for_a_local_player() {
    fn snapshot(server_player: bool) -> Json {
        json!({
            "initial_replication_complete":true,
            "local_player":"player",
            "services":{"StarterGui":"sg","StarterPack":"sp","StarterPlayer":"spl"},
            "nodes":[
                {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
                {"id":"players","class_name":"Players","name":"Players","parent":"root","server_owned":true},
                {"id":"player","class_name":"Player","name":"Local","parent":"players","server_owned":server_player},
                {"id":"pgui","class_name":"PlayerGui","name":"PlayerGui","parent":"player","server_owned":server_player},
                {"id":"bp","class_name":"Backpack","name":"Backpack","parent":"player","server_owned":server_player},
                {"id":"sg","class_name":"StarterGui","name":"StarterGui","parent":"root","server_owned":true},
                {"id":"menu","class_name":"ScreenGui","name":"Menu","parent":"sg","server_owned":true},
                {"id":"sp","class_name":"StarterPack","name":"StarterPack","parent":"root","server_owned":true},
                {"id":"tool","class_name":"Tool","name":"Sword","parent":"sp","server_owned":true},
                {"id":"spl","class_name":"StarterPlayer","name":"StarterPlayer","parent":"root","server_owned":true},
                {"id":"sps","class_name":"StarterPlayerScripts","name":"StarterPlayerScripts","parent":"spl","server_owned":true},
                {"id":"folder","class_name":"Folder","name":"ClientBits","parent":"sps","server_owned":true}
            ]
        })
    }
    let names = |world: &WorldRef, id: &str| -> Vec<String> {
        world::children(world, id)
            .into_iter()
            .map(|child| world.borrow().nodes[&child].name.clone())
            .collect()
    };
    for server_player in [true, false] {
        let (lua, world) = session(&snapshot(server_player));
        reconcile(&lua, &world).unwrap();
        let scripts = world::children(&world, "player").into_iter().find(|id| {
            world.borrow().nodes.get(id).is_some_and(|node| node.class_name == "PlayerScripts")
        });
        assert!(names(&world, &scripts.unwrap()).contains(&"ClientBits".to_string()));
        let expected_gui: Vec<String> = if server_player { vec![] } else { vec!["Menu".into()] };
        let expected_pack: Vec<String> = if server_player { vec![] } else { vec!["Sword".into()] };
        assert_eq!(names(&world, "pgui"), expected_gui, "server_player={server_player}");
        assert_eq!(names(&world, "bp"), expected_pack, "server_player={server_player}");
    }
}

#[test]
fn require_by_string_resolves_from_the_requiring_script() {
    // Roblox's require by string (Brookhaven's framework: require("./OscillatingSpring"),
    // its ripple package: require("@self/config")): "./" is the script's parent, "../"
    // its grandparent, "@self" the script and "@game" the DataModel.
    let snapshot = json!({
        "nodes": [
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"pkg","class_name":"Folder","name":"Pkg","parent":"root","server_owned":true},
            {"id":"a","class_name":"ModuleScript","name":"A","parent":"pkg","server_owned":true},
            {"id":"cfg","class_name":"ModuleScript","name":"config","parent":"a","server_owned":true},
            {"id":"b","class_name":"ModuleScript","name":"B","parent":"pkg","server_owned":true},
            {"id":"top","class_name":"ModuleScript","name":"Top","parent":"root","server_owned":true},
            {"id":"bad","class_name":"ModuleScript","name":"Bad","parent":"pkg","server_owned":true}
        ],
        "script_sources": {
            "a":{"source":"local c = require('@self/config'); local b = require('./B'); local t = require('../Top'); local g = require('@game/Pkg/B'); local up = require('@self/../B'); return {c = c, b = b, t = t, same = g == b and up == b}"},
            "cfg":{"source":"return 'config'"},
            "b":{"source":"return {name = 'B'}"},
            "top":{"source":"return 'top'"},
            "bad":{"source":"local ok, e = pcall(require, './Missing'); return e"}
        }
    });
    let (lua, world) = session(&snapshot);
    lua.globals().set("module_a", world::instance(&lua, &world, "a").unwrap()).unwrap();
    lua.globals().set("module_bad", world::instance(&lua, &world, "bad").unwrap()).unwrap();
    // Executed code has a global `script` (a nil-parented LocalScript); a
    // module's require must still read its own script, not that global.
    let executor_script = world::instance(&lua, &world, "top").unwrap();
    lua.set_named_registry_value(crate::rust_host::source_helpers::EXECUTOR_SCRIPT_KEY, executor_script.clone()).unwrap();
    lua.globals().set("script", executor_script).unwrap();
    let task: Function = lua
        .load("return function() local a = require(module_a); shared.result = a.c .. ',' .. a.b.name .. ',' .. a.t .. ',' .. tostring(a.same); shared.bad = require(module_bad) end")
        .eval()
        .unwrap();
    scheduler::enqueue(&lua, task, MultiValue::new()).unwrap();
    let errors = run_scheduler(&lua);
    let result = lua.load("return shared.result").eval::<Value>().unwrap();
    assert_eq!(
        lua.load("return tostring(shared.result)").eval::<String>().unwrap(),
        "config,B,top,true",
        "result={result:?} errors={errors:?}"
    );
    assert_eq!(
        lua.load("return tostring(shared.bad)").eval::<String>().unwrap(),
        "error requiring \"./Missing\": could not resolve child component \"Missing\""
    );
}

#[test]
fn require_by_string_inside_a_function_resolves_from_the_module_that_contains_it() {
    // Fisch's SimpleFetchQuests.lib runs require("../fishing/mutations") inside
    // mutationDisplay, which other modules call while they load. Roblox reads
    // "./", "../" and "@self" from the module that contains the require call,
    // never from the module or script whose thread happens to run it: each
    // wrong answer below (Other/B, C/X, Top) is what C's own path gives.
    let snapshot = json!({
        "nodes": [
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"pkg","class_name":"Folder","name":"Pkg","parent":"root","server_owned":true},
            {"id":"lib","class_name":"Folder","name":"Lib","parent":"pkg","server_owned":true},
            {"id":"a","class_name":"ModuleScript","name":"A","parent":"lib","server_owned":true},
            {"id":"a-x","class_name":"ModuleScript","name":"X","parent":"a","server_owned":true},
            {"id":"proxy","class_name":"ModuleScript","name":"Proxy","parent":"lib","server_owned":true},
            {"id":"lib-b","class_name":"ModuleScript","name":"B","parent":"lib","server_owned":true},
            {"id":"pkg-top","class_name":"ModuleScript","name":"Top","parent":"pkg","server_owned":true},
            {"id":"other","class_name":"Folder","name":"Other","parent":"root","server_owned":true},
            {"id":"c","class_name":"ModuleScript","name":"C","parent":"other","server_owned":true},
            {"id":"c-x","class_name":"ModuleScript","name":"X","parent":"c","server_owned":true},
            {"id":"other-b","class_name":"ModuleScript","name":"B","parent":"other","server_owned":true},
            {"id":"root-top","class_name":"ModuleScript","name":"Top","parent":"root","server_owned":true}
        ],
        "script_sources": {
            "a":{"source":"local A = {}\nfunction A.sibling() return require('./B') end\nfunction A.own() return require('@self/X') end\nfunction A.up() return require('../Top') end\nfunction A.guarded() local ok, value = pcall(require, './B'); return ok and value or ('failed: ' .. tostring(value)) end\nreturn A"},
            "a-x":{"source":"return 'A/X'"},
            "proxy":{"source":"setfenv(1, setmetatable({}, {__index = getfenv(1)}))\nlocal P = {}\nfunction P.sibling() return require('./B') end\nreturn P"},
            "lib-b":{"source":"return 'Lib/B'"},
            "pkg-top":{"source":"return 'Pkg/Top'"},
            "c":{"source":"local A = require('../Pkg/Lib/A')\nlocal P = require('../Pkg/Lib/Proxy')\nreturn table.concat({A.sibling(), A.own(), A.up(), A.guarded(), coroutine.wrap(A.sibling)(), P.sibling(), require('./B'), require('@self/X')}, ',')"},
            "c-x":{"source":"return 'C/X'"},
            "other-b":{"source":"return 'Other/B'"},
            "root-top":{"source":"return 'Top'"}
        }
    });
    let (lua, world) = session(&snapshot);
    lua.globals().set("module_a", world::instance(&lua, &world, "a").unwrap()).unwrap();
    lua.globals().set("module_c", world::instance(&lua, &world, "c").unwrap()).unwrap();
    let task: Function = lua
        .load("return function() shared.while_loading = require(module_c); shared.later = require(module_a).sibling() end")
        .eval()
        .unwrap();
    scheduler::enqueue(&lua, task, MultiValue::new()).unwrap();
    let errors = run_scheduler(&lua);
    assert_eq!(
        lua.load("return tostring(shared.while_loading)").eval::<String>().unwrap(),
        "Lib/B,A/X,Pkg/Top,Lib/B,Lib/B,Lib/B,Other/B,C/X",
        "errors={errors:?}"
    );
    // Called later from a thread that has no script at all.
    assert_eq!(lua.load("return tostring(shared.later)").eval::<String>().unwrap(), "Lib/B", "errors={errors:?}");
}

#[test]
fn deprecated_game_and_workspace_globals_follow_the_live_datamodel_and_workspace() {
    // Roblox's globals hold Game and Workspace beside game and workspace (the
    // same objects); a game script and the executor both read them.
    let snapshot = json!({"nodes":[{"id":"root","class_name":"DataModel","name":"game","server_owned":true}]});
    let (lua, world) = session(&snapshot);
    let before: (bool, bool, bool, bool) = lua
        .load("local e = getrenv(); return e.Game ~= nil and e.Game == game, e.Workspace == nil, Game == game, Workspace == nil")
        .eval()
        .unwrap();
    assert_eq!(before, (true, true, true, true));
    world::apply_delta_with_lua(
        &lua,
        &world,
        &json!({
            "version":1,"delta":true,"sequence":1,"services":{"Workspace":"workspace"},"actions":[{
                "kind":"create","sequence":1,"node":{
                    "id":"workspace","class_name":"Workspace","name":"Workspace",
                    "parent":"root","server_owned":true,"properties":{}
                }
            }]
        }),
        None,
    )
    .unwrap();
    let after: (bool, bool, bool) = lua
        .load("local e = getrenv(); return e.Workspace ~= nil and e.Workspace == workspace, Workspace == workspace, e.Game == e.game")
        .eval()
        .unwrap();
    assert_eq!(after, (true, true, true));
}

#[test]
fn a_local_script_reads_the_deprecated_game_and_workspace_globals() {
    // BedWars' roblox-ts runtime (PlayerScripts.TS.lib.screen-space:2) starts
    // with `local Workspace2 = Game:GetService("Workspace")`.
    let snapshot = json!({
        "initial_replication_complete":true,
        "services":{"Workspace":"ws"},
        "nodes":[
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"root","server_owned":true},
            {"id":"rf","class_name":"ReplicatedFirst","name":"ReplicatedFirst","parent":"root","server_owned":true},
            {"id":"ls","class_name":"LocalScript","name":"screen-space","parent":"rf","server_owned":true}
        ],
        "script_sources":{"ls":{"source":"local Workspace2 = Game:GetService('Workspace')\nshared.legacy_globals = tostring(Workspace2 == workspace and Workspace == workspace and Game == game)"}}
    });
    let (lua, world) = session(&snapshot);
    assert_eq!(reconcile(&lua, &world).unwrap()["running"], 1);
    let errors = run_scheduler(&lua);
    assert_eq!(
        lua.load("return tostring(shared.legacy_globals)").eval::<String>().unwrap(),
        "true",
        "errors={errors:?}"
    );
}

#[test]
fn disabled_script_releases_already_closed_delay_and_preserves_other_timers() {
    use std::time::{Duration, Instant};
    let (lua, world) = session(&json!({
        "initial_replication_complete":true,
        "nodes":[
            {"id":"game","class_name":"DataModel","name":"game"},
            {"id":"rf","class_name":"ReplicatedFirst","name":"ReplicatedFirst","parent":"game"},
            {"id":"s","class_name":"LocalScript","name":"Worker","parent":"rf","server_owned":true}
        ],
        "script_sources":{"s":{"source":r#"
            shared.worker = script
            local closed = task.delay(30, function() error("closed task fired") end)
            assert(coroutine.close(closed))
            task.delay(45, function() error("disabled task fired") end)
        "#}}
    }));
    reconcile(&lua, &world).unwrap();
    assert!(run_scheduler(&lua).is_empty());
    lua.load("task.delay(90, function() end); shared.worker.Disabled = true").exec().unwrap();
    reconcile(&lua, &world).unwrap();
    let sched = lua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    assert_eq!(scheduler::snapshot(&sched).sleeping, 1);
    assert!(scheduler::next_wake_at(&sched, Instant::now()).unwrap() > Instant::now() + Duration::from_secs(60));
}

/// A script that is destroyed (here with its model, by the server, as when a
/// character is replaced) or disabled ends everything it started, as on
/// Roblox: its connections stop firing and read Connected = false, and the
/// threads it spawned stop. weird strict dad's old character's HeadMove kept
/// a RenderStepped handler that indexed the destroyed character's Humanoid
/// every frame.
#[test]
fn destroyed_or_disabled_script_loses_its_connections_and_threads() {
    let snapshot = json!({
        "initial_replication_complete":true,
        "nodes":[
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"rf","class_name":"ReplicatedFirst","name":"ReplicatedFirst","parent":"root","server_owned":true},
            {"id":"ev","class_name":"BindableEvent","name":"Tick","parent":"rf","server_owned":true},
            {"id":"model","class_name":"Model","name":"OldCharacter","parent":"rf","server_owned":true},
            {"id":"head","class_name":"LocalScript","name":"HeadMove","parent":"model","server_owned":true},
            {"id":"other","class_name":"LocalScript","name":"Other","parent":"rf","server_owned":true}
        ],
        "script_sources":{
            "head":{"source":"local ev = script.Parent.Parent.Tick\nshared.fired = 0; shared.spun = 0; shared.inner = 0\nshared.conn = ev.Event:Connect(function()\n  shared.fired += 1\n  -- a connection made from inside a handler belongs to the script too\n  if not shared.inner_conn then shared.inner_conn = ev.Event:Connect(function() shared.inner += 1 end) end\nend)\ntask.spawn(function() while true do task.wait() shared.spun += 1 end end)"},
            "other":{"source":"shared.other = 0\nshared.other_conn = script.Parent.Tick.Event:Connect(function() shared.other += 1 end)"}
        }
    });
    let (lua, world) = session(&snapshot);
    super::super::bindables::install(&lua, &world).unwrap();
    let step = |lua: &Lua| {
        let errors = run_scheduler(lua);
        assert!(errors.is_empty(), "{errors:?}");
    };
    reconcile(&lua, &world).unwrap();
    step(&lua);
    lua.globals().set("ev", world::instance(&lua, &world, "ev").unwrap()).unwrap();
    lua.load("ev:Fire()").exec().unwrap();
    step(&lua);
    lua.load("ev:Fire()").exec().unwrap();
    step(&lua);
    lua.load(r#"
        assert(shared.fired == 2 and shared.inner == 1 and shared.other == 2, `{shared.fired} {shared.inner} {shared.other}`)
        assert(shared.spun > 0)
    "#).exec().unwrap();

    // The server destroys the old character, with the script in it.
    world::apply_delta_with_lua(
        &lua,
        &world,
        &json!({"version":1,"delta":true,"sequence":1,"actions":[{"kind":"destroy","sequence":1,"id":"model"}]}),
        None,
    )
    .unwrap();
    reconcile(&lua, &world).unwrap();
    lua.load("spun_at_destroy = shared.spun; ev:Fire()").exec().unwrap();
    step(&lua);
    lua.load(r#"
        assert(shared.fired == 2 and shared.inner == 1, `the destroyed script's handlers still ran: {shared.fired} {shared.inner}`)
        assert(not shared.conn.Connected and not shared.inner_conn.Connected)
        assert(shared.spun == spun_at_destroy, "the destroyed script's spawned loop kept running")
        assert(shared.other == 3 and shared.other_conn.Connected, "another script's connection must stay")
    "#).exec().unwrap();

    // Disabling a script ends its connections the same way.
    lua.load("script_other = ev.Parent.Other; script_other.Disabled = true").exec().unwrap();
    reconcile(&lua, &world).unwrap();
    lua.load("ev:Fire()").exec().unwrap();
    step(&lua);
    lua.load(r#"assert(shared.other == 3 and not shared.other_conn.Connected, `{shared.other}`)"#).exec().unwrap();
}

#[test]
fn clones_of_received_instances_read_their_values_from_the_source_record() {
    use crate::{engine_world_projection::ProjectionContext, engine_world_view::SharedWorldView};
    use crate::rust_host::record_base;
    use rove_client_core::{schema::Schema, world::WorldStore};
    let nodes = vec![
        json!({"id":"game","class_name":"DataModel","name":"game"}),
        json!({"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game"}),
        json!({"id":"m","class_name":"Model","name":"Template","parent":"ws","received_creation_complete":true,
            "properties":{"LevelOfDetail":{"$enum":{"type":"ModelLevelOfDetail","name":"Disabled","value":2}}}}),
        json!({"id":"a","class_name":"Part","name":"Body","parent":"m","received_creation_complete":true,
            "attributes":{"Hp":3},
            "properties":{"Anchored":true,"Transparency":0.5,"CanCollide":false,"CastShadow":true,
                "Size":{"$vector3":[2.0,3.0,4.0]},"Material":{"$enum":{"type":"Material","name":"Neon","value":288}},
                "Color":{"$color3":[0.1,0.2,0.3]}}}),
        json!({"id":"b","class_name":"Part","name":"Partial","parent":"m","properties":{"Anchored":true}}),
        json!({"id":"link","class_name":"ObjectValue","name":"Link","parent":"m","received_creation_complete":true,
            "properties":{"Value":{"$ref":"a"}}}),
        json!({"id":"far","class_name":"ObjectValue","name":"Far","parent":"m","received_creation_complete":true,
            "properties":{"Value":{"$ref":"ws"}}}),
    ];
    let names = ["Template", "Body", "Partial", "Link", "Far"];
    let snapshot = json!({"version":1,"sequence":1,"nodes":nodes});
    let store = WorldStore::from_snapshot(&snapshot).unwrap();
    let schema = Schema { version: 3, flags: 0, enums: vec![], classes: vec![], properties: vec![], events: vec![],
        strings: vec![], names: vec![], lr_types: vec![], parent_property_id: 0, decoded_bytes: 0 };
    let view = SharedWorldView::projected(store.view(), ProjectionContext::new(&schema, Default::default()).unwrap());
    // Each world clones the template three times: twice from the record and
    // once more from the second copy. Reads are compared by instance name,
    // with references written as the referenced instance's name.
    let run = |bases: bool| {
        record_base::set_disabled(!bases);
        let world = Rc::new(RefCell::new(World::from_snapshot(&snapshot, Some(&view)).unwrap()));
        let lua = Lua::new();
        super::super::integrity::install(&lua).unwrap();
        scheduler::install(&lua, &Rc::new(RefCell::new(scheduler::Scheduler::new()))).unwrap();
        super::super::world::install(&lua, &world).unwrap();
        let ids = |world: &Rc<RefCell<World>>| world.borrow().nodes.ids().map(str::to_owned).collect::<HashSet<_>>();
        let mut copies: Vec<HashMap<String, String>> = Vec::new();
        for round in 0..3 {
            let known = ids(&world);
            let source = if round < 2 { "m".to_owned() } else { copies[1]["Template"].clone() };
            super::super::world::clone_instance_tree(&lua, &world, &source, false).unwrap();
            let w = world.borrow();
            let new: HashMap<String, String> = ids(&world)
                .difference(&known)
                .map(|id| (w.nodes.get(id).unwrap().name.clone(), id.clone()))
                .collect();
            assert_eq!(new.len(), names.len());
            copies.push(new);
        }
        // Writes stay with the clone that made them.
        {
            let mut w = world.borrow_mut();
            let first = w.nodes.get_mut(&copies[0]["Body"]).unwrap();
            first.properties.insert("Anchored".into(), json!(false));
            first.properties.remove("Transparency");
            first.properties.insert("Extra".into(), json!(1));
        }
        record_base::set_disabled(false);
        let w = world.borrow();
        let id_names: HashMap<String, String> =
            w.nodes.ids().map(|id| (id.to_owned(), w.nodes.get(id).unwrap().name.clone())).collect();
        let named = |mut value: Json| {
            if let Some(target) = value.get("$ref").and_then(Json::as_str) {
                value = json!({"$ref": id_names[target]});
            }
            value
        };
        let mut reads = Vec::new();
        for (round, copy) in copies.iter().enumerate() {
            for name in names {
                let node = w.nodes.get(&copy[name]).unwrap();
                let map: Map<String, Json> = node.properties.to_map().into_iter().map(|(k, v)| (k, named(v))).collect();
                let local: Map<String, Json> = node.properties.local_map().into_iter().map(|(k, v)| (k, named(v))).collect();
                for key in map.keys() {
                    assert_eq!(node.properties.get(key).cloned().map(named).as_ref(), map.get(key));
                }
                if bases && name == "Body" {
                    let (_, keys, decoded) = node.properties.shared_layer().unwrap();
                    assert!(keys >= 5 && decoded.is_some(), "{keys}");
                }
                reads.push((round, name, map, local, node.attributes.to_map(), node.parent.clone().map(|p| id_names[&p].clone())));
            }
        }
        if bases {
            let layer = |round: usize| w.nodes.get(&copies[round]["Body"]).unwrap().properties.shared_layer().unwrap().0;
            assert!(layer(0) == layer(1) && layer(1) == layer(2));
        }
        reads
    };
    let plain = run(false);
    let based = run(true);
    assert_eq!(plain.len(), based.len());
    for (plain, based) in plain.iter().zip(&based) {
        assert_eq!(plain, based);
    }
    // The source's values are untouched by the clone's writes.
    assert_eq!(based[names.len() + 1].2.get("Anchored"), Some(&json!(true)));
    assert_eq!(based[1].2.get("Anchored"), Some(&json!(false)));
}

#[test]
fn logged_error_stack_names_the_script_as_it_is_now() {
    // Checked on a Roblox server (6 Dec 2026): a module loaded as
    // Workspace.Holder.First, renamed Second and parented to nil, logs
    // "Script 'Second', Line 69" under Stack Begin, while the message and
    // ScriptContext.Error's trace keep "Workspace.Holder.First".
    let mut snapshot = json!({
        "nodes": [
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"log","class_name":"LogService","name":"LogService","parent":"root","server_owned":true},
            {"id":"holder","class_name":"Folder","name":"Holder","parent":"root","server_owned":true},
            {"id":"module","class_name":"ModuleScript","name":"First","parent":"holder","server_owned":true},
            {"id":"caller","class_name":"LocalScript","name":"Caller","parent":"root","server_owned":true}
        ],
        "script_sources": {
            "module":{"source":"return function()\nlocal t = nil\nreturn t.x\nend"}
        }
    });
    snapshot["version"] = json!(1);
    snapshot["sequence"] = json!(0);
    let world = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
    let lua = Lua::new();
    scheduler::install(&lua, &Rc::new(RefCell::new(scheduler::Scheduler::new()))).unwrap();
    crate::rust_host::install_bindings(&lua, &world).unwrap();
    lua.globals()
        .set("module", world::instance(&lua, &world, "module").unwrap())
        .unwrap();
    // The errors happen in a game script's threads.
    let environment = lua.create_table().unwrap();
    environment.set("script", world::instance(&lua, &world, "caller").unwrap()).unwrap();
    let metatable = lua.create_table().unwrap();
    metatable.set("__index", lua.globals()).unwrap();
    environment.set_metatable(Some(metatable)).unwrap();
    let caller: Function = lua
        .load(
            r#"
            local f = require(module)
            task.spawn(f)
            task.defer(function()
                module.Name = "Second"
                module.Parent = nil
                task.spawn(f)
            end)
            "#,
        )
        .set_environment(environment)
        .into_function()
        .unwrap();
    scheduler::enqueue_owned(&lua, caller, MultiValue::new(), "script:caller".into()).unwrap();
    run_scheduler(&lua);
    let history: Vec<String> = lua
        .load(
            r#"
            local out = {}
            for _, entry in game:GetService("LogService"):GetLogHistory() do
                if entry.messageType == Enum.MessageType.MessageError then table.insert(out, entry.message) end
            end
            return out
            "#,
        )
        .eval()
        .unwrap();
    assert_eq!(history.len(), 2, "{history:?}");
    assert!(history[0].starts_with("Holder.First:3: attempt to index nil"), "{history:?}");
    assert!(history[0].contains("\n    Script 'Holder.First', Line 3"), "{history:?}");
    assert!(history[1].starts_with("Holder.First:3: attempt to index nil"), "{history:?}");
    assert!(history[1].contains("\n    Script 'Second', Line 3"), "{history:?}");
}

#[test]
fn script_sent_without_code_logs_its_name_once_and_is_not_retried() {
    // The sUNC game's ReplicatedFirst.poopydoopy."ILOVEBEING########" and four
    // other LocalScripts arrive with no code. A real client (MacSploit
    // captures, 7 Dec) logs one MessageError per script that is just its full
    // name, with no stack; a script whose code Rove couldn't admit stays quiet.
    let snapshot = json!({
        "initial_replication_complete":true,
        "nodes":[
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"log","class_name":"LogService","name":"LogService","parent":"root","server_owned":true},
            {"id":"rf","class_name":"ReplicatedFirst","name":"ReplicatedFirst","parent":"root","server_owned":true},
            {"id":"actor","class_name":"Folder","name":"poopydoopy","parent":"rf","server_owned":true},
            {"id":"empty","class_name":"LocalScript","name":"ILOVEBEING########","parent":"actor","server_owned":true,"properties":{"Source":{"$bytes_hex":""}}},
            {"id":"held","class_name":"LocalScript","name":"Held","parent":"rf","server_owned":true},
            {"id":"ok","class_name":"LocalScript","name":"Fine","parent":"rf","server_owned":true}
        ],
        "script_sources":{
            "empty":{"reason":"code_unavailable"},
            "held":{"reason":"public_trust_unavailable"},
            "ok":{"source":"shared.fine_ran=true"}
        }
    });
    let mut snapshot = snapshot;
    snapshot["version"] = json!(1);
    snapshot["sequence"] = json!(0);
    let world = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
    let lua = Lua::new();
    scheduler::install(&lua, &Rc::new(RefCell::new(scheduler::Scheduler::new()))).unwrap();
    crate::rust_host::install_bindings(&lua, &world).unwrap();
    let scheduler_ref = lua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    for _ in 0..3 {
        reconcile(&lua, &world).unwrap();
        scheduler::step(&lua, &scheduler_ref, std::time::Instant::now(), std::time::Duration::from_millis(20));
    }
    let errors: Vec<(String, String)> = lua
        .load(
            r#"
            local out = {}
            for _, entry in game:GetService("LogService"):GetLogHistory() do
                table.insert(out, {entry.message, tostring(entry.messageType)})
            end
            return out
            "#,
        )
        .eval::<Vec<Vec<String>>>()
        .unwrap()
        .into_iter()
        .map(|pair| (pair[0].clone(), pair[1].clone()))
        .collect();
    assert_eq!(
        errors,
        vec![("ReplicatedFirst.poopydoopy.ILOVEBEING########".to_owned(), "Enum.MessageType.MessageError".to_owned())]
    );
    assert!(lua.load("return shared.fine_ran").eval::<bool>().unwrap());
    let guard = lua.app_data_ref::<Rc<RefCell<Lifecycle>>>().unwrap().clone();
    let guard = guard.borrow();
    assert_eq!(guard.scripts["empty"].state, "failed");
    assert_eq!(guard.scripts["held"].state, "blocked");
}

#[test]
fn module_errors_reach_the_output_and_requirers_get_roblox_messages() {
    let snapshot = json!({
        "nodes": [
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"bad","class_name":"ModuleScript","name":"Bad","parent":"root","server_owned":true},
            {"id":"loop","class_name":"ModuleScript","name":"Loop","parent":"root","server_owned":true}
        ],
        "script_sources": {
            "bad":{"source":"local function inner() error('boom from module') end\ninner()\nreturn 1"},
            "loop":{"source":"shared.loop_inner = select(2, pcall(require, script)); return 1"}
        }
    });
    let (lua, world) = session(&snapshot);
    lua.globals().set("bad", world::instance(&lua, &world, "bad").unwrap()).unwrap();
    lua.globals().set("loop", world::instance(&lua, &world, "loop").unwrap()).unwrap();
    let task: Function = lua.load(r#"return function()
        shared.first = table.pack(pcall(require, bad))
        shared.second = table.pack(pcall(require, bad))
        shared.loop_ok = require(loop)
    end"#).eval().unwrap();
    scheduler::enqueue(&lua, task, MultiValue::new()).unwrap();
    run_scheduler(&lua);
    lua.load(r#"
        assert(shared.first[1] == false and shared.first[2] == "Requested module experienced an error while loading", tostring(shared.first[2]))
        assert(shared.second[1] == false and shared.second[2] == shared.first[2])
        assert(shared.loop_inner == "Requested module was required recursively", tostring(shared.loop_inner))
        assert(shared.loop_ok == 1)
    "#).exec().unwrap();
}

#[test]
fn requiring_a_destroyed_module_warns_and_still_requires_it() {
    // 0.751 (sub_10152B14C): a ParentLocked module with no Parent warns on
    // every require, then loads as usual.
    let snapshot = json!({
        "nodes": [
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"log","class_name":"LogService","name":"LogService","parent":"root","server_owned":true},
            {"id":"m","class_name":"ModuleScript","name":"M","parent":"root","server_owned":true}
        ],
        "script_sources": {"m":{"source":"return 7"}}
    });
    let mut snapshot = snapshot;
    snapshot["version"] = json!(1);
    snapshot["sequence"] = json!(0);
    let world = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
    let lua = Lua::new();
    scheduler::install(&lua, &Rc::new(RefCell::new(scheduler::Scheduler::new()))).unwrap();
    crate::rust_host::install_bindings(&lua, &world).unwrap();
    lua.globals().set("m", world::instance(&lua, &world, "m").unwrap()).unwrap();
    let task: Function = lua.load(r#"return function()
        m:Destroy()
        shared.a = require(m)
        shared.b = require(m)
    end"#).eval().unwrap();
    scheduler::enqueue(&lua, task, MultiValue::new()).unwrap();
    run_scheduler(&lua);
    let (a, b, warnings): (i64, i64, i64) = lua.load(r#"
        local n = 0
        for _, entry in game:GetService("LogService"):GetLogHistory() do
            if entry.messageType == Enum.MessageType.MessageWarning
                and entry.message:find("require() should not be called on a destroyed ModuleScript, this will become an error in the future", 1, true) == 1 then
                n += 1
            end
        end
        return shared.a, shared.b, n
    "#).eval().unwrap();
    assert_eq!((a, b, warnings), (7, 7, 2));
}

/// Client scripts that become ready together start in world order, not by
/// id: Bee Swarm's ControlScript (an earlier child of PlayerScripts) sets
/// MasterControl.ControlState before ClientSessionInit disables it.
#[test]
fn scripts_ready_together_start_in_world_order() {
    let snapshot = json!({
        "version": 1, "sequence": 1, "initial_replication_complete": true, "local_player": "player",
        "nodes": [
            {"id":"root","class_name":"DataModel","name":"game","server_owned":true},
            {"id":"players","class_name":"Players","name":"Players","parent":"root","server_owned":true},
            {"id":"player","class_name":"Player","name":"Tester","parent":"players"},
            {"id":"ps","class_name":"PlayerScripts","name":"PlayerScripts","parent":"player"},
            {"id":"zz-control","class_name":"LocalScript","name":"ControlScript","parent":"ps","server_owned":true},
            {"id":"mm-camera","class_name":"LocalScript","name":"CameraScript","parent":"ps","server_owned":true},
            {"id":"aa-session","class_name":"LocalScript","name":"ClientSessionInit","parent":"ps","server_owned":true}
        ],
        "script_sources": {
            "zz-control": {"source": "shared.order = (shared.order or '') .. 'control,'"},
            "mm-camera": {"source": "shared.order = (shared.order or '') .. 'camera,'"},
            "aa-session": {"source": "shared.order = (shared.order or '') .. 'session'"}
        }
    });
    let (lua, world) = session(&snapshot);
    reconcile(&lua, &world).unwrap();
    let errors = run_scheduler(&lua);
    let status = reconcile(&lua, &world).unwrap();
    let order: String = lua.load("return shared.order").eval()
        .unwrap_or_else(|_| panic!("{status} {errors:?}"));
    assert_eq!(order, "control,camera,session");
}

/// A VM like a client session's: engine bindings, the scheduler, and the
/// memory cap (under which mlua's allocations are protected calls, the C
/// calls a host function nests at the C-call limit in a real client).
fn capped_session() -> (Lua, WorldRef, scheduler::SchedulerRef) {
    let lua = Lua::new();
    let world = Rc::new(RefCell::new(
        World::from_snapshot(
            &json!({"version":1,"sequence":1,"services":{"Workspace":"ws","RunService":"run"},"nodes":[
                {"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{},"server_owned":true},
                {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{},"server_owned":true},
                {"id":"run","class_name":"RunService","name":"RunService","parent":"game","properties":{},"server_owned":true}
            ]}),
            None,
        )
        .unwrap(),
    ));
    let sched = Rc::new(RefCell::new(scheduler::Scheduler::new()));
    scheduler::install(&lua, &sched).unwrap();
    crate::rust_host::install_bindings(&lua, &world).unwrap();
    lua.set_memory_limit(1536 * 1024 * 1024).unwrap();
    (lua, world, sched)
}

/// Runs `source` to completion as a scheduled task whose globals are `env`.
fn run_in_environment(lua: &Lua, sched: &scheduler::SchedulerRef, env: Table, name: &str, source: &str) {
    let f = lua
        .load(format!("{source}\n__done = true"))
        .set_name(name)
        .set_environment(env.clone())
        .into_function()
        .unwrap();
    scheduler::enqueue_with_policy(lua, f, MultiValue::new(), scheduler::TaskPolicy::default()).unwrap();
    let started = std::time::Instant::now();
    while !env.raw_get::<bool>("__done").unwrap_or(false) {
        assert!(started.elapsed() < std::time::Duration::from_secs(120), "task did not finish");
        let report = scheduler::step(lua, sched, std::time::Instant::now(), std::time::Duration::from_millis(50));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }
}

// Luraph's own check, as Steal An Egg's ReplicatedFirst scripts and the
// sam-obfuscated sample run it: after getfenv(), nested coroutine.wrap calls
// counted up to the C-call limit, with game:GetService on the last levels.
// Checked on a Roblox server: 200 levels, each adding its position to the
// message. A count that comes out different sends the protected script into
// an endless loop ("Script timeout: exhausted allowed execution time").
const LURAPH_WRAP_COUNT: &str = r#"
    getfenv()
    for round = 1, 3 do
        local count = 0
        local function o()
            count += 1
            if count > 195 then game:GetService("RunService") end
            coroutine.wrap(o)()
        end
        local ok, message = pcall(o)
        local positions = 0
        for _ in string.gmatch(message, ":%d+: ") do positions += 1 end
        assert(not ok and count == 200 and positions == 200, `round {round}: {count} {positions} {string.sub(message, -70)}`)
        assert(string.sub(message, -18) == ": C stack overflow", string.sub(message, -70))
    end
"#;

// In a game script's environment `game` came from the engine table's native
// __index: one C call, which raised "C stack overflow" at count 199.
#[test]
fn a_game_script_counts_200_nested_wraps_with_get_service_at_the_limit() {
    let (lua, _world, sched) = capped_session();
    let env = script_environment(&lua, Value::Nil).unwrap();
    run_in_environment(&lua, &sched, env, "=ReplicatedFirst.LocalScript", LURAPH_WRAP_COUNT);
}

// An executor script reads every global through its environment's native
// __index, where a real executor's globals are plain table entries.
#[test]
fn an_executor_script_counts_200_nested_wraps_with_get_service_at_the_limit() {
    let (lua, _world, sched) = capped_session();
    let env = crate::rust_host::source_helpers::executor_job_environment(&lua).unwrap();
    run_in_environment(&lua, &sched, env, "=LocalScript", LURAPH_WRAP_COUNT);
}

// Roblox's `game` and `workspace` are plain entries of the table a game
// script's globals come from: reading them calls no metamethod.
#[test]
fn game_and_workspace_are_plain_entries_of_a_game_scripts_globals() {
    let (lua, _world, _sched) = capped_session();
    let _env = script_environment(&lua, Value::Nil).unwrap();
    let plain: bool = lua
        .load(
            r#"
            local engine = getrenv()
            return rawget(engine, "game") == game and rawget(engine, "workspace") == workspace
                and rawget(engine, "workspace"):IsA("Workspace")
        "#,
        )
        .eval()
        .unwrap();
    assert!(plain);
}

// getgenv() writes through to the VM's own globals, where the engine table
// finds `game` and `workspace`. On Roblox an executor's getgenv().game = x
// changes the executor's environment only: a game script whose environment
// is made afterwards still reads the DataModel and the Workspace, and so do
// the ones made before (the engine table is shared), also after the executor
// has put the real ones back.
#[test]
fn an_executor_write_to_getgenv_game_does_not_reach_game_scripts() {
    let (lua, _world, _sched) = capped_session();
    let before = script_environment(&lua, Value::Nil).unwrap();
    lua.load(r#"getgenv().__real = {game, workspace} getgenv().game = "FAKE" getgenv().workspace = {}"#).exec().unwrap();
    let after = script_environment(&lua, Value::Nil).unwrap();
    let read = lua
        .load(r#"local env = ... return typeof(env.game) .. " " .. typeof(env.workspace) .. " " .. tostring(env.game and env.game.ClassName)"#)
        .into_function()
        .unwrap();
    for env in [&before, &after] {
        assert_eq!(read.call::<String>(env.clone()).unwrap(), "Instance Instance DataModel");
    }
    // The executor itself reads what it wrote.
    let own: String = lua.load(r#"return typeof(getgenv().game) .. " " .. typeof(getgenv().workspace)"#).eval().unwrap();
    assert_eq!(own, "string table");
    lua.load(r#"getgenv().game, getgenv().workspace = getgenv().__real[1], getgenv().__real[2]"#).exec().unwrap();
    let later = script_environment(&lua, Value::Nil).unwrap();
    assert_eq!(read.call::<String>(later).unwrap(), "Instance Instance DataModel");
}

// Checked on a Roblox server (edge.lua, 4 Dec): at the C-call limit a global
// read, GetService and Instance.new still run; a metamethod the script wrote
// itself costs the level and fails there. A global the engine table answers
// from its native __index (an undefined name, `script` of a nil-parented
// script) is a plain table read on Roblox.
#[test]
fn a_game_scripts_global_reads_cost_no_c_call_depth_at_the_limit() {
    let (lua, _world, sched) = capped_session();
    let env = script_environment(&lua, Value::Nil).unwrap();
    run_in_environment(
        &lua,
        &sched,
        env,
        "=ReplicatedFirst.LocalScript",
        r#"
        getfenv()
        local function at(n, f)
            for _ = 1, n do f = coroutine.wrap(f) end
            return pcall(f)
        end
        local free = {
            Undefined = function() return undefined_global_zz == nil end,
            Script = function() return script == nil end,
            Game = function() return game ~= nil end,
            Workspace = function() return workspace ~= nil end,
            GetService = function() return game:GetService("RunService") ~= nil end,
            InstanceNew = function() return Instance.new("Folder") ~= nil end,
            TaskSpawn = function() local ran = false task.spawn(function() ran = true end) return ran end,
        }
        for name, f in free do
            for _, n in {150, 195, 196, 197, 198} do
                local ok, result = at(n, f)
                assert(ok and result == true, `{name} at {n}: {result}`)
            end
        end
        -- Globals answered by a Luau __index the script set itself: counted.
        local own = setmetatable({}, {__index = function() return 1 end})
        local read = setfenv(function() return own_global_zz end, own)
        assert(at(196, read))
        local ok, e = at(197, read)
        assert(not ok and string.find(e, "C stack overflow", 1, true), tostring(e))
        assert(at(198, read))
    "#,
    );
}
