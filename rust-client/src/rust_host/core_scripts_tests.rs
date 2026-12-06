use super::{modules, modules_in, with_removed, Module, TEST_MODULES};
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
    let found = modules(roblox_content::load(Some(&root), "core-scripts"));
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

/// Roblox's own flag modules (`Modules/Common/Flags`) declare their flags with
/// `game:DefineFastFlag` and read them with `game:GetFastFlag`.
#[test]
fn fast_flags_are_defined_read_and_shared_with_setfflag() {
    let (lua, scheduler) = vm(Vec::new());
    run(
        &lua,
        &scheduler,
        r#"
        assert(game:DefineFastFlag("RoveTestFlag", true) == true)
        assert(game:GetFastFlag("RoveTestFlag") == true)
        -- a later definition does not change a flag that exists
        assert(game:DefineFastFlag("RoveTestFlag", false) == true)
        assert(game:DefineFastInt("RoveTestInt", 7) == 7 and game:GetFastInt("RoveTestInt") == 7)
        assert(game:DefineFastString("RoveTestString", "abc") == "abc")
        assert(game:GetFastString("RoveTestString") == "abc")
        local ok, message = pcall(game.GetFastFlag, game, "RoveNeverDefined")
        assert(not ok and string.find(message, "RoveNeverDefined", 1, true))
        assert(not pcall(game.DefineFastFlag, game, "RoveBadDefault", {}))
        assert(not pcall(game.DefineFastInt, game, "RoveBadDefault", "x"))
        assert(not pcall(game.DefineFastFlag, game))
        -- one store with getfflag/setfflag: a value set before the definition stays
        setfflag("FFlagRovePreset", "true")
        assert(game:DefineFastFlag("RovePreset", false) == true)
        setfflag("RoveTestInt", "12")
        assert(game:GetFastInt("RoveTestInt") == 12)
        assert(getfflag("FFlagRoveTestFlag") == true)
        -- a game script's thread may not call them (checked on a Roblox server)
        local identity = getthreadidentity()
        setthreadidentity(2)
        local defined, why = pcall(function() return game:DefineFastFlag("RoveGameFlag", true) end)
        local read, why_read = pcall(function() return game:GetFastFlag("RoveTestFlag") end)
        setthreadidentity(identity)
        assert(not defined and string.find(why, "lacking capability RobloxScript", 1, true), why)
        assert(not read and string.find(why_read, "lacking capability LocalUser", 1, true), why_read)
        "#,
    );
}

/// The flag modules themselves, where this machine has Roblox's files.
#[test]
fn roblox_flag_modules_can_be_required() {
    let Some(root) = roblox_content::tests::installed("core-scripts", "roblox_flag_modules_can_be_required") else {
        return;
    };
    let (lua, scheduler) = vm(modules_in(Some(&root)));
    run(
        &lua,
        &scheduler,
        r#"
        local flags = game:GetService("CoreGui").RobloxGui.Modules.Common.Flags
        assert(getrenv().require(flags.GetFFlagEnableInGameMenuDurationLogger)() == false)
        assert(getrenv().require(flags.FFlagInExperienceRequestProfileSettings) == false)
        assert(type(getrenv().require(flags.FStringRoCaptchaUniverseIds)) == "string")
        "#,
    );
}

#[test]
fn removed_modules_join_the_tree_without_replacing_any() {
    let pinned = TestContent::new(
        "core-pinned",
        "core-scripts/0.0.0.1",
        &[("Modules/Common/Kept.lua", "return 'pinned'\n")],
    );
    let removed = TestContent::new(
        "core-removed",
        "core-scripts/removed",
        &[("Modules/Common/Kept.lua", "return 'removed'\n"), ("Modules/Common/Gone.lua", "return 'gone'\n")],
    );
    let read = |content: &TestContent| modules(roblox_content::read(&content.root, &content.set).unwrap());
    // none without the client's own modules
    assert!(with_removed(Vec::new(), read(&removed)).is_empty());
    let (lua, scheduler) = vm(with_removed(read(&pinned), read(&removed)));
    run(
        &lua,
        &scheduler,
        r#"
        local common = game:GetService("CoreGui").RobloxGui.Modules.Common
        assert(#common:GetChildren() == 2)
        assert(getrenv().require(common.Kept) == "pinned")
        assert(getrenv().require(common.Gone) == "gone")
        "#,
    );
    let pinned_set = roblox_content::set("core-scripts").unwrap();
    for file in &roblox_content::set("core-scripts-removed").unwrap().files {
        assert!(pinned_set.files.iter().all(|kept| kept.path != file.path), "{}", file.path);
    }
}

/// The UNC environment check's getscriptclosure test, as written there. The
/// module it names left the Roblox client in 0.657; it is there only when the
/// optional `core-scripts/removed` folder is.
#[test]
fn the_removed_constants_module_loads_like_the_unc_check_expects() {
    const TEST: &str = "the_removed_constants_module_loads_like_the_unc_check_expects";
    let Some(root) = roblox_content::tests::installed("core-scripts", TEST) else {
        return;
    };
    // the pinned client alone does not have it
    let (lua, scheduler) = vm(modules(roblox_content::load(Some(&root), "core-scripts")));
    run(
        &lua,
        &scheduler,
        r#"assert(game:GetService("CoreGui").RobloxGui.Modules.Common:FindFirstChild("Constants") == nil)"#,
    );
    if roblox_content::tests::installed("core-scripts-removed", TEST).is_none() {
        return;
    }
    let (lua, scheduler) = vm(modules_in(Some(&root)));
    run(
        &lua,
        &scheduler,
        r#"
        local function shallowEqual(t1, t2)
            if t1 == t2 then return true end
            local UNIQUE_TYPES = { ["function"] = true, ["table"] = true, ["userdata"] = true, ["thread"] = true }
            for k, v in pairs(t1) do
                if UNIQUE_TYPES[type(v)] then
                    if type(t2[k]) ~= type(v) then return false end
                elseif t2[k] ~= v then return false end
            end
            for k, v in pairs(t2) do
                if UNIQUE_TYPES[type(v)] then
                    if type(t2[k]) ~= type(v) then return false end
                elseif t1[k] ~= v then return false end
            end
            return true
        end
        local module = game:GetService("CoreGui").RobloxGui.Modules.Common.Constants
        local constants = getrenv().require(module)
        local generated = getscriptclosure(module)()
        assert(constants ~= generated, "Generated module should not match the original")
        assert(shallowEqual(constants, generated), "Generated constant table should be shallow equal to the original")
        assert(constants.COLORS.SLATE == Color3.fromRGB(35, 37, 39) and constants.BUTTON_HEIGHT == 36)
        assert(constants.VIP_SERVER == "VIPServer")
        "#,
    );
}
