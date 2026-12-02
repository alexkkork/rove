use crate::rust_host::{
    enums, input_actions, scheduler::{self, Scheduler}, signals, value_types,
    world::{self, World, WorldRef},
};
use mlua::Lua;
use serde_json::json;
use std::{cell::RefCell, rc::Rc};

fn fixture() -> WorldRef {
    Rc::new(RefCell::new(
        World::from_snapshot(
            &json!({"version":1,"sequence":0,"services":{},"nodes":[
                {"id":"game","class_name":"DataModel","name":"game"},
                {"id":"ctx","class_name":"InputContext","name":"ctx","parent":"game","properties":{},"server_owned":true},
                {"id":"act","class_name":"InputAction","name":"act","parent":"ctx","properties":{},"server_owned":true},
                {"id":"bind","class_name":"InputBinding","name":"b","parent":"act","properties":{},"server_owned":true}
            ]}),
            None,
        )
        .unwrap(),
    ))
}

#[test]
fn bool_action_state_fires_and_reports_typed_value() -> mlua::Result<()> {
    let lua = Lua::new();
    enums::install(&lua)?;
    value_types::install(&lua)?;
    let ctx = fixture();
    world::install(&lua, &ctx)?;
    let sched = Rc::new(RefCell::new(Scheduler::new()));
    scheduler::install(&lua, &sched)?;
    let sched = Rc::new(RefCell::new(Scheduler::new()));
    scheduler::install(&lua, &sched)?;
    signals::install(&lua, &ctx)?;
    input_actions::install(&lua, &ctx)?;
    lua.globals().set("act", world::instance(&lua, &ctx, "act")?)?;

    assert!(!lua.load("return act:GetState()").eval::<bool>()?);
    // Roblox (checked with oc-luau): BoolState is not scriptable, so a script's read
    // fails; the state itself is checked through GetState and the world below.
    let hidden = lua.load("return act.BoolState").eval::<bool>().unwrap_err().to_string();
    assert!(hidden.contains("BoolState is not a valid member of InputAction"), "{hidden}");
    lua.load(
            r#"
            act.Pressed:Connect(function() shared_seen = (shared_seen or 0) + 1 end)
        "#,
    )
    .exec()?;
    let state = lua
        .load(
            r#"
            shared_seen = 0
            act:Fire(true)
            return act:GetState(), act:GetState()
        "#,
        )
        .eval::<(bool, bool)>()?;
    assert_eq!(state, (true, true));
    // Signal callbacks run on the scheduler, so the count lands after a step.
    scheduler::step(&lua, &sched, std::time::Instant::now(), std::time::Duration::from_millis(50));
    assert_eq!(lua.load("return shared_seen").eval::<i64>()?, 1);

    let released = lua
        .load("act:Fire(false); return act:GetState()")
        .eval::<bool>()?;
    assert!(!released);
    Ok(())
}

#[test]
fn key_dispatch_matches_keycode_bindings_and_is_idempotent() -> mlua::Result<()> {
    let lua = Lua::new();
    enums::install(&lua)?;
    value_types::install(&lua)?;
    let ctx = fixture();
    world::install(&lua, &ctx)?;
    let sched = Rc::new(RefCell::new(Scheduler::new()));
    scheduler::install(&lua, &sched)?;
    signals::install(&lua, &ctx)?;
    input_actions::install(&lua, &ctx)?;
    lua.globals().set(
        "key",
        crate::rust_host::enums::enum_item(&lua, "KeyCode", "E")?,
    )?;
    world::set_property(&lua, &ctx, "bind", "KeyCode", json!({"$enum":{"type":"KeyCode","name":"E","value":101}}))?;

    let none = |_: &str| false;
    let fired = input_actions::dispatch_key(&ctx, "E", true, false, &|k| k == "E");
    assert_eq!(fired, vec![("act".to_string(), json!(true))]);
    assert_eq!(
        world::get_property(&ctx, "act", "BoolState")?.as_bool(),
        Some(true)
    );
    // Repeat without `repeat` stays a no-op.
    assert!(input_actions::dispatch_key(&ctx, "E", true, false, &|k| k == "E").is_empty());
    assert!(!input_actions::dispatch_key(&ctx, "E", false, false, &none).is_empty());
    assert_eq!(
        world::get_property(&ctx, "act", "BoolState")?.as_bool(),
        Some(false)
    );
    Ok(())
}

#[test]
fn direction2d_composite_binding_sums_held_directions() -> mlua::Result<()> {
    // Roblox's PlayerModule MoveAction: Direction2D with a binding whose
    // Up/Down/Left/Right are W/S/A/D (content PlayerScripts.rbxp).
    let ctx = Rc::new(RefCell::new(
        World::from_snapshot(
            &json!({"version":1,"sequence":0,"services":{},"nodes":[
                {"id":"game","class_name":"DataModel","name":"game"},
                {"id":"ctx","class_name":"InputContext","name":"ctx","parent":"game","properties":{},"server_owned":true},
                {"id":"move","class_name":"InputAction","name":"MoveAction","parent":"ctx","properties":{
                    "Type":{"$enum":{"type":"InputActionType","name":"Direction2D","value":2}}},"server_owned":true},
                {"id":"wasd","class_name":"InputBinding","name":"KeyboardPrimaryBinding","parent":"move","properties":{
                    "Up":{"$enum":{"type":"KeyCode","name":"W","value":119}},
                    "Down":{"$enum":{"type":"KeyCode","name":"S","value":115}},
                    "Left":{"$enum":{"type":"KeyCode","name":"A","value":97}},
                    "Right":{"$enum":{"type":"KeyCode","name":"D","value":100}}},"server_owned":true}
            ]}),
            None,
        )
        .unwrap(),
    ));
    let lua = Lua::new();
    enums::install(&lua)?;
    value_types::install(&lua)?;
    world::install(&lua, &ctx)?;
    signals::install(&lua, &ctx)?;
    input_actions::install(&lua, &ctx)?;
    let fired = input_actions::dispatch_key(&ctx, "W", true, false, &|k| k == "W");
    assert_eq!(fired, vec![("move".to_string(), json!({"$vector2":[0.0, 1.0]}))]);
    let fired = input_actions::dispatch_key(&ctx, "D", true, false, &|k| k == "W" || k == "D");
    assert_eq!(fired, vec![("move".to_string(), json!({"$vector2":[1.0, 1.0]}))]);
    let fired = input_actions::dispatch_key(&ctx, "W", false, false, &|k| k == "D");
    assert_eq!(fired, vec![("move".to_string(), json!({"$vector2":[1.0, 0.0]}))]);
    let fired = input_actions::dispatch_key(&ctx, "D", false, false, &|_| false);
    assert_eq!(fired, vec![("move".to_string(), json!({"$vector2":[0.0, 0.0]}))]);
    // Unrelated keys leave it alone.
    assert!(input_actions::dispatch_key(&ctx, "E", true, false, &|k| k == "E").is_empty());
    Ok(())
}
