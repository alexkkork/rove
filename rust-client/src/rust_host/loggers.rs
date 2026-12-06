//! `LogService:GetLogger(name)` and the Logger objects it hands out (Roblox,
//! checked on a server): one Logger per name, typeof "Object", tostring
//! "Logger", with Name, FullPath, ClassName, IsA, GetLogger for a child
//! logger ("nb.sub"), Info/Warn/Error/Output/Log that write their line to
//! the output and LogService (Error logs, it does not raise), and a
//! MessageOut event of its own that also passes the context table.
use super::{signals, world};
use mlua::{Lua, MetaMethod, MultiValue, Table, UserData, UserDataFields, UserDataMethods, Value};

fn err(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

struct Logger {
    full_path: String,
}

impl Logger {
    fn name(&self) -> &str {
        self.full_path.rsplit('.').next().unwrap_or(&self.full_path)
    }
    fn signal_id(&self) -> String {
        format!("local-logger:{}", self.full_path)
    }
}

const REGISTRY_KEY: &str = "Rove.Loggers";

/// The Logger for `full_path`, the same object each time it is asked for.
fn logger(lua: &Lua, full_path: String) -> mlua::Result<Value> {
    let cache = match lua.named_registry_value::<Option<Table>>(REGISTRY_KEY)? {
        Some(cache) => cache,
        None => {
            let cache = lua.create_table()?;
            lua.set_named_registry_value(REGISTRY_KEY, cache.clone())?;
            cache
        }
    };
    if let Some(existing) = cache.raw_get::<Option<mlua::AnyUserData>>(full_path.as_str())? {
        return Ok(Value::UserData(existing));
    }
    let data = lua.create_userdata(Logger { full_path: full_path.clone() })?;
    cache.raw_set(full_path, data.clone())?;
    Ok(Value::UserData(data))
}

/// A logger name argument, as a Luau string check reads it (numbers become
/// text). `position` counts the receiver, as Roblox's message does.
fn name_arg(lua: &Lua, value: Option<&Value>, position: usize) -> mlua::Result<String> {
    let name = match value {
        Some(Value::String(text)) => text.to_str()?.to_string(),
        Some(number @ (Value::Integer(_) | Value::Number(_))) => match lua.coerce_string(number.clone())? {
            Some(text) => text.to_str()?.to_string(),
            None => String::new(),
        },
        other => {
            let got = other.map_or("no value".to_owned(), |v| world::luau_typeof(lua, v));
            return Err(err(format!("invalid argument #{position} (string expected, got {got})")));
        }
    };
    if name.is_empty() {
        return Err(err("Logger name cannot be empty"));
    }
    Ok(name)
}

/// LogService:GetLogger(name).
pub(super) fn log_service_get_logger(
    lua: &Lua,
    ctx: &world::WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    if ctx.borrow().nodes.class_name(id) != Some("LogService") {
        return Err(err("Expected ':' not '.' calling member function GetLogger"));
    }
    let name = name_arg(lua, args.front(), 2)?;
    Ok(MultiValue::from_vec(vec![logger(lua, name)?]))
}

fn message_arg(lua: &Lua, value: Option<&Value>) -> mlua::Result<Vec<u8>> {
    match value {
        Some(Value::String(text)) => Ok(text.as_bytes().to_vec()),
        Some(number @ (Value::Integer(_) | Value::Number(_))) => Ok(lua
            .coerce_string(number.clone())?
            .map(|text| text.as_bytes().to_vec())
            .unwrap_or_default()),
        _ => Err(err("Argument 2 missing or nil")),
    }
}

fn write(lua: &Lua, this: &Logger, message_type: &'static str, message: Vec<u8>, context: Value) -> mlua::Result<()> {
    let Some(ctx) = lua.app_data_ref::<world::WorldRef>().map(|ctx| ctx.clone()) else {
        return Ok(());
    };
    super::source_helpers::engine_log(lua, &ctx, &message, message_type)?;
    let context = match context {
        Value::Table(table) => table,
        _ => lua.create_table()?,
    };
    let args = MultiValue::from_vec(vec![
        Value::String(lua.create_string(&message)?),
        Value::UserData(super::enums::enum_item(lua, "MessageType", message_type)?),
        Value::Table(context),
    ]);
    signals::fire(lua, &ctx, &this.signal_id(), "MessageOut", args)
}

impl UserData for Logger {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_meta_field("__type", "Object");
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::ToString, |_, _, ()| Ok("Logger"));
        methods.add_meta_method(MetaMethod::Index, |lua, this, key: Value| {
            let Value::String(key) = key else {
                return Err(err(format!(
                    "invalid argument #2 (string expected, got {})",
                    world::luau_typeof(lua, &key)
                )));
            };
            let key = key.to_str()?.to_string();
            match key.as_str() {
                "Name" => return Ok(Value::String(lua.create_string(this.name())?)),
                "FullPath" => return Ok(Value::String(lua.create_string(&this.full_path)?)),
                "ClassName" => return Ok(Value::String(lua.create_string("Logger")?)),
                "MessageOut" => {
                    let ctx = lua
                        .app_data_ref::<world::WorldRef>()
                        .map(|ctx| ctx.clone())
                        .ok_or_else(|| err("MessageOut is not a valid member of Logger"))?;
                    return signals::signal(lua, &ctx, &this.signal_id(), "MessageOut");
                }
                _ => {}
            }
            let method: Option<mlua::Function> = match key.as_str() {
                "IsA" => Some(lua.create_function(|_, (_, class): (Value, String)| {
                    Ok(matches!(class.as_str(), "Logger" | "Object"))
                })?),
                "GetLogger" => Some(lua.create_function(|lua, args: MultiValue| {
                    let this = match args.front() {
                        Some(Value::UserData(data)) => data.borrow::<Logger>()?.full_path.clone(),
                        _ => return Err(err("Expected ':' not '.' calling member function GetLogger")),
                    };
                    let name = name_arg(lua, args.get(1), 2)?;
                    logger(lua, format!("{this}.{name}"))
                })?),
                "Info" | "Warn" | "Error" | "Output" | "Log" => {
                    let method = key.clone();
                    Some(lua.create_function(move |lua, args: MultiValue| {
                        let Some(Value::UserData(data)) = args.front() else {
                            return Err(err(format!("Expected ':' not '.' calling member function {method}")));
                        };
                        let this = data.borrow::<Logger>()?;
                        let (message_type, rest) = match method.as_str() {
                            "Info" => ("MessageInfo", 1),
                            "Warn" => ("MessageWarning", 1),
                            "Error" => ("MessageError", 1),
                            "Output" => ("MessageOutput", 1),
                            _ => {
                                let value = super::enums::cast_enum_arg(lua, "MessageType", args.get(1), 2)?;
                                let kind = match value {
                                    1 => "MessageInfo",
                                    2 => "MessageWarning",
                                    3 => "MessageError",
                                    _ => "MessageOutput",
                                };
                                (kind, 2)
                            }
                        };
                        let message = message_arg(lua, args.get(rest))?;
                        let context = args.get(rest + 1).cloned().unwrap_or(Value::Nil);
                        write(lua, &this, message_type, message, context)
                    })?)
                }
                _ => None,
            };
            match method {
                Some(function) => Ok(Value::Function(function)),
                None => Err(err(format!("{key} is not a valid member of Logger"))),
            }
        });
    }
}
