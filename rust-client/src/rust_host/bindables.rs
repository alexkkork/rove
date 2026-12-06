//! Local BindableEvent and BindableFunction behavior for in-process instances.
//!
//! These bindings only connect Luau callbacks inside the current VM. They do
//! not create transport effects or invoke remotes.

use super::{
    scheduler, signals,
    world::{self, WorldRef},
};
use mlua::{Function, Lua, MultiValue, Result, Value};
use std::{cell::RefCell, collections::HashMap, rc::Rc};

const MAX_ARGS: usize = 256;
const MAX_PENDING_INVOKES: usize = 512;

type BindableKey = (usize, String);
type BindableStateRef = Rc<RefCell<BindableState>>;

#[derive(Default)]
struct BindableState {
    callbacks: HashMap<BindableKey, Function>,
    pending_invokes: HashMap<u64, PendingInvoke>,
    next_invocation: u64,
    runner: Option<Function>,
}

struct PendingInvoke {
    key: BindableKey,
    caller: mlua::Thread,
    // Present only while waiting for OnInvoke. Dispatch moves the tuple into
    // the callback task, so assignment cannot schedule the same call twice.
    arguments: Option<MultiValue>,
}

fn state(lua: &Lua) -> Result<BindableStateRef> {
    lua.app_data_ref::<BindableStateRef>()
        .map(|state| state.clone())
        .ok_or_else(|| mlua::Error::RuntimeError("local bindables are not installed".into()))
}

pub(super) fn prune_inactive_callers(lua: &Lua) {
    let Some(state) = lua
        .app_data_ref::<BindableStateRef>()
        .map(|state| state.clone())
    else {
        return;
    };
    state
        .borrow_mut()
        .pending_invokes
        .retain(|_, pending| scheduler::is_waiting(lua, &pending.caller));
}

fn world_key(ctx: &WorldRef) -> usize {
    Rc::as_ptr(ctx) as usize
}

fn live_class(ctx: &WorldRef, id: &str, class: &str) -> bool {
    ctx.borrow()
        .nodes
        .get(id)
        .is_some_and(|node| node.class_name == class && !node.destroyed)
}

fn event_getter(lua: &Lua, ctx: &WorldRef, id: &str) -> Result<Option<Value>> {
    if live_class(ctx, id, "BindableEvent") {
        Ok(Some(signals::signal(lua, ctx, id, "Event")?))
    } else {
        Ok(None)
    }
}

fn invoke_getter(lua: &Lua, ctx: &WorldRef, id: &str) -> Result<Option<Value>> {
    if !live_class(ctx, id, "BindableFunction") {
        return Ok(None);
    }
    let weak_world = Rc::downgrade(ctx);
    let instance_id = id.to_owned();
    let _state = state(lua)?;
    let begin = lua.create_function(move |lua, args: MultiValue| {
        let ctx = weak_world
            .upgrade()
            .ok_or_else(|| mlua::Error::RuntimeError("world has been released".into()))?;
        begin_invoke(lua, &ctx, &instance_id, args)
    })?;
    let factory: Function = lua.load(
        "return function(begin)\n\
            return function(self, ...)\n\
                if not coroutine.isyieldable() then error('BindableFunction:Invoke must run in a yieldable coroutine', 2) end\n\
                local ok, err = pcall(begin, ...)\n\
                if not ok then error(tostring(err), 2) end\n\
                local result = table.pack(coroutine.yield())\n\
                if not result[1] then error(tostring(result[2] or 'BindableFunction callback failed'), 2) end\n\
                return table.unpack(result, 2, result.n)\n\
            end\n\
        end"
    ).eval()?;
    let invoke = factory.call::<Function>(begin)?;
    Ok(Some(Value::Function(super::closures::wrap_builtin(lua, invoke, "Invoke")?)))
}

fn on_invoke_getter(_lua: &Lua, ctx: &WorldRef, id: &str) -> Result<Option<Value>> {
    if live_class(ctx, id, "BindableFunction") {
        return Err(mlua::Error::RuntimeError(
            // Roblox's message (checked).
            "OnInvoke is a callback member of BindableFunction; you can only set the callback value, get is not available".into(),
        ));
    }
    Ok(None)
}

fn set_on_invoke(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> Result<bool> {
    if !live_class(ctx, id, "BindableFunction") {
        return Ok(false);
    }
    let key = (world_key(ctx), id.to_owned());
    let state = state(lua)?;
    let callback = match value {
        Value::Function(callback) => callback,
        Value::Nil => {
            state.borrow_mut().callbacks.remove(&key);
            return Ok(true);
        }
        // Roblox (checked) accepts any value here, a callable table or even a
        // number; invoking a non-function then fails. Wrap it so Invoke calls
        // it the way Luau would.
        other => {
            let target = other.clone();
            lua.create_function(move |lua, args: mlua::MultiValue| {
                match &target {
                    Value::Table(t) => {
                        let call: Option<mlua::Function> = t
                            .metatable()
                            .and_then(|m| m.raw_get::<Option<mlua::Function>>("__call").ok().flatten());
                        match call {
                            Some(f) => {
                                let mut full = vec![target.clone()];
                                full.extend(args);
                                f.call::<mlua::MultiValue>(mlua::MultiValue::from_vec(full))
                            }
                            None => Err(mlua::Error::RuntimeError("attempt to call a table value".into())),
                        }
                    }
                    other => Err(mlua::Error::RuntimeError(format!("attempt to call a {} value", other.type_name()))),
                }
                .map(|v| { let _ = lua; v })
            })?
        }
    };
    prune_inactive_callers(lua);
    let mut pending = {
        let mut state = state.borrow_mut();
        state.callbacks.insert(key.clone(), callback.clone());
        state
            .pending_invokes
            .iter()
            .filter_map(|(id, pending)| {
                (pending.key == key && pending.arguments.is_some()).then_some(*id)
            })
            .collect::<Vec<_>>()
    };
    pending.sort_unstable();
    for invocation_id in pending {
        dispatch_pending(lua, &state, invocation_id, callback.clone())?;
    }
    Ok(true)
}

/// Read the callback for host-owned local call plumbing. This intentionally
/// exposes no network request or remote invocation behavior.
pub fn get_on_invoke(lua: &Lua, ctx: &WorldRef, id: &str) -> Result<Option<Function>> {
    if !live_class(ctx, id, "BindableFunction") {
        return Ok(None);
    }
    let state = state(lua)?;
    let callback = state
        .borrow()
        .callbacks
        .get(&(world_key(ctx), id.to_owned()))
        .cloned();
    Ok(callback)
}

/// Bindable arguments and results cross the engine as Roblox values, so
/// tables arrive as copies (all checked on a Roblox server):
/// - a table with `#t > 0` is an array of t[1..#t] (other keys dropped);
///   otherwise a dictionary whose keys become strings: numbers as int64
///   ("1.5" -> "1", inf -> "-9223372036854775808"), other values as
///   "<Instance> (Workspace)", "<Vector3> (1, 1, 1)", "<token> (Enum...)",
///   "<Table> (table: ...)", "<Function> (function: ...)", named by
///   Roblox's internal type ("<CoordinateFrame> (...)", "<Buffer> (...)",
///   "<int> (Bright red)" for a BrickColor, "<Rect2D> (...)",
///   "<EventInstance> (Signal ChildAdded)", "<Connection> (Connection)",
///   "<null> (...)" for newproxy, Enum, Enums and RotationCurveKey); a
///   boolean or thread key is "Invalid table key type used";
/// - metatables are dropped, nested tables are copied (shared ones twice),
///   a cycle is "tables cannot be cyclic";
/// - threads and other non-Roblox values (newproxy, the Enum objects)
///   become nil; functions, buffers and datatypes pass through, except
///   buffers, which are copied.
pub(super) fn copy_bindable_values(lua: &Lua, values: MultiValue) -> Result<MultiValue> {
    let mut out = MultiValue::with_capacity(values.len());
    let mut path = Vec::new();
    for value in values {
        out.push_back(copy_bindable_value(lua, value, &mut path)?);
    }
    Ok(out)
}

fn copy_bindable_value(lua: &Lua, value: Value, path: &mut Vec<*const std::ffi::c_void>) -> Result<Value> {
    match value {
        Value::Table(table) => {
            let pointer = table.to_pointer();
            if path.contains(&pointer) {
                return Err(mlua::Error::RuntimeError("tables cannot be cyclic".into()));
            }
            if path.len() >= 256 {
                return Err(mlua::Error::RuntimeError("tables cannot be cyclic".into()));
            }
            path.push(pointer);
            let result = copy_bindable_table(lua, &table, path);
            path.pop();
            result
        }
        Value::Thread(_) => Ok(Value::Nil),
        Value::Buffer(buffer) => Ok(Value::Buffer(lua.create_buffer(buffer.to_vec())?)),
        Value::UserData(_) | Value::LightUserData(_) => {
            match world::luau_typeof(lua, &value).as_str() {
                "userdata" | "Enum" | "Enums" => Ok(Value::Nil),
                _ => Ok(value),
            }
        }
        other => Ok(other),
    }
}

fn copy_bindable_table(lua: &Lua, table: &mlua::Table, path: &mut Vec<*const std::ffi::c_void>) -> Result<Value> {
    let len = table.raw_len();
    if len > 0 {
        let copy = lua.create_table_with_capacity(len, 0)?;
        for index in 1..=len {
            let value = table.raw_get::<Value>(index)?;
            copy.raw_set(index, copy_bindable_value(lua, value, path)?)?;
        }
        return Ok(Value::Table(copy));
    }
    let copy = lua.create_table()?;
    let stringify: Function = lua.globals().get("tostring")?;
    for pair in table.clone().pairs::<Value, Value>() {
        let (key, value) = pair?;
        let key = match &key {
            Value::String(_) => key.clone(),
            Value::Integer(n) => Value::String(lua.create_string(n.to_string())?),
            Value::Number(n) if n.is_nan() => continue,
            Value::Number(n) => {
                let int = if n.is_finite() && n.abs() < 9.2e18 { n.trunc() as i64 } else { i64::MIN };
                Value::String(lua.create_string(int.to_string())?)
            }
            Value::Boolean(_) | Value::Thread(_) => {
                return Err(mlua::Error::RuntimeError("Invalid table key type used".into()))
            }
            other => {
                // Roblox names the key by its internal value type.
                let kind = match world::luau_typeof(lua, other).as_str() {
                    "EnumItem" => "token".to_owned(),
                    "table" => "Table".to_owned(),
                    "function" => "Function".to_owned(),
                    "buffer" => "Buffer".to_owned(),
                    "CFrame" => "CoordinateFrame".to_owned(),
                    "BrickColor" => "int".to_owned(),
                    "Rect" => "Rect2D".to_owned(),
                    "RBXScriptSignal" => "EventInstance".to_owned(),
                    "RBXScriptConnection" => "Connection".to_owned(),
                    "userdata" | "Enum" | "Enums" | "RotationCurveKey" => "null".to_owned(),
                    name => name.to_owned(),
                };
                let text = stringify.call::<mlua::LuaString>(other.clone())?;
                Value::String(lua.create_string(format!("<{kind}> ({})", text.to_string_lossy()))?)
            }
        };
        copy.raw_set(key, copy_bindable_value(lua, value, path)?)?;
    }
    Ok(Value::Table(copy))
}

fn fire_event(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> Result<MultiValue> {
    if !live_class(ctx, id, "BindableEvent") {
        return Err(mlua::Error::RuntimeError(
            "Fire requires a live BindableEvent".into(),
        ));
    }
    if args.len() > MAX_ARGS {
        return Err(mlua::Error::RuntimeError(
            "BindableEvent argument limit exceeded".into(),
        ));
    }
    let args = copy_bindable_values(lua, args)?;
    signals::fire(lua, ctx, id, "Event", args)?;
    Ok(MultiValue::new())
}

fn begin_invoke(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> Result<()> {
    if !live_class(ctx, id, "BindableFunction") {
        return Err(mlua::Error::RuntimeError(
            "Invoke requires a live BindableFunction".into(),
        ));
    }
    if args.len() > MAX_ARGS {
        return Err(mlua::Error::RuntimeError(
            "BindableFunction argument limit exceeded".into(),
        ));
    }
    let args = copy_bindable_values(lua, args)?;
    let state = state(lua)?;
    let (callback, caller, invocation_id) = {
        prune_inactive_callers(lua);
        let mut state_ref = state.borrow_mut();
        if state_ref.pending_invokes.len() >= MAX_PENDING_INVOKES {
            return Err(mlua::Error::RuntimeError(
                "BindableFunction invocation limit exceeded".into(),
            ));
        }
        let key = (world_key(ctx), id.to_owned());
        let callback = state_ref.callbacks.get(&key).cloned();
        state_ref.next_invocation = state_ref.next_invocation.wrapping_add(1).max(1);
        let invocation_id = state_ref.next_invocation;
        let caller = lua.current_thread();
        state_ref.pending_invokes.insert(
            invocation_id,
            PendingInvoke {
                key,
                caller: caller.clone(),
                arguments: Some(args),
            },
        );
        (callback, caller, invocation_id)
    };

    if let Err(error) = scheduler::park(lua, &caller) {
        state.borrow_mut().pending_invokes.remove(&invocation_id);
        return Err(error);
    }
    if let Some(callback) = callback {
        dispatch_pending(lua, &state, invocation_id, callback)?;
    }
    Ok(())
}

fn callback_runner(lua: &Lua, state: &BindableStateRef) -> Result<Function> {
    if let Some(runner) = state.borrow().runner.clone() {
        return Ok(runner);
    }
    // Roblox reports an error in OnInvoke like any script error (LogService,
    // ScriptContext.Error) and also hands it to the invoker. The handler
    // runs where the error was raised, so the report has its frames.
    let report = lua.create_function(|lua, error: Value| {
        let message = match &error {
            Value::String(text) => text.as_bytes().to_vec(),
            Value::Integer(n) => n.to_string().into_bytes(),
            Value::Number(n) => lua
                .coerce_string(Value::Number(*n))?
                .map(|text| text.as_bytes().to_vec())
                .unwrap_or_default(),
            _ => b"Error occurred, no output from Luau.".to_vec(),
        };
        let frames = super::source_helpers::current_frames(lua);
        scheduler::queue_error_report(
            lua,
            lua.current_thread(),
            scheduler::ScriptError { message, frames },
        );
        Ok(error)
    })?;
    let runner: Function = lua
        .load(
            "return function(report)\n\
        return function(callback, done, ...)\n\
        local result = table.pack(xpcall(callback, report, ...))\n\
        if not result[1] then local e = result[2]; result[2] = type(e) == \"string\" and e or \"\" end\n\
        done(table.unpack(result, 1, result.n))\n\
        end end",
        )
        .set_name("=[C]")
        .eval::<Function>()?
        .call(report)?;
    state.borrow_mut().runner = Some(runner.clone());
    Ok(runner)
}

fn dispatch_pending(
    lua: &Lua,
    state: &BindableStateRef,
    invocation_id: u64,
    callback: Function,
) -> Result<()> {
    let (caller, args) = {
        let mut state = state.borrow_mut();
        let Some(pending) = state.pending_invokes.get_mut(&invocation_id) else {
            return Ok(());
        };
        let Some(args) = pending.arguments.take() else {
            return Ok(());
        };
        (pending.caller.clone(), args)
    };
    let scheduled = (|| -> Result<()> {
        let runner = callback_runner(lua, state)?;
        let state_on_done = state.clone();
        let done = lua.create_function(move |lua, results: MultiValue| {
            let pending = state_on_done
                .borrow_mut()
                .pending_invokes
                .remove(&invocation_id);
            // An error in OnInvoke was logged when it was raised, before
            // the invoker sees it; ScriptContext.Error fires once the queue
            // runs dry, after the invoker resumed (Roblox order, checked).
            if let Some(pending) = pending {
                if scheduler::is_waiting(lua, &pending.caller) {
                    // Returned values are copied like arguments.
                    let mut values = results.into_iter();
                    let ok = values.next().unwrap_or(Value::Nil);
                    let results = if matches!(ok, Value::Boolean(true)) {
                        match copy_bindable_values(lua, values.collect()) {
                            Ok(copied) => {
                                let mut out = MultiValue::with_capacity(copied.len() + 1);
                                out.push_back(ok);
                                out.extend(copied);
                                out
                            }
                            Err(error) => MultiValue::from_vec(vec![
                                Value::Boolean(false),
                                Value::String(lua.create_string(match &error {
                                    mlua::Error::RuntimeError(message) => message.clone(),
                                    other => other.to_string(),
                                })?),
                            ]),
                        }
                    } else {
                        let mut out = MultiValue::new();
                        out.push_back(ok);
                        out.extend(values);
                        out
                    };
                    scheduler::resume(lua, pending.caller, results)?;
                }
            }
            Ok(())
        })?;
        let mut runner_args = MultiValue::with_capacity(args.len() + 2);
        runner_args.push_back(Value::Function(callback));
        runner_args.push_back(Value::Function(done));
        runner_args.extend(args);
        scheduler::enqueue_from(lua, runner, runner_args, Some(&caller))?;
        Ok(())
    })();
    if let Err(error) = scheduled {
        state.borrow_mut().pending_invokes.remove(&invocation_id);
        let mut response = MultiValue::new();
        response.push_back(Value::Boolean(false));
        response.push_back(Value::String(lua.create_string(error.to_string())?));
        scheduler::resume(lua, caller, response)?;
    }
    Ok(())
}

fn fire_method(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> Result<MultiValue> {
    fire_event(lua, ctx, id, args)
}

/// Register local behavior on the supplied in-process world. Bindable callbacks
/// stay in this Luau VM, including for instances loaded from an offline snapshot.
pub fn install(lua: &Lua, ctx: &WorldRef) -> Result<()> {
    if lua.app_data_ref::<BindableStateRef>().is_none() {
        lua.set_app_data(Rc::new(RefCell::new(BindableState::default())));
    }
    world::register_getter(ctx, "Event", event_getter);
    world::register_getter(ctx, "Invoke", invoke_getter);
    world::register_getter(ctx, "OnInvoke", on_invoke_getter);
    world::register_setter(ctx, "OnInvoke", set_on_invoke);
    world::register_method(ctx, "BindableEvent", "Fire", fire_method);
    Ok(())
}

/// Clear a local BindableFunction callback when its owning local instance is
/// removed by the host.
pub fn cleanup_instance(lua: &Lua, ctx: &WorldRef, id: &str) -> Result<bool> {
    let state = state(lua)?;
    let key = (world_key(ctx), id.to_owned());
    let (removed, callers) = {
        let mut state = state.borrow_mut();
        let removed = state.callbacks.remove(&key).is_some();
        let pending_ids = state
            .pending_invokes
            .iter()
            .filter_map(|(id, pending)| (pending.key == key).then_some(*id))
            .collect::<Vec<_>>();
        let callers = pending_ids
            .into_iter()
            .filter_map(|id| {
                state
                    .pending_invokes
                    .remove(&id)
                    .map(|pending| pending.caller)
            })
            .collect::<Vec<_>>();
        (removed, callers)
    };
    for caller in callers {
        if !scheduler::is_waiting(lua, &caller) {
            continue;
        }
        let mut values = MultiValue::new();
        values.push_back(Value::Boolean(false));
        values.push_back(Value::String(lua.create_string(
            "BindableFunction was destroyed while Invoke was waiting",
        )?));
        scheduler::resume(lua, caller, values)?;
    }
    Ok(removed)
}
