//! What Roblox Studio loads from a place or model file: for every class, the properties Studio
//! reads and the XML type each one must be written as.
//!
//! `saveinstance` writes only these properties, with these types. Studio rejects the whole file
//! when a property arrives under the wrong type ("Invalid type conversion from string to
//! SharedString"), so the writer never guesses a type from the shape of a value.
//!
//! The table is `studio_schema.tsv`, generated from Roblox's own reflection data by
//! `tools/gen-studio-schema.py`. It is parsed when a save starts and dropped when it ends, so
//! it costs no memory in clients that never save.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use md5::{Digest, Md5};
use std::collections::{BTreeMap, HashMap};

const TABLE: &str = include_str!("studio_schema.tsv");

/// The XML value type Studio expects for a property.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Bool,
    Int,
    Int64,
    Float,
    Double,
    Str,
    /// An enum, written as `<token>` with the item's number.
    Token,
    /// The newer content type: `<Content><uri>…</uri></Content>`.
    Content,
    /// A classic content id: `<Content><url>…</url></Content>`.
    ContentId,
    /// Bytes, written as base64 in `<BinaryString>`.
    Binary,
    /// Bytes stored once in the file's `<SharedStrings>` table and referenced by key.
    Shared,
    Protected,
    Vector3,
    Vector2,
    Color3,
    /// A colour packed into one integer (`BasePart.Color3uint8`).
    Color3U8,
    CFrame,
    /// A CFrame that may be absent (`Model.WorldPivotData`).
    OptionalCFrame,
    UDim,
    UDim2,
    Ref,
    BrickColor,
}

impl Kind {
    // The letters match tools/gen-studio-schema.py.
    fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            b'b' => Self::Bool,
            b'i' => Self::Int,
            b'l' => Self::Int64,
            b'f' => Self::Float,
            b'd' => Self::Double,
            b's' => Self::Str,
            b'e' => Self::Token,
            b'c' => Self::Content,
            b'u' => Self::ContentId,
            b'B' => Self::Binary,
            b'S' => Self::Shared,
            b'P' => Self::Protected,
            b'3' => Self::Vector3,
            b'2' => Self::Vector2,
            b'C' => Self::Color3,
            b'8' => Self::Color3U8,
            b'F' => Self::CFrame,
            b'O' => Self::OptionalCFrame,
            b'U' => Self::UDim,
            b'D' => Self::UDim2,
            b'R' => Self::Ref,
            b'K' => Self::BrickColor,
            _ => return None,
        })
    }
}

struct Class {
    parent: &'static str,
    properties: HashMap<&'static str, Kind>,
}

pub(super) struct StudioSchema {
    classes: HashMap<&'static str, Class>,
}

impl StudioSchema {
    pub(super) fn load() -> Self {
        let mut classes = HashMap::with_capacity(1024);
        for line in TABLE.lines() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut fields = line.split('\t');
            let (Some(name), Some(parent)) = (fields.next(), fields.next()) else {
                continue;
            };
            let mut properties = HashMap::new();
            for field in fields {
                // One type letter (ASCII), then the property name.
                if let Some(kind) = field.bytes().next().and_then(Kind::from_code) {
                    properties.insert(&field[1..], kind);
                }
            }
            classes.insert(name, Class { parent, properties });
        }
        Self { classes }
    }

    pub(super) fn knows_class(&self, class: &str) -> bool {
        self.classes.contains_key(class)
    }

    /// The type Studio expects for `class.property`, inherited properties included. `None`
    /// when Studio would not load it: unknown, replication-only, or a type this writer
    /// can't produce.
    pub(super) fn kind(&self, class: &str, property: &str) -> Option<Kind> {
        let mut current = class;
        for _ in 0..64 {
            let entry = self.classes.get(current)?;
            if let Some(kind) = entry.properties.get(property) {
                return Some(*kind);
            }
            if entry.parent.is_empty() {
                return None;
            }
            current = entry.parent;
        }
        None
    }
}

/// Some properties replicate under a second name that Studio does not load. Returns the name
/// Studio loads for them (the same name for everything else).
pub(super) fn saved_name(property: &str) -> &str {
    match property {
        "AttributesReplicate" => "AttributesSerialize",
        "CollisionGroupReplicate" => "CollisionGroup",
        "RenderFidelityReplicate" => "RenderFidelity",
        other => other,
    }
}

/// The file's `<SharedStrings>` table: each distinct value once, keyed by its MD5 (base64),
/// which is also what the property that uses it holds.
#[derive(Default)]
pub(super) struct SharedStrings {
    entries: BTreeMap<String, String>,
    skip: bool,
}

impl SharedStrings {
    /// A table for a save that leaves SharedString data out.
    pub(super) fn skipping() -> Self {
        Self { entries: BTreeMap::new(), skip: true }
    }

    pub(super) fn skipped(&self) -> bool {
        self.skip
    }

    /// Adds a value and returns its key.
    pub(super) fn add(&mut self, bytes: &[u8]) -> String {
        let key = BASE64.encode(Md5::digest(bytes));
        self.entries
            .entry(key.clone())
            .or_insert_with(|| BASE64.encode(bytes));
        key
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Key and base64 data of every entry, in key order.
    pub(super) fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
}

pub(super) fn base64(bytes: &[u8]) -> String {
    BASE64.encode(bytes)
}

pub(super) fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let compact: String = text.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    BASE64.decode(compact).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn properties_resolve_through_the_class_chain_with_studio_types() {
        let schema = StudioSchema::load();
        // The three properties that made Studio reject a save.
        assert_eq!(schema.kind("MeshPart", "PhysicalConfigData"), Some(Kind::Shared));
        assert_eq!(schema.kind("Model", "ModelMeshData"), Some(Kind::Shared));
        assert_eq!(schema.kind("Model", "SlimHash"), Some(Kind::Shared));
        assert_eq!(schema.kind("Part", "AttributesSerialize"), Some(Kind::Binary));
        // Inherited, enum, content and packed-colour properties.
        assert_eq!(schema.kind("MeshPart", "Anchored"), Some(Kind::Bool));
        assert_eq!(schema.kind("MeshPart", "Material"), Some(Kind::Token));
        assert_eq!(schema.kind("MeshPart", "MeshContent"), Some(Kind::Content));
        assert_eq!(schema.kind("MeshPart", "MeshId"), Some(Kind::ContentId));
        assert_eq!(schema.kind("Part", "Color3uint8"), Some(Kind::Color3U8));
        assert_eq!(schema.kind("Model", "WorldPivotData"), Some(Kind::OptionalCFrame));
        assert_eq!(schema.kind("NumberValue", "Value"), Some(Kind::Double));
        assert_eq!(schema.kind("IntValue", "Value"), Some(Kind::Int64));
        assert_eq!(schema.kind("Sound", "TimePosition"), Some(Kind::Double));
        assert_eq!(schema.kind("Frame", "Size"), Some(Kind::UDim2));
        assert_eq!(schema.kind("Model", "PrimaryPart"), Some(Kind::Ref));
    }

    #[test]
    fn replication_only_and_unknown_properties_are_not_saved() {
        let schema = StudioSchema::load();
        for (class, property) in [
            ("MeshPart", "ReplicationPV"),
            ("MeshPart", "CollisionGroupReplicate"),
            ("Part", "AttributesReplicate"),
            ("MeshPart", "RenderFidelityReplicate"),
            ("MeshPart", "NetworkIsSleeping"),
            ("Part", "Archivable"),
            ("Part", "Position"),
            ("Part", "NotAProperty"),
            ("NotAClass", "Name"),
        ] {
            assert_eq!(schema.kind(class, property), None, "{class}.{property}");
        }
        assert!(schema.knows_class("MeshPart") && !schema.knows_class("NotAClass"));
        // Their saved twins are loadable.
        assert_eq!(saved_name("CollisionGroupReplicate"), "CollisionGroup");
        assert_eq!(schema.kind("MeshPart", saved_name("CollisionGroupReplicate")), Some(Kind::Str));
        assert_eq!(schema.kind("Part", saved_name("AttributesReplicate")), Some(Kind::Binary));
        assert_eq!(schema.kind("MeshPart", saved_name("RenderFidelityReplicate")), Some(Kind::Token));
        assert_eq!(saved_name("Anchored"), "Anchored");
    }

    #[test]
    fn shared_strings_are_stored_once_under_their_md5() {
        let mut shared = SharedStrings::default();
        assert!(shared.is_empty());
        let block = b"CSGPHS\0\0\0\0BLOCK";
        let key = shared.add(block);
        assert_eq!(shared.add(block), key);
        let other = shared.add(b"");
        // MD5 of the empty string, as Studio writes it.
        assert_eq!(other, "1B2M2Y8AsgTpgAmY7PhCfg==");
        let entries: Vec<_> = shared.iter().collect();
        assert_eq!(entries.len(), 2);
        let (_, data) = entries.iter().find(|(k, _)| *k == key).unwrap();
        assert_eq!(base64_decode(data).unwrap(), block);
        assert_eq!(base64_decode(&base64(&[0, 255, 16])).unwrap(), vec![0, 255, 16]);
        // Line breaks inside base64 are fine; other text is not base64.
        assert_eq!(base64_decode("AP8\n Q").unwrap(), vec![0, 255, 16]);
        assert_eq!(base64_decode("not base64!"), None);
    }
}
