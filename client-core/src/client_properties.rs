//! Property changes a Roblox client replicates to the server on its own.
//!
//! The client may only change the properties in its replicable-property table
//! (macOS RobloxPlayer `sub_105025934`, 2 Dec 2026: Humanoid Jump,
//! JumpReplicate, Sit, WalkDirection, MoveDirectionInternal, WalkAngleError,
//! Strafe, Camera*, NetworkHumanoidState; Player ChatPrivacyMode, OsPlatform,
//! GameplayPaused, ...). Of those, a real client's own Humanoid sends
//! `MoveDirectionInternal` (when the move direction changes),
//! `NetworkHumanoidState` (on every state change) and `JumpReplicate` (the
//! Jump value: Humanoid `setJump` raises Jump and JumpReplicate together,
//! `sub_103088D88`), which the server applies and relays to other clients
//! (measured live in NDS, 12 real players). `Sit` is sent when a script on the
//! client changes it.
//!
//! The item is `ID_DATA` item 3 written by the client: `Guid instance`,
//! `u16 property id`, the client version header (`bool has_version`
//! [+ `zigzag32 version`], `sub_104DBAD38`), the value as a compressed
//! PropertyValue, and no shared-string trailer. The version is the count of
//! changes received for that property since its last reset
//! (`sub_104DBA9B4`); it is sent once, then `has_version` is false until the
//! server changes the property again (`sub_104DBADB0`).

use crate::{rpc::RpcError, schema::Schema, world::WorldView};
use serde_json::Value;
use std::collections::HashMap;

/// (class, property) pairs Rove sends. All are in the client's table above.
pub const REPLICATED: &[(&str, &str)] = &[
    ("Humanoid", "MoveDirectionInternal"),
    ("Humanoid", "NetworkHumanoidState"),
    ("Humanoid", "JumpReplicate"),
    ("Humanoid", "Sit"),
    // A client equips and unequips its own tools by moving them between its
    // Backpack and character itself (Humanoid:EquipTool, `sub_10307F11C`,
    // reparents a Backpack tool locally) and replicates the Parent change;
    // real players' equips reach other clients as Tool Parent changes.
    ("Tool", "Parent"),
];

const MAX_TRACKED: usize = 4096;

pub fn is_replicated(class: &str, property: &str) -> bool {
    REPLICATED.iter().any(|&(c, p)| c == class && p == property)
}

#[derive(Debug, Clone, Copy)]
struct Version {
    version: u32,
    sent: bool,
}

/// Received-version bookkeeping for the replicated properties above.
#[derive(Debug, Default)]
pub struct ClientPropertyVersions {
    versions: HashMap<(String, String), Version>,
}

impl ClientPropertyVersions {
    /// Count received changes (`property_changes` receipts: id,
    /// property_index, reset_version) of the replicated properties.
    pub fn observe(&mut self, schema: &Schema, view: &WorldView, changes: &[Value]) {
        for change in changes {
            let (Some(id), Some(index)) = (
                change.get("id").and_then(Value::as_str),
                change.get("property_index").and_then(Value::as_u64),
            ) else {
                continue;
            };
            let Some(property) = schema.properties.get(index as usize) else { continue };
            let Some(class) = view.class_name(id) else { continue };
            if !is_replicated(class, &property.name) {
                continue;
            }
            if self.versions.len() >= MAX_TRACKED {
                self.versions.retain(|(id, _), _| view.contains(id));
                if self.versions.len() >= MAX_TRACKED {
                    continue;
                }
            }
            let reset = change.get("reset_version").and_then(Value::as_bool) == Some(true);
            let entry = self
                .versions
                .entry((id.to_owned(), property.name.clone()))
                .or_insert(Version { version: 0, sent: false });
            entry.version = if reset { 0 } else { entry.version.wrapping_add(1) };
            entry.sent = false;
        }
    }

    /// The version to put in the next change of `property` on `id`, once.
    pub fn take(&mut self, id: &str, property: &str) -> Option<u32> {
        let entry = self.versions.get_mut(&(id.to_owned(), property.to_owned()))?;
        if entry.sent {
            return None;
        }
        entry.sent = true;
        Some(entry.version)
    }
}

/// Encode one client property change as a complete `ID_DATA` packet.
pub fn encode_change(
    schema: &Schema,
    view: &WorldView,
    node: &str,
    property: &str,
    value: &Value,
    version: Option<u32>,
) -> Result<Vec<u8>, RpcError> {
    let class = view
        .class_name(node)
        .ok_or_else(|| RpcError::Invalid("Property owner is not present in this session".into()))?;
    if !is_replicated(class, property) {
        return Err(RpcError::Invalid("Property is not client-replicated".into()));
    }
    if property == "Parent" {
        let parent = value
            .get("$ref")
            .and_then(Value::as_str)
            .filter(|id| view.contains(id))
            .ok_or_else(|| RpcError::Invalid("Parent change needs a present parent".into()))?;
        // Parent's id is one past the received property table.
        let id = schema.parent_property_id;
        if id > usize::from(u16::MAX) {
            return Err(RpcError::Invalid("Parent id is outside the wire range".into()));
        }
        let mut payload = vec![0x83, 0x03];
        payload.extend(crate::rpc::encode_guid(node)?);
        payload.extend((id as u16).to_le_bytes());
        push_version(&mut payload, version);
        payload.extend(crate::rpc::encode_guid(parent)?);
        payload.push(0);
        return Ok(payload);
    }
    let descriptor = schema
        .classes
        .iter()
        .find(|c| c.name == class)
        .and_then(|c| {
            c.properties
                .iter()
                .copied()
                .find(|&id| schema.properties.get(id).is_some_and(|p| p.name == property))
        })
        .filter(|&id| id < usize::from(u16::MAX) && id != schema.parent_property_id)
        .ok_or_else(|| RpcError::Invalid("Property is missing from the received schema".into()))?;
    let type_id = schema.properties[descriptor].type_id;
    let body = crate::rpc::typed_property_value(schema, type_id, value, view)?;
    let mut payload = vec![0x83, 0x03];
    payload.extend(crate::rpc::encode_guid(node)?);
    payload.extend((descriptor as u16).to_le_bytes());
    push_version(&mut payload, version);
    payload.extend(body);
    payload.push(0);
    Ok(payload)
}

/// Encode an instance this client made as a complete `ID_DATA` packet: New
/// Instance item 2 (`Guid instance`, u16 class index, two property lists of
/// u8 class-property index and value, each closed by 255, the bytes of any
/// SharedString values, then `Guid parent`), as the server-to-client item the
/// decoder reads. Roblox's client sends the RightGrip weld of a tool it
/// equips this way; the server adopts it (`sub_103EDA0E0`). All properties go
/// in the first list (only ContentId values read differently there).
pub fn encode_new_instance(
    schema: &Schema,
    view: &WorldView,
    guid: &str,
    class: &str,
    properties: &[(String, Value)],
    parent: &str,
) -> Result<Vec<u8>, RpcError> {
    if !view.contains(parent) {
        return Err(RpcError::Invalid("New instance needs a present parent".into()));
    }
    let (class_index, desc) = schema
        .classes
        .iter()
        .enumerate()
        .find(|(_, c)| c.name == class)
        .ok_or_else(|| RpcError::Invalid("Class is missing from the received schema".into()))?;
    let class_index = u16::try_from(class_index)
        .map_err(|_| RpcError::Invalid("Class index is outside the wire range".into()))?;
    let mut payload = vec![0x83, 0x02];
    payload.extend(crate::rpc::encode_guid(guid)?);
    payload.extend(class_index.to_le_bytes());
    let mut shared: Vec<([u8; 16], Vec<u8>)> = Vec::new();
    // The server reads two property lists, each ended by 255: first the
    // reference-like types, then everything else, and rejects a property
    // read in the other list ("Invalid property id: wrong property group").
    let mut lists: [Vec<(u8, Vec<u8>)>; 2] = [Vec::new(), Vec::new()];
    for (name, value) in properties {
        let Some((index, &id)) = desc
            .properties
            .iter()
            .enumerate()
            .find(|(_, &id)| schema.properties.get(id).is_some_and(|p| &p.name == name))
        else {
            continue;
        };
        let index = u8::try_from(index)
            .ok()
            .filter(|i| *i != 255)
            .ok_or_else(|| RpcError::Invalid("Property index is outside the wire range".into()))?;
        let type_id = schema.properties[id].type_id;
        let (body, payload_bytes) = crate::rpc::new_instance_value(schema, type_id, value, view)
            .map_err(|e| RpcError::Invalid(format!("{class}.{name} (type {type_id}): {e}")))?;
        lists[usize::from(!first_list_type(type_id))].push((index, body));
        if let Some(entry) = payload_bytes {
            if !shared.iter().any(|(key, _)| *key == entry.0) {
                shared.push(entry);
            }
        }
    }
    for mut list in lists {
        list.sort_by_key(|(index, _)| *index);
        for (index, body) in list {
            payload.push(index);
            payload.extend(body);
        }
        payload.push(255);
    }
    for (key, bytes) in shared {
        payload.extend(key);
        payload.push(0);
        payload.extend(crate::rpc::encode_varuint(bytes.len() as u64));
        payload.extend(bytes);
    }
    payload.extend(crate::rpc::encode_guid(parent)?);
    payload.push(0);
    Ok(payload)
}

/// Property types a new instance carries in its first list (the server's
/// group 2: references and the other types it resolves after creation).
fn first_list_type(type_id: u8) -> bool {
    matches!(type_id, 3 | 6 | 28 | 33 | 34 | 47 | 69)
}

/// Encode the removal of an instance this client made (`ID_DATA` item 1).
pub fn encode_removal(guid: &str) -> Result<Vec<u8>, RpcError> {
    let mut payload = vec![0x83, 0x01];
    payload.extend(crate::rpc::encode_guid(guid)?);
    payload.push(0);
    Ok(payload)
}

fn push_version(payload: &mut Vec<u8>, version: Option<u32>) {
    match version {
        Some(version) => {
            payload.push(1);
            let v = version as i32;
            let mut zigzag = ((v << 1) ^ (v >> 31)) as u32;
            while zigzag > 0x7f {
                payload.push((zigzag as u8 & 0x7f) | 0x80);
                zigzag >>= 7;
            }
            payload.push(zigzag as u8);
        }
        None => payload.push(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{ClassDesc, PropertyDesc};
    use serde_json::json;

    fn schema() -> Schema {
        // Parent's id is one past the property table, as in a received schema.
        let names = [("MoveDirectionInternal", 22u8), ("NetworkHumanoidState", 7), ("JumpReplicate", 9), ("Health", 11), ("Sit", 9)];
        Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![ClassDesc {
                id: 0,
                name: "Humanoid".into(),
                properties: vec![0, 1, 2, 3, 4],
                events: vec![],
                isr_properties: vec![],
                unknown_u16: 0,
            }],
            properties: names
                .iter()
                .enumerate()
                .map(|(id, (name, type_id))| PropertyDesc {
                    id,
                    class: 0,
                    name: (*name).into(),
                    type_id: *type_id,
                    enum_id: None,
                    lr_type: None,
                })
                .collect(),
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 5,
            decoded_bytes: 0,
        }
    }

    fn view() -> WorldView {
        crate::world::WorldStore::from_snapshot(&json!({"version":1,"sequence":1,"nodes":[
            {"id":"1:20","class_name":"Humanoid","name":"Humanoid","parent":null,"properties":{}}
        ]}))
        .unwrap()
        .view()
    }

    #[test]
    fn humanoid_changes_encode_as_client_property_items_the_decoder_reads_back() {
        let (schema, view) = (schema(), view());
        let payload = encode_change(&schema, &view, "1:20", "MoveDirectionInternal",
            &json!({"$vector3":[0.6, 0.0, -0.8]}), None).unwrap();
        // Guid 1:20, property 0, has_version false, three floats, end.
        let mut expected = vec![0x83, 3, 1, 20, 0, 0, 0, 0, 0, 0];
        for f in [0.6f32, 0.0, -0.8] {
            expected.extend(f.to_le_bytes());
        }
        expected.push(0);
        assert_eq!(payload, expected);
        // With no version the client header is one zero byte, where the
        // server's own items carry their reset byte, so Rove's received-item
        // decoder reads the packet back.
        let decoder = crate::replication::ReplicationDecoder::new(schema.clone());
        let tx = decoder.packet(&payload).unwrap();
        assert_eq!(tx.property_changes[0]["property_index"], 0);
        assert_eq!(tx.world_delta["actions"][0]["fields"]["MoveDirectionInternal"], json!({"$vector3":[0.6000000238418579, 0.0, -0.800000011920929]}));
        let state = encode_change(&schema, &view, "1:20", "NetworkHumanoidState", &json!(3), Some(2)).unwrap();
        assert_eq!(state, vec![0x83, 3, 1, 20, 0, 0, 0, 1, 0, 1, 4, 3, 0]);
        let jump = encode_change(&schema, &view, "1:20", "JumpReplicate", &json!(true), None).unwrap();
        assert_eq!(jump, vec![0x83, 3, 1, 20, 0, 0, 0, 2, 0, 0, 1, 0]);
        // Only the client-replicated properties, and only with their own types.
        assert!(encode_change(&schema, &view, "1:20", "Health", &json!(5), None).is_err());
        assert!(encode_change(&schema, &view, "1:20", "JumpReplicate", &json!(3), None).is_err());
        assert!(encode_change(&schema, &view, "1:21", "JumpReplicate", &json!(true), None).is_err());
    }

    #[test]
    fn tool_parent_changes_carry_the_new_parent_guid() {
        let schema = schema();
        let view = crate::world::WorldStore::from_snapshot(&json!({"version":1,"sequence":1,"nodes":[
            {"id":"1:20","class_name":"Humanoid","name":"Humanoid","parent":null,"properties":{}},
            {"id":"1:30","class_name":"Model","name":"Mover","parent":null,"properties":{}},
            {"id":"1:31","class_name":"Tool","name":"Sword","parent":null,"properties":{}}
        ]}))
        .unwrap()
        .view();
        let payload = encode_change(&schema, &view, "1:31", "Parent", &json!({"$ref":"1:30"}), None).unwrap();
        assert_eq!(payload, vec![0x83, 3, 1, 31, 0, 0, 0, 5, 0, 0, 1, 30, 0, 0, 0, 0]);
        let decoder = crate::replication::ReplicationDecoder::new(schema.clone());
        let tx = decoder.packet(&payload).unwrap();
        assert_eq!(tx.world_delta["actions"][0]["fields"]["Parent"], json!({"$ref":"1:30"}));
        // Only tools; never a Humanoid's Parent.
        assert!(encode_change(&schema, &view, "1:20", "Parent", &json!({"$ref":"1:30"}), None).is_err());
    }

    #[test]
    fn versions_count_received_changes_and_are_sent_once() {
        let (schema, view) = (schema(), view());
        let mut versions = ClientPropertyVersions::default();
        assert_eq!(versions.take("1:20", "Sit"), None);
        let change = |reset| json!({"id":"1:20","property_index":4,"reset_version":reset});
        versions.observe(&schema, &view, &[change(true), change(false), change(false)]);
        // Health is not client-replicated and is not tracked.
        versions.observe(&schema, &view, &[json!({"id":"1:20","property_index":3,"reset_version":true})]);
        assert_eq!(versions.take("1:20", "Health"), None);
        assert_eq!(versions.take("1:20", "Sit"), Some(2));
        assert_eq!(versions.take("1:20", "Sit"), None);
        versions.observe(&schema, &view, &[change(false)]);
        assert_eq!(versions.take("1:20", "Sit"), Some(3));
    }

    #[test]
    fn a_client_made_weld_encodes_as_a_new_instance_the_decoder_reads_back() {
        // Name is a type-49 name (live schema, weird strict dad, 6 Dec 2026).
        let names = [("Name", 49u8), ("Part0", 28), ("Part1", 28), ("C0", 27), ("C1", 27), ("Enabled", 9)];
        let mut schema = Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![
                ClassDesc { id: 0, name: "Part".into(), properties: vec![], events: vec![], isr_properties: vec![], unknown_u16: 0 },
                ClassDesc { id: 1, name: "Weld".into(), properties: vec![0, 1, 2, 3, 4, 5], events: vec![], isr_properties: vec![], unknown_u16: 0 },
            ],
            properties: names
                .iter()
                .enumerate()
                .map(|(id, (name, type_id))| PropertyDesc {
                    id,
                    class: 1,
                    name: (*name).into(),
                    type_id: *type_id,
                    enum_id: None,
                    lr_type: None,
                })
                .collect(),
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 6,
            decoded_bytes: 0,
        };
        let view = crate::world::WorldStore::from_snapshot(&json!({"version":1,"sequence":1,"nodes":[
            {"id":"1:30","class_name":"Part","name":"Right Arm","parent":null,"properties":{}},
            {"id":"1:31","class_name":"Part","name":"Handle","parent":null,"properties":{}}
        ]}))
        .unwrap()
        .view();
        let grip = std::f64::consts::FRAC_PI_6;
        let (c, s) = (grip.cos(), grip.sin());
        let properties = vec![
            ("Name".to_owned(), json!("RightGrip")),
            ("Part0".to_owned(), json!({"$ref":"1:30"})),
            ("Part1".to_owned(), json!({"$ref":"1:31"})),
            ("C0".to_owned(), json!({"$cframe":{"position":[0.,-1.,0.],"rotation":[1.,0.,0.,0.,0.,1.,0.,-1.,0.]}})),
            ("C1".to_owned(), json!({"$cframe":{"position":[0.,0.,0.5],"rotation":[c,0.,s,0.,1.,0.,-s,0.,c]}})),
            ("Enabled".to_owned(), json!(true)),
        ];
        let payload = encode_new_instance(&schema, &view, "7:1", "Weld", &properties, "1:30").unwrap();
        assert_eq!(&payload[..5], &[0x83, 2, 7, 1, 0]);
        let decoder = crate::replication::ReplicationDecoder::new(schema.clone());
        let tx = decoder.packet(&payload).unwrap();
        let text = tx.world_delta.to_string();
        assert!(text.contains("RightGrip") && text.contains("7:1") && text.contains("1:31"), "{text}");
        let created = tx.world_delta["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a.to_string().contains("RightGrip"))
            .unwrap()
            .clone();
        assert_eq!(created["kind"], "create");
        assert_eq!(created["node"]["class_name"], "Weld");
        assert_eq!(created["node"]["parent"], json!({"$ref":"1:30"}));
        let fields = &created["node"]["properties"];
        assert_eq!(fields["Part1"], json!({"$ref":"1:31"}));
        assert_eq!(fields["Enabled"], true);
        let c1 = crate::rpc::normalize_received_cframe(&fields["C1"]).unwrap();
        let rot = c1["$cframe"]["rotation"].as_array().unwrap();
        for (got, want) in rot.iter().zip([c, 0., s, 0., 1., 0., -s, 0., c]) {
            assert!((got.as_f64().unwrap() - want).abs() < 1e-3, "{c1}");
        }
        let c0 = crate::rpc::normalize_received_cframe(&fields["C0"]).unwrap();
        assert_eq!(c0["$cframe"]["position"], json!([0.0, -1.0, 0.0]));
        // An unknown parent or class is refused; removal is item 1.
        assert!(encode_new_instance(&schema, &view, "7:1", "Weld", &properties, "1:99").is_err());
        assert!(encode_new_instance(&schema, &view, "7:1", "Motor6D", &properties, "1:30").is_err());
        assert_eq!(encode_removal("7:1").unwrap(), vec![0x83, 1, 7, 1, 0, 0, 0, 0]);
        // A name in the schema's name table goes as its index.
        schema.names = vec!["Handle".into(), "RightGrip".into()];
        let indexed = encode_new_instance(&schema, &view, "7:2", "Weld", &properties, "1:30").unwrap();
        // Class 1; the first list holds only the references (Part0, Part1),
        // then 255, then the rest in property order: Name (index 0) = name 1.
        assert_eq!(&indexed[7..10], &[1, 0, 1], "{indexed:?}");
        assert_eq!(indexed[15], 2, "{indexed:?}");
        assert_eq!(&indexed[21..24], &[255, 0, 0x81], "{indexed:?}");
        let decoder = crate::replication::ReplicationDecoder::new(schema.clone());
        let text = decoder.packet(&indexed).unwrap().world_delta.to_string();
        assert!(text.contains("\"Name\":\"RightGrip\""), "{text}");
    }
}
