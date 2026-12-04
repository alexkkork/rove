use super::{modules, modules_in, Module, TEST_MODULES};
use crate::roblox_content::{self, tests::TestContent};
use crate::rust_host::{install_bindings, scheduler, world::World};
use mlua::Lua;
use serde_json::json;
use std::{cell::RefCell, rc::Rc, sync::Arc};

/// A VM whose CoreGui gets `found`, as if the content folder had provided it.
fn vm(found: Vec<Module>) -> (Lua, scheduler::SchedulerRef) {
    TEST_MODULES.with(|modules| *modules.borrow_mut() = Arc::new(found));
    let world = Rc::new(RefCell::new(
        World::from_snapshot(
            &json!({"version":1,"sequence":0,"nodes":[{"id":"game","class_name":"DataModel","name":"game"}]}),
            None,
        )
        .unwrap(),
    ));
    let lua = Lua::new();
    let scheduler = Rc::new(RefCell::new(scheduler::Scheduler::new()));
    scheduler::install(&lua, &scheduler).unwrap();
    install_bindings(&lua, &world).unwrap();
    TEST_MODULES.with(|modules| *modules.borrow_mut() = Arc::default());
    (lua, scheduler)
}

fn run(lua: &Lua, scheduler: &scheduler::SchedulerRef, source: &str) {
    lua.load(format!("task.spawn(function()\n{source}\n__done = true end)")).exec().unwrap();
    let report = scheduler::step(lua, scheduler, std::time::Instant::now(), std::time::Duration::from_millis(500));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(lua.globals().get::<bool>("__done").unwrap(), "the script did not finish");
}

const EMPTY_TREE: &str = r#"
    local core = game:GetService("CoreGui")
    local gui = core.RobloxGui
    assert(gui.ClassName == "ScreenGui" and gui.Parent == core)
    assert(gui.Modules.ClassName == "Folder" and gui.Modules.Parent == gui)
    assert(#gui.Modules:GetChildren() == 0 and #gui:GetDescendants() == 1)
    assert(gui.Modules:FindFirstChild("Common") == nil)
    -- an executor script can still put its interface there
    local frame = Instance.new("Frame")
    frame.Parent = gui
    assert(gui:FindFirstChildOfClass("Frame") == frame)
"#;

/// The machinery, with modules this test writes itself: files of a content
/// folder become ModuleScripts in Folders, with code and without readable text.
#[test]
fn files_of_the_content_folder_become_modules_under_roblox_gui() {
    let content = TestContent::new(
        "core-tree",
        "core-scripts/0.0.0.1",
        &[
            ("Modules/Common/Numbers.lua", "local Numbers = { ONE = 1, list = {} }\nreturn Numbers\n"),
            ("Modules/Common/Deep/Twice.lua", "local Numbers = require(script.Parent.Parent.Numbers)\nreturn function(n) return (n + Numbers.ONE) * 2 end\n"),
            ("Modules/NotAModule.txt", "left alone: only .lua files are modules"),
        ],
    );
    let (lua, scheduler) = vm(modules(roblox_content::read(&content.root, &content.set).unwrap()));
    run(
        &lua,
        &scheduler,
        r#"
        local gui = game:GetService("CoreGui").RobloxGui
        local common = gui.Modules.Common
        assert(#gui.Modules:GetChildren() == 1 and common.ClassName == "Folder")
        local numbers, twice = common.Numbers, common.Deep.Twice
        assert(common.Deep.ClassName == "Folder" and #common:GetChildren() == 2)
        for _, module in { numbers, twice } do
            assert(module.ClassName == "ModuleScript")
            -- the text is not readable, as on a client; the code is there
            assert(module.Source == "")
            assert(type(getscriptbytecode(module)) == "string")
        end
        local required = getrenv().require(numbers)
        assert(required.ONE == 1)
        assert(getrenv().require(twice)(4) == 10)
        local generated = getscriptclosure(numbers)()
        assert(generated ~= required and generated.ONE == 1)
        assert(getsenv(numbers).script == numbers)
        assert(getscripthash(numbers) == getscripthash(numbers) and #getscripthash(numbers) == 96)
        assert(getscripthash(numbers) ~= getscripthash(twice))
        local found = false
        for _, module in getloadedmodules() do
            if module == numbers then found = true end
        end
        assert(found, "a required CoreGui module is a loaded module")
        -- CoreScripts are not among a game's scripts
        for _, item in getscripts() do
            assert(item ~= numbers and item ~= twice)
        end
        "#,
    );
}

#[test]
fn without_the_content_folder_roblox_gui_has_an_empty_modules_folder() {
    assert!(modules_in(None).is_empty());
    let nowhere = std::env::temp_dir().join(format!("rove-no-content-{}", std::process::id()));
    assert!(modules_in(Some(&nowhere)).is_empty());
    let (lua, scheduler) = vm(modules_in(Some(&nowhere)));
    run(&lua, &scheduler, EMPTY_TREE);
}

/// One wrong file and none of the set is used: a half-right tree of modules
/// that require each other would fail in stranger ways than an empty one.
#[test]
fn a_content_folder_with_a_wrong_file_gives_no_modules() {
    let pinned = roblox_content::set("core-scripts").unwrap();
    let files: Vec<(&str, &str)> = pinned.files.iter().map(|file| (file.path.as_str(), "return nil\n")).collect();
    let content = TestContent::new("core-wrong", &pinned.folder, &files);
    assert!(matches!(roblox_content::read(&content.root, pinned), Err(roblox_content::Unusable::Wrong(_))));
    let found = modules_in(Some(&content.root));
    assert!(found.is_empty());
    let (lua, scheduler) = vm(found);
    run(&lua, &scheduler, EMPTY_TREE);
}

/// Roblox's own modules, where this machine has them.
#[test]
fn core_gui_holds_the_pinned_common_modules() {
    let Some(root) = roblox_content::tests::installed("core-scripts", "core_gui_holds_the_pinned_common_modules") else {
        return;
    };
    let found = modules_in(Some(&root));
    assert_eq!(found.len(), roblox_content::set("core-scripts").unwrap().files.len());
    let paths: Vec<String> = found.iter().map(|module| module.path.clone()).collect();
    let (lua, scheduler) = vm(found);
    lua.globals().set("module_paths", lua.create_sequence_from(paths).unwrap()).unwrap();
    run(
        &lua,
        &scheduler,
        r#"
        local core = game:GetService("CoreGui")
        local gui = core.RobloxGui
        assert(gui.ClassName == "ScreenGui" and gui.Parent == core)
        assert(gui.Modules.ClassName == "Folder" and gui.Modules.Common.ClassName == "Folder")
        for _, path in module_paths do
            local at = gui
            for name in string.gmatch(path, "[^/]+") do
                at = at:FindFirstChild(name)
                assert(at, path)
            end
            assert(at.ClassName == "ModuleScript", path)
            assert(at.Parent.ClassName == "Folder", path)
            assert(at.Source == "", path)
            assert(type(getscriptbytecode(at)) == "string", path)
        end
        local common = gui.Modules.Common
        local constants = common.AvatarChatConstants
        local required = getrenv().require(constants)
        assert(required.ThrottleUpdateEventName == "AvatarChatThrottleUpdateEvent")
        local generated = getscriptclosure(constants)()
        assert(generated ~= required and generated.ThrottleUpdateEventName == required.ThrottleUpdateEventName)
        local util = getrenv().require(common.CommonUtil)
        assert(#util.TableConcat({1, 2}, {3}) == 3)
        "#,
    );
}
