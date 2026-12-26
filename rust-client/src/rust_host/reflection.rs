//! Roblox's own description of its API: every class, its properties (type, whether Studio
//! saves it, whether scripts may read it) and its method names.
//!
//! Three things are built on it:
//!
//! * `ReflectionService`, which scripts such as save tools query for what to save.
//! * The `SecurityCapabilities` datatype that its filters and results use.
//! * Members the engine has no value for. Roblox never fails an index of a member its API
//!   has, so a method the engine does not implement is still a function (it fails when it
//!   is called, where `pcall(instance.Method, instance)` expects it to), and a property
//!   whose type has one natural empty value reads as that value.
//!
//! The table is `reflection.tsv`, generated from Roblox's API dump by
//! `tools/gen-studio-schema.py`. It is read in place: the only thing built from it is a
//! 960-entry index of where each class's line starts.

use super::{
    enums,
    world::{self, WorldRef},
};
use mlua::{
    AnyUserData, Lua, MetaMethod, MultiValue, Table, UserData, UserDataFields, UserDataMethods,
    Value,
};
use serde_json::{json, Value as Json};
use std::sync::OnceLock;

const TABLE: &str = include_str!("reflection.tsv");
const CAPABILITY_ENUM: &str = "SecurityCapability";

#[path = "reflection_signatures.rs"]
mod signatures;

fn error(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

#[derive(Clone, Copy)]
pub(super) struct Class {
    pub(super) name: &'static str,
    /// Empty for the root class.
    pub(super) parent: &'static str,
    tags: &'static str,
    members: &'static str,
}

impl Class {
    pub(super) fn is_service(&self) -> bool {
        self.tags.contains('S')
    }

    pub(super) fn creatable(&self) -> bool {
        !self.tags.contains('N')
    }

    /// The properties this class declares itself, in name order.
    pub(super) fn properties(&self) -> impl Iterator<Item = Property> {
        self.members.split('\t').filter_map(Property::parse)
    }

    /// `properties`, each with its member text in the table.
    fn property_fields(&self) -> impl Iterator<Item = (&'static str, Property)> {
        self.members.split('\t').filter_map(|field| Some((field, Property::parse(field)?)))
    }

    fn declares_method(&self, name: &str) -> bool {
        self.members
            .split('\t')
            .any(|field| field.strip_prefix("m|") == Some(name))
    }
}

/// Roblox's TweenService:Create refusal for goal `key` on a `class_name`
/// object given a value of Roblox type `given` ("double" for a number,
/// "token" for an EnumItem, "CoordinateFrame" for a CFrame), checked on a
/// server. None when Roblox takes the goal. A property this API table does
/// not list (`known` false) is left to the caller: a newer Roblox property
/// the world holds still tweens.
pub(super) fn tween_goal_error(class_name: &str, key: &str, given: &str, known: &mut bool) -> Option<String> {
    let Some((_, declared)) = property(class_name, key).filter(|(_, p)| p.scriptable()) else {
        *known = false;
        return None;
    };
    *known = true;
    if declared.read_only() {
        return Some(format!(
            "TweenService:Create property named '{key}' on object '{class_name}' is read only"
        ));
    }
    let expected = match (declared.category, declared.type_name) {
        (Category::Enum, _) => "int",
        (Category::Primitive, kind @ ("float" | "double" | "int" | "int64" | "bool")) => kind,
        (Category::DataType, "CFrame") => "CoordinateFrame",
        (
            Category::DataType,
            kind @ ("Vector3" | "Vector2" | "Color3" | "UDim" | "UDim2" | "Rect" | "Vector2int16"),
        ) => kind,
        _ => {
            return Some(format!(
                "TweenService:Create property named '{key}' on object '{class_name}' is not a data type that can be tweened"
            ))
        }
    };
    // Numbers and bools stand in for each other (checked: Anchored = 1,
    // Transparency = true, Material = 288 all tween).
    let scalar = |kind: &str| matches!(kind, "float" | "double" | "int" | "int64" | "bool");
    if expected == given || (scalar(expected) && matches!(given, "double" | "bool")) {
        return None;
    }
    Some(format!(
        "TweenService:Create property named '{key}' cannot be tweened due to type mismatch (property is a '{expected}', but given type is '{given}')"
    ))
}

/// How a property's type is classified, as in Roblox's API dump.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Category {
    Primitive,
    DataType,
    Enum,
    Class,
}

#[derive(Clone, Copy)]
pub(super) struct Property {
    pub(super) name: &'static str,
    /// Roblox's type name ("bool", "Vector3"), the enum's name, or the class of a reference.
    pub(super) type_name: &'static str,
    pub(super) category: Category,
    flags: &'static str,
    read: u8,
    write: u8,
    /// Roblox's default as its dump prints it, for saved properties whose text is
    /// unambiguous.
    default: Option<&'static str>,
    /// The other name of the same asset address: `Image` for `ImageContent` and back.
    twin: Option<&'static str>,
}

impl Property {
    // p<read><write><flags>|<category><type>|<name>[|~<twin>][|<default>]
    fn parse(field: &'static str) -> Option<Self> {
        let mut parts = field.strip_prefix('p')?.splitn(4, '|');
        let (head, kind, name) = (parts.next()?, parts.next()?, parts.next()?);
        let mut extra = parts.next();
        let mut twin = None;
        if let Some(rest) = extra.and_then(|extra| extra.strip_prefix('~')) {
            let (pair, after) = rest.split_once('|').map_or((rest, None), |(a, b)| (a, Some(b)));
            twin = Some(pair);
            extra = after;
        }
        let default = extra;
        let levels = head.as_bytes();
        if levels.len() < 2 || kind.len() < 2 || !kind.is_char_boundary(1) {
            return None;
        }
        let category = match kind.as_bytes()[0] {
            b'P' => Category::Primitive,
            b'D' => Category::DataType,
            b'E' => Category::Enum,
            b'C' => Category::Class,
            _ => return None,
        };
        Some(Self {
            name,
            type_name: &kind[1..],
            category,
            flags: &head[2..],
            read: levels[0].wrapping_sub(b'0'),
            write: levels[1].wrapping_sub(b'0'),
            default,
            twin,
        })
    }

    /// Roblox's default for this property, when the table has one.
    pub(super) fn default_value(&self) -> Option<Json> {
        let text = self.default?;
        if self.category == Category::Enum {
            let value = enums::catalog_iter(self.type_name)?
                .find(|(name, _)| *name == text)?
                .1;
            return Some(json!({"$enum":{"type":self.type_name,"name":text,"value":value}}));
        }
        match self.type_name {
            "bool" => Some(Json::Bool(text == "true")),
            "string" => Some(json!(text)),
            "int" | "int64" => text.parse::<i64>().ok().map(Json::from),
            "float" | "double" => text.parse::<f64>().ok().filter(|n| n.is_finite()).map(Json::from),
            "NumberSequence" => {
                // Studio encodes consecutive (time, value, envelope) triples.
                let mut fields = text.split_ascii_whitespace();
                let parse = |s: &str| s.parse::<f64>().ok().filter(|v| v.is_finite());
                let mut points = Vec::new();
                let mut previous = 0.;
                while let Some(raw) = fields.next() {
                    let time = parse(raw)?;
                    let value = parse(fields.next()?)?;
                    let envelope = parse(fields.next()?)?;
                    if points.len() >= 20 || envelope < 0. || time > 1.
                        || time < previous || (points.is_empty() && time != 0.) {
                        return None;
                    }
                    points.push(json!({"$number_keypoint":[time, value, envelope]}));
                    previous = time;
                }
                (points.len() >= 2 && previous == 1.).then(|| json!({"$number_sequence":points}))
            }
            "Vector3" => {
                let parts: Vec<f64> = text.split(',').filter_map(|part| part.trim().parse().ok()).collect();
                (parts.len() == 3).then(|| json!({"$vector3": parts}))
            }
            _ => None,
        }
    }

    /// Studio both loads and saves it.
    pub(super) fn serialized(&self) -> bool {
        self.flags.contains('l') && self.flags.contains('s')
    }

    pub(super) fn scriptable(&self) -> bool {
        !self.flags.contains('n')
    }

    pub(super) fn read_only(&self) -> bool {
        self.flags.contains('r')
    }

    fn deprecated(&self) -> bool {
        self.flags.contains('d')
    }

    /// A hidden property Studio loads from a file but never saves: it has a setter and
    /// no getter (`Workspace.CollisionGroups`, `HopperBin.Command`).
    pub(super) fn write_only(&self) -> bool {
        !self.scriptable() && self.flags.contains('l') && !self.flags.contains('s')
    }

    /// Never sent by a server, so every client holds Roblox's default for it.
    fn never_replicated(&self) -> bool {
        self.flags.contains('x')
    }
}

fn classes() -> &'static [Class] {
    static INDEX: OnceLock<Vec<Class>> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut classes: Vec<Class> = TABLE
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .filter_map(|line| {
                let mut fields = line.splitn(4, '\t');
                Some(Class {
                    name: fields.next()?,
                    parent: fields.next()?,
                    tags: fields.next()?,
                    members: fields.next().unwrap_or(""),
                })
            })
            .collect();
        classes.sort_unstable_by_key(|class| class.name);
        classes
    })
}

pub(super) fn class(name: &str) -> Option<Class> {
    class_index(name).map(|at| classes()[at])
}

/// The lookup tables here are static and read on every property access; the
/// standard hasher was a tenth of a property read.
type Fast<K, V> = std::collections::HashMap<K, V, foldhash::fast::FixedState>;

/// A class's position in `classes()`. Every property read asks this several
/// times (once per ancestor, for several checks); a binary search over ~1000
/// names by string comparison was ~45% of the CPU of reading `part.Position`.
fn class_index(name: &str) -> Option<usize> {
    static BY_NAME: OnceLock<Fast<&'static str, usize>> = OnceLock::new();
    BY_NAME
        .get_or_init(|| classes().iter().enumerate().map(|(at, class)| (class.name, at)).collect())
        .get(name)
        .copied()
}

/// The position of class `at`'s parent, resolved once.
fn parent_index(at: usize) -> Option<usize> {
    static PARENTS: OnceLock<Box<[Option<usize>]>> = OnceLock::new();
    PARENTS.get_or_init(|| {
        classes()
            .iter()
            .map(|class| (!class.parent.is_empty()).then(|| class_index(class.parent)).flatten())
            .collect()
    })[at]
}

/// Every property class `at` has, its own and inherited (the nearest
/// declaration wins), built on first use. Each name maps to the declaring
/// class's position and the property's slot in its `own_properties`: 4 bytes
/// instead of a copy of both (~150), for every property of every class used.
fn inherited_properties(at: usize) -> &'static Fast<&'static str, (u16, u16)> {
    static FLAT: OnceLock<Box<[OnceLock<Fast<&'static str, (u16, u16)>>]>> = OnceLock::new();
    let slots = FLAT.get_or_init(|| (0..classes().len()).map(|_| OnceLock::new()).collect());
    slots[at].get_or_init(|| {
        let mut all = Fast::default();
        let mut next = Some(at);
        // Same bound as `lineage`.
        let mut left = 64;
        while let Some(index) = next {
            for (slot, property) in own_properties(index).iter().enumerate() {
                // The pinned table has ~1000 classes, each declaring well under 65536.
                all.entry(property.name).or_insert((index as u16, slot as u16));
            }
            left -= 1;
            next = if left > 0 { parent_index(index) } else { None };
        }
        all.shrink_to_fit();
        all
    })
}

/// The properties class `index` declares, parsed once and sorted by name (stable, so
/// the first of two equal names stays first). Property reads ask for these on every
/// numeric value; parsing the member text each time was ~10% of a live client's CPU.
fn own_properties(index: usize) -> &'static [Property] {
    static PARSED: OnceLock<Box<[OnceLock<Box<[Property]>>]>> = OnceLock::new();
    let slots = PARSED.get_or_init(|| (0..classes().len()).map(|_| OnceLock::new()).collect());
    slots[index].get_or_init(|| {
        let mut properties: Vec<Property> = classes()[index].properties().collect();
        properties.sort_by(|a, b| a.name.cmp(b.name));
        properties.into_boxed_slice()
    })
}

/// A class and its ancestors, nearest first.
fn lineage(name: &str) -> impl Iterator<Item = Class> {
    let mut next = class(name);
    // Roblox's hierarchy is under ten deep; the bound only guards a bad table.
    let mut left = 64;
    std::iter::from_fn(move || {
        let current = next?;
        left -= 1;
        next = (left > 0 && !current.parent.is_empty())
            .then(|| class(current.parent))
            .flatten();
        Some(current)
    })
}

/// Public asset fields used by client preloading, including inherited fields.
/// Resolve an address pair through the text field when available. Numeric
/// CharacterMesh IDs use their Content twin to preserve the URI.
pub(super) fn preload_fields(name: &str) -> &'static [&'static str] {
    static FIELDS: OnceLock<Fast<&'static str, Vec<&'static str>>> = OnceLock::new();
    FIELDS.get_or_init(|| {
        let mut fields = Fast::default();
        for (index, class) in classes().iter().enumerate() {
            if matches!(class.name, "SurfaceAppearance" | "MaterialVariant" | "PackageLink") {
                continue;
            }
            let mut keys = Vec::new();
            let mut next = Some(index);
            while let Some(owner) = next {
                next = parent_index(owner);
                if !classes()[owner].members.contains("|DContent") {
                    continue;
                }
                for p in own_properties(owner) {
                    if !matches!(p.type_name, "Content" | "ContentId")
                        || p.read != 0 || !p.scriptable()
                        || matches!(p.name, "LinkedSource" | "ExplorerIconContent")
                    {
                        continue;
                    }
                    if p.type_name == "Content" && p.twin.is_some_and(|key| {
                        own_properties(owner).iter().any(|t| t.name == key && t.type_name == "ContentId"
                            && t.read == 0 && t.scriptable())
                    }) {
                        continue;
                    }
                    keys.push(p.name);
                }
            }
            if !keys.is_empty() {
                fields.insert(class.name, keys);
            }
        }
        fields
    }).get(name).map_or(&[], Vec::as_slice)
}

/// The property `key` of `class_name`, with the class that declares it.
pub(super) fn property(class_name: &str, key: &str) -> Option<(Class, Property)> {
    let &(class, slot) = inherited_properties(class_index(class_name)?).get(key)?;
    Some((classes()[class as usize], own_properties(class as usize)[slot as usize]))
}

/// A property scripts read with no rule beyond "return the value": declared
/// for the class, spelled as declared, readable by any script, and not one of
/// the string types whose scriptability the session's schema decides.
pub(super) fn plain_property(class_name: &str, key: &str) -> bool {
    key.starts_with(|c: char| c.is_ascii_uppercase())
        && guarded(class_name, key).is_none()
        && property(class_name, key).is_some_and(|(_, property)| {
            !matches!(property.type_name, "BinaryString" | "SharedString" | "ProtectedString")
        })
}

/// A name that is no property of the class under any rule: not declared in
/// its lineage, and not the guarded property a lower-case first letter names.
pub(super) fn no_member(class_name: &str, key: &str) -> bool {
    if property(class_name, key).is_some() || guarded(class_name, key).is_some() {
        return false;
    }
    if key.starts_with(|c: char| c.is_ascii_lowercase()) {
        let upper = format!("{}{}", key[..1].to_ascii_uppercase(), &key[1..]);
        if guarded_names().contains(upper.as_str()) || deprecated_alias_of(class_name, key).is_some() {
            return false;
        }
    }
    true
}

/// The current property a deprecated lower-case alias reads and writes: `archivable` is
/// `Archivable`, `className` is `ClassName`, `Fire.size` is `Fire.Size`, `formFactor` is
/// `FormFactor`. Both are declared in `class_name`'s lineage.
pub(super) fn deprecated_alias_of(class_name: &str, key: &str) -> Option<&'static str> {
    if !key.starts_with(|c: char| c.is_ascii_lowercase()) {
        return None;
    }
    let (_, alias) = property(class_name, key)?;
    if !alias.deprecated() || !alias.scriptable() {
        return None;
    }
    let upper = format!("{}{}", key[..1].to_ascii_uppercase(), &key[1..]);
    property(class_name, &upper)
        .filter(|(_, current)| current.scriptable())
        .map(|(_, current)| current.name)
}

/// The property a deprecated alias is another name for, when the two are one value
/// (read on a real 0.751 client, 23 Dec 2026): the lower-case spellings
/// (`part1`, `formFactor`, `Fire.size`), `GuiObject.Transparency`
/// (BackgroundTransparency), `GuiBase2d.Localize` (AutoLocalize) and
/// `ConstrainedValue` (Value; hidden rather than deprecated). Both names are
/// declared in `class_name`'s lineage.
pub(super) fn script_alias_of(class_name: &str, key: &str) -> Option<&'static str> {
    let (owner, current) = match key {
        "Transparency" => ("GuiObject", "BackgroundTransparency"),
        "Localize" => ("GuiBase2d", "AutoLocalize"),
        "ConstrainedValue" => ("", "Value"),
        _ if key.starts_with(|c: char| c.is_ascii_lowercase()) => {
            return deprecated_alias_of(class_name, key);
        }
        _ => return None,
    };
    let (declarer, _) = property(class_name, key)?;
    if !owner.is_empty() && declarer.name != owner {
        return None;
    }
    property(class_name, current).filter(|(_, p)| p.scriptable()).map(|(_, p)| p.name)
}

/// The capability Roblox names when a thread may not read or write a property of this
/// security level ("lacking capability RobloxScript"; checked on a server).
fn level_capability(level: u8) -> Option<&'static str> {
    match level {
        1 => Some("Plugin"),
        2 => Some("LocalUser"),
        3 => Some("RobloxScript"),
        4 => Some("RobloxEngine"),
        5 => Some("NotAccessible"),
        6 => Some("WritePlayer"),
        7 => Some("InternalTest"),
        _ => None,
    }
}

type ByName<T> = std::collections::HashMap<&'static str, Vec<(&'static str, T)>, foldhash::fast::FixedState>;

/// Properties scripts may not simply use, by name, with their declaring classes: those
/// the API marks not scriptable and those that need a capability to read or write. Keyed
/// by name so the common read (a name not in it) costs one lookup. Each keeps its
/// member text from the table, parsed again when used (only guarded names get there).
fn guarded_properties() -> &'static ByName<&'static str> {
    static GUARDED: OnceLock<ByName<&'static str>> = OnceLock::new();
    GUARDED.get_or_init(|| {
        let mut map = ByName::default();
        for class in classes() {
            for (field, property) in class.property_fields() {
                if !property.scriptable()
                    || level_capability(property.read).is_some()
                    || level_capability(property.write).is_some()
                {
                    map.entry(property.name).or_insert_with(Vec::new).push((class.name, field));
                }
            }
        }
        for declared in map.values_mut() {
            declared.shrink_to_fit();
        }
        map
    })
}

fn in_lineage<T: Copy>(table: &ByName<T>, class_name: &str, key: &str) -> Option<T> {
    let declared = table.get(key)?;
    lineage(class_name).find_map(|class| {
        declared.iter().find(|(owner, _)| *owner == class.name).map(|(_, value)| *value)
    })
}

fn guarded(class_name: &str, key: &str) -> Option<Property> {
    // Most names are no guarded property of any class.
    if !guarded_names().contains(key) {
        return None;
    }
    static FLAT: OnceLock<Box<[OnceLock<Fast<&'static str, &'static str>>]>> = OnceLock::new();
    let at = class_index(class_name)?;
    let slots = FLAT.get_or_init(|| (0..classes().len()).map(|_| OnceLock::new()).collect());
    slots[at]
        .get_or_init(|| {
            // The nearest declaring class wins, as `in_lineage` finds it.
            let mut all = Fast::default();
            for class in lineage(classes()[at].name) {
                for (name, declared) in guarded_properties() {
                    if let Some((_, field)) = declared.iter().find(|(owner, _)| *owner == class.name) {
                        all.entry(*name).or_insert(*field);
                    }
                }
            }
            all.shrink_to_fit();
            all
        })
        .get(key)
        .and_then(|field| Property::parse(*field))
}

fn guarded_names() -> &'static std::collections::HashSet<&'static str, foldhash::fast::FixedState> {
    static NAMES: OnceLock<std::collections::HashSet<&'static str, foldhash::fast::FixedState>> = OnceLock::new();
    NAMES.get_or_init(|| guarded_properties().keys().copied().collect())
}

/// Roblox (checked on a server): reading a property that needs a capability the thread
/// lacks fails with `The current thread cannot read 'RobloxLocked' (lacking capability
/// Plugin)`, even when a child has that name, and a lower-case first letter
/// (`robloxLocked`) names the same property.
pub(super) fn check_property_read(lua: &Lua, class_name: &str, key: &str) -> mlua::Result<()> {
    let mut found = guarded(class_name, key);
    if found.is_none() && key.starts_with(|c: char| c.is_ascii_lowercase()) {
        let upper = format!("{}{}", key[..1].to_ascii_uppercase(), &key[1..]);
        if guarded_properties().contains_key(upper.as_str()) && property(class_name, key).is_none() {
            found = guarded(class_name, &upper);
        }
    }
    let Some(property) = found.filter(Property::scriptable) else {
        return Ok(());
    };
    match level_capability(property.read) {
        Some(capability) if !super::scheduler::has_capability(lua, capability) => Err(error(format!(
            "The current thread cannot read '{}' (lacking capability {capability})",
            property.name
        ))),
        _ => Ok(()),
    }
}

/// Roblox (checked): writing a property that needs a capability the thread lacks fails
/// with `The current thread cannot write 'RobloxLocked' (lacking capability Plugin)`.
pub(super) fn check_property_write(lua: &Lua, class_name: &str, key: &str) -> mlua::Result<()> {
    let Some(property) = guarded(class_name, key).filter(Property::scriptable) else {
        return Ok(());
    };
    match level_capability(property.write) {
        Some(capability) if !super::scheduler::has_capability(lua, capability) => Err(error(format!(
            "The current thread cannot write '{}' (lacking capability {capability})",
            property.name
        ))),
        _ => Ok(()),
    }
}

/// Whether Roblox's API marks this property not scriptable: a script's read of it finds a
/// child of that name or fails with `X is not a valid member of ...` (checked).
pub(super) fn not_scriptable(class_name: &str, key: &str) -> bool {
    guarded(class_name, key).is_some_and(|property| !property.scriptable())
}

/// The Color3 property a BrickColor property is another view of (`BackgroundColor` of
/// `BackgroundColor3`, `HeadColor` of `HeadColor3`): Roblox stores only the colour, and
/// the BrickColor reads as the closest brick colour to it.
pub(super) fn brick_color_twin(class_name: &str, key: &str) -> Option<&'static str> {
    static TWINS: OnceLock<ByName<&'static str>> = OnceLock::new();
    let twins = TWINS.get_or_init(|| {
        let mut map = ByName::default();
        for class in classes() {
            for own in class.properties().filter(|p| p.type_name == "BrickColor") {
                let twin = format!("{}3", own.name);
                if let Some(twin) = class.properties().find(|p| p.name == twin && p.type_name == "Color3") {
                    map.entry(own.name).or_insert_with(Vec::new).push((class.name, twin.name));
                }
            }
        }
        map
    });
    in_lineage(twins, class_name, key)
}

/// Whether the class has the legacy `Font` enum and `FontSize` beside `FontFace` and
/// `TextSize` (TextLabel, TextButton, TextBox), which Roblox computes from those two.
pub(super) fn derives_font(class_name: &str) -> bool {
    // Asked on every property write; the answer depends on the class alone.
    type Known = Fast<Box<str>, bool>;
    thread_local! {
        static KNOWN: std::cell::RefCell<Known> = std::cell::RefCell::new(Known::default());
    }
    if let Some(known) = KNOWN.with(|known| known.borrow().get(class_name).copied()) {
        return known;
    }
    let derives = lineage_derives_font(class_name);
    KNOWN.with(|known| {
        let mut known = known.borrow_mut();
        if known.len() >= 4096 {
            known.clear();
        }
        known.insert(class_name.into(), derives);
    });
    derives
}

/// `derives_font` by a walk of the class lineage.
pub(super) fn lineage_derives_font(class_name: &str) -> bool {
    static OWNERS: OnceLock<Vec<&'static str>> = OnceLock::new();
    let owners = OWNERS.get_or_init(|| {
        classes()
            .iter()
            .filter(|class| {
                class.properties().any(|p| p.name == "Font" && p.category == Category::Enum && p.type_name == "Font")
                    && class.properties().any(|p| p.name == "FontFace")
            })
            .map(|class| class.name)
            .collect()
    });
    lineage(class_name).any(|class| owners.contains(&class.name))
}

/// The capability Roblox requires to call `class_name`'s method `key`, with
/// the method name its error uses (`getDebugId` reports `GetDebugId`).
pub(super) fn method_capability(class_name: &str, key: &str) -> Option<(&'static str, &'static str)> {
    // Checked on every method call; a script calls few distinct methods.
    type Found = Option<(&'static str, &'static str)>;
    type Memo = Fast<Box<str>, Fast<Box<str>, Found>>;
    thread_local! {
        static MEMO: std::cell::RefCell<(Memo, usize)> = std::cell::RefCell::new((Memo::default(), 0));
    }
    if let Some(found) = MEMO.with(|memo| {
        memo.borrow().0.get(class_name).and_then(|keys| keys.get(key)).copied()
    }) {
        return found;
    }
    let found = method_capability_uncached(class_name, key);
    MEMO.with(|memo| {
        let (memo, entries) = &mut *memo.borrow_mut();
        if *entries >= 4096 {
            memo.clear();
            *entries = 0;
        }
        memo.entry(class_name.into()).or_default().insert(key.into(), found);
        *entries += 1;
    });
    found
}

fn method_capability_uncached(class_name: &str, key: &str) -> Option<(&'static str, &'static str)> {
    // The 751 dump lists Security=None but requires PluginOrOpenCloud
    // separately. The game client has neither an authorization broker nor
    // that capability. Check before argument conversion, including aliases.
    if class_name == "HttpService" && matches!(key, "RequestAccessTokenScopesAsync" | "requestAccessTokenScopesAsync") {
        return Some(("PluginOrOpenCloud", "RequestAccessTokenScopesAsync"));
    }
    let table = super::method_security::METHOD_SECURITY;
    let mut upper = key.to_owned();
    if let Some(first) = upper.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    lineage(class_name).find_map(|class| {
        [key, upper.as_str()].into_iter().find_map(|name| {
            table
                .binary_search_by(|row| (row.0, row.1).cmp(&(class.name, name)))
                .ok()
                .map(|i| (table[i].2, table[i].3))
        })
    })
}

/// Roblox (checked): a thread without the capability can index the method
/// but calling it, with any self, raises this error.
pub(super) fn check_method_capability(lua: &Lua, class_name: &str, key: &str) -> mlua::Result<()> {
    match method_capability(class_name, key) {
        Some((capability, name)) if !super::scheduler::has_capability(lua, capability) => Err(error(format!(
            "The current thread cannot call '{name}' (lacking capability {capability})"
        ))),
        _ => Ok(()),
    }
}

/// Whether Roblox's API gives `class_name` a method called `key`.
pub(super) fn has_method(class_name: &str, key: &str) -> bool {
    lineage(class_name).any(|class| class.declares_method(key))
}

// ---------------------------------------------------------------------------------------
// Members the engine has no value for.

/// The value of a property that was never received, when its type has exactly one natural
/// empty value: no object, no text, no offset. Types whose defaults differ by property
/// (numbers, booleans, enums, vectors, colours) have none here, so those reads still fail
/// rather than report a value that may be wrong.
fn empty_value(property: &Property) -> Option<Json> {
    if property.category == Category::Class {
        return Some(Json::Null);
    }
    match property.type_name {
        "string" | "ContentId" | "BinaryString" | "SharedString" | "ProtectedString" => {
            Some(json!(""))
        }
        "Content" => Some(json!({"$content":{"source_type":0}})),
        "CFrame" => Some(json!({"$cframe":{"position":[0,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}})),
        "OptionalCoordinateFrame" | "PhysicalProperties" => Some(Json::Null),
        _ => None,
    }
}

/// The empty value of `key` on this instance, if Roblox's API gives its class that property
/// and the instance is complete: made locally, or received with all of its properties, so a
/// property that is missing has its default.
pub(super) fn missing_property_value(ctx: &WorldRef, id: &str, key: &str) -> Option<Json> {
    let class_name = ctx.borrow().nodes.class_name(id)?.to_owned();
    let (_, property) = property(&class_name, key)?;
    // The other name of an asset address may hold what this one does not.
    if let Some(twin) = property.twin {
        let (set, held) = address_parts(&ctx.borrow(), id, twin);
        if let Some(source) = set.or(held) {
            return Some(in_declared_type(&property, source));
        }
        // Neither name holds anything: the pair's shared default, else no address.
        let source = paired_default(&class_name, key, twin).unwrap_or_else(|| json!(""));
        return Some(in_declared_type(&property, source));
    }
    // Only what a place file keeps has a default to fall back on. A value that exists
    // only while a session runs (`JobId`) is never made up.
    if !property.serialized() {
        return None;
    }
    if !property.never_replicated() && !world::holds_all_it_received(ctx, id) {
        return None;
    }
    property
        .default_value()
        .or_else(|| inherited_default(owner_of(&class_name, key)?, key))
        .or_else(|| empty_value(&property))
        .or_else(|| neutral_value(&property))
        // A saved flag scripts cannot read is off until something turns it on.
        .or_else(|| (!property.scriptable() && property.type_name == "bool").then(|| json!(false)))
}

/// The neutral value of a property's type, for a saved property that has no default
/// anywhere (it is declared on a singleton or an abstract class): false, zero, black, the
/// first item of its enum. A save script reads every saved property on every instance and
/// stops at the first one that fails, so a plain value is better than none.
fn neutral_value(property: &Property) -> Option<Json> {
    if property.category == Category::Enum {
        let mut items = enums::catalog_iter(property.type_name)?;
        let (name, value) = items.clone().find(|(_, value)| *value == 0)
            .or_else(|| items.next())?;
        return Some(json!({"$enum":{"type":property.type_name,"name":name,"value":value}}));
    }
    Some(match property.type_name {
        "bool" => json!(false),
        "int" | "int64" | "float" | "double" => json!(0),
        "Vector3" => json!({"$vector3":[0.0, 0.0, 0.0]}),
        "Vector2" => json!({"$vector2":[0.0, 0.0]}),
        "Color3" => json!({"$color3":[0.0, 0.0, 0.0]}),
        // BrickColor.new()'s colour, Medium stone grey.
        "BrickColor" => json!({"$brickcolor":194}),
        "NumberRange" => json!({"$number_range":[0.0, 0.0]}),
        "UDim" => json!({"$udim":[0.0, 0]}),
        "UDim2" => json!({"$udim2":[{"$udim":[0.0, 0]}, {"$udim":[0.0, 0]}]}),
        "Font" => json!({"$font":{"family":"rbxasset://fonts/families/SourceSansPro.json","weight":400,"style":0}}),
        _ => return None,
    })
}

fn owner_of(class_name: &str, key: &str) -> Option<&'static str> {
    property(class_name, key).map(|(owner, _)| owner.name)
}

/// The default of a property declared on a class that cannot be created (`BasePart`,
/// `GuiObject`, `LayerCollector`), which Roblox's API dump therefore has none for: the
/// default the property has on the classes that can be created and inherit it, when they
/// all agree.
fn inherited_default(owner: &str, key: &str) -> Option<Json> {
    let mut found: Option<Json> = None;
    for class in classes() {
        if !class.creatable() || !lineage(class.name).any(|ancestor| ancestor.name == owner) {
            continue;
        }
        if let Some(value) = world::instance_new_default(class.name, key) {
            match &found {
                None => found = Some(value),
                Some(previous) if *previous == value => {}
                Some(_) => return None,
            }
        }
    }
    found
}

/// Every `Content` property's name ends in "Content", bar two.
fn content_name(key: &str) -> bool {
    key.ends_with("Content") || key == "DisplayImage" || key == "PackageContentSerialize"
}

fn content_from_address(address: &str) -> Json {
    if address.is_empty() {
        return json!({"$content":{"source_type":0}});
    }
    let hex: String = address.bytes().map(|byte| format!("{byte:02x}")).collect();
    json!({"$content":{"source_type":1,"uri_hex":hex}})
}

/// A stored address as the `Content` value scripts get for it. A number is an asset id.
pub(super) fn as_content(value: Json) -> Json {
    match &value {
        Json::String(address) => content_from_address(address),
        Json::Number(id) => match id.as_i64() {
            Some(id) if id > 0 => content_from_address(&format!("rbxassetid://{id}")),
            _ => content_from_address(""),
        },
        Json::Null => json!({"$content":{"source_type":0}}),
        _ if bytes_address(&value).is_some() => match bytes_address(&value) {
            Some("") | None => json!({"$content":{"source_type":0}}),
            Some(hex) => json!({"$content":{"source_type":1,"uri_hex":hex.to_ascii_lowercase()}}),
        },
        _ if value.get("$content").is_some() && no_address(&value) && value["$content"].get("object_id").is_none() => {
            json!({"$content":{"source_type":0}})
        }
        _ => value,
    }
}

/// A stored address as the asset-id number a numeric id property holds (CharacterMesh).
fn as_asset_number(value: Json) -> Json {
    if value.is_number() {
        return value;
    }
    let text = as_address(value);
    let digits: String = text
        .as_str()
        .unwrap_or("")
        .rsplit(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap_or("")
        .to_owned();
    json!(digits.parse::<i64>().unwrap_or(0))
}

/// `source`, an address taken from either name of a pair, in the type `property` declares.
fn in_declared_type(property: &Property, source: Json) -> Json {
    match property.type_name {
        "Content" => as_content(source),
        "int64" => as_asset_number(source),
        _ => as_address(source),
    }
}

/// A stored address as the asset-id text scripts get for it. A `Content` that refers to
/// an object instead of an address has no text form.
pub(super) fn as_address(value: Json) -> Json {
    let Some(content) = value.get("$content") else {
        return value;
    };
    let hex = content.get("uri_hex").and_then(Json::as_str).unwrap_or("");
    let bytes: Option<Vec<u8>> = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok())
        .collect();
    match bytes {
        Some(bytes) => match String::from_utf8(bytes) {
            Ok(text) => json!(text),
            // Not text: keep the bytes, so the pair still holds one address.
            Err(_) => json!({"$bytes_hex": hex.to_ascii_lowercase()}),
        },
        None => json!(""),
    }
}

/// The hex of an address held as raw bytes (`{"$bytes_hex": ...}`), which is how the world
/// keeps text that is not valid UTF-8.
pub(super) fn bytes_address(value: &Json) -> Option<&str> {
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    object.get("$bytes_hex")?.as_str()
}

/// What the world holds under one name of an asset address. A null there (some servers send
/// an unset `Content` as null) holds no address at all, so it never outranks the other name;
/// on a received instance it is still an empty value that beats the class default.
fn address_parts(world: &world::World, id: &str, key: &str) -> (Option<Json>, Option<Json>) {
    let (set, held) = world::stored_parts(world, id, key);
    // A server sends an empty Content as its "none" form, which decodes to null. That is
    // a value the server chose, not an absent one: read on a real 0.751 client, 23 Dec
    // 2026, Brookhaven's RainSky receives an empty MoonTextureContent and reads
    // MoonTextureId "" rather than the class default rbxasset://sky/moon.jpg.
    let received = world.nodes.server_owned(id) == Some(true);
    let held = held.and_then(|value| match value {
        Json::Null if received => Some(json!({"$content":{"source_type":0}})),
        Json::Null => None,
        value => Some(value),
    });
    (set.filter(|value| !value.is_null()), held)
}

fn no_address(value: &Json) -> bool {
    match value {
        Json::String(address) => address.is_empty(),
        // A numeric asset id (CharacterMesh) of 0 or less names no asset.
        Json::Number(id) => id.as_i64().is_none_or(|id| id <= 0),
        Json::Null => true,
        other if bytes_address(other).is_some() => bytes_address(other).is_some_and(str::is_empty),
        other => other.get("$content").is_some_and(|content| {
            content.get("object_id").is_none()
                && content.get("uri_hex").and_then(Json::as_str).is_none_or(str::is_empty)
        }),
    }
}

/// Whether `key` could be one name of an asset address: a `Content` property, or the
/// asset-id text it is paired with. One short search of a fixed list, so it can sit in
/// front of every text read; the table is consulted only for names that pass.
pub(super) fn address_name(key: &str) -> bool {
    static NAMES: OnceLock<Vec<&'static str>> = OnceLock::new();
    let names = NAMES.get_or_init(|| {
        let mut names: Vec<&'static str> = classes()
            .iter()
            .flat_map(Class::properties)
            .filter(|property| property.twin.is_some())
            .map(|property| property.name)
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    });
    content_name(key) || names.binary_search(&key).is_ok()
}

/// Whether Roblox's API declares `class.key` as an enum.
pub(super) fn is_enum_property(class_name: &str, key: &str) -> bool {
    property(class_name, key).is_some_and(|(_, property)| property.category == Category::Enum)
}

/// Whether Roblox's API declares `class.key` as text of some kind.
pub(super) fn text_property(class_name: &str, key: &str) -> bool {
    property(class_name, key).is_some_and(|(_, property)| {
        matches!(
            property.type_name,
            "string" | "ContentId" | "BinaryString" | "SharedString" | "ProtectedString"
        )
    })
}

/// Whether Roblox's API declares `class.key` as a boolean.
pub(super) fn is_bool_property(class_name: &str, key: &str) -> bool {
    property(class_name, key).is_some_and(|(_, property)| property.type_name == "bool")
}

/// A received number in the type Roblox declares for its property: a live server sends
/// enums and some flags as plain integers, and the schema it sends does not cover every
/// class. Everything else is returned unchanged.
/// A received `PhysicalProperties` that arrived without its type tag (as five or six numbers,
/// or as named fields) in the form the engine reads. Anything else is returned unchanged.
pub(super) fn coerce_physical(class_name: &str, key: &str, value: Json) -> Json {
    if !matches!(&value, Json::Array(_) | Json::Object(_)) || value.get("$physical_properties").is_some() {
        return value;
    }
    if !property(class_name, key).is_some_and(|(_, property)| property.type_name == "PhysicalProperties") {
        return value;
    }
    const FIELDS: [(&str, &str); 6] = [
        ("density", "Density"),
        ("friction", "Friction"),
        ("elasticity", "Elasticity"),
        ("friction_weight", "FrictionWeight"),
        ("elasticity_weight", "ElasticityWeight"),
        ("acoustic_absorption", "AcousticAbsorption"),
    ];
    let numbers: Option<Vec<f64>> = match &value {
        Json::Array(items) if matches!(items.len(), 5 | 6) => items.iter().map(Json::as_f64).collect(),
        Json::Object(map) => {
            let mut out = Vec::with_capacity(6);
            for (index, (lower, upper)) in FIELDS.iter().enumerate() {
                match map.get(*lower).or_else(|| map.get(*upper)).and_then(Json::as_f64) {
                    Some(number) => out.push(number),
                    // Older values have no acoustic absorption; Roblox's default is 1.
                    None if index == 5 => out.push(1.0),
                    None => return value,
                }
            }
            Some(out)
        }
        _ => None,
    };
    match numbers {
        Some(numbers) if numbers.iter().all(|n| n.is_finite()) => json!({"$physical_properties": numbers}),
        _ => value,
    }
}

pub(super) fn coerce_number(class_name: &str, key: &str, value: Json) -> Json {
    let Some(number) = value.as_i64().or_else(|| value.as_f64().filter(|n| n.fract() == 0.0).map(|n| n as i64)) else {
        return value;
    };
    let Some((_, property)) = property(class_name, key) else {
        return value;
    };
    match property.category {
        Category::Enum => enums::catalog_name(property.type_name, number)
            .map(|name| json!({"$enum":{"type":property.type_name,"name":name,"value":number}}))
            .unwrap_or(value),
        _ if property.type_name == "bool" => Json::Bool(number != 0),
        _ => value,
    }
}

/// The other name of the asset address `key` names on this class, if it is one of a pair.
pub(super) fn address_twin(class_name: &str, key: &str) -> Option<&'static str> {
    property(class_name, key)?.1.twin
}

/// The value one name of an asset address takes from its twin, in the type `key` declares:
/// when a script set the twin, when the instance holds nothing under `key`, or when it
/// holds an empty value there and an address under the twin. `None` when `key`'s own
/// value stands. The same order `declared` reads a pair in.
pub(super) fn address_through_twin(
    world: &world::World,
    id: &str,
    class_name: &str,
    key: &str,
) -> Option<Json> {
    let (_, property) = property(class_name, key)?;
    let twin = property.twin?;
    let (set, held) = address_parts(world, id, key);
    if set.is_some() {
        return None;
    }
    let (twin_set, twin_held) = address_parts(world, id, twin);
    // On an instance made here an empty held value is the constructor's.
    let local = world.nodes.server_owned(id) == Some(false);
    let held = held.filter(|value| !(local && no_address(value)));
    let twin_held = twin_held.filter(|value| !(local && no_address(value)));
    let source = match (held, twin_set, twin_held) {
        (None, None, None) => paired_default(class_name, key, twin)?,
        (_, Some(set), _) => set,
        (None, None, Some(held)) => held,
        (Some(own), None, Some(other)) if no_address(&own) && !no_address(&other) => other,
        // Both hold an address: the asset id follows its Content twin.
        (Some(_), None, Some(other)) if property.type_name != "Content" && !no_address(&other) => other,
        _ => return None,
    };
    Some(in_declared_type(&property, source))
}

/// The default of a pair of address names, as one address: whichever of the two class
/// defaults holds an address (`None` when neither does).
fn paired_default(class_name: &str, key: &str, twin: &str) -> Option<Json> {
    [key, twin]
        .into_iter()
        .filter_map(|name| {
            world::constructor_default(class_name, name)
                .ok()
                .map(|(value, _)| value)
                .or_else(|| world::instance_new_default(class_name, name))
        })
        .find(|value| !no_address(value))
}

/// What a script reads for `key` given the value the world produced for it.
///
/// An asset address has two names in Roblox, the older asset-id text (`Image`) and the
/// newer `Content` value (`ImageContent`), and the two always agree. The world often
/// holds only one of them, or holds a `Content` address as plain text. This returns the
/// value under the type Roblox declares, taken from whichever name actually holds it: a
/// value a script set here first, then one that was received, then the default.
pub(super) fn declared(
    world: &world::World,
    id: &str,
    class_name: &str,
    key: &str,
    value: Json,
) -> Json {
    if value.is_number() && !address_name(key) {
        return coerce_number(class_name, key, value);
    }
    // Roblox never answers nil for a text property or an asset address: a null the world
    // holds reads as the empty value, and an address then still reads through its twin.
    let value = match (value.is_null(), property(class_name, key)) {
        (true, Some((_, p))) if matches!(p.type_name, "Content" | "ContentId") => {
            empty_value(&p).unwrap_or(value)
        }
        (true, _) if text_property(class_name, key) => return json!(""),
        _ => value,
    };
    if matches!(value, Json::Array(_)) || (value.is_object() && key.ends_with("PhysicalProperties")) {
        return coerce_physical(class_name, key, value);
    }
    // Only text and Content values can be an address, and few property names are.
    let address_like =
        matches!(value, Json::String(_) | Json::Number(_))
            || value.get("$content").is_some()
            || bytes_address(&value).is_some();
    if !address_like || !address_name(key) {
        return value;
    }
    let Some((_, property)) = property(class_name, key) else {
        return value;
    };
    if !matches!(property.type_name, "Content" | "ContentId" | "int64") {
        return if value.is_number() { coerce_number(class_name, key, value) } else { value };
    }
    let source = match property.twin {
        None => value,
        Some(twin) => {
            let (set, held) = address_parts(world, id, key);
            let (twin_set, twin_held) = address_parts(world, id, twin);
            // Of two received values, an address beats an empty one: the empty one is
            // a default that was filled in, since Roblox keeps the pair equal. When both
            // hold an address the Content one is the reference, so the two can never be
            // written differently (the same asset can be spelled in more than one way).
            let held = match (held, twin_held) {
                (Some(own), Some(other)) if no_address(&own) && !no_address(&other) => Some(other),
                (Some(_), Some(other)) if property.type_name != "Content" && !no_address(&other) => Some(other),
                (own, other) => own.or(other),
            };
            // On an instance made here an empty held value is the constructor's, not a
            // choice anyone made, so it gives way to the pair's default.
            let local = world.nodes.server_owned(id) == Some(false);
            let held = held.filter(|value| !(local && no_address(value)));
            match set.or(twin_set).or(held) {
                Some(source) => source,
                // Neither name holds anything: both read the default, which Roblox keeps as
                // the same address (ParticleEmitter's texture is a non-empty default).
                None => paired_default(class_name, key, twin).unwrap_or(value),
            }
        }
    };
    in_declared_type(&property, source)
}

/// Whether `instance[key]` names a property before it can name a child. Roblox resolves
/// members first, so a child called "Wind" never hides `Workspace.Wind`. Object references
/// are left out: the world often answers those with the child itself (`Workspace.Terrain`).
pub(super) fn shadows_child(class_name: &str, key: &str) -> bool {
    static NAMES: OnceLock<Vec<&'static str>> = OnceLock::new();
    let names = NAMES.get_or_init(|| {
        let mut names: Vec<&'static str> = classes()
            .iter()
            .flat_map(Class::properties)
            .filter(|property| property.scriptable() && property.category != Category::Class)
            .map(|property| property.name)
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    });
    // Almost every child name fails this first test, which is a dozen comparisons.
    names.binary_search(&key).is_ok()
        && property(class_name, key)
            .is_some_and(|(_, property)| property.scriptable() && property.category != Category::Class)
}

/// Methods in Studio's API dump that a real 0.751 client does not have: its
/// ReflectionService:GetMethodsOfClass("DataModel") lists 77 methods without
/// them, and reading one fails like any unknown name, at identity 8 and 2
/// (`GetObjectsAsync is not a valid member of DataModel "Ugc"`; read on a real
/// 0.751 client, 23 Dec 2026). game.GetObjects is still the executor's own
/// (source_helpers). (class, method), sorted.
const STUDIO_ONLY_METHODS: &[(&str, &str)] = &[
    ("DataModel", "GetObjects"),
    ("DataModel", "GetObjectsAllOrNone"),
    ("DataModel", "GetObjectsAsync"),
    ("DataModel", "GetObjectsList"),
    ("DataModel", "InsertObjectsAndJoinIfLegacyAsync"),
    ("DataModel", "SetFastFlagForTesting"),
    ("DataModel", "SetFastIntForTesting"),
    ("DataModel", "SetFastStringForTesting"),
    ("DataModel", "SetPlaceId"),
    ("DataModel", "SetUniverseId"),
];

/// Whether `owner`'s method `key` exists only in Studio (see STUDIO_ONLY_METHODS).
fn studio_only_method(owner: &str, key: &str) -> bool {
    STUDIO_ONLY_METHODS.binary_search(&(owner, key)).is_ok()
}

/// What indexing `instance[key]` gives after the world had nothing for it. Returns the
/// original error when Roblox's API has no such member either.
pub(super) fn member_fallback(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    key: &str,
    original: mlua::Error,
) -> mlua::Result<Value> {
    // Only "the world has no value" is answered here; a refused read stays refused.
    if !world::unavailable_in_snapshot(&original) {
        return Err(original);
    }
    let Some(class_name) = ctx.borrow().nodes.class_name(id).map(str::to_owned) else {
        return Err(original);
    };
    // Nor their lower-case spellings, which would name them below.
    let mut upper = key.to_owned();
    if let Some(first) = upper.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    if lineage(&class_name).any(|class| studio_only_method(class.name, &upper)) {
        return Err(world::not_a_member_error(ctx, id, key));
    }
    // Roblox (checked) also answers a secured method's lower-case alias
    // (`getDebugId`), naming the real method in its error.
    if has_method(&class_name, key) || method_capability(&class_name, key).is_some() {
        // One function per member, as Roblox hands out (`a.F == a.F`).
        let cache_key = format!("{class_name}\0{key}");
        let cache = stand_in_cache(lua)?;
        if let Some(f) = cache.raw_get::<Option<mlua::Function>>(cache_key.as_str())? {
            return Ok(Value::Function(f));
        }
        let message = format!("{key} is not available for {class_name} in this client");
        let (class_owned, key_owned) = (class_name.clone(), key.to_owned());
        let stand_in = lua.create_function(move |lua, args: MultiValue| -> mlua::Result<()> {
            check_method_capability(lua, &class_owned, &key_owned)?;
            // Roblox's argument casts come first (ApplyDescription(nil) is
            // "Argument 1 missing or nil" there too).
            if let Some(spec) = super::method_params::spec(&class_owned, &key_owned) {
                spec.apply(lua, args.into_iter().skip(1).collect())?;
            }
            Err(error(message.clone()))
        })?;
        stand_ins(lua)?.raw_set(stand_in.clone(), true)?;
        cache.raw_set(cache_key, stand_in.clone())?;
        return Ok(Value::Function(stand_in));
    }
    // A property scripts cannot read stays unreadable here; gethiddenproperty is its door.
    let Some((_, declared)) = property(&class_name, key) else {
        return Err(original);
    };
    if !declared.scriptable() {
        // setscriptable opened it on this instance: it reads as gethiddenproperty does.
        if super::instance_helpers::made_scriptable(lua, ctx, id, key) {
            return super::instance_helpers::opened_property_value(lua, ctx, id, key);
        }
        return Err(original);
    }
    if declared.type_name == "SecurityCapabilities" {
        return empty_capabilities(lua);
    }
    match unheld_property_value(ctx, id, key) {
        Some(value) => world::value_from_json(lua, ctx, &value),
        None => Err(original),
    }
}

/// What a script reads for a scriptable property of a live instance Rove holds no
/// value for. A real 0.751 client never fails such a read (every property of a live
/// instance has a value): the default of an instance that holds all it was sent,
/// else the class default as the best answer there is (for one still arriving, a
/// value that exists only while a session runs, state the client works out itself),
/// else the empty value of its type. A BrickColor view reads as its colour.
pub(super) fn unheld_property_value(ctx: &WorldRef, id: &str, key: &str) -> Option<Json> {
    let class_name = ctx.borrow().nodes.class_name(id)?.to_owned();
    let (_, declared) = property(&class_name, key)?;
    if !declared.scriptable() {
        return None;
    }
    if let Some(twin) = brick_color_twin(&class_name, key) {
        let color = world::get_property(ctx, id, twin)
            .ok()
            .or_else(|| unheld_property_value(ctx, id, twin))?;
        return super::sequences::closest_brick_json(&color).ok();
    }
    missing_property_value(ctx, id, key)
        .or_else(|| world::constructor_default(&class_name, key).ok().map(|(value, _)| value))
        .or_else(|| unknown_value(&class_name, key, &declared))
}

/// The class default of a property, else the empty value of its type.
fn unknown_value(class_name: &str, key: &str, property: &Property) -> Option<Json> {
    property
        .default_value()
        .or_else(|| inherited_default(owner_of(class_name, key)?, key))
        .or_else(|| empty_value(property))
        .or_else(|| neutral_value(property))
}

/// Stand-ins by "class\0member", so repeated lookups return the same function.
fn stand_in_cache(lua: &Lua) -> mlua::Result<Table> {
    const KEY: &str = "__rove_method_stand_in_cache";
    if let Ok(table) = lua.named_registry_value::<Table>(KEY) {
        return Ok(table);
    }
    let table = lua.create_table()?;
    lua.set_named_registry_value(KEY, table.clone())?;
    Ok(table)
}

/// The stand-ins handed out so far, held weakly so they are collected with their users.
fn stand_ins(lua: &Lua) -> mlua::Result<Table> {
    const KEY: &str = "__rove_method_stand_ins";
    if let Ok(table) = lua.named_registry_value::<Table>(KEY) {
        return Ok(table);
    }
    let table = lua.create_table()?;
    let meta = lua.create_table()?;
    meta.set("__mode", "k")?;
    table.set_metatable(Some(meta))?;
    lua.set_named_registry_value(KEY, table.clone())?;
    Ok(table)
}

/// Whether a function is a stand-in for a method the engine does not implement. Engine
/// code that looks a method up before choosing how to do something must ask this, because
/// the lookup itself no longer fails.
pub(super) fn is_stand_in(lua: &Lua, function: &mlua::Function) -> bool {
    stand_ins(lua)
        .and_then(|table| table.raw_get::<Option<bool>>(function.clone()))
        .ok()
        .flatten()
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------------------
// SecurityCapabilities

/// An immutable set of `Enum.SecurityCapability` items, one bit per item value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SecurityCapabilities(u64);

impl SecurityCapabilities {
    fn all() -> Self {
        Self(
            enums::catalog_items(CAPABILITY_ENUM)
                .unwrap_or_default()
                .iter()
                .filter_map(|(_, value)| bit(*value))
                .fold(0, |set, bit| set | bit),
        )
    }

    fn named(name: &str) -> Self {
        Self(
            enums::catalog_items(CAPABILITY_ENUM)
                .unwrap_or_default()
                .iter()
                .find(|(item, _)| item == name)
                .and_then(|(_, value)| bit(*value))
                .unwrap_or(0),
        )
    }
}

fn bit(value: i32) -> Option<u64> {
    (0..64).contains(&value).then(|| 1u64 << value)
}

/// The set named by a call's arguments: capability items, or one other set.
fn capability_arguments(args: MultiValue, what: &str) -> mlua::Result<u64> {
    let mut set = 0;
    for value in args {
        let Value::UserData(item) = &value else {
            return Err(error(format!("{what} expects Enum.SecurityCapability items")));
        };
        if let Ok(other) = item.borrow::<SecurityCapabilities>() {
            set |= other.0;
        } else if enums::enum_item_matches(item, CAPABILITY_ENUM).unwrap_or(false) {
            set |= bit(enums::enum_item_value(item)?)
                .ok_or_else(|| error("unknown Enum.SecurityCapability item"))?;
        } else {
            return Err(error(format!("{what} expects Enum.SecurityCapability items")));
        }
    }
    Ok(set)
}

impl UserData for SecurityCapabilities {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_meta_field("__type", "SecurityCapabilities");
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("Add", |_, this, args: MultiValue| {
            Ok(Self(this.0 | capability_arguments(args, "SecurityCapabilities:Add")?))
        });
        methods.add_method("Remove", |_, this, args: MultiValue| {
            Ok(Self(this.0 & !capability_arguments(args, "SecurityCapabilities:Remove")?))
        });
        methods.add_method("Contains", |_, this, args: MultiValue| {
            let wanted = capability_arguments(args, "SecurityCapabilities:Contains")?;
            Ok(this.0 & wanted == wanted)
        });
        methods.add_meta_method(MetaMethod::Eq, |_, this, other: AnyUserData| {
            Ok(other
                .borrow::<SecurityCapabilities>()
                .map(|other| *this == *other)
                .unwrap_or(false))
        });
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| {
            let names: Vec<String> = enums::catalog_items(CAPABILITY_ENUM)
                .unwrap_or_default()
                .into_iter()
                .filter(|(_, value)| bit(*value).is_some_and(|bit| this.0 & bit != 0))
                .map(|(name, _)| name)
                .collect();
            Ok(names.join(" | "))
        });
        methods.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, (key, _): (Value, Value)| -> mlua::Result<()> {
                Err(error(format!("SecurityCapabilities values are immutable ({key:?})")))
            },
        );
    }
}

/// An empty `SecurityCapabilities`, Roblox's default for `Instance.Capabilities`.
pub(super) fn empty_capabilities(lua: &Lua) -> mlua::Result<Value> {
    lua.create_userdata(SecurityCapabilities::default()).map(Value::UserData)
}

/// A received `Capabilities` value as scripts see it. Servers send the set as its
/// bare bit mask (an empty set is the number 0); a real client still reads a
/// `SecurityCapabilities` value (`typeof` "SecurityCapabilities", read on a real
/// 0.751 client, 23 Dec 2026, for Workspace, StarterGui, TeleportService...).
/// `None` when the stored value is not a bit mask.
pub(super) fn capabilities_from_mask(lua: &Lua, stored: &Json) -> Option<mlua::Result<Value>> {
    let mask = stored.as_u64().or_else(|| {
        stored.as_f64().filter(|n| n.fract() == 0.0 && *n >= 0.0 && *n <= u64::MAX as f64).map(|n| n as u64)
    })?;
    Some(lua.create_userdata(SecurityCapabilities(mask)).map(Value::UserData))
}

/// `Instance.Capabilities` on an instance that holds a received bit mask.
fn capabilities_getter(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<Value>> {
    match world::stored_property(ctx, id, "Capabilities") {
        Some(stored) => capabilities_from_mask(lua, &stored).transpose(),
        None => Ok(None),
    }
}

// ---------------------------------------------------------------------------------------
// ReflectionService

struct Filter {
    is_a: Option<String>,
    exclude_inherited: bool,
}

fn filter(value: Option<&Value>, method: &str) -> mlua::Result<Filter> {
    let table = match value {
        None | Some(Value::Nil) => {
            return Ok(Filter {
                is_a: None,
                exclude_inherited: false,
            })
        }
        Some(Value::Table(table)) => table,
        Some(_) => return Err(error(format!("{method} filter must be a table"))),
    };
    // `Security` widens what a script may see. Scripts here already see every member, so
    // it is checked for its type and otherwise has nothing to add.
    match table.get::<Value>("Security")? {
        Value::Nil => {}
        Value::UserData(set) if set.is::<SecurityCapabilities>() => {}
        _ => return Err(error(format!("{method} filter Security must be SecurityCapabilities"))),
    }
    Ok(Filter {
        is_a: table.get::<Option<String>>("IsA")?,
        exclude_inherited: table.get::<Option<bool>>("ExcludeInherited")?.unwrap_or(false),
    })
}

fn class_name_argument(value: Option<&Value>, method: &str) -> mlua::Result<String> {
    match value {
        Some(Value::String(name)) => Ok(name.to_str()?.to_string()),
        _ => Err(error(format!("{method} expects a class name"))),
    }
}

/// The capabilities that open a member guarded at `level`; `None` when nothing does.
fn permit(lua: &Lua, level: u8) -> mlua::Result<Option<AnyUserData>> {
    let set = match level {
        0 => SecurityCapabilities::default(),
        1 => SecurityCapabilities::named("Plugin"),
        2 => SecurityCapabilities::named("LocalUser"),
        3 => SecurityCapabilities::named("RobloxScript"),
        4 => SecurityCapabilities::named("RobloxEngine"),
        6 => SecurityCapabilities::named("WritePlayer"),
        7 => SecurityCapabilities::named("InternalTest"),
        _ => return Ok(None),
    };
    lua.create_userdata(set).map(Some)
}

fn reflected_class(lua: &Lua, class: Class) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("Name", class.name)?;
    // Every class of the API can be written to a file; what a file keeps of it is
    // decided property by property.
    table.set("Serialized", true)?;
    if !class.parent.is_empty() {
        table.set("Superclass", class.parent)?;
    }
    let subclasses = lua.create_table()?;
    for child in classes().iter().filter(|child| child.parent == class.name) {
        subclasses.push(child.name)?;
    }
    table.set("Subclasses", subclasses)?;
    let permits = lua.create_table()?;
    let open = lua.create_userdata(SecurityCapabilities::default())?;
    if class.is_service() {
        permits.set("GetService", open.clone())?;
    }
    if class.creatable() {
        permits.set("New", open)?;
    }
    table.set("Permits", permits)?;
    Ok(table)
}

/// The engine's own name for a type, where it differs from the name scripts see.
fn engine_type(type_name: &str) -> &str {
    match type_name {
        "CFrame" => "CoordinateFrame",
        "Rect" => "Rect2D",
        "Vector3int16" => "Vector3Int16",
        "Vector2int16" => "Vector2Int16",
        "Region3int16" => "Region3Int16",
        other => other,
    }
}

fn reflected_property(lua: &Lua, owner: Class, property: Property) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("Name", property.name)?;
    table.set("Owner", owner.name)?;
    table.set("Serialized", property.serialized())?;
    let kind = lua.create_table()?;
    match property.category {
        Category::Enum => {
            kind.set("Category", "Enum")?;
            kind.set("EngineType", "Enum")?;
            kind.set("EnumType", property.type_name)?;
        }
        Category::Class => {
            kind.set("Category", "Class")?;
            kind.set("EngineType", "RefType")?;
            kind.set("InstanceType", property.type_name)?;
        }
        Category::Primitive | Category::DataType => {
            let category = if property.category == Category::Primitive {
                "Primitive"
            } else {
                "DataType"
            };
            kind.set("Category", category)?;
            kind.set("EngineType", engine_type(property.type_name))?;
        }
    }
    table.set("Type", kind)?;
    // A property scripts cannot reach has no permits at all.
    let permits = lua.create_table()?;
    if property.scriptable() {
        if let Some(read) = permit(lua, property.read)? {
            permits.set("Read", read.clone())?;
            permits.set("ReadParallel", read)?;
        }
        if !property.read_only() {
            if let Some(write) = permit(lua, property.write)? {
                permits.set("Write", write.clone())?;
                permits.set("WriteParallel", write)?;
            }
        }
    }
    table.set("Permits", permits)?;
    Ok(table)
}

fn receiver(ctx: &WorldRef, id: &str, method: &str) -> mlua::Result<()> {
    let world = ctx.borrow();
    if world.nodes.class_name(id) != Some("ReflectionService") || !world.nodes.is_live(id) {
        return Err(error(format!("{method} requires ReflectionService")));
    }
    Ok(())
}

fn get_class(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    receiver(ctx, id, "GetClass")?;
    let args: Vec<Value> = args.into_iter().collect();
    let name = class_name_argument(args.first(), "GetClass")?;
    let filter = filter(args.get(1), "GetClass")?;
    let found = class(&name).filter(|class| match &filter.is_a {
        Some(ancestor) => lineage(class.name).any(|class| class.name == ancestor),
        None => true,
    });
    Ok(MultiValue::from_vec(vec![match found {
        Some(class) => Value::Table(reflected_class(lua, class)?),
        None => Value::Nil,
    }]))
}

fn get_classes(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    receiver(ctx, id, "GetClasses")?;
    let args: Vec<Value> = args.into_iter().collect();
    let filter = filter(args.first(), "GetClasses")?;
    let list = lua.create_table()?;
    for class in classes() {
        if let Some(ancestor) = &filter.is_a {
            if !lineage(class.name).any(|class| class.name == ancestor) {
                continue;
            }
        }
        list.push(reflected_class(lua, *class)?)?;
    }
    Ok(MultiValue::from_vec(vec![Value::Table(list)]))
}

fn get_properties(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    receiver(ctx, id, "GetPropertiesOfClass")?;
    let args: Vec<Value> = args.into_iter().collect();
    let name = class_name_argument(args.first(), "GetPropertiesOfClass")?;
    let filter = filter(args.get(1), "GetPropertiesOfClass")?;
    if class(&name).is_none() {
        return Ok(MultiValue::from_vec(vec![Value::Nil]));
    }
    let list = lua.create_table()?;
    for owner in lineage(&name) {
        for property in owner.properties() {
            list.push(reflected_property(lua, owner, property)?)?;
        }
        if filter.exclude_inherited {
            break;
        }
    }
    Ok(MultiValue::from_vec(vec![Value::Table(list)]))
}

pub(super) fn install(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    for (method, events) in [("GetMethodsOfClass",false),("GetEventsOfClass",true)] {
        world::register_method_closure(ctx,"ReflectionService",method,move |lua,ctx,id,args| {
            receiver(ctx,id,method)?;
            signatures::list(lua,args,method,events)
        });
    }
    world::register_method(ctx, "ReflectionService", "GetClass", get_class);
    world::register_method(ctx, "ReflectionService", "GetClasses", get_classes);
    world::register_method(ctx, "ReflectionService", "GetPropertiesOfClass", get_properties);
    world::register_getter(ctx, "Capabilities", capabilities_getter);
    // `inst.Capabilities = SecurityCapabilities.new(...)` is stored as its bit mask, as
    // a server sends it (real 0.751 client: the write is taken and reads back; nil
    // fails as "SecurityCapabilities expected, got nil").
    world::register_setter(ctx, "Capabilities", |lua, ctx, id, value| {
        let Value::UserData(set) = &value else {
            return Ok(false);
        };
        let Ok(mask) = set.borrow::<SecurityCapabilities>().map(|set| set.0) else {
            return Ok(false);
        };
        world::set_property(lua, ctx, id, "Capabilities", serde_json::json!(mask))?;
        Ok(true)
    });

    let constructors = lua.create_table()?;
    constructors.set(
        "new",
        lua.create_function(|_, args: MultiValue| {
            Ok(SecurityCapabilities(capability_arguments(
                args,
                "SecurityCapabilities.new",
            )?))
        })?,
    )?;
    // A script run here is not held to a capability set, so its own set is all of them.
    constructors.set(
        "fromCurrent",
        lua.create_function(|_, ()| Ok(SecurityCapabilities::all()))?,
    )?;
    constructors.set_readonly(true);
    lua.globals().set("SecurityCapabilities", constructors)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_describes_classes_properties_and_methods() {
        let part = class("Part").unwrap();
        assert_eq!(part.parent, "FormFactorPart");
        assert!(part.creatable() && !part.is_service());
        let workspace = class("Workspace").unwrap();
        assert!(workspace.is_service() && !workspace.creatable());
        assert!(class("NotAClass").is_none());

        // Inherited members resolve through the class chain.
        let (owner, anchored) = property("MeshPart", "Anchored").unwrap();
        assert_eq!(owner.name, "BasePart");
        assert_eq!((anchored.type_name, anchored.category), ("bool", Category::Primitive));
        assert!(anchored.serialized() && anchored.scriptable());
        let (_, material) = property("Part", "Material").unwrap();
        assert_eq!((material.type_name, material.category), ("Material", Category::Enum));
        let (_, primary) = property("Model", "PrimaryPart").unwrap();
        assert_eq!((primary.type_name, primary.category), ("BasePart", Category::Class));
        // Saved but out of a script's reach, and replicated but never saved.
        let (_, attributes) = property("Part", "AttributesSerialize").unwrap();
        assert!(attributes.serialized() && !attributes.scriptable());
        assert!(!property("Part", "AttributesReplicate").unwrap().1.serialized());
        assert!(property("Part", "NotAProperty").is_none());

        assert!(has_method("Part", "GetMass") && has_method("Part", "Destroy"));
        assert!(has_method("AssetService", "GetGamePlacesAsync"));
        assert!(!has_method("Part", "GetGamePlacesAsync") && !has_method("NotAClass", "Destroy"));
    }

    #[test]
    fn studio_only_methods_are_sorted_api_methods() {
        // studio_only_method binary-searches the list.
        assert!(STUDIO_ONLY_METHODS.windows(2).all(|pair| pair[0] < pair[1]));
        for (class, method) in STUDIO_ONLY_METHODS {
            assert!(has_method(class, method), "{class}.{method}");
            assert!(studio_only_method(class, method));
        }
        assert!(!studio_only_method("DataModel", "GetJobsInfo"));
    }

    #[test]
    fn only_types_with_one_empty_value_have_a_missing_value() {
        let empty = |class: &str, key: &str| empty_value(&property(class, key).unwrap().1);
        assert_eq!(empty("Weld", "Part0"), Some(Json::Null));
        assert_eq!(empty("Decal", "Texture"), Some(json!("")));
        assert_eq!(empty("Decal", "TextureContent"), Some(json!({"$content":{"source_type":0}})));
        assert!(empty("Attachment", "CFrame").unwrap().get("$cframe").is_some());
        assert_eq!(empty("Model", "WorldPivotData"), Some(Json::Null));
        // A saved property scripts cannot read keeps Roblox's default with it.
        let default = |class: &str, key: &str| property(class, key).unwrap().1.default_value();
        assert_eq!(default("Model", "ScaleFactor"), Some(json!(1.0)));
        assert_eq!(default("Model", "NeedsPivotMigration"), Some(json!(false)));
        assert_eq!(default("PartOperation", "InitialSize"), Some(json!({"$vector3":[1.0, 1.0, 1.0]})));
        assert_eq!(
            default("Part", "shape"),
            Some(json!({"$enum":{"type":"PartType","name":"Block","value":1}}))
        );
        assert_eq!(default("Part", "Anchored"), None);
        // An address reads as Content or as asset-id text, whichever the property declares.
        let content = json!({"$content":{"source_type":1,"uri_hex":"72627861737365746964".to_owned() + "3a2f2f31"}});
        assert_eq!(as_content(json!("rbxassetid://1")), content);
        assert_eq!(as_content(json!("")), json!({"$content":{"source_type":0}}));
        assert_eq!(as_address(content.clone()), json!("rbxassetid://1"));
        assert_eq!(as_address(json!({"$content":{"source_type":0}})), json!(""));
        assert_eq!(as_address(json!("rbxassetid://2")), json!("rbxassetid://2"));
        assert!(no_address(&json!("")) && no_address(&json!({"$content":{"source_type":0}})));
        assert!(!no_address(&content) && !no_address(&json!("rbxassetid://1")));
        // Both names of a pair know each other; other properties have no twin.
        assert_eq!(property("ImageLabel", "Image").unwrap().1.twin, Some("ImageContent"));
        assert_eq!(property("ImageLabel", "ImageContent").unwrap().1.twin, Some("Image"));
        assert_eq!(property("Sound", "AudioContent").unwrap().1.twin, Some("SoundId"));
        assert_eq!(property("MeshPart", "MeshId").unwrap().1.twin, Some("MeshContent"));
        assert_eq!(property("Part", "Name").unwrap().1.twin, None);
        assert!(address_name("Image") && address_name("MeshContent") && address_name("SoundId"));
        assert!(!address_name("Name") && !address_name("Text"));
        // A property is found before a child of the same name, unless it refers to an object.
        assert!(shadows_child("Workspace", "Wind") && shadows_child("Part", "Transparency"));
        assert!(!shadows_child("Workspace", "Terrain") && !shadows_child("Model", "PrimaryPart"));
        assert!(!shadows_child("Workspace", "SomeChild") && !shadows_child("Part", "size"));
        // A number, a boolean, an enum or a size is different for every property.
        for (class, key) in [
            ("Model", "ScaleFactor"),
            ("Part", "CanCollide"),
            ("Part", "Material"),
            ("Part", "Size"),
            ("Part", "Color"),
        ] {
            assert_eq!(empty(class, key), None, "{class}.{key}");
        }
    }
}

/// Creatable, non-service classes and every property a game script may read on
/// each (inherited ones included), for read sweeps in tests.
#[cfg(test)]
pub(super) fn scriptable_properties_by_class() -> Vec<(&'static str, Vec<&'static str>)> {
    scriptable_properties_where(|class| class.creatable() && !class.is_service())
}

/// Services and every property a game script may read on each, for read sweeps
/// in tests.
#[cfg(test)]
pub(super) fn scriptable_properties_by_service() -> Vec<(&'static str, Vec<&'static str>)> {
    scriptable_properties_where(Class::is_service)
}

#[cfg(test)]
fn scriptable_properties_where(keep: impl Fn(&Class) -> bool) -> Vec<(&'static str, Vec<&'static str>)> {
    classes()
        .iter()
        .filter(|class| keep(class))
        .map(|class| {
            let mut names: Vec<&'static str> = lineage(class.name)
                .flat_map(|c| c.properties().collect::<Vec<_>>())
                // What a game script may read: no capability needed.
                .filter(|p| p.scriptable() && !p.write_only() && level_capability(p.read).is_none())
                .map(|p| p.name)
                .collect();
            names.sort_unstable();
            names.dedup();
            (class.name, names)
        })
        .collect()
}
