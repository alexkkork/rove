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

use std::collections::HashMap;
use std::sync::OnceLock;

use mlua::{Lua, MultiValue, Value};

use super::arg_cast::{cast_source_name, reflect_bool_value, strtod_prefix};

const TABLE: &str = include_str!("method_params.tsv");

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Text,
    Bool,
    Number(&'static str),
    Object,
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

#[derive(Debug)]
pub(crate) struct Spec {
    params: Vec<Param>,
    variadic: bool,
    /// Whether every required argument is checked for before any is cast.
    presence_first: bool,
    /// Added to argument numbers in errors: LogService's script-facing
    /// writers count the service itself as argument 1 (checked:
    /// LogService:Info() is "Argument 2 missing or nil").
    offset: usize,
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

fn table() -> &'static HashMap<(&'static str, &'static str), &'static str> {
    static TABLE_MAP: OnceLock<HashMap<(&'static str, &'static str), &'static str>> = OnceLock::new();
    TABLE_MAP.get_or_init(|| {
        TABLE
            .lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| {
                let mut fields = line.splitn(3, '\t');
                Some(((fields.next()?, fields.next()?), fields.next().unwrap_or("")))
            })
            .collect()
    })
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
            | ("AudioEmitter" | "AudioListener", "SetDistanceAttenuation")
            // A Luau string check (checked: "invalid argument #2 (string expected, got nil)").
            | ("LogService", "GetLogger")
    ) {
        return None;
    }
    let table = table();
    let params = super::world::class_chain(class)
        .iter()
        .find_map(|ancestor| table.get(&(ancestor.as_str(), name)).copied())?;
    let presence_first = name == "Create" && super::world::class_chain(class).iter().any(|c| c == "TweenService");
    let offset = usize::from(
        matches!(name, "Log" | "Info" | "Warn" | "Error" | "Output")
            && super::world::class_chain(class).iter().any(|c| c == "LogService"),
    );
    let mut spec = Spec { params: Vec::new(), variadic: false, presence_first, offset };
    for raw in params.split(',').filter(|raw| !raw.is_empty()) {
        let (text, optional) = match raw.strip_suffix('?') {
            Some(text) => (text, true),
            None => (raw, false),
        };
        let mut kind = parse_kind(text);
        // LogService's writers take any context value (checked: Info("x", 5)).
        if offset > 0 && matches!(kind, Kind::Table(_)) {
            kind = Kind::Unchecked;
        }
        if kind == Kind::Tuple {
            spec.variadic = true;
            break;
        }
        spec.params.push(Param { kind, optional });
    }
    Some(spec)
}

fn err(message: String) -> mlua::Error {
    mlua::Error::RuntimeError(message)
}

impl Spec {
    /// Casts `args` like Roblox's reflection layer; the method then sees
    /// what Roblox's implementation would.
    pub(crate) fn apply(&self, lua: &Lua, args: MultiValue) -> mlua::Result<MultiValue> {
        let mut values: Vec<Value> = args.into_iter().collect();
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
            for (index, param) in self.params.iter().enumerate() {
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
            let param = &self.params[index];
            let position = index + 1 + self.offset;
            let value = values.get(index).cloned().unwrap_or(Value::Nil);
            let missing = || err(format!("Argument {position} missing or nil"));
            // A required bool or enum is "missing or nil" too (checked:
            // Humanoid:SetStateEnabled(state), TweenService:GetValue(a, s));
            // an Instance only when absent (IsDescendantOf(nil) is allowed).
            if required(param, index, &value, values.len()) {
                return Err(missing());
            }
            match param.kind {
                Kind::Unchecked | Kind::Tuple => {}
                Kind::Text => match value {
                    Value::Nil if !param.optional => return Err(missing()),
                    Value::Nil | Value::String(_) => {}
                    other => {
                        let text = super::services::reflected_string_arg(lua, &other, position)?;
                        values[index] = Value::String(lua.create_string(text)?);
                    }
                },
                Kind::Bool => match value {
                    Value::Nil | Value::Boolean(_) => {}
                    other => values[index] = Value::Boolean(reflect_bool_value(lua, &other)?),
                },
                Kind::Number(name) => match value {
                    Value::Nil if !param.optional => return Err(missing()),
                    Value::Nil | Value::Number(_) | Value::Integer(_) => {}
                    Value::Boolean(b) => values[index] = Value::Number(if b { 1.0 } else { 0.0 }),
                    Value::String(s) => match strtod_prefix(&s.as_bytes()) {
                        Some(n) => values[index] = Value::Number(n),
                        None => return Err(err(format!("Unable to cast string to {name}"))),
                    },
                    other => {
                        return Err(err(format!("Unable to cast {} to {name}", cast_source_name(lua, &other))))
                    }
                },
                Kind::Object => match value {
                    Value::Nil => {}
                    ref other if super::world::instance_id(other).is_some() => {}
                    ref other if cast_source_name(lua, other) == "null" => values[index] = Value::Nil,
                    _ => return Err(err("Unable to cast value to Object".into())),
                },
                Kind::Enum(name) => match value {
                    Value::Nil => {}
                    other => {
                        // An item of the enum, its value or its name (checked).
                        let number = super::enums::cast_enum_arg(lua, name, Some(&other), position)?;
                        if let Some(item) = super::enums::enum_item_by_value(lua, name, number)? {
                            values[index] = Value::UserData(item);
                        }
                    }
                },
                Kind::Data(type_name, cast_name) => match value {
                    Value::Nil if !param.optional => return Err(missing()),
                    Value::Nil => {}
                    Value::Vector(_) if type_name == "Vector3" => {}
                    ref other if super::world::luau_typeof(lua, other) == type_name => {}
                    other => {
                        return Err(err(format!(
                            "Unable to cast {} to {cast_name}",
                            cast_source_name(lua, &other)
                        )))
                    }
                },
                Kind::Table(name) => match value {
                    Value::Nil if !param.optional => return Err(missing()),
                    Value::Nil | Value::Table(_) => {}
                    other => {
                        return Err(err(format!("Unable to cast {} to {name}", cast_source_name(lua, &other))))
                    }
                },
            }
        }
        if !self.variadic {
            values.truncate(self.params.len());
        }
        Ok(values.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs_come_from_the_declaring_class() {
        let pivot = spec("Model", "PivotTo").expect("PVInstance:PivotTo");
        assert_eq!(pivot.params.len(), 1);
        assert_eq!(pivot.params[0].kind, Kind::Data("CFrame", "CoordinateFrame"));
        let raycast = spec("Workspace", "Raycast").expect("WorldRoot:Raycast");
        assert_eq!(raycast.params.len(), 3);
        assert!(raycast.params[2].optional);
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
