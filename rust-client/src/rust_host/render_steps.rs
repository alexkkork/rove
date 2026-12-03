//! `RunService:BindToRenderStep` storage. Bound callbacks replay every render
//! frame in ascending priority order, ahead of ordinary frame tasks.
use super::{scheduler, world::WorldRef};
use mlua::{Function, Lua, MultiValue, Value};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    rc::Rc,
};

const MAX_BOUND: usize = 1024;

struct Bound {
    name: String,
    priority: i64,
    callback: Function,
    /// The binding thread: each frame's callback runs with its identity and
    /// script (a PlayerModule step is game code: checkcaller() is false).
    creator: mlua::Thread,
}

#[derive(Default)]
struct Steps {
    /// Keyed by priority so replay is already ordered; names stay unique.
    items: BTreeMap<(i64, String), Bound>,
}

struct StepsRef(Rc<RefCell<Steps>>);

fn state(lua: &Lua) -> Rc<RefCell<Steps>> {
    if lua.app_data_ref::<StepsRef>().is_none() {
        lua.set_app_data(StepsRef(Rc::new(RefCell::new(Steps::default()))));
    }
    lua.app_data_ref::<StepsRef>().expect("render steps installed").0.clone()
}

fn error(message: &str) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

/// A reflection-bound `string` argument: numbers convert to their text; any other
/// value is accepted (Roblox prints "argument #1 expects a string, but table was
/// passed") and names nothing.
fn reflect_name(lua: &Lua, value: Option<Value>, index: usize) -> mlua::Result<String> {
    match value {
        None | Some(Value::Nil) => Err(error(&format!("Argument {index} missing or nil"))),
        Some(Value::String(s)) => Ok(s.to_string_lossy().to_string()),
        Some(v @ (Value::Integer(_) | Value::Number(_))) => Ok(lua
            .coerce_string(v)?
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default()),
        Some(_) => Ok(String::new()),
    }
}

/// A reflection-bound `int` argument: numbers truncate, booleans are 1 or 0,
/// strings are read like strtod, anything else is "Unable to cast <type> to int".
fn reflect_int(lua: &Lua, value: Option<Value>, index: usize) -> mlua::Result<i64> {
    let number = match value {
        None | Some(Value::Nil) => return Err(error(&format!("Argument {index} missing or nil"))),
        Some(Value::Integer(n)) => n as f64,
        Some(Value::Number(n)) => n,
        Some(Value::Boolean(b)) => f64::from(u8::from(b)),
        Some(Value::String(s)) => super::arg_cast::strtod_prefix(&s.as_bytes())
            .ok_or_else(|| error("Unable to cast string to int"))?,
        Some(other) => {
            return Err(error(&format!(
                "Unable to cast {} to int",
                super::arg_cast::cast_source_name(lua, &other)
            )))
        }
    };
    Ok(i64::from(super::arg_cast::int32_trunc(number)))
}

/// Roblox (checked on a server): the arguments are reflection casts, checked in
/// order ("Argument 2 missing or nil", "Unable to cast string to int", "Unable to
/// cast double to Function"); any int priority is accepted, negative, fractional
/// (truncated) or above Enum.RenderPriority.Last, and names may be empty or long.
fn bind(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    if ctx.borrow().nodes.class_name(id) != Some("RunService") {
        return Err(error("BindToRenderStep requires RunService"));
    }
    let mut args = args.into_iter();
    let name = reflect_name(lua, args.next(), 1)?;
    let priority = reflect_int(lua, args.next(), 2)?;
    let callback = match args.next() {
        Some(Value::Function(f)) => f,
        None | Some(Value::Nil) => return Err(error("Argument 3 missing or nil")),
        Some(other) => {
            return Err(error(&format!(
                "Unable to cast {} to Function",
                super::arg_cast::cast_source_name(lua, &other)
            )))
        }
    };
    let steps = state(lua);
    let mut steps = steps.borrow_mut();
    steps.items.retain(|(_, n), _| n != &name);
    if steps.items.len() >= MAX_BOUND {
        return Err(error("BindToRenderStep limit exceeded"));
    }
    steps.items.insert(
        (priority, name.clone()),
        Bound {
            name,
            priority,
            callback,
            creator: lua.current_thread(),
        },
    );
    Ok(MultiValue::new())
}

fn unbind(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    if ctx.borrow().nodes.class_name(id) != Some("RunService") {
        return Err(error("UnbindFromRenderStep requires RunService"));
    }
    // Roblox (checked): only a missing name fails; an unknown one does nothing.
    let name = reflect_name(lua, args.into_iter().next(), 1)?;
    let steps = state(lua);
    let mut steps = steps.borrow_mut();
    steps.items.retain(|(_, n), _| n != &name);
    if steps.items.is_empty() {
        steps.items = BTreeMap::new();
    }
    Ok(MultiValue::new())
}

fn unbind_all(lua: &Lua, _ctx: &WorldRef, _id: &str, _args: MultiValue) -> mlua::Result<MultiValue> {
    state(lua).borrow_mut().items = BTreeMap::new();
    Ok(MultiValue::new())
}

fn bound_names(lua: &Lua, _ctx: &WorldRef, _id: &str, _args: MultiValue) -> mlua::Result<MultiValue> {
    let steps = state(lua);
    let steps = steps.borrow();
    let mut out = MultiValue::new();
    for bound in steps.items.values() {
        out.push_back(Value::String(lua.create_string(&bound.name)?));
    }
    Ok(out)
}

/// Enqueue every bound callback for this frame in priority order.
pub(crate) fn replay(lua: &Lua, elapsed: f64) -> mlua::Result<()> {
    let callbacks = {
        let steps = state(lua);
        let steps = steps.borrow();
        if steps.items.is_empty() {
            return Ok(());
        }
        steps
            .items
            .values()
            .map(|b| (b.priority, b.callback.clone(), b.creator.clone()))
            .collect::<Vec<_>>()
    };
    for (priority, callback, creator) in callbacks {
        let _ = priority;
        scheduler::enqueue_from(
            lua,
            callback,
            MultiValue::from_vec(vec![Value::Number(elapsed)]),
            Some(&creator),
        )?;
    }
    Ok(())
}

/// `getrendersteppedlist()`: every bound render step in the order they run, each as
/// `{Name, Priority, Function, Thread}`.
fn rendered_list(lua: &Lua, _: ()) -> mlua::Result<mlua::Table> {
    let steps = state(lua);
    let steps = steps.borrow();
    let list = lua.create_table_with_capacity(steps.items.len(), 0)?;
    for bound in steps.items.values() {
        let entry = lua.create_table_with_capacity(0, 4)?;
        entry.set("Name", bound.name.as_str())?;
        entry.set("Priority", bound.priority)?;
        entry.set("Function", bound.callback.clone())?;
        entry.set("Thread", bound.creator.clone())?;
        list.raw_push(entry)?;
    }
    Ok(list)
}

pub fn install(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    state(lua);
    let list = lua.create_function(rendered_list)?;
    super::closures::mark_executor_closure(lua, &list)?;
    lua.globals().set("getrendersteppedlist", list)?;
    super::world::register_method(ctx, "RunService", "BindToRenderStep", bind);
    super::world::register_method(ctx, "RunService", "UnbindFromRenderStep", unbind);
    super::world::register_method(ctx, "RunService", "UnbindAllRenderSteps", unbind_all);
    super::world::register_method(ctx, "RunService", "GetBoundRenderSteps", bound_names);
    Ok(())
}
