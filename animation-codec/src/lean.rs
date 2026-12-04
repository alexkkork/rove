//! A binary KeyframeSequence reader that keeps only what the codec reads.
//!
//! rbx_binary builds every property of every instance (about 1.3 KB a Pose),
//! and its first use starts the global string interner and the reflection
//! database (about 11 MB that stay for the life of the process). A 1 MB
//! animation took about 55 MB as a WeakDom. This reader follows rbx_binary's
//! deserializer step by step but stores names, the tree and the properties
//! the codec asks for (about 0.3 KB a Pose).
//!
//! It accepts a subset of what rbx_binary accepts and reads the same values
//! from it: whatever it is not certain about (a property type or class it does
//! not know, a value rbx_binary would reject, panic on or convert) returns
//! `None`, and the caller decodes the asset with rbx_binary as before.
use rbx_dom_weak::types::{CFrame, Matrix3, Variant, VariantType, Vector3};
use std::collections::HashMap;

/// Canonical property names the codec reads. Others are checked and skipped.
const NEEDED: [&str; 18] = [
    "CFrame",
    "Weight",
    "MaskWeight",
    "EasingStyle",
    "EasingDirection",
    "Time",
    "Loop",
    "Priority",
    "AuthoredHipHeight",
    "Value",
    "label",
    "name",
    "parent",
    "preTransform",
    "postTransform",
    "transform",
    "ValuesAndTimes",
    "RotationOrder",
];

/// A property value as the codec sees it.
pub(crate) enum PropRef<'a> {
    Missing,
    F32(f32),
    F64(f64),
    Enum(u32),
    Bool(bool),
    Str(&'a str),
    Bin(&'a [u8]),
    CFrame(&'a CFrame),
    /// Present, of a type the codec rejects wherever it reads it.
    Other,
}

pub(crate) enum Prop {
    F32(f32),
    F64(f64),
    Enum(u32),
    Bool(bool),
    Str(Box<str>),
    Bin(Box<[u8]>),
    CFrame(CFrame),
    Other,
}

/// Where a node's properties live.
pub(crate) enum Props<'a> {
    Weak(&'a rbx_dom_weak::UstrMap<Variant>),
    Lean(&'a [(u8, Prop)]),
}
impl<'a> Props<'a> {
    pub(crate) fn get(&self, key: &str) -> PropRef<'a> {
        match self {
            Props::Weak(map) => match map.get(&key.into()) {
                None => PropRef::Missing,
                Some(Variant::Float32(v)) => PropRef::F32(*v),
                Some(Variant::Float64(v)) => PropRef::F64(*v),
                Some(Variant::Enum(v)) => PropRef::Enum(v.to_u32()),
                Some(Variant::EnumItem(v)) => PropRef::Enum(v.value),
                Some(Variant::Bool(v)) => PropRef::Bool(*v),
                Some(Variant::String(v)) => PropRef::Str(v),
                Some(Variant::BinaryString(v)) => PropRef::Bin(v.as_ref()),
                Some(Variant::CFrame(v)) => PropRef::CFrame(v),
                Some(_) => PropRef::Other,
            },
            Props::Lean(props) => {
                debug_assert!(NEEDED.contains(&key), "{key} is not kept by the lean reader");
                let Some(index) = NEEDED.iter().position(|k| *k == key) else {
                    return PropRef::Missing;
                };
                match props.iter().find(|(k, _)| *k as usize == index) {
                    None => PropRef::Missing,
                    Some((_, Prop::F32(v))) => PropRef::F32(*v),
                    Some((_, Prop::F64(v))) => PropRef::F64(*v),
                    Some((_, Prop::Enum(v))) => PropRef::Enum(*v),
                    Some((_, Prop::Bool(v))) => PropRef::Bool(*v),
                    Some((_, Prop::Str(v))) => PropRef::Str(v),
                    Some((_, Prop::Bin(v))) => PropRef::Bin(v),
                    Some((_, Prop::CFrame(v))) => PropRef::CFrame(v),
                    Some((_, Prop::Other)) => PropRef::Other,
                }
            }
        }
    }
}

/// One instance, borrowed from either tree.
pub(crate) struct Node<'a, Id> {
    pub class: &'a str,
    pub name: &'a str,
    pub children: &'a [Id],
    pub props: Props<'a>,
}

/// The decoded instance tree the codec walks: a WeakDom or a lean `Tree`.
pub(crate) trait Dom {
    type Id: Copy;
    fn roots(&self) -> &[Self::Id];
    fn get(&self, id: Self::Id) -> Option<Node<'_, Self::Id>>;
}
impl Dom for rbx_dom_weak::WeakDom {
    type Id = rbx_dom_weak::types::Ref;
    fn roots(&self) -> &[Self::Id] {
        self.root().children()
    }
    fn get(&self, id: Self::Id) -> Option<Node<'_, Self::Id>> {
        self.get_by_ref(id).map(weak)
    }
}
fn weak(i: &rbx_dom_weak::Instance) -> Node<'_, rbx_dom_weak::types::Ref> {
    Node { class: i.class.as_str(), name: &i.name, children: i.children(), props: Props::Weak(&i.properties) }
}

pub(crate) struct Tree {
    classes: Vec<Box<str>>,
    nodes: Vec<LeanNode>,
    roots: Vec<u32>,
}
struct LeanNode {
    class: u32,
    name: Box<str>,
    children: Vec<u32>,
    props: Vec<(u8, Prop)>,
}
impl Dom for Tree {
    type Id = u32;
    fn roots(&self) -> &[u32] {
        &self.roots
    }
    fn get(&self, id: u32) -> Option<Node<'_, u32>> {
        self.nodes.get(id as usize).map(|n| Node {
            class: &self.classes[n.class as usize],
            name: &n.name,
            children: &n.children,
            props: Props::Lean(&n.props),
        })
    }
}

// ---- Reflection data -------------------------------------------------------
//
// rbx_binary maps each serialized property to a canonical name and type through
// the reflection database. Loading that database (and the interner it needs) is
// what this reader avoids, so the classes animation assets contain carry their
// lineage's entries here; `reflection_table_matches_database` checks every entry
// against the database rbx_binary uses. A class not listed falls back.

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Kind {
    Serializes,
    DoesNotSerialize,
    SerializesAs(&'static str),
    Alias(&'static str),
}
pub(crate) struct ClassInfo {
    pub name: &'static str,
    pub superclass: Option<&'static str>,
    pub properties: &'static [(&'static str, VariantType, Kind)],
}
use Kind::*;
use VariantType as T;
pub(crate) const CLASSES: &[ClassInfo] = &[
    ClassInfo {
        name: "Object",
        superclass: None,
        properties: &[
            ("ClassName", T::String, DoesNotSerialize),
            ("className", T::String, Alias("ClassName")),
        ],
    },
    ClassInfo {
        name: "Instance",
        superclass: Some("Object"),
        properties: &[
            ("Archivable", T::Bool, SerializesAs("archivable")),
            ("Attributes", T::Attributes, SerializesAs("AttributesSerialize")),
            ("AttributesReplicate", T::String, DoesNotSerialize),
            ("AttributesSerialize", T::BinaryString, Alias("Attributes")),
            ("Capabilities", T::SecurityCapabilities, Serializes),
            ("DataCost", T::Int32, DoesNotSerialize),
            ("DefinesCapabilities", T::Bool, Alias("Sandboxed")),
            ("HistoryId", T::UniqueId, Serializes),
            ("IsInSandbox", T::Bool, DoesNotSerialize),
            ("Name", T::String, Serializes),
            ("Parent", T::Ref, DoesNotSerialize),
            ("PredictionMode", T::Enum, DoesNotSerialize),
            ("PropertyStatusStudio", T::Enum, DoesNotSerialize),
            ("RobloxLocked", T::Bool, DoesNotSerialize),
            ("Sandboxed", T::Bool, SerializesAs("DefinesCapabilities")),
            ("SerializedOverrides", T::BinaryString, Serializes),
            ("SourceAssetId", T::Int64, Serializes),
            ("Tags", T::Tags, Serializes),
            ("UniqueId", T::UniqueId, Serializes),
            ("archivable", T::Bool, Alias("Archivable")),
            ("numExpectedDirectChildren", T::Int32, DoesNotSerialize),
        ],
    },
    ClassInfo {
        name: "AnimationClip",
        superclass: Some("Instance"),
        properties: &[
            ("Guid", T::String, DoesNotSerialize),
            ("GuidBinaryString", T::BinaryString, Serializes),
            ("Length", T::Float32, DoesNotSerialize),
            ("Loop", T::Bool, Serializes),
            ("Priority", T::Enum, Serializes),
        ],
    },
    ClassInfo {
        name: "KeyframeSequence",
        superclass: Some("AnimationClip"),
        properties: &[("AuthoredHipHeight", T::Float32, Serializes)],
    },
    ClassInfo {
        name: "Keyframe",
        superclass: Some("Instance"),
        properties: &[("Time", T::Float32, Serializes)],
    },
    ClassInfo {
        name: "PoseBase",
        superclass: Some("Instance"),
        properties: &[
            ("EasingDirection", T::Enum, Serializes),
            ("EasingStyle", T::Enum, Serializes),
            ("Weight", T::Float32, Serializes),
        ],
    },
    ClassInfo {
        name: "Pose",
        superclass: Some("PoseBase"),
        properties: &[
            ("CFrame", T::CFrame, Serializes),
            ("MaskWeight", T::Float32, DoesNotSerialize),
        ],
    },
    ClassInfo {
        name: "NumberPose",
        superclass: Some("PoseBase"),
        properties: &[("Value", T::Float64, Serializes)],
    },
    ClassInfo {
        name: "KeyframeMarker",
        superclass: Some("Instance"),
        properties: &[("Value", T::String, Serializes)],
    },
    ClassInfo {
        name: "Folder",
        superclass: Some("Instance"),
        properties: &[
            ("IconTint", T::Color3, Serializes),
            ("ReplicatedGuiInsertionOrder", T::Int32, DoesNotSerialize),
        ],
    },
    ClassInfo {
        name: "CurveAnimation",
        superclass: Some("AnimationClip"),
        properties: &[],
    },
    ClassInfo { name: "Vector3Curve", superclass: Some("Instance"), properties: &[] },
    ClassInfo {
        name: "EulerRotationCurve",
        superclass: Some("Instance"),
        properties: &[("RotationOrder", T::Enum, Serializes)],
    },
    ClassInfo {
        name: "FloatCurve",
        superclass: Some("Instance"),
        properties: &[
            ("Length", T::Int32, DoesNotSerialize),
            ("ValuesAndTimes", T::BinaryString, Serializes),
        ],
    },
    ClassInfo {
        name: "RotationCurve",
        superclass: Some("Instance"),
        properties: &[
            ("Length", T::Int32, DoesNotSerialize),
            ("ValuesAndTimes", T::BinaryString, Serializes),
        ],
    },
    ClassInfo {
        name: "MarkerCurve",
        superclass: Some("Instance"),
        properties: &[
            ("Length", T::Int32, DoesNotSerialize),
            ("ValuesAndTimes", T::BinaryString, Serializes),
        ],
    },
    // Editors leave value objects in clips (Moon Animator's "Null" IntValue).
    ClassInfo { name: "ValueBase", superclass: Some("Instance"), properties: &[] },
    ClassInfo {
        name: "IntValue",
        superclass: Some("ValueBase"),
        properties: &[("Value", T::Int64, Serializes)],
    },
    ClassInfo {
        name: "StringValue",
        superclass: Some("ValueBase"),
        properties: &[("Value", T::String, Serializes)],
    },
    ClassInfo {
        name: "NumberValue",
        superclass: Some("ValueBase"),
        properties: &[("Value", T::Float64, Serializes)],
    },
    ClassInfo {
        name: "BoolValue",
        superclass: Some("ValueBase"),
        properties: &[("Value", T::Bool, Serializes)],
    },
    ClassInfo {
        name: "ObjectValue",
        superclass: Some("ValueBase"),
        properties: &[("Value", T::Ref, Serializes)],
    },
    ClassInfo {
        name: "AnimationRigData",
        superclass: Some("Instance"),
        properties: &[
            ("Generic", T::BinaryString, Serializes),
            ("label", T::BinaryString, Serializes),
            ("name", T::BinaryString, Serializes),
            ("parent", T::BinaryString, Serializes),
            ("postTransform", T::BinaryString, Serializes),
            ("preTransform", T::BinaryString, Serializes),
            ("transform", T::BinaryString, Serializes),
        ],
    },
];

fn class_info(name: &str) -> Option<&'static ClassInfo> {
    CLASSES.iter().find(|c| c.name == name)
}

/// What rbx_binary does with a property chunk (`find_canonical_property`).
enum Canonical {
    Skip,
    Prop { name: &'static str, ty: VariantType },
    /// Not in the database: kept under its own name with the binary type's
    /// default variant type.
    Unknown,
}
/// `None`: a case this reader leaves to rbx_binary.
fn canonical(class: &'static ClassInfo, prop: &str) -> Option<Canonical> {
    let mut current = class;
    loop {
        let find = |n: &str| current.properties.iter().find(|(p, _, _)| *p == n).copied();
        if let Some(entry) = find(prop) {
            let canonical = match entry.2 {
                // rbx_binary unwraps the target; an alias of an alias it
                // treats as unknown. Neither occurs in the table.
                Alias(target) => find(target).filter(|t| !matches!(t.2, Alias(_)))?,
                _ => entry,
            };
            if let SerializesAs(alias) = canonical.2 {
                // rbx_binary unwraps this lookup too.
                find(alias)?;
            }
            return Some(match canonical.2 {
                DoesNotSerialize => Canonical::Skip,
                _ => Canonical::Prop { name: canonical.0, ty: canonical.1 },
            });
        }
        match current.superclass {
            // Every listed class's lineage is listed.
            Some(parent) => current = class_info(parent)?,
            None => return Some(Canonical::Unknown),
        }
    }
}

// ---- Reading -----------------------------------------------------------------

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let bytes = self.data.get(self.at..end)?;
        self.at = end;
        Some(bytes)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    }
    fn f32(&mut self) -> Option<f32> {
        self.take(4).map(|b| f32::from_le_bytes(b.try_into().unwrap()))
    }
    fn f64(&mut self) -> Option<f64> {
        self.take(8).map(|b| f64::from_le_bytes(b.try_into().unwrap()))
    }
    /// A length-prefixed byte string. rbx_binary reads a short tail without
    /// complaint; this reader leaves that case to it.
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let len = self.u32()? as usize;
        self.take(len)
    }
    fn string(&mut self) -> Option<&'a str> {
        std::str::from_utf8(self.bytes()?).ok()
    }
    /// `len` interleaved big-endian 4-byte words.
    fn words(&mut self, len: usize) -> Option<impl Iterator<Item = u32> + 'a> {
        let bytes = self.take(len.checked_mul(4)?)?;
        Some((0..len).map(move |i| {
            u32::from_be_bytes([bytes[i], bytes[i + len], bytes[i + 2 * len], bytes[i + 3 * len]])
        }))
    }
    fn f32s(&mut self, len: usize) -> Option<impl Iterator<Item = f32> + 'a> {
        Some(self.words(len)?.map(|w| f32::from_bits(w.rotate_right(1))))
    }
    fn i32s(&mut self, len: usize) -> Option<impl Iterator<Item = i32> + 'a> {
        Some(self.words(len)?.map(|w| ((w >> 1) as i32) ^ -((w & 1) as i32)))
    }
    fn referents(&mut self, len: usize) -> Option<Vec<i32>> {
        let mut last = 0i32;
        Some(
            self.i32s(len)?
                .map(|r| {
                    last = last.wrapping_add(r);
                    last
                })
                .collect(),
        )
    }
}

struct TypeInfo {
    info: Option<&'static ClassInfo>,
    instances: std::ops::Range<usize>,
}
struct Building {
    nodes: Vec<LeanNode>,
    /// Children as file referents until `finish`.
    children: Vec<Vec<i32>>,
    classes: Vec<Box<str>>,
    types: HashMap<u32, TypeInfo>,
    by_ref: HashMap<i32, usize>,
    roots: Vec<i32>,
    /// Per shared string: whether it is UTF-8 (Tags may be stored there).
    shared: Vec<bool>,
}

/// Reads a binary model the way rbx_binary would, keeping the codec's
/// properties. `None` when the asset should be decoded with rbx_binary.
pub(crate) fn read(data: &[u8]) -> Option<Tree> {
    let mut input = Reader { data, at: 0 };
    if input.take(8)? != b"<roblox!" || input.take(6)? != b"\x89\xff\r\n\x1a\n" {
        return None;
    }
    if input.take(2)? != [0, 0] {
        return None;
    }
    let _types = input.u32()?;
    let _instances = input.u32()?;
    if input.take(8)? != [0; 8] {
        return None;
    }
    let mut state = Building {
        nodes: Vec::new(),
        children: Vec::new(),
        classes: Vec::new(),
        types: HashMap::new(),
        by_ref: HashMap::new(),
        roots: Vec::new(),
        shared: Vec::new(),
    };
    loop {
        let name: [u8; 4] = input.take(4)?.try_into().unwrap();
        let compressed = input.u32()? as usize;
        let len = input.u32()? as usize;
        if input.u32()? != 0 {
            return None; // rbx_binary panics on a nonzero reserved word.
        }
        let plain;
        let chunk: &[u8] = if compressed == 0 {
            input.take(len)?
        } else {
            let packed = input.take(compressed)?;
            if packed.len() < 4 {
                return None;
            }
            plain = if packed[..4] == [0x28, 0xb5, 0x2f, 0xfd] {
                zstd::bulk::decompress(packed, len).ok()?
            } else {
                lz4_flex::block::decompress(packed, len).ok()?
            };
            if plain.len() != len {
                return None;
            }
            &plain
        };
        let mut chunk = Reader { data: chunk, at: 0 };
        match &name {
            b"META" => {
                for _ in 0..chunk.u32()? {
                    chunk.string()?;
                    chunk.string()?;
                }
            }
            b"SSTR" => {
                if chunk.u32()? != 0 {
                    return None;
                }
                for _ in 0..chunk.u32()? {
                    chunk.take(16)?;
                    let value = chunk.bytes()?;
                    state.shared.push(std::str::from_utf8(value).is_ok());
                }
            }
            b"INST" => inst(&mut state, &mut chunk)?,
            b"PROP" => prop(&mut state, &mut chunk)?,
            b"PRNT" => {
                if chunk.u8()? != 0 {
                    return None;
                }
                let count = chunk.u32()? as usize;
                let subjects = chunk.referents(count)?;
                let parents = chunk.referents(count)?;
                for (subject, parent) in subjects.into_iter().zip(parents) {
                    if parent == -1 {
                        state.roots.push(subject);
                    } else {
                        // rbx_binary panics on an unknown parent.
                        let parent = *state.by_ref.get(&parent)?;
                        state.children[parent].push(subject);
                    }
                }
            }
            b"END\0" => break,
            _ => {}
        }
    }
    finish(state)
}

fn inst(state: &mut Building, chunk: &mut Reader) -> Option<()> {
    let type_id = chunk.u32()?;
    let class_name = chunk.string()?;
    let _format = chunk.u8()?;
    let count = chunk.u32()? as usize;
    let referents = chunk.referents(count)?;
    let class = state.classes.len() as u32;
    state.classes.push(class_name.into());
    let start = state.nodes.len();
    for referent in referents {
        if state.by_ref.insert(referent, state.nodes.len()).is_some() {
            return None;
        }
        state.nodes.push(LeanNode {
            class,
            name: class_name.into(),
            children: Vec::new(),
            props: Vec::new(),
        });
        state.children.push(Vec::new());
    }
    let info = TypeInfo {
        info: class_info(class_name),
        instances: start..state.nodes.len(),
    };
    if state.types.insert(type_id, info).is_some() {
        return None;
    }
    Some(())
}

fn prop(state: &mut Building, chunk: &mut Reader) -> Option<()> {
    let type_id = chunk.u32()?;
    let name = chunk.string()?;
    let info = state.types.get(&type_id)?;
    let (class, range) = (info.info, info.instances.clone());
    // A chunk without a type byte, or with a type rbx_binary does not know, is
    // ignored.
    let Some(binary) = chunk.u8() else { return Some(()) };
    if !matches!(binary, 0x01..=0x0e | 0x10 | 0x12..=0x1c | 0x1e..=0x22) {
        return Some(());
    }
    let n = range.len();
    if name == "Name" {
        for node in &mut state.nodes[range] {
            let bytes = chunk.bytes()?;
            node.name = String::from_utf8_lossy(bytes).into();
        }
        return Some(());
    }
    let (key, ty) = match canonical(class?, name)? {
        Canonical::Skip => return Some(()),
        Canonical::Prop { name, ty } => (name, ty),
        Canonical::Unknown => (
            name,
            match binary {
                0x01 => T::BinaryString,
                0x02 => T::Bool,
                0x03 => T::Int32,
                0x04 => T::Float32,
                0x05 => T::Float64,
                0x0c => T::Color3,
                0x0d => T::Vector2,
                0x0e => T::Vector3,
                0x10 => T::CFrame,
                0x12 => T::Enum,
                0x13 => T::Ref,
                0x1b => T::Int64,
                0x1c => T::SharedString,
                0x1f => T::UniqueId,
                0x21 => T::SecurityCapabilities,
                0x22 => T::Content,
                _ => return None,
            },
        ),
    };
    let slot = NEEDED.iter().position(|k| *k == key).map(|i| i as u8);
    let mut values: Vec<Prop> = Vec::new();
    let keep = slot.is_some();
    // Each arm reads exactly what rbx_binary reads for this (binary type,
    // canonical type) pair; a pair it rejects or that is not handled here
    // falls back.
    match (binary, ty) {
        (0x01, T::String) => {
            for _ in 0..n {
                let bytes = chunk.bytes()?;
                if keep {
                    values.push(Prop::Str(String::from_utf8_lossy(bytes).into()));
                }
            }
        }
        (0x01, T::BinaryString) => {
            for _ in 0..n {
                let bytes = chunk.bytes()?;
                if keep {
                    values.push(Prop::Bin(bytes.into()));
                }
            }
        }
        (0x01, T::ContentId | T::Tags) => {
            for _ in 0..n {
                std::str::from_utf8(chunk.bytes()?).ok()?;
            }
        }
        (0x01, T::Attributes) => {
            // rbx_binary parses these and keeps the raw bytes when parsing
            // fails, so they never fail a load; the codec does not read them.
            for _ in 0..n {
                chunk.bytes()?;
            }
        }
        (0x02, T::Bool) => {
            values.extend(chunk.take(n)?.iter().map(|b| Prop::Bool(*b != 0)));
        }
        (0x03, T::Int32 | T::Int64) | (0x13, T::Ref) => {
            chunk.take(n.checked_mul(4)?)?;
        }
        (0x04, T::Float32) => values.extend(chunk.f32s(n)?.map(Prop::F32)),
        (0x05, T::Float64) => {
            for _ in 0..n {
                values.push(Prop::F64(chunk.f64()?));
            }
        }
        (0x05, T::Float32) => values.extend(chunk.f32s(n)?.map(|v| Prop::F64(v.into()))),
        (0x0c, T::Color3) | (0x0e, T::Vector3) => {
            chunk.take(n.checked_mul(12)?)?;
        }
        (0x0d, T::Vector2) | (0x1b, T::Int64) | (0x21, T::SecurityCapabilities) => {
            chunk.take(n.checked_mul(8)?)?;
        }
        (0x1f, T::UniqueId) => {
            chunk.take(n.checked_mul(16)?)?;
        }
        (0x1c, T::SharedString | T::NetAssetRef | T::Tags) => {
            for index in chunk.words(n)? {
                let utf8 = *state.shared.get(index as usize)?;
                if ty == T::Tags && !utf8 {
                    return None;
                }
            }
        }
        (0x10, T::CFrame) => {
            let mut rotations = Vec::with_capacity(if keep { n } else { 0 });
            for _ in 0..n {
                let id = chunk.u8()?;
                let rotation = if id == 0 {
                    let mut m = [0f32; 9];
                    for v in &mut m {
                        *v = chunk.f32()?;
                    }
                    Matrix3::new(
                        Vector3::new(m[0], m[1], m[2]),
                        Vector3::new(m[3], m[4], m[5]),
                        Vector3::new(m[6], m[7], m[8]),
                    )
                } else {
                    Matrix3::from_basic_rotation_id(id).ok()?
                };
                if keep {
                    rotations.push(rotation);
                }
            }
            let x = chunk.f32s(n)?;
            let y = chunk.f32s(n)?;
            let z = chunk.f32s(n)?;
            if keep {
                values.extend(
                    x.zip(y)
                        .zip(z)
                        .zip(rotations)
                        .map(|(((x, y), z), r)| Prop::CFrame(CFrame::new(Vector3::new(x, y, z), r))),
                );
            }
        }
        (0x12, T::Enum) => values.extend(chunk.words(n)?.map(Prop::Enum)),
        (0x22, T::Content) => {
            // Per instance a kind (0 none, 1 the next URI from the end, 2 the
            // next object from the end), the URIs, the objects, then an
            // external count and data rbx_binary reads to the chunk's end.
            // It panics when a kind runs out of entries.
            let kinds: Vec<i32> = chunk.i32s(n)?.collect();
            let uris = chunk.u32()? as usize;
            for _ in 0..uris {
                chunk.string()?;
            }
            let objects = chunk.u32()? as usize;
            chunk.take(objects.checked_mul(4)?)?;
            let external = chunk.u32()? as usize;
            if external.checked_mul(4)? > chunk.data.len() - chunk.at {
                return None;
            }
            chunk.at = chunk.data.len();
            let (mut uri, mut object) = (0, 0);
            for kind in kinds {
                match kind {
                    0 => {}
                    1 => uri += 1,
                    2 => object += 1,
                    _ => return None,
                }
            }
            if uri > uris || object > objects {
                return None;
            }
        }
        _ => return None,
    }
    if let Some(slot) = slot {
        // Types the codec does not read are kept as present but unreadable.
        values.resize_with(n, || Prop::Other);
        for (node, value) in state.nodes[range].iter_mut().zip(values) {
            // A later chunk for the same property replaces the earlier value.
            match node.props.iter_mut().find(|(k, _)| *k == slot) {
                Some(entry) => entry.1 = value,
                None => node.props.push((slot, value)),
            }
        }
    }
    Some(())
}

/// rbx_binary inserts instances breadth first from the roots, each parent's
/// children in file order; it panics on a referent reached twice or unknown.
fn finish(mut state: Building) -> Option<Tree> {
    let mut queue = std::collections::VecDeque::new();
    let mut roots = Vec::with_capacity(state.roots.len());
    for referent in std::mem::take(&mut state.roots) {
        let index = state.by_ref.remove(&referent)?;
        roots.push(index as u32);
        queue.push_back(index);
    }
    while let Some(index) = queue.pop_front() {
        let refs = std::mem::take(&mut state.children[index]);
        let mut children = Vec::with_capacity(refs.len());
        for referent in refs {
            let child = state.by_ref.remove(&referent)?;
            children.push(child as u32);
            queue.push_back(child);
        }
        state.nodes[index].children = children;
    }
    Some(Tree { classes: state.classes, nodes: state.nodes, roots })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rbx_reflection::{PropertyKind, PropertySerialization};

    /// The table above must say what the database rbx_binary uses says.
    #[test]
    fn reflection_table_matches_database() {
        let db = rbx_reflection_database::get().unwrap();
        for class in CLASSES {
            let described = db.classes.get(class.name).unwrap_or_else(|| panic!("{}", class.name));
            assert_eq!(described.superclass, class.superclass, "{}", class.name);
            assert_eq!(described.properties.len(), class.properties.len(), "{}", class.name);
            for (name, ty, kind) in class.properties {
                let p = described.properties.get(name).unwrap_or_else(|| panic!("{}.{name}", class.name));
                assert_eq!(p.data_type.ty(), *ty, "{}.{name}", class.name);
                let expected = match &p.kind {
                    PropertyKind::Canonical { serialization } => match serialization {
                        PropertySerialization::Serializes => Serializes,
                        PropertySerialization::DoesNotSerialize => DoesNotSerialize,
                        PropertySerialization::SerializesAs(n) => {
                            assert_eq!(kind, &SerializesAs(n));
                            continue;
                        }
                        other => panic!("{}.{name}: {other:?}", class.name),
                    },
                    PropertyKind::Alias { alias_for } => {
                        assert_eq!(kind, &Alias(alias_for));
                        continue;
                    }
                    other => panic!("{}.{name}: {other:?}", class.name),
                };
                assert_eq!(*kind, expected, "{}.{name}", class.name);
            }
        }
    }
}

// ---- XML ---------------------------------------------------------------------
//
// Old assets (the default Animate set among them) are XML. rbx_xml builds a
// WeakDom with the same interner and database; this follows its default
// decoding (properties without a canonical descriptor are read and dropped,
// `Name` becomes the instance name) for the value types those assets use, and
// leaves every other construct to rbx_xml.

type XmlEvent = xml::reader::XmlEvent;

/// rbx_xml's event reader: comments ignored, whitespace events skipped.
struct XmlReader<'a> {
    reader: xml::EventReader<&'a [u8]>,
    peeked: Option<XmlEvent>,
}
impl<'a> XmlReader<'a> {
    fn next(&mut self) -> Option<XmlEvent> {
        if let Some(event) = self.peeked.take() {
            return Some(event);
        }
        loop {
            match self.reader.next().ok()? {
                XmlEvent::Whitespace(_) => continue,
                event => return Some(event),
            }
        }
    }
    fn peek(&mut self) -> Option<&XmlEvent> {
        if self.peeked.is_none() {
            self.peeked = Some(self.next()?);
        }
        self.peeked.as_ref()
    }
    fn start(&mut self, expected: &str) -> Option<Vec<xml::attribute::OwnedAttribute>> {
        match self.next()? {
            XmlEvent::StartElement { name, attributes, .. } if name.local_name == expected => Some(attributes),
            _ => None,
        }
    }
    fn end(&mut self, expected: &str) -> Option<()> {
        match self.next()? {
            XmlEvent::EndElement { name } if name.local_name == expected => Some(()),
            _ => None,
        }
    }
    /// Consecutive text and CDATA, as `read_characters`.
    fn characters(&mut self) -> Option<String> {
        let mut text = String::new();
        while let Some(XmlEvent::Characters(_) | XmlEvent::CData(_)) = self.peek() {
            match self.next()? {
                XmlEvent::Characters(piece) | XmlEvent::CData(piece) => text.push_str(&piece),
                _ => unreachable!(),
            }
        }
        Some(text)
    }
    fn f32(&mut self) -> Option<f32> {
        Some(match self.characters()?.as_str() {
            "INF" => f32::INFINITY,
            "-INF" => f32::NEG_INFINITY,
            "NAN" => f32::NAN,
            number => number.parse().ok()?,
        })
    }
}

enum XmlValue {
    Bool(bool),
    Str(String),
    F32(f32),
    Enum(u32),
    CFrame(CFrame),
}

fn xml_value(reader: &mut XmlReader, tag: &str) -> Option<XmlValue> {
    reader.start(tag)?;
    let value = match tag {
        "bool" => XmlValue::Bool(match reader.characters()?.as_str() {
            "true" => true,
            "false" => false,
            _ => return None,
        }),
        "string" => XmlValue::Str(reader.characters()?),
        "float" => XmlValue::F32(reader.f32()?),
        "token" => XmlValue::Enum(reader.characters()?.parse().ok()?),
        "CoordinateFrame" => {
            let mut c = [0f32; 12];
            for (slot, name) in c.iter_mut().zip(["X", "Y", "Z", "R00", "R01", "R02", "R10", "R11", "R12", "R20", "R21", "R22"]) {
                reader.start(name)?;
                *slot = reader.f32()?;
                reader.end(name)?;
            }
            XmlValue::CFrame(CFrame::new(
                Vector3::new(c[0], c[1], c[2]),
                Matrix3::new(Vector3::new(c[3], c[4], c[5]), Vector3::new(c[6], c[7], c[8]), Vector3::new(c[9], c[10], c[11])),
            ))
        }
        _ => return None,
    };
    reader.end(tag)?;
    Some(value)
}

/// Reads an XML model the way rbx_xml's default decoder would, keeping the
/// codec's properties. `None` when the asset should be decoded with rbx_xml.
pub(crate) fn read_xml(data: &[u8]) -> Option<Tree> {
    let mut reader = XmlReader {
        reader: xml::reader::ParserConfig::new().ignore_comments(true).create_reader(data),
        peeked: None,
    };
    if !matches!(reader.next()?, XmlEvent::StartDocument { .. }) {
        return None;
    }
    let attributes = reader.start("roblox")?;
    if attributes.iter().find(|a| a.name.local_name == "version").map(|a| a.value.as_str()) != Some("4") {
        return None;
    }
    let mut tree = Tree { classes: Vec::new(), nodes: Vec::new(), roots: Vec::new() };
    loop {
        match reader.peek()? {
            XmlEvent::StartElement { name, .. } => match name.local_name.as_str() {
                "Item" => {
                    let index = xml_item(&mut reader, &mut tree)?;
                    tree.roots.push(index);
                }
                "External" => {
                    // Skipped whole, as rbx_xml does.
                    let mut depth = 0;
                    loop {
                        match reader.next()? {
                            XmlEvent::StartElement { .. } => depth += 1,
                            XmlEvent::EndElement { .. } => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => return None,
            },
            XmlEvent::EndElement { name } if name.local_name == "roblox" => break,
            _ => return None,
        }
    }
    Some(tree)
}

fn xml_item(reader: &mut XmlReader, tree: &mut Tree) -> Option<u32> {
    let attributes = reader.start("Item")?;
    let class_name = attributes.iter().find(|a| a.name.local_name == "class")?.value.clone();
    // Without the database, a class outside the table is not known to be one
    // whose properties rbx_xml keeps.
    let info = class_info(&class_name)?;
    let class = match tree.classes.iter().position(|c| **c == *class_name) {
        Some(index) => index as u32,
        None => {
            tree.classes.push(class_name.as_str().into());
            (tree.classes.len() - 1) as u32
        }
    };
    let index = u32::try_from(tree.nodes.len()).ok()?;
    tree.nodes.push(LeanNode { class, name: class_name.as_str().into(), children: Vec::new(), props: Vec::new() });
    let mut name: Option<String> = None;
    let mut children = Vec::new();
    loop {
        match reader.peek()? {
            XmlEvent::StartElement { name: tag, .. } => match tag.local_name.as_str() {
                "Properties" => {
                    reader.start("Properties")?;
                    loop {
                        let (tag, property) = match reader.peek()? {
                            XmlEvent::StartElement { name, attributes, .. } => (
                                name.local_name.clone(),
                                attributes.iter().find(|a| a.name.local_name == "name")?.value.clone(),
                            ),
                            XmlEvent::EndElement { name } if name.local_name == "Properties" => {
                                reader.next()?;
                                break;
                            }
                            _ => return None,
                        };
                        let value = xml_value(reader, &tag)?;
                        let Canonical::Prop { name: key, ty } = canonical(info, &property)? else { continue };
                        let value = match (value, ty) {
                            (XmlValue::Str(v), T::String) if key == "Name" => {
                                name = Some(v);
                                continue;
                            }
                            (XmlValue::Str(v), T::String) => Prop::Str(v.into()),
                            (XmlValue::Bool(v), T::Bool) => Prop::Bool(v),
                            (XmlValue::F32(v), T::Float32) => Prop::F32(v),
                            (XmlValue::Enum(v), T::Enum) => Prop::Enum(v),
                            (XmlValue::CFrame(v), T::CFrame) => Prop::CFrame(v),
                            // rbx_xml converts or rejects other pairings.
                            _ => return None,
                        };
                        if let Some(slot) = NEEDED.iter().position(|k| *k == key) {
                            let props = &mut tree.nodes[index as usize].props;
                            match props.iter_mut().find(|(k, _)| *k as usize == slot) {
                                Some(entry) => entry.1 = value,
                                None => props.push((slot as u8, value)),
                            }
                        }
                    }
                }
                "Item" => children.push(xml_item(reader, tree)?),
                _ => return None,
            },
            XmlEvent::EndElement { name: tag } if tag.local_name == "Item" => {
                reader.next()?;
                break;
            }
            _ => return None,
        }
    }
    let node = &mut tree.nodes[index as usize];
    node.children = children;
    if let Some(name) = name {
        node.name = name.into();
    }
    Some(index)
}
