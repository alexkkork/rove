//! Outgoing instance-state records using the session's received ISR schema.
//! Unknown remote/local clock offset is represented explicitly, never guessed.
use crate::{owned_part_poses::PartFrame, physics_codec::{encode_position, encode_velocity}};
use rove_client_core::{schema::Schema, world::WorldView};
use std::sync::OnceLock;

pub(crate) const APPLICATION: u8 = 4;
pub(crate) const CHANNEL: u8 = 5;
pub(crate) const WIRE_ID: u32 = 10;
const MAX_DATAGRAM: usize = 1100;

struct StackGuid {
    buf: [u8; 24],
    len: usize,
}

impl StackGuid {
    fn new(id: u64) -> Self {
        use std::io::Write;
        let mut buf = [0u8; 24];
        let mut cursor = &mut buf[..];
        write!(cursor, "{}:{}", id >> 32, id as u32).expect("u32:u32 fits in 24 bytes");
        let len = 24 - cursor.len();
        Self { buf, len }
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len]).expect("ASCII guid")
    }
}

fn trace_enabled() -> bool {
    static TRACE: OnceLock<bool> = OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("ROVE_ISR_SEND_TRACE").is_some())
}

pub(crate) fn record_into(
    output: &mut Vec<u8>,
    schema: &Schema,
    view: &WorldView,
    frame: &PartFrame,
    adaptive: bool,
) -> Result<(), &'static str> {
    output.clear();
    let guid = StackGuid::new(frame.id);
    let id = guid.as_str();
    let name = view.class_name(id).ok_or("isr-part-unavailable")?;
    if trace_enabled() {
        eprintln!(
            "ISR-SEND part={} name={} scope_owner={:?}",
            id,
            name,
            view.get_property(id, "NetworkOwnerV3")
        );
    }
    let class_index = schema
        .classes
        .iter()
        .position(|class| class.name == name)
        .ok_or("isr-class-unavailable")?;
    let class = &schema.classes[class_index];
    if class.id != class_index
        || class_index > u16::MAX as usize
        || class.isr_properties.is_empty()
        || class.isr_properties.len() > 256
    {
        return Err("isr-property-table-invalid");
    }
    let mut selected = None;
    for (bit, &index) in class.isr_properties.iter().enumerate() {
        let property = schema
            .properties
            .get(index as usize)
            .ok_or("isr-property-index-invalid")?;
        if property.name == "ReplicationPV" {
            if property.type_id != 57 || selected.replace(bit).is_some() {
                return Err("isr-pv-schema-ambiguous");
            }
        }
    }
    let bit = selected.ok_or("isr-pv-schema-unavailable")?;
    // The PV value (everything after the record's LOD byte) is either the
    // legacy pos/rot/lin/ang encoding or a single AdaptivePV blob. The record
    // framing around it is identical for both (see `read_adaptive_pv`: the LOD
    // byte is record framing, not part of the PV value).
    let pv_body = if adaptive {
        let matrix = [
            frame.rotation[0], frame.rotation[1], frame.rotation[2],
            frame.rotation[3], frame.rotation[4], frame.rotation[5],
            frame.rotation[6], frame.rotation[7], frame.rotation[8],
        ];
        let rot_mode = rove_client_core::instance_state::choose_rot_mode(matrix);
        rove_client_core::instance_state::write_adaptive_pv(
            frame.position,
            frame.linear,
            frame.angular,
            matrix,
            rot_mode,
        )?
    } else {
        let pos = encode_position(frame.position).map_err(|_| "isr-position-invalid")?;
        let rot = crate::physics_sender::encode_rotation(frame.rotation)?;
        let lin = encode_velocity(frame.linear).map_err(|_| "isr-velocity-invalid")?;
        let ang = encode_velocity(frame.angular).map_err(|_| "isr-velocity-invalid")?;
        let mut body = Vec::with_capacity(pos.len() + rot.len() + lin.len() + ang.len());
        body.extend_from_slice(&pos);
        body.extend_from_slice(&rot);
        body.extend_from_slice(&lin);
        body.extend_from_slice(&ang);
        body
    };
    let body_len = 1 + pv_body.len();
    let mask_words = class.isr_properties.len().div_ceil(64);
    output.reserve(9 + 6 + mask_words * 8 + body_len);
    if let Err(err) =
        crate::physics_sender::reference(output, (frame.id >> 32) as u32, frame.id as u32)
    {
        output.clear();
        return Err(err);
    }
    output.extend_from_slice(&(class_index as u16).to_le_bytes());
    output.extend_from_slice(&(class.isr_properties.len() as u16).to_le_bytes());
    for word in 0..mask_words {
        let mask = if word == bit / 64 { 1u64 << (bit % 64) } else { 0 };
        output.extend_from_slice(&mask.to_le_bytes());
    }
    output.extend_from_slice(&(body_len as u16).to_le_bytes());
    output.push(0); // LOD 0, explicit position/rotation/both velocities
    output.extend_from_slice(&pv_body);
    Ok(())
}

pub(crate) fn record(schema: &Schema, view: &WorldView, frame: &PartFrame, adaptive: bool) -> Result<Vec<u8>, &'static str> {
    let mut output = Vec::new();
    record_into(&mut output, schema, view, frame, adaptive)?;
    Ok(output)
}

/// The FLT_MAX sentinel the real client writes for ChararacterRegionId when the
/// world is not StreamingEnabled (real client `sub_10509C76C`).
pub(crate) const REGION_UNSET: [f32; 3] = [f32::MAX; 3];

/// Encode a single raw-float-vector property of the LocalPlayer as an ISR
/// record exactly as a real 0.751 client does on ch5/0xa1. These are plain
/// Vector2 (type 21) / Vector3 (type 22) self-reports, so there is NO per-item
/// LOD byte and NO adaptive PV header — the body is just the little-endian f32
/// components, matching the captured real-client records byte-for-byte. The bit
/// is resolved by property NAME in this session's negotiated schema (the index
/// is session-specific; the receiver maps bit→property). Never emits a record
/// for a missing/ambiguous/wrong-typed property — it returns Err and the caller
/// skips, so a malformed record is never queued.
fn player_vector_record(
    schema: &Schema,
    view: &WorldView,
    player_id: &str,
    prop_name: &str,
    type_id: u8,
    values: &[f32],
) -> Result<Vec<u8>, &'static str> {
    let name = view.class_name(player_id).ok_or("player-isr-instance-unavailable")?;
    if name != "Player" {
        return Err("player-isr-not-a-player");
    }
    let class_index = schema
        .classes
        .iter()
        .position(|class| class.name == name)
        .ok_or("player-isr-class-unavailable")?;
    let class = &schema.classes[class_index];
    if class.id != class_index || class_index > u16::MAX as usize {
        return Err("player-isr-class-id-mismatch");
    }
    let mut target_bit = None;
    for (bit, &index) in class.isr_properties.iter().enumerate() {
        let property = schema
            .properties
            .get(index as usize)
            .ok_or("player-isr-property-index-invalid")?;
        if property.name == prop_name {
            if property.type_id != type_id || target_bit.replace(bit).is_some() {
                return Err("player-isr-property-schema-ambiguous");
            }
        }
    }
    let bit = target_bit.ok_or("player-isr-property-unavailable")?;
    if bit > u16::MAX as usize - 1 {
        return Err("player-isr-bit-out-of-range");
    }
    let (scope, index) = player_id.split_once(':').ok_or("player-isr-guid-malformed")?;
    let scope: u32 = scope.parse().map_err(|_| "player-isr-scope-malformed")?;
    let index: u32 = index.parse().map_err(|_| "player-isr-index-malformed")?;

    // Minimal mask width, exactly as the real Player record (bitCount = bit+1).
    let bit_count = bit + 1;
    let mask_words = bit_count.div_ceil(64);
    let body_len = values.len() * 4;
    let mut output = Vec::with_capacity(9 + 6 + mask_words * 8 + body_len);
    crate::physics_sender::reference(&mut output, scope, index)?;
    output.extend_from_slice(&(class_index as u16).to_le_bytes());
    output.extend_from_slice(&(bit_count as u16).to_le_bytes());
    for word in 0..mask_words {
        let m = if word == bit / 64 { 1u64 << (bit % 64) } else { 0 };
        output.extend_from_slice(&m.to_le_bytes());
    }
    output.extend_from_slice(&(body_len as u16).to_le_bytes());
    for component in values {
        output.extend_from_slice(&component.to_le_bytes());
    }
    Ok(output)
}

/// The LocalPlayer's `ChararacterRegionId` (Vec3, type 22) — the real client's
/// `floor(characterPosition/64)` per axis (setter `sub_100CAE814`), sent every
/// ISR tick on a StreamingEnabled world.
pub(crate) fn player_region_record(
    schema: &Schema,
    view: &WorldView,
    player_id: &str,
    region: [f32; 3],
) -> Result<Vec<u8>, &'static str> {
    player_vector_record(schema, view, player_id, "ChararacterRegionId", 22, &region)
}

/// The LocalPlayer's `CameraViewportSize` (Vec2, type 21) — the client's window
/// viewport. Sent rarely (on resize); a headless client reports it once.
pub(crate) fn player_viewport_record(
    schema: &Schema,
    view: &WorldView,
    player_id: &str,
    viewport: [f32; 2],
) -> Result<Vec<u8>, &'static str> {
    player_vector_record(schema, view, player_id, "CameraViewportSize", 21, &viewport)
}

/// The LocalPlayer's own `Humanoid.NetworkHumanoidState` (enum, type 7) — the
/// real client's ch5/0xa1 self-report of its network humanoid state. Unlike the
/// Player self-reports this record uses the FULL class bitCount (= the Humanoid
/// class's isr-property count, 50 in 0.751), NOT highest-dirty-bit+1 — confirmed
/// byte-exact against the real client (13/13 records: bitCount=50, mask bit 29
/// only, bodyLen 1). The `state` byte is the NetworkHumanoidState enum value,
/// which is DISTINCT from HumanoidStateType; the caller must supply the correctly
/// RE-derived value. A wrong value is a worse tell than silence, so this encoder
/// never invents one — it only frames the byte the caller provides.
pub(crate) fn humanoid_network_state_record(
    schema: &Schema,
    view: &WorldView,
    humanoid_id: &str,
    state: u8,
) -> Result<Vec<u8>, &'static str> {
    let name = view.class_name(humanoid_id).ok_or("humanoid-isr-instance-unavailable")?;
    if name != "Humanoid" {
        return Err("humanoid-isr-not-a-humanoid");
    }
    let class_index = schema
        .classes
        .iter()
        .position(|class| class.name == name)
        .ok_or("humanoid-isr-class-unavailable")?;
    let class = &schema.classes[class_index];
    if class.id != class_index || class_index > u16::MAX as usize {
        return Err("humanoid-isr-class-id-mismatch");
    }
    // Humanoid self-reports carry the full class mask width (not bit+1).
    let bit_count = class.isr_properties.len();
    if bit_count == 0 || bit_count > u16::MAX as usize {
        return Err("humanoid-isr-nbits-invalid");
    }
    let mut target_bit = None;
    for (bit, &index) in class.isr_properties.iter().enumerate() {
        let property = schema
            .properties
            .get(index as usize)
            .ok_or("humanoid-isr-property-index-invalid")?;
        if property.name == "NetworkHumanoidState" {
            if property.type_id != 7 || target_bit.replace(bit).is_some() {
                return Err("humanoid-isr-state-schema-ambiguous");
            }
        }
    }
    let bit = target_bit.ok_or("humanoid-isr-state-unavailable")?;
    if bit >= bit_count {
        return Err("humanoid-isr-state-bit-out-of-range");
    }
    let (scope, index) = humanoid_id.split_once(':').ok_or("humanoid-isr-guid-malformed")?;
    let scope: u32 = scope.parse().map_err(|_| "humanoid-isr-scope-malformed")?;
    let index: u32 = index.parse().map_err(|_| "humanoid-isr-index-malformed")?;

    let mask_words = bit_count.div_ceil(64);
    let mut output = Vec::with_capacity(9 + 6 + mask_words * 8 + 1);
    crate::physics_sender::reference(&mut output, scope, index)?;
    output.extend_from_slice(&(class_index as u16).to_le_bytes());
    output.extend_from_slice(&(bit_count as u16).to_le_bytes());
    for word in 0..mask_words {
        let m = if word == bit / 64 { 1u64 << (bit % 64) } else { 0 };
        output.extend_from_slice(&m.to_le_bytes());
    }
    output.extend_from_slice(&1u16.to_le_bytes());
    output.push(state);
    Ok(output)
}

#[allow(dead_code)]
pub(crate) fn packet(local_step: u32, records: &[Vec<u8>]) -> Result<Vec<u8>, &'static str> {
    packet_with_offset(local_step,records,None)
}

pub(crate) fn packet_with_offset_into<R: AsRef<[u8]>>(
    output: &mut Vec<u8>,
    local_step: u32,
    records: &[R],
    offset: Option<i32>,
) -> Result<(), &'static str> {
    output.clear();
    if offset.is_some_and(|v| !(-0x7fff_fffe..=0x7fff_fffe).contains(&v)) {
        return Err("isr-clock-reserved-offset");
    }
    let body_bytes: usize = records.iter().map(|r| r.as_ref().len()).sum();
    if records.is_empty()
        || records.len() > 8
        || records.iter().any(|r| r.as_ref().is_empty())
        || 17 + body_bytes > MAX_DATAGRAM
    {
        return Err("isr-packet-batch-invalid");
    }
    output.reserve(17 + body_bytes);
    output.push(161);
    output.extend_from_slice(&local_step.to_le_bytes());
    output.extend_from_slice(&1u32.to_le_bytes()); // one group
    output.extend_from_slice(&offset.map_or(i32::MAX, |v| -v).to_le_bytes()); // unknown until actual delivery history
    output.extend_from_slice(&(records.len() as u16).to_le_bytes());
    output.extend_from_slice(&[0, 0]); // LOD 0, current state at this group's own local step
    for record in records {
        output.extend_from_slice(record.as_ref());
    }
    Ok(())
}

pub(crate) fn packet_with_offset(local_step:u32,records:&[Vec<u8>],offset:Option<i32>)->Result<Vec<u8>, &'static str> {
    let mut output = Vec::new();
    packet_with_offset_into(&mut output, local_step, records, offset)?;
    Ok(output)
}

#[cfg(test)]
#[path = "isr_sender_tests.rs"]
mod tests;
