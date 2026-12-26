//! Roblox's reflection casts for the arguments of class methods (checked on a
//! live server with oc-luau, Instance methods and services alike): before a
//! method runs, each declared parameter is cast the way Roblox's reflection
//! layer casts it, and arguments past the declared ones are ignored.
//!
//! - A required parameter that is missing or nil: "Argument N missing or nil".
//! - `string`: any other value becomes text (numbers as "%.20g", a table
//!   "{}", an Instance "Instance", ...; see `reflected_string_arg`).
//! - `bool`: a number is true unless 0, "true"/"false" in any case, else
//!   "Unable to cast <type> to bool".
//! - `float`/`double`/`int`/`int64`: a bool is 1 or 0, a string is read like
//!   strtod ("5x" is 5), else "Unable to cast <type> to <kind>".
//! - An Instance class: nil (and values read as null: a thread, newproxy(),
//!   Enum) is no Instance, any other non-Instance is "Unable to cast value to
//!   Object".
//! - An enum: an item of that enum, its value or its name, else "Unable to
//!   cast <type> to <enum>".
//! - A datatype (CFrame, Vector3, TweenInfo, RaycastParams, ...) or a table
//!   (Dictionary, Array): "Unable to cast <type> to <name>".
//!
//! The parameter list of every class function comes from the API dump
//! (method_params.tsv, written by tools/gen-method-params.py).

use std::sync::LazyLock;

use mlua::{Lua, MultiValue, Value};

use super::arg_cast::{cast_source_name, reflect_bool_value, strtod_prefix};

// Decode only the distinct cast kinds, once per process. The list of
// indices for each method is borrowed directly from read-only API data.
static KINDS: LazyLock<Box<[Param]>> = LazyLock::new(|| {
    super::enums::cast_names().map(|raw| {
        let text = raw.strip_suffix('?').unwrap_or(raw);
        Param { kind: parse_kind(text), optional: text != raw }
    }).collect()
});

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Text,
    Bool,
    Number(&'static str),
    Object,
    AssetObject,
    Capture,
    Enum(&'static str),
    /// typeof name, name in "Unable to cast X to <name>".
    Data(&'static str, &'static str),
    Table(&'static str),
    Tuple,
    Unchecked,
}

#[derive(Clone, Copy, Debug)]
struct Param {
    kind: Kind,
    optional: bool,
}

#[derive(Debug, Clone, Copy)]
enum ObjectCast {
    PlaybackInstance,
    Instance,
    Asset,
    Capture,
}

#[derive(Debug)]
pub(crate) struct Spec {
    params: &'static [u16],
    objects: ObjectCast,
    variadic: bool,
    /// Whether every required argument is checked for before any is cast.
    presence_first: bool,
    /// Added to argument numbers in errors: LogService's script-facing
    /// writers count the service itself as argument 1 (checked:
    /// LogService:Info() is "Argument 2 missing or nil").
    offset: u8,
    /// Unchecked parameters (bit i: parameter i) that must still be given.
    present: u8,
}

fn parse_kind(text: &'static str) -> Kind {
    if let Some(name) = text.strip_prefix("Enum:") {
        return if super::enums::enum_known(name) { Kind::Enum(name) } else { Kind::Unchecked };
    }
    match text {
        "string" => Kind::Text,
        "bool" => Kind::Bool,
        "float" => Kind::Number("float"),
        "double" => Kind::Number("double"),
        "int" => Kind::Number("int"),
        "int64" => Kind::Number("int64"),
        "Object" => Kind::Object,
        "CFrame" => Kind::Data("CFrame", "CoordinateFrame"),
        "Vector3" => Kind::Data("Vector3", "Vector3"),
        "Vector2" => Kind::Data("Vector2", "Vector2"),
        "Ray" => Kind::Data("Ray", "Ray"),
        "UDim" => Kind::Data("UDim", "UDim"),
        "UDim2" => Kind::Data("UDim2", "UDim2"),
        "Color3" => Kind::Data("Color3", "Color3"),
        "TweenInfo" => Kind::Data("TweenInfo", "TweenInfo"),
        "RaycastParams" => Kind::Data("RaycastParams", "RaycastParams"),
        "OverlapParams" => Kind::Data("OverlapParams", "OverlapParams"),
        "Dictionary" => Kind::Table("Dictionary"),
        "Array" => Kind::Table("Array"),
        "Tuple" => Kind::Tuple,
        _ => Kind::Unchecked,
    }
}

/// The cast rules for `class:name(...)`, from the nearest class in `class`'s
/// chain that declares it.
pub(crate) fn spec(class: &str, name: &str) -> Option<Spec> {
    // Methods whose own checks differ from the generic casts (checked).
    // SetDistanceAttenuation takes anything a Dictionary would refuse
    // (no argument, a number: checked) and checks the table itself.
    if matches!(
        (class, name),
        ("CollectionService", "HasTag")
            // The legacy part list documented for BasePart:MakeJoints is
            // absent from the reflected zero-argument signature.
            | ("BasePart", "MakeJoints")
            | ("AudioEmitter" | "AudioListener", "SetDistanceAttenuation")
            // A Luau string check (checked: "invalid argument #2 (string expected, got nil)").
            | ("LogService", "GetLogger")
            // Its own Lua function in the 0.751 client: it needs one argument
            // after `self` (an explicit nil encodes as "null") and keeps every
            // argument on the stack while it encodes (services.rs
            // JSON_ENCODE_STACK_LIMIT), so none is dropped first.
            | ("HttpService", "JSONEncode")
    ) {
        return None;
    }
    let chain = super::world::class_chain(class);
    let mut params = chain.iter().find_map(|ancestor| super::enums::cast_tokens(ancestor, name))?;
    let presence_first = name == "Create" && chain.iter().any(|c| c == "TweenService");
    let offset = u8::from(
        matches!(name, "Log" | "Info" | "Warn" | "Error" | "Output")
            && chain.iter().any(|c| c == "LogService"),
    );
    let objects = match (class, name) {
        ("CollectionService", "AddTag" | "RemoveTag" | "GetTags")
        | ("Debris", "AddItem") => ObjectCast::PlaybackInstance,
        ("CaptureService", "UploadCaptureAsync" | "StartUploadCaptureAsync") => ObjectCast::Capture,
        ("AssetService", "CreateAssetAsync" | "CreateAssetVersionAsync")
        | ("WrapTarget", "CreateTextureInCageSpaceAsync" | "CreateTextureInTargetSpaceAsync") => ObjectCast::Asset,
        _ => ObjectCast::Instance,
    };
    let variadic = params.iter().position(|&id| KINDS[id as usize].kind == Kind::Tuple);
    if let Some(end) = variadic {
        params = &params[..end];
    }
    // BindAction's callback is cast in its place: a real 0.751 client says
    // BindAction(5) is "Argument 2 missing or nil" (read on a real 0.751
    // client, 23 Dec 2026), before the touch flag (argument 3) is looked at.
    let present = if class == "ContextActionService"
        && matches!(name, "BindAction" | "BindActionAtPriority" | "BindActionToInputTypes")
    {
        1 << 1
    } else {
        0
    };
    Some(Spec { params, objects, variadic: variadic.is_some(), presence_first, offset, present })
}

fn err(message: String) -> mlua::Error {
    mlua::Error::RuntimeError(message)
}

impl Spec {
    #[inline]
    fn param(&self, kinds: &[Param], index: usize) -> Param {
        let mut param = kinds[self.params[index] as usize];
        // Object normally means Instance. Only these asset overloads accept
        // editable objects. LogService writers accept any context value.
        param.kind = match (param.kind, self.objects) {
            (Kind::Object, ObjectCast::Capture) => Kind::Capture,
            (Kind::Object, ObjectCast::Asset) if index == 0 => Kind::AssetObject,
            (Kind::Table(_), _) if self.offset > 0 => Kind::Unchecked,
            (kind, _) => kind,
        };
        param
    }

    /// Casts `args` like Roblox's reflection layer; the method then sees
    /// what Roblox's implementation would.
    pub(crate) fn apply(&self, lua: &Lua, args: MultiValue) -> mlua::Result<MultiValue> {
        if self.params.is_empty() {
            return Ok(if self.variadic { args } else { MultiValue::new() });
        }
        let mut values = args;
        let kinds = &*KINDS;
        // Roblox (checked) casts the parameters one by one, in order:
        // Workspace:Raycast(5) is "Unable to cast double to Vector3", not
        // "Argument 2 missing or nil". TweenService:Create first takes its
        // Instance and checks every argument is there, then casts the rest:
        // Create(nil, "x") is "Argument 3 missing or nil", Create("x", 5)
        // "Unable to cast value to Object", Create(nil) "Argument 2 missing".
        let required = |param: &Param, index: usize, value: &Value, count: usize| {
            !param.optional
                && param.kind != Kind::Unchecked
                && value.is_nil()
                && (param.kind != Kind::Object || index >= count)
        };
        if self.presence_first {
            for index in 0..self.params.len() {
                let param = &self.param(kinds, index);
                let value = values.get(index).unwrap_or(&Value::Nil);
                if required(param, index, value, values.len()) {
                    return Err(err(format!("Argument {} missing or nil", index + 1)));
                }
                if param.kind == Kind::Object
                    && !value.is_nil()
                    && super::world::instance_id(value).is_none()
                    && cast_source_name(lua, value) != "null"
                {
                    return Err(err("Unable to cast value to Object".into()));
                }
            }
        }
        for index in 0..self.params.len() {
            let param = &self.param(kinds, index);
            let position = index + 1 + usize::from(self.offset);
            let value = values.get(index).unwrap_or(&Value::Nil);
            let missing = || err(format!("Argument {position} missing or nil"));
            // A required bool or enum is "missing or nil" too (checked:
            // Humanoid:SetStateEnabled(state), TweenService:GetValue(a, s));
            // an Instance only when absent (IsDescendantOf(nil) is allowed).
            if required(param, index, value, values.len()) {
                return Err(missing());
            }
            match param.kind {
                Kind::Unchecked if index < 8 && self.present & (1 << index) != 0 && value.is_nil() => {
                    return Err(missing())
                }
                Kind::Unchecked | Kind::Tuple => {}
                Kind::Text => match value {
                    Value::Nil if !param.optional => return Err(missing()),
                    Value::Nil | Value::String(_) => {}
                    other => {
                        let text = super::services::reflected_string_arg(lua, other, position)?;
                        values[index] = Value::String(lua.create_string(text)?);
                    }
                },
                Kind::Bool => match value {
                    Value::Nil | Value::Boolean(_) => {}
                    other => values[index] = Value::Boolean(reflect_bool_value(lua, other)?),
                },
                Kind::Number(name) => match value {
                    Value::Nil if !param.optional => return Err(missing()),
                    Value::Nil | Value::Number(_) | Value::Integer(_) => {}
                    Value::Boolean(b) => values[index] = Value::Number(if *b { 1.0 } else { 0.0 }),
                    Value::String(s) => match strtod_prefix(&s.as_bytes()) {
                        Some(n) => values[index] = Value::Number(n),
                        None => return Err(err(format!("Unable to cast string to {name}"))),
                    },
                    other => {
                        return Err(err(format!("Unable to cast {} to {name}", cast_source_name(lua, other))))
                    }
                },
                Kind::Capture => {
                    if super::engine_methods::capture_uri(value).is_none(){return Err(err("Expected a Capture object".into()));}
                }
                Kind::Object | Kind::AssetObject => match value {
                    Value::Nil => {}
                    Value::UserData(ud) if matches!(self.objects, ObjectCast::PlaybackInstance)
                        && super::playback::is_playback_instance(ud) => {}
                    Value::UserData(ud) if param.kind == Kind::AssetObject && super::editable::is_editable(ud) => {}
                    other if super::world::instance_id(other).is_some() => {}
                    other if cast_source_name(lua, other) == "null" => values[index] = Value::Nil,
                    _ => return Err(err("Unable to cast value to Object".into())),
                },
                Kind::Enum(name) => match value {
                    Value::Nil => {}
                    other => {
                        // An item of the enum, its value or its name (checked).
                        let number = super::enums::cast_enum_arg(lua, name, Some(other), position)?;
                        if let Some(item) = super::enums::enum_item_by_value(lua, name, number)? {
                            values[index] = Value::UserData(item);
                        }
                    }
                },
                Kind::Data(type_name, cast_name) => match value {
                    Value::Nil if !param.optional => return Err(missing()),
                    Value::Nil => {}
                    Value::Vector(_) if type_name == "Vector3" => {}
                    other if super::world::luau_typeof(lua, other) == type_name => {}
                    other => {
                        return Err(err(format!(
                            "Unable to cast {} to {cast_name}",
                            cast_source_name(lua, other)
                        )))
                    }
                },
                Kind::Table(name) => match value {
                    Value::Nil if !param.optional => return Err(missing()),
                    Value::Nil | Value::Table(_) => {}
                    other => {
                        return Err(err(format!("Unable to cast {} to {name}", cast_source_name(lua, other))))
                    }
                },
            }
        }
        if !self.variadic {
            values.truncate(self.params.len());
        }
        Ok(values)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_compiled_cast_lists_match_source() {
        let names: Vec<_> = super::super::enums::cast_names().collect();
        for line in include_str!("method_params.tsv").lines().filter(|s| !s.starts_with('#') && !s.is_empty()) {
            let mut columns = line.splitn(3, '\t');
            let class = columns.next().unwrap();
            let method = columns.next().unwrap();
            let ids = super::super::enums::cast_tokens(class, method)
                .unwrap_or_else(|| panic!("missing {class}.{method}"));
            let actual = ids.iter().map(|&id| names[id as usize]).collect::<Vec<_>>().join(",");
            assert_eq!(actual, columns.next().unwrap(), "{class}.{method}");
            assert!(super::super::enums::api_event_parameters(class, method).is_none());
        }
    }

    #[test]
    fn specs_come_from_the_declaring_class() {
        let pivot = spec("Model", "PivotTo").expect("PVInstance:PivotTo");
        assert_eq!(pivot.params.len(), 1);
        assert_eq!(pivot.param(&KINDS, 0).kind, Kind::Data("CFrame", "CoordinateFrame"));
        let raycast = spec("Workspace", "Raycast").expect("WorldRoot:Raycast");
        assert_eq!(raycast.params.len(), 3);
        assert!(raycast.param(&KINDS, 2).optional);
        assert!(spec("Workspace", "NoSuchMethod").is_none());
    }

    #[test]
    fn casts_and_extra_arguments_follow_roblox() {
        let lua = Lua::new();
        let create = spec("TweenService", "Create").unwrap();
        let message = |r: mlua::Result<MultiValue>| match r {
            Err(mlua::Error::RuntimeError(m)) => m,
            other => panic!("{other:?}"),
        };
        assert_eq!(message(create.apply(&lua, MultiValue::new())), "Argument 1 missing or nil");
        assert_eq!(
            message(create.apply(&lua, MultiValue::from_vec(vec![Value::Nil]))),
            "Argument 2 missing or nil"
        );
        assert_eq!(
            message(create.apply(&lua, MultiValue::from_vec(vec![Value::Number(5.0)]))),
            "Unable to cast value to Object"
        );
        let text = Value::String(lua.create_string("x").unwrap());
        assert_eq!(
            message(create.apply(&lua, MultiValue::from_vec(vec![Value::Nil, text]))),
            "Argument 3 missing or nil"
        );
        let raycast = spec("Workspace", "Raycast").unwrap();
        assert_eq!(
            message(raycast.apply(&lua, MultiValue::from_vec(vec![Value::Number(5.0)]))),
            "Unable to cast double to Vector3"
        );
        let damage = spec("Humanoid", "TakeDamage").unwrap();
        let cast = damage
            .apply(&lua, MultiValue::from_vec(vec![Value::String(lua.create_string("5x").unwrap()), Value::Boolean(true)]))
            .unwrap();
        assert_eq!(cast.len(), 1, "the extra argument is dropped");
        assert_eq!(cast.get(0), Some(&Value::Number(5.0)));
        assert_eq!(
            message(damage.apply(&lua, MultiValue::from_vec(vec![Value::Table(lua.create_table().unwrap())]))),
            "Unable to cast Array to float"
        );
    }
}
