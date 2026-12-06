//! UI styling: StyleSheet, StyleRule, StyleDerive and StyleLink, and the styles they put
//! on GuiObjects.
//!
//! Everything here was checked on a Roblox server (Open Cloud Luau execution, 6 Dec 2026):
//! - `StyleRule:SetProperty(name, value)` stores any name (a number name is stored as its
//!   text) and any value but an Instance, table or function, which warns
//!   "Type `X` is not supported as a StyleRule property value" and stores nothing; a nil
//!   value removes the name. `SetProperties` replaces every stored value; an array or a
//!   mixed table is "Unable to cast Array to Dictionary". `GetProperty` of a name not
//!   stored is nil; `GetProperties` is a fresh dictionary.
//! - A StyleSheet (or a StyleRule, whose own child rules are nested rules) keeps a list of
//!   rules: a StyleRule parented to it joins the list, ordered by its hidden Index (0 for a
//!   new rule; SetStyleRules numbers its rules 0, 1, ...; InsertStyleRule takes the index,
//!   0 by default) and, for equal indexes, by when it joined. SetStyleRules unparents the
//!   rules it drops ("Unparenting existing styles in SetStyles().") and a rule that was
//!   already a child does not rejoin the list (Roblox adds rules as they are parented).
//! - A StyleLink styles its Parent and the Parent's descendants with its StyleSheet; a
//!   StyleDerive child of a sheet puts the derived sheet's rules before the sheet's own.
//!   A sheet outside the DataModel (parented to nil) contributes nothing.
//! - Selectors: `Class` (IsA), `#Name`, `.Tag` and `:State` parts make one compound (spaces
//!   inside a compound change nothing, so `ScreenGui TextButton` is an error: "Matching more
//!   than one class on the same element is impossible"); `A > B` is a child and `A >> B` a
//!   descendant; a leading `>`/`>>` is relative to the link's parent (top-level rules) or
//!   to an element the parent rule matched (nested rules; with no combinator a nested
//!   selector adds to the parent's last compound, its class replacing the parent's);
//!   `,` separates alternatives; `X::Class` styles a modifier the engine adds, not X.
//! - Among the rules that match an element, a higher Priority wins, then the later rule.
//!   A value that is a string `$Name` is the attribute Name of the linked sheet or a sheet
//!   it derives from (a token).
//! - A property whose value differs from its default is not styled (set it back to the
//!   default and the style applies again). Reading a property never returns a styled value
//!   (`Frame.BackgroundColor3` stays the default); `Instance:GetStyled(name)` does.
use super::world::{self, WorldRef};

#[cfg(test)]
#[path = "styling_tests.rs"]
mod tests;
use mlua::{Lua, MultiValue, Table, Value};
use serde_json::{json, Value as Json};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

/// Styling state kept with the World (copied into Actor forks with it).
#[derive(Clone, Default)]
pub(crate) struct StyleStore {
    /// StyleRule id -> its properties as world values, in the order they were set.
    props: HashMap<String, Vec<(String, Json)>>,
    /// The hidden StyleRule.Index.
    index: HashMap<String, i64>,
    /// The order rules joined their parent's list.
    joined: HashMap<String, u64>,
    next_join: u64,
    /// Rules still parented to a sheet but left out of its list by SetStyleRules.
    detached: HashSet<String>,
    /// Bumped by every change made through the styling API.
    generation: u64,
    /// What the styles put on GuiObjects, for the renderer and layout.
    applied: RefCell<Applied>,
}

#[derive(Clone, Default)]
struct Applied {
    stamp: Option<(u64, u64, u64, u64, usize)>,
    /// When the values were last worked out from scratch.
    computed_at: Option<std::time::Instant>,
    values: HashMap<String, HashMap<String, Json>>,
    /// Pseudo-instance modifiers (`::UICorner`) per element: class -> property -> value.
    modifiers: HashMap<String, HashMap<String, HashMap<String, Json>>>,
}

impl StyleStore {
    /// The styled value the renderer uses for `key` on `id`, when the last refresh is
    /// still current for this world.
    pub(crate) fn applied_value(&self, world: &world::World, id: &str, key: &str) -> Option<Json> {
        let applied = self.applied.borrow();
        if applied.values.is_empty() || applied.stamp != Some(stamp(world)) {
            return None;
        }
        applied.values.get(id)?.get(key).cloned()
    }

    /// A property of the modifier a `::Class` rule adds to `id` (a styled UICorner).
    pub(crate) fn modifier_value(&self, world: &world::World, id: &str, class: &str, key: &str) -> Option<Json> {
        let applied = self.applied.borrow();
        if applied.modifiers.is_empty() || applied.stamp != Some(stamp(world)) {
            return None;
        }
        applied.modifiers.get(id)?.get(class)?.get(key).cloned()
    }

    fn touch(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }
}

fn stamp(world: &world::World) -> (u64, u64, u64, u64, usize) {
    (
        world.styling.generation,
        world.local_revision_stamp(),
        world.sequence,
        world.nodes.epoch(),
        world.nodes.len(),
    )
}

fn error(text: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(text.into())
}

const PROPS_REGISTRY: &str = "Rove.StyleRuleProperties";

/// Lua-side copies of each rule's values, so GetProperty hands back the very values set.
fn props_table(lua: &Lua) -> mlua::Result<Table> {
    if let Some(table) = lua.named_registry_value::<Option<Table>>(PROPS_REGISTRY)? {
        return Ok(table);
    }
    let table = lua.create_table()?;
    lua.set_named_registry_value(PROPS_REGISTRY, &table)?;
    Ok(table)
}

fn rule_values(lua: &Lua, id: &str) -> mlua::Result<Option<Table>> {
    props_table(lua)?.raw_get(id)
}

/// The name of an unsupported value's type in Roblox's warning, or None when it is stored.
fn unsupported_kind(lua: &Lua, value: &Value) -> Option<&'static str> {
    match value {
        Value::Table(table) => {
            // Roblox calls a table with a key 1 an Array, any other a Dictionary.
            let array = table.raw_get::<Value>(1).is_ok_and(|v| !v.is_nil());
            Some(if array { "Array" } else { "Dictionary" })
        }
        Value::Function(_) => Some("Function"),
        Value::UserData(_) if world::instance_id(value).is_some() => Some("Instance"),
        _ => {
            let _ = lua;
            None
        }
    }
}

/// Values Roblox drops without a warning: the Enum type itself and plain userdata.
fn silently_dropped(lua: &Lua, value: &Value) -> bool {
    match value {
        Value::Thread(_) | Value::LightUserData(_) => true,
        Value::UserData(_) => matches!(world::luau_typeof(lua, value).as_str(), "Enum" | "Enums" | "userdata"),
        _ => false,
    }
}

fn property_name(lua: &Lua, value: Option<&Value>) -> mlua::Result<String> {
    match value {
        None | Some(Value::Nil) => Err(error("Argument 1 missing or nil")),
        Some(Value::String(text)) => Ok(text.to_string_lossy()),
        Some(value @ (Value::Integer(_) | Value::Number(_))) => {
            Ok(lua.coerce_string(value.clone())?.map(|s| s.to_string_lossy()).unwrap_or_default())
        }
        Some(other) => Err(error(format!("Unable to cast {} to string", cast_name(lua, other)))),
    }
}

/// Roblox's name for a value's type in "Unable to cast X to Y".
fn cast_name(lua: &Lua, value: &Value) -> String {
    match value {
        Value::Integer(_) | Value::Number(_) => "double".into(),
        Value::Boolean(_) => "bool".into(),
        Value::String(_) => "string".into(),
        Value::Table(_) => "Array".into(),
        Value::Function(_) => "Function".into(),
        Value::UserData(_) if world::instance_id(value).is_some() => "Object".into(),
        other => world::luau_typeof(lua, other),
    }
}

/// Store one value (or remove it with nil). Returns false when nothing changed.
fn store_value(lua: &Lua, ctx: &WorldRef, id: &str, name: &str, value: Value) -> mlua::Result<bool> {
    if let Some(kind) = unsupported_kind(lua, &value) {
        super::source_helpers::engine_warning(
            lua,
            ctx,
            &format!("Type `{kind}` is not supported as a StyleRule property value"),
        )?;
        return Ok(false);
    }
    if silently_dropped(lua, &value) {
        return Ok(false);
    }
    let values = match rule_values(lua, id)? {
        Some(table) => table,
        None => {
            let table = lua.create_table()?;
            props_table(lua)?.raw_set(id, &table)?;
            table
        }
    };
    let encoded = if value.is_nil() { None } else { super::values::to_json(lua, &value).ok() };
    values.raw_set(name, value)?;
    let mut world = ctx.borrow_mut();
    let store = &mut world.styling;
    let props = store.props.entry(id.to_owned()).or_default();
    props.retain(|(key, _)| key != name);
    if let Some(encoded) = encoded {
        props.push((name.to_owned(), encoded));
    }
    store.touch();
    Ok(true)
}

fn clear_values(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<()> {
    props_table(lua)?.raw_set(id, lua.create_table()?)?;
    let mut world = ctx.borrow_mut();
    world.styling.props.remove(id);
    world.styling.touch();
    Ok(())
}

fn args_vec(args: MultiValue) -> Vec<Value> {
    args.into_iter().collect()
}

fn rule_set_property(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let args = args_vec(args);
    let name = property_name(lua, args.first())?;
    store_value(lua, ctx, id, &name, args.get(1).cloned().unwrap_or(Value::Nil))?;
    Ok(MultiValue::new())
}

fn rule_set_properties(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let args = args_vec(args);
    let table = match args.first() {
        None | Some(Value::Nil) => return Err(error("Argument 1 missing or nil")),
        Some(Value::Table(table)) => table.clone(),
        Some(other) => return Err(error(format!("Unable to cast {} to Dictionary", cast_name(lua, other)))),
    };
    // A table with an array part is no dictionary, even with string keys beside it.
    if table.raw_get::<Value>(1).is_ok_and(|v| !v.is_nil()) {
        return Err(error("Unable to cast Array to Dictionary"));
    }
    let mut entries = Vec::new();
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let name = match &key {
            Value::String(text) => text.to_string_lossy(),
            Value::Integer(_) | Value::Number(_) => {
                lua.coerce_string(key.clone())?.map(|s| s.to_string_lossy()).unwrap_or_default()
            }
            _ => return Err(error("Unable to cast Array to Dictionary")),
        };
        entries.push((name, value));
    }
    clear_values(lua, ctx, id)?;
    for (name, value) in entries {
        store_value(lua, ctx, id, &name, value)?;
    }
    Ok(MultiValue::new())
}

fn rule_get_property(lua: &Lua, _ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let args = args_vec(args);
    let name = property_name(lua, args.first())?;
    let value = match rule_values(lua, id)? {
        Some(values) => values.raw_get::<Value>(name)?,
        None => Value::Nil,
    };
    Ok(MultiValue::from_vec(vec![value]))
}

fn rule_get_properties(lua: &Lua, _ctx: &WorldRef, id: &str, _args: MultiValue) -> mlua::Result<MultiValue> {
    let out = lua.create_table()?;
    if let Some(values) = rule_values(lua, id)? {
        for pair in values.pairs::<Value, Value>() {
            let (key, value) = pair?;
            out.raw_set(key, value)?;
        }
    }
    Ok(MultiValue::from_vec(vec![Value::Table(out)]))
}

// ---------------------------------------------------------------------------------------
// Rule lists

fn class_of(ctx: &WorldRef, id: &str) -> Option<String> {
    ctx.borrow().nodes.class_name(id).map(str::to_owned)
}

/// The rules in a StyleSheet's or StyleRule's list, in order.
fn rule_list(world: &world::World, base: &str) -> Vec<String> {
    let mut rules: Vec<String> = world::world_children(world, base)
        .into_iter()
        .filter(|child| world.nodes.class_name(child) == Some("StyleRule"))
        .filter(|child| !world.styling.detached.contains(child))
        .collect();
    let store = &world.styling;
    rules.sort_by_key(|rule| {
        (
            store.index.get(rule).copied().unwrap_or(0),
            store.joined.get(rule).copied().unwrap_or(0),
        )
    });
    rules
}

fn set_parent_fn(lua: &Lua) -> mlua::Result<mlua::Function> {
    const KEY: &str = "Rove.StyleSetParent";
    if let Some(f) = lua.named_registry_value::<Option<mlua::Function>>(KEY)? {
        return Ok(f);
    }
    let f: mlua::Function = lua
        .load("local child, parent = ...; child.Parent = parent")
        .set_name("=StyleSheet")
        .into_function()?;
    lua.set_named_registry_value(KEY, &f)?;
    Ok(f)
}

fn set_parent(lua: &Lua, ctx: &WorldRef, child: &str, parent: Option<&str>) -> mlua::Result<()> {
    let child = world::instance(lua, ctx, child)?;
    let parent = match parent {
        Some(id) => world::instance(lua, ctx, id)?,
        None => Value::Nil,
    };
    set_parent_fn(lua)?.call::<()>((child, parent))
}

fn rules_changed(lua: &Lua, ctx: &WorldRef, base: &str) -> mlua::Result<()> {
    ctx.borrow_mut().styling.touch();
    super::signals::fire(lua, ctx, base, "StyleRulesChanged", MultiValue::new())
}

/// Hierarchy hook: a StyleRule joining or leaving a StyleSheet/StyleRule list.
pub(crate) fn parent_changed(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    old: Option<&str>,
    new: Option<&str>,
) -> mlua::Result<()> {
    let class = class_of(ctx, id);
    let styled = |world: &world::World, base: Option<&str>| {
        base.and_then(|base| world.nodes.class_name(base))
            .is_some_and(|class| matches!(class, "StyleSheet" | "StyleRule"))
    };
    let (old_base, new_base) = {
        let world = ctx.borrow();
        (styled(&world, old).then_some(old).flatten(), styled(&world, new).then_some(new).flatten())
    };
    if class.as_deref() != Some("StyleRule") {
        // Links, derives and sheets moving change what is styled.
        if matches!(class.as_deref(), Some("StyleLink" | "StyleDerive" | "StyleSheet")) {
            ctx.borrow_mut().styling.touch();
        }
        return Ok(());
    }
    {
        let mut world = ctx.borrow_mut();
        let store = &mut world.styling;
        store.detached.remove(id);
        if new_base.is_some() {
            store.next_join += 1;
            let join = store.next_join;
            store.joined.insert(id.to_owned(), join);
        }
        store.touch();
    }
    if let Some(base) = old_base {
        rules_changed(lua, ctx, base)?;
    }
    if let Some(base) = new_base {
        rules_changed(lua, ctx, base)?;
    }
    Ok(())
}

fn list_value(lua: &Lua, ctx: &WorldRef, ids: &[String]) -> mlua::Result<Value> {
    let table = lua.create_table_with_capacity(ids.len(), 0)?;
    for (i, id) in ids.iter().enumerate() {
        table.raw_set(i + 1, world::instance(lua, ctx, id)?)?;
    }
    Ok(Value::Table(table))
}

fn base_get_style_rules(lua: &Lua, ctx: &WorldRef, id: &str, _args: MultiValue) -> mlua::Result<MultiValue> {
    let rules = rule_list(&ctx.borrow(), id);
    Ok(MultiValue::from_vec(vec![list_value(lua, ctx, &rules)?]))
}

fn style_rule_arg(ctx: &WorldRef, value: &Value) -> Option<String> {
    let id = world::instance_id(value)?;
    (world::instance_belongs_to(value, ctx) && ctx.borrow().nodes.class_name(&id) == Some("StyleRule")).then_some(id)
}

fn base_set_style_rules(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let args = args_vec(args);
    let table = match args.first() {
        Some(Value::Table(table)) => table.clone(),
        other => {
            let got = other.map_or_else(|| "nil".to_owned(), |v| world::luau_typeof(lua, v));
            return Err(error(format!("Expected table argument, got {got}")));
        }
    };
    let mut rules = Vec::new();
    for (i, value) in table.sequence_values::<Value>().enumerate() {
        let value = value?;
        match style_rule_arg(ctx, &value) {
            Some(rule) => rules.push(rule),
            None => {
                let got = match world::instance_id(&value) {
                    Some(other) => class_of(ctx, &other).unwrap_or_else(|| "nil".into()),
                    None => world::luau_typeof(lua, &value),
                };
                return Err(error(format!("Expected StyleRule at index {i}, got {got}")));
            }
        }
    }
    let old = rule_list(&ctx.borrow(), id);
    for (i, rule) in rules.iter().enumerate() {
        ctx.borrow_mut().styling.index.insert(rule.clone(), i as i64);
        let parent = ctx.borrow().nodes.live_parent(rule);
        if parent.as_deref() == Some(id) {
            // Already a child: Roblox adds rules to the list as they are parented, so
            // this one is left out of it.
            ctx.borrow_mut().styling.detached.insert(rule.clone());
        } else {
            set_parent(lua, ctx, rule, Some(id))?;
        }
    }
    let dropped: Vec<&String> = old.iter().filter(|rule| !rules.contains(rule)).collect();
    if !dropped.is_empty() {
        super::source_helpers::engine_warning(lua, ctx, "Unparenting existing styles in SetStyles().")?;
        for rule in dropped {
            set_parent(lua, ctx, rule, None)?;
        }
    }
    rules_changed(lua, ctx, id)?;
    Ok(MultiValue::new())
}

fn base_insert_style_rule(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let args = args_vec(args);
    let rule = match args.first() {
        None | Some(Value::Nil) => return Err(error("Argument 1 missing or nil")),
        Some(value) if world::instance_id(value).is_none() => {
            return Err(error(format!("Unable to cast {} to Object", cast_name(lua, value))))
        }
        Some(value) => style_rule_arg(ctx, value)
            .ok_or_else(|| error("InsertStyleRule(): Expected StyleRule, got nil"))?,
    };
    let index = match args.get(1) {
        None | Some(Value::Nil) => 0,
        Some(Value::Integer(i)) => *i,
        Some(Value::Number(n)) => super::enums::roblox_int32(*n) as i64,
        Some(other) => match lua.coerce_number(other.clone())? {
            Some(n) => super::enums::roblox_int32(n) as i64,
            None => return Err(error(format!("Unable to cast {} to int", cast_name(lua, other)))),
        },
    };
    ctx.borrow_mut().styling.index.insert(rule.clone(), index);
    let parent = ctx.borrow().nodes.live_parent(&rule);
    if parent.as_deref() == Some(id) {
        ctx.borrow_mut().styling.detached.insert(rule);
        rules_changed(lua, ctx, id)?;
    } else {
        set_parent(lua, ctx, &rule, Some(id))?;
    }
    Ok(MultiValue::new())
}

fn derive_ids(world: &world::World, sheet: &str) -> Vec<String> {
    world::world_children(world, sheet)
        .into_iter()
        .filter(|child| world.nodes.class_name(child) == Some("StyleDerive"))
        .collect()
}

fn ref_property(world: &world::World, id: &str, key: &str) -> Option<String> {
    let value = world::get_property_from_world(world, id, key).ok()?;
    let id = value.get("$ref").and_then(Json::as_str).or_else(|| value.as_str())?;
    world.nodes.is_live(id).then(|| id.to_owned())
}

fn sheet_get_derives(lua: &Lua, ctx: &WorldRef, id: &str, _args: MultiValue) -> mlua::Result<MultiValue> {
    let sheets: Vec<String> = {
        let world = ctx.borrow();
        derive_ids(&world, id)
            .iter()
            .filter_map(|derive| ref_property(&world, derive, "StyleSheet"))
            .collect()
    };
    Ok(MultiValue::from_vec(vec![list_value(lua, ctx, &sheets)?]))
}

fn sheet_set_derives(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let args = args_vec(args);
    let table = match args.first() {
        Some(Value::Table(table)) => table.clone(),
        other => {
            let got = other.map_or_else(|| "nil".to_owned(), |v| world::luau_typeof(lua, v));
            return Err(error(format!("Expected table argument, got {got}")));
        }
    };
    let mut sheets = Vec::new();
    for (i, value) in table.sequence_values::<Value>().enumerate() {
        let value = value?;
        let sheet = world::instance_id(&value)
            .filter(|sheet| world::instance_belongs_to(&value, ctx) && class_of(ctx, sheet).as_deref() == Some("StyleSheet"));
        match sheet {
            Some(sheet) => sheets.push((value, sheet)),
            None => {
                let got = match world::instance_id(&value) {
                    Some(other) => class_of(ctx, &other).unwrap_or_else(|| "nil".into()),
                    None => world::luau_typeof(lua, &value),
                };
                return Err(error(format!("Expected StyleSheet at index {i}, got {got}")));
            }
        }
    }
    let old = derive_ids(&ctx.borrow(), id);
    for derive in old {
        set_parent(lua, ctx, &derive, None)?;
    }
    let setup: mlua::Function = lua
        .load("local derive, name, sheet, parent = ...; derive.Name = name; derive.StyleSheet = sheet; derive.Parent = parent")
        .set_name("=StyleSheet")
        .into_function()?;
    let me = world::instance(lua, ctx, id)?;
    for (value, sheet) in sheets {
        let derive = world::create_instance(lua, ctx, "StyleDerive", None)?;
        let name = ctx.borrow().nodes.header_name(&sheet).map(|n| n.into_owned()).unwrap_or_default();
        setup.call::<()>((derive, format!("Derive from {name}"), value, me.clone()))?;
    }
    ctx.borrow_mut().styling.touch();
    Ok(MultiValue::new())
}

/// Clone copies a rule's values and index with it.
pub(crate) fn record_clone(lua: &Lua, ctx: &WorldRef, id_map: &HashMap<String, String>) -> mlua::Result<()> {
    let copies: Vec<(String, String)> = {
        let world = ctx.borrow();
        id_map
            .iter()
            .filter(|(source, _)| world.styling.props.contains_key(*source) || world.styling.index.contains_key(*source))
            .map(|(source, clone)| (source.clone(), clone.clone()))
            .collect()
    };
    if copies.is_empty() {
        return Ok(());
    }
    let table = props_table(lua)?;
    for (source, clone) in copies {
        if let Some(values) = table.raw_get::<Option<Table>>(source.as_str())? {
            let copy = lua.create_table()?;
            for pair in values.pairs::<Value, Value>() {
                let (key, value) = pair?;
                copy.raw_set(key, value)?;
            }
            table.raw_set(clone.as_str(), copy)?;
        }
        let mut world = ctx.borrow_mut();
        let store = &mut world.styling;
        if let Some(props) = store.props.get(&source).cloned() {
            store.props.insert(clone.clone(), props);
        }
        if let Some(index) = store.index.get(&source).copied() {
            store.index.insert(clone, index);
        }
        store.touch();
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Selectors

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Combinator {
    None,
    Child,
    Descendant,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Compound {
    class: Option<String>,
    name: Option<String>,
    tags: Vec<String>,
    states: Vec<String>,
    pseudo: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Alternative {
    steps: Vec<(Combinator, Compound)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Selector {
    alternatives: Vec<Alternative>,
    error: Option<String>,
}

/// States a selector may name (`:Hover`); Roblox reports any other ("Unknown state
/// `NonDefault`") but still matches the rest of the compound.
const STATES: &[&str] = &["Idle", "Hover", "Press", "NonInteractable", "Selected", "Focus", "Disabled"];

fn name_char(ch: char) -> bool {
    !ch.is_whitespace() && !matches!(ch, ',' | '>' | '#' | '.' | ':' | '*')
}

pub(crate) fn parse_selector(text: &str) -> Selector {
    let mut selector = Selector::default();
    if text.trim().is_empty() {
        // What Roblox reports for an empty selector in a sheet.
        selector.error = Some("Selector was invalid, but no error message was generated.".into());
        return selector;
    }
    let fail = |selector: &mut Selector, message: String| {
        if selector.error.is_none() {
            selector.error = Some(message);
        }
    };
    for part in text.split(',') {
        let chars: Vec<char> = part.chars().collect();
        let mut at = 0;
        let mut steps: Vec<(Combinator, Compound)> = Vec::new();
        let mut pending = Combinator::None;
        let mut current: Option<Compound> = None;
        let mut broken = false;
        while at < chars.len() {
            let ch = chars[at];
            if ch.is_whitespace() {
                at += 1;
                continue;
            }
            if ch == '>' {
                if let Some(compound) = current.take() {
                    steps.push((pending, compound));
                } else if !steps.is_empty() || pending != Combinator::None {
                    fail(&mut selector, "Expected a selector part, but found nothing.".into());
                    broken = true;
                    break;
                }
                if chars.get(at + 1) == Some(&'>') {
                    pending = Combinator::Descendant;
                    at += 2;
                } else {
                    pending = Combinator::Child;
                    at += 1;
                }
                continue;
            }
            let compound = current.get_or_insert_with(Compound::default);
            let (prefix, skip) = match ch {
                '#' => ('#', 1),
                '.' => ('.', 1),
                ':' if chars.get(at + 1) == Some(&':') => ('p', 2),
                ':' => (':', 1),
                c if name_char(c) => ('c', 0),
                _ => {
                    fail(&mut selector, "Expected a selector part, but found nothing.".into());
                    broken = true;
                    break;
                }
            };
            at += skip;
            let start = at;
            while at < chars.len() && name_char(chars[at]) {
                at += 1;
            }
            let word: String = chars[start..at].iter().collect();
            if word.is_empty() {
                fail(&mut selector, "Expected a selector part, but found nothing.".into());
                broken = true;
                break;
            }
            match prefix {
                '#' => compound.name = Some(word),
                '.' => compound.tags.push(word),
                ':' => {
                    if !STATES.contains(&word.as_str()) {
                        fail(&mut selector, format!("Unknown state `{word}`"));
                    } else {
                        compound.states.push(word);
                    }
                }
                'p' => compound.pseudo = Some(word),
                _ => {
                    if compound.class.is_some() {
                        fail(&mut selector, "Matching more than one class on the same element is impossible".into());
                        broken = true;
                        break;
                    }
                    if !super::enums::api_class_exists(&word) {
                        fail(&mut selector, format!("No class named `{word}` exists"));
                        broken = true;
                        break;
                    }
                    compound.class = Some(word);
                }
            }
        }
        if broken {
            continue;
        }
        match current.take() {
            Some(compound) => steps.push((pending, compound)),
            None => {
                fail(&mut selector, "Expected a selector part, but found nothing.".into());
                continue;
            }
        }
        selector.alternatives.push(Alternative { steps });
    }
    selector
}

/// The text StyleRule.SelectorError reads.
pub(crate) fn selector_error(text: &str) -> String {
    parse_selector(text).error.unwrap_or_default()
}

// ---------------------------------------------------------------------------------------
// Matching and the cascade

struct FlatRule {
    /// The rule and its enclosing rules, outermost first, with their parsed selectors.
    chain: Vec<Selector>,
    priority: i64,
    order: usize,
    rule: String,
}

/// The rules a sheet applies, in cascade order: derived sheets' first, then its own (each
/// followed by its nested rules).
fn flatten(world: &world::World, sheet: &str, seen: &mut HashSet<String>, out: &mut Vec<FlatRule>, tokens: &mut Vec<String>) {
    if !seen.insert(sheet.to_owned()) || seen.len() > 64 || !in_data_model(world, sheet) {
        return;
    }
    tokens.push(sheet.to_owned());
    for derive in derive_ids(world, sheet) {
        if let Some(derived) = ref_property(world, &derive, "StyleSheet") {
            flatten(world, &derived, seen, out, tokens);
        }
    }
    fn rule_tree(world: &world::World, base: &str, chain: &[Selector], depth: usize, out: &mut Vec<FlatRule>) {
        if depth > 16 {
            return;
        }
        for rule in rule_list(world, base) {
            let text = world::get_property_from_world(world, &rule, "Selector")
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            let priority = world::get_property_from_world(world, &rule, "Priority")
                .ok()
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0) as i64;
            let mut own = chain.to_vec();
            own.push(parse_selector(&text));
            let order = out.len();
            out.push(FlatRule { chain: own.clone(), priority, order, rule: rule.clone() });
            rule_tree(world, &rule, &own, depth + 1, out);
        }
    }
    rule_tree(world, sheet, &[], 0, out);
}

/// Only a sheet in the DataModel styles anything (checked: a linked or derived sheet
/// parented to nil, or to a folder that is, gives no rules and no tokens).
fn in_data_model(world: &world::World, id: &str) -> bool {
    let mut cursor = id.to_owned();
    for _ in 0..4096 {
        match world.nodes.live_parent(&cursor) {
            Some(parent) => cursor = parent,
            None => return world.nodes.class_name(&cursor) == Some("DataModel"),
        }
    }
    false
}

struct Scope<'a> {
    world: &'a world::World,
    root: &'a str,
}

impl Scope<'_> {
    /// The parent of `id` while it is inside the scope.
    fn parent(&self, id: &str) -> Option<String> {
        if id == self.root {
            return None;
        }
        self.world.nodes.live_parent(id)
    }

    /// Whether `id` matches a compound; `skip_class` leaves its class out (a nested rule
    /// naming its own class replaces its parent's).
    fn compound(&self, compound: &Compound, id: &str, skip_class: bool) -> bool {
        let nodes = &self.world.nodes;
        if let Some(class) = compound.class.as_ref().filter(|_| !skip_class) {
            let Some(own) = nodes.class_name(id) else { return false };
            if !world::class_is_a_pub(own, class) {
                return false;
            }
        }
        if let Some(name) = &compound.name {
            if nodes.header_name(id).as_deref() != Some(name.as_str()) {
                return false;
            }
        }
        if !compound.tags.iter().all(|tag| nodes.has_tag(id, tag)) {
            return false;
        }
        // Interaction states other than Idle do not hold for a client nobody points at.
        if compound.states.iter().any(|state| state != "Idle") {
            return false;
        }
        true
    }

    fn rule_matches(&self, chain: &[Selector], id: &str, pseudo: bool, skip_class: bool) -> bool {
        let Some((selector, outer)) = chain.split_last() else { return false };
        selector.alternatives.iter().any(|alt| {
            let last = alt.steps.len() - 1;
            if alt.steps[last].1.pseudo.is_some() != pseudo {
                return false;
            }
            self.steps_match(alt, last, id, outer, skip_class)
        })
    }

    fn steps_match(&self, alt: &Alternative, at: usize, id: &str, outer: &[Selector], skip_class: bool) -> bool {
        let (combinator, compound) = &alt.steps[at];
        let last = at == alt.steps.len() - 1;
        if !self.compound(compound, id, skip_class && last) {
            return false;
        }
        if at == 0 {
            return self.leading(*combinator, compound, id, outer);
        }
        match combinator {
            Combinator::Child => self.parent(id).is_some_and(|parent| self.steps_match(alt, at - 1, &parent, outer, false)),
            _ => {
                let mut cursor = self.parent(id);
                while let Some(ancestor) = cursor {
                    if self.steps_match(alt, at - 1, &ancestor, outer, false) {
                        return true;
                    }
                    cursor = self.parent(&ancestor);
                }
                false
            }
        }
    }

    /// The first compound of a selector against what comes before it: the link's parent
    /// for a top-level rule, the parent rule's match for a nested one. A nested selector
    /// with no leading combinator adds to its parent's last compound (checked:
    /// `#H { Frame }` styles H itself, and `Frame { TextButton }` every TextButton, its
    /// class replacing the parent's).
    fn leading(&self, combinator: Combinator, first: &Compound, id: &str, outer: &[Selector]) -> bool {
        if outer.is_empty() {
            return match combinator {
                Combinator::None => true,
                Combinator::Child => self.parent(id).as_deref() == Some(self.root),
                Combinator::Descendant => id != self.root,
            };
        }
        match combinator {
            Combinator::None => self.rule_matches(outer, id, false, first.class.is_some()),
            Combinator::Child => self.parent(id).is_some_and(|parent| self.rule_matches(outer, &parent, false, false)),
            Combinator::Descendant => {
                let mut cursor = self.parent(id);
                while let Some(ancestor) = cursor {
                    if self.rule_matches(outer, &ancestor, false, false) {
                        return true;
                    }
                    cursor = self.parent(&ancestor);
                }
                false
            }
        }
    }
}

fn pseudo_class(rule: &FlatRule) -> Option<String> {
    rule.chain.last()?.alternatives.iter().find_map(|alt| alt.steps.last()?.1.pseudo.clone())
}

/// Resolve a `$Token` from the linked sheet and the sheets it derives from.
fn resolve_token(world: &world::World, tokens: &[String], value: &Json) -> Option<Json> {
    let Some(text) = value.as_str() else { return Some(value.clone()) };
    let Some(name) = text.strip_prefix('$') else { return Some(value.clone()) };
    tokens.iter().find_map(|sheet| world.nodes.attribute(sheet, name))
}

fn dollar_tag(value: &Json) -> Option<&str> {
    let map = value.as_object()?;
    (map.len() == 1).then(|| map.keys().next().map(String::as_str)).flatten()
}

/// A style value in the shape the world keeps for `class.key`, or None when it does not fit.
fn coerce(class: &str, key: &str, value: &Json) -> Option<Json> {
    let (_, property) = super::reflection::property(class, key)?;
    if property.category == super::reflection::Category::Enum {
        let items = super::enums::catalog_items(property.type_name)?;
        let found = match value {
            Json::String(name) => items.iter().find(|(item, _)| item == name),
            Json::Number(n) => items.iter().find(|(_, v)| Some(*v as f64) == n.as_f64()),
            _ => {
                let inner = value.get("$enum")?;
                let wanted = inner.get("value").and_then(Json::as_i64)?;
                if inner.get("type").and_then(Json::as_str).is_some_and(|t| t != property.type_name) {
                    return None;
                }
                items.iter().find(|(_, v)| *v as i64 == wanted)
            }
        }?;
        return Some(json!({"$enum":{"type":property.type_name,"name":found.0,"value":found.1}}));
    }
    match property.type_name {
        "bool" => value.as_bool().map(Json::Bool),
        "float" | "double" => value.as_f64().map(Json::from),
        "int" | "int64" => value.as_f64().map(|n| Json::from(n.round() as i64)),
        "string" | "Content" | "ContentId" => value.as_str().map(|s| json!(s)),
        expected => {
            let tag = dollar_tag(value)?;
            let wanted = match expected {
                "Color3" => "$color3",
                "UDim2" => "$udim2",
                "UDim" => "$udim",
                "Vector2" => "$vector2",
                "Vector3" => "$vector3",
                "Rect" => "$rect",
                "Font" => "$font",
                "NumberRange" => "$number_range",
                "CFrame" => "$cframe",
                _ => return Some(value.clone()),
            };
            (tag == wanted).then(|| value.clone())
        }
    }
}

fn close(a: &Json, b: &Json) -> bool {
    match (a, b) {
        (Json::Number(x), Json::Number(y)) => {
            let (x, y) = (x.as_f64().unwrap_or(f64::NAN), y.as_f64().unwrap_or(f64::NAN));
            (x - y).abs() <= 1e-5 * x.abs().max(y.abs()).max(1.0)
        }
        (Json::Array(x), Json::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(x, y)| close(x, y)),
        (Json::Object(x), Json::Object(y)) => {
            // Enum values may or may not carry their name.
            if let (Some(x), Some(y)) = (x.get("$enum"), y.get("$enum")) {
                return x.get("value") == y.get("value");
            }
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| close(v, w)))
        }
        _ => a == b,
    }
}

/// Whether `id.key` still holds its default, so a style may set it.
fn at_default(world: &world::World, id: &str, class: &str, key: &str) -> bool {
    let Some(default) = world::instance_new_default(class, key) else {
        // No known default: only a value nobody stored is styled.
        return world::stored_parts(world, id, key) == (None, None);
    };
    match world::get_property_from_world(world, id, key) {
        Ok(actual) => close(&actual, &default),
        Err(_) => true,
    }
}

/// The styled values for one element: property -> value, plus pseudo-instance modifiers.
type Styled = (HashMap<String, Json>, HashMap<String, HashMap<String, Json>>);

fn cascade(world: &world::World, root: &str, sheet: &str, elements: &[String], out: &mut HashMap<String, Styled>) {
    let mut rules = Vec::new();
    let mut tokens = Vec::new();
    flatten(world, sheet, &mut HashSet::new(), &mut rules, &mut tokens);
    if rules.is_empty() {
        return;
    }
    let mut ranked: Vec<&FlatRule> = rules.iter().collect();
    ranked.sort_by_key(|rule| (rule.priority, rule.order));
    let scope = Scope { world, root };
    for id in elements {
        let Some(class) = world.nodes.class_name(id) else { continue };
        for rule in &ranked {
            let Some(props) = world.styling.props.get(&rule.rule) else { continue };
            if props.is_empty() {
                continue;
            }
            let pseudo = pseudo_class(rule);
            if !scope.rule_matches(&rule.chain, id, pseudo.is_some(), false) {
                continue;
            }
            let entry = out.entry(id.clone()).or_default();
            for (key, value) in props {
                // Styles never rename an instance (checked: a rule's Name leaves GetStyled("Name")).
                if key == "Name" {
                    continue;
                }
                let Some(value) = resolve_token(world, &tokens, value) else { continue };
                match &pseudo {
                    Some(modifier) => {
                        if let Some(value) = coerce(modifier, key, &value) {
                            entry.1.entry(modifier.clone()).or_default().insert(key.clone(), value);
                        }
                    }
                    None => {
                        // GuiObject.Transparency is BackgroundTransparency under another name.
                        let key = if key == "Transparency" && world::class_is_a_pub(class, "GuiObject") {
                            "BackgroundTransparency"
                        } else {
                            key.as_str()
                        };
                        if let Some(value) = coerce(class, key, &value) {
                            entry.0.insert(key.to_owned(), value);
                        }
                    }
                }
            }
        }
    }
}

/// Every element styled by any StyleLink: element -> styled values.
fn compute(world: &world::World) -> HashMap<String, Styled> {
    let mut out = HashMap::new();
    let links = world.nodes.class_ids("StyleLink");
    for link in links {
        if !world.nodes.is_live(&link) {
            continue;
        }
        let Some(root) = world.nodes.live_parent(&link) else { continue };
        let Some(sheet) = ref_property(world, &link, "StyleSheet") else { continue };
        let mut elements = vec![root.clone()];
        elements.extend(world::world_descendants(world, &root));
        cascade(world, &root, &sheet, &elements, &mut out);
    }
    out
}

/// Bring the applied styles up to date for the renderer (cheap when nothing changed).
pub(crate) fn refresh(ctx: &WorldRef) {
    let world = ctx.borrow();
    let now = stamp(&world);
    let current = {
        let mut applied = world.styling.applied.borrow_mut();
        match applied.stamp {
            Some(last) if last == now => true,
            Some(last) => {
                // Server updates arrive every frame; when nothing else changed (no new
                // node, no local change, no style edit), recompute at most four times a
                // second.
                let only_received = (last.0, last.1, last.3, last.4) == (now.0, now.1, now.3, now.4);
                let recent = applied
                    .computed_at
                    .is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(250));
                if only_received && recent {
                    applied.stamp = Some(now);
                }
                only_received && recent
            }
            None => false,
        }
    };
    if !current {
        refresh_now(&world, now);
    }
}

fn refresh_now(world: &world::World, now: (u64, u64, u64, u64, usize)) {
    let mut values = HashMap::new();
    let mut modifiers = HashMap::new();
    if world.nodes.class_count(&["StyleLink"]) > 0 {
        for (id, (props, mods)) in compute(&world) {
            let Some(class) = world.nodes.class_name(&id) else { continue };
            let kept: HashMap<String, Json> = props
                .into_iter()
                .filter(|(key, _)| at_default(&world, &id, class, key))
                .collect();
            if !kept.is_empty() {
                values.insert(id.clone(), kept);
            }
            if !mods.is_empty() {
                modifiers.insert(id, mods);
            }
        }
    }
    *world.styling.applied.borrow_mut() =
        Applied { stamp: Some(now), computed_at: Some(std::time::Instant::now()), values, modifiers };
}

/// The styled value of one property of one element, if a style sets it.
fn styled_value(world: &world::World, id: &str, key: &str) -> Option<Json> {
    let mut chain = Vec::new();
    let mut cursor = Some(id.to_owned());
    while let Some(at) = cursor {
        chain.push(at.clone());
        cursor = world.nodes.live_parent(&at);
    }
    let mut out = HashMap::new();
    // Outer links first, so a link nearer the element wins a tie.
    for root in chain.iter().rev() {
        for link in world::world_children(world, root) {
            if world.nodes.class_name(&link) != Some("StyleLink") {
                continue;
            }
            if let Some(sheet) = ref_property(world, &link, "StyleSheet") {
                cascade(world, root, &sheet, &[id.to_owned()], &mut out);
            }
        }
    }
    out.remove(id)?.0.remove(key)
}

fn instance_get_styled(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let args = args_vec(args);
    let name = property_name(lua, args.first())?;
    let class = class_of(ctx, id).unwrap_or_default();
    let readable = super::reflection::property(&class, &name).is_some_and(|(_, p)| p.scriptable());
    if !readable {
        return Err(error(format!("GetStyled(): No such property named `{name}`")));
    }
    let key = if name == "Transparency" && world::class_is_a_pub(&class, "GuiObject") { "BackgroundTransparency" } else { name.as_str() };
    let styled = {
        let world = ctx.borrow();
        styled_value(&world, id, key).filter(|_| at_default(&world, id, &class, key))
    };
    if let Some(value) = styled {
        return Ok(MultiValue::from_vec(vec![world::value_from_json(lua, ctx, &value)?]));
    }
    let read: mlua::Function = lua.load("local i, k = ...; return i[k]").set_name("=GetStyled").into_function()?;
    let value: Value = read.call((world::instance(lua, ctx, id)?, name))?;
    Ok(MultiValue::from_vec(vec![value]))
}

fn instance_get_styled_signal(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let args = args_vec(args);
    let name = property_name(lua, args.first())?;
    let class = class_of(ctx, id).unwrap_or_default();
    if super::reflection::property(&class, &name).is_none() {
        return Err(error(format!("GetStyledPropertyChangedSignal(): No such property named `{name}`")));
    }
    Ok(MultiValue::from_vec(vec![super::signals::signal(lua, ctx, id, &format!("styled:{name}"))?]))
}

fn selector_error_getter(lua: &Lua, ctx: &WorldRef, id: &str, _key: &str) -> mlua::Result<Option<Value>> {
    let text = {
        let world = ctx.borrow();
        if world.nodes.class_name(id) != Some("StyleRule") {
            return Ok(None);
        }
        // Roblox parses a selector only for a rule in a StyleSheet in the DataModel
        // (checked: a loose rule, or one in a sheet parented to nil, reads "").
        let mut base = world.nodes.live_parent(id);
        while let Some(at) = base.clone().filter(|at| world.nodes.class_name(at) == Some("StyleRule")) {
            base = world.nodes.live_parent(&at);
        }
        let parsed = base.is_some_and(|sheet| {
            world.nodes.class_name(&sheet) == Some("StyleSheet") && in_data_model(&world, &sheet)
        });
        if !parsed {
            return Ok(Some(Value::String(lua.create_string("")?)));
        }
        world::get_property_from_world(&world, id, "Selector")
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default()
    };
    Ok(Some(Value::String(lua.create_string(selector_error(&text))?)))
}

pub fn install(_lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    for (name, method) in [
        ("SetProperty", rule_set_property as world::Method),
        ("SetProperties", rule_set_properties),
        ("GetProperty", rule_get_property),
        ("GetProperties", rule_get_properties),
    ] {
        world::register_method(ctx, "StyleRule", name, method);
    }
    for (name, method) in [
        ("GetStyleRules", base_get_style_rules as world::Method),
        ("SetStyleRules", base_set_style_rules),
        ("InsertStyleRule", base_insert_style_rule),
    ] {
        world::register_method(ctx, "StyleBase", name, method);
    }
    world::register_method(ctx, "StyleSheet", "GetDerives", sheet_get_derives);
    world::register_method(ctx, "StyleSheet", "SetDerives", sheet_set_derives);
    world::register_method(ctx, "Instance", "GetStyled", instance_get_styled);
    world::register_method(ctx, "Instance", "GetStyledPropertyChangedSignal", instance_get_styled_signal);
    world::register_keyed_getter(ctx, "SelectorError", selector_error_getter);
    Ok(())
}
