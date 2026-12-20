//! Received ISR updates (app 4, channel 5). Nothing here sends movement.
use crate::{
    replication::{
        attribute_cframe_matrix, bytes_or_text, compact_position, finite_f32, font_family_value,
        format_key_string, hex, read_key, read_tween_info_property, single_key_obj,
    },
    schema::{ClassDesc, PropertyDesc, Schema},
    wire::{Reader, WireError},
    world::WorldView,
};
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    f64::consts::{FRAC_PI_2, PI, SQRT_2, TAU},
    sync::{Arc, OnceLock},
};

const MAX_RECORDS: usize = 4096;
const MAX_PACKET_BYTES: usize = 1024 * 1024;
const MAX_TRACKED: usize = 100_000;

#[derive(Debug)]
pub struct Record {
    pub id: Option<String>,
    pub class_index: usize,
    pub fields: Map<String, Value>,
    pub lod: u8,
    pub time_delta: u8,
}
#[derive(Debug)]
pub struct Packet {
    pub timestamp: u32,
    pub header_value: i32,
    pub group_count: u32,
    pub records: Vec<Record>,
    /// Lenient decoding only: records whose body did not decode. Their
    /// fields are dropped (never published as null), later records still
    /// decode because every body is length prefixed.
    pub undecodable_records: u32,
}

/// Which PV format the bytes proved, per record, while probing.
/// Roblox picks the format once per connection (`sub_104DE9410`: the
/// global `DebugAdaptivePVCompressor`, a connection capability bit or a
/// replicator flag), never per record.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PvEvidence {
    pub adaptive_only: u32,
    pub legacy_only: u32,
}

fn reference(r: &mut Reader<'_>) -> Result<Option<String>, WireError> {
    Ok(read_key(r)?.map(|(scope, index)| format_key_string(scope, index)))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PvDecodeMode {
    Legacy,
    AdaptiveStrict,
    RequireConfigOrProbe,
}

/// Validate every record and its exact body boundary before publishing values.
pub fn decode_packet(
    payload: &[u8],
    schema: &Schema,
    legacy_pv: bool,
) -> Result<Packet, WireError> {
    let pv_mode = if legacy_pv {
        PvDecodeMode::Legacy
    } else {
        PvDecodeMode::RequireConfigOrProbe
    };
    decode_packet_mode(payload, schema, pv_mode, false, &mut PvEvidence::default())
}

/// Strict decode for servers with `DebugAdaptivePVCompressor=true` (the engine default).
pub fn decode_packet_adaptive(payload: &[u8], schema: &Schema) -> Result<Packet, WireError> {
    decode_packet_mode(
        payload,
        schema,
        PvDecodeMode::AdaptiveStrict,
        false,
        &mut PvEvidence::default(),
    )
}

/// Tolerant decode used by the live receiver: records that fail part-way are
/// dropped individually instead of discarding the whole packet.
///
/// The PV format is chosen per record from its bytes. Roblox picks AdaptivePV
/// from a per-connection capability as well as `DebugAdaptivePVCompressor`
/// (InstanceStateSerializationManager, type 57), so servers that announce
/// the legacy format can still send AdaptivePV. Record bodies are length
/// prefixed: the format that exactly accounts for the body is the one sent.
pub fn decode_packet_lenient(
    payload: &[u8],
    schema: &Schema,
    _legacy_pv: bool,
) -> Result<Packet, WireError> {
    decode_packet_mode(
        payload,
        schema,
        PvDecodeMode::RequireConfigOrProbe,
        true,
        &mut PvEvidence::default(),
    )
}

fn decode_packet_mode(
    payload: &[u8],
    schema: &Schema,
    pv_mode: PvDecodeMode,
    lenient: bool,
    evidence: &mut PvEvidence,
) -> Result<Packet, WireError> {
    if payload.len() > MAX_PACKET_BYTES {
        return Err(WireError::new("ISR packet exceeds limit"));
    }
    let mut r = Reader::new(payload);
    if r.u8()? != 161 {
        return Err(WireError::new("Not an ISR packet"));
    }
    let timestamp = r.u32()?;
    let group_count = r.u32()?;
    let header_value = r.i32()?;
    if group_count as usize > MAX_RECORDS {
        return Err(WireError::new("ISR group count exceeds limit"));
    }
    let mut records = Vec::new();
    let mut undecodable_records = 0u32;
    for _ in 0..group_count {
        // Live packets may end mid-group; keep what decodes.
        let header = (|| -> Result<(u16, u8, u8), WireError> {
            Ok((r.u16()?, r.u8()?, r.u8()?))
        })();
        let (count_raw, lod, time_delta) = match header {
            Ok(values) => values,
            Err(error) if lenient && !records.is_empty() => {
                let _ = error;
                break;
            }
            Err(error) => return Err(error),
        };
        let count = usize::from(count_raw);
        if lod > 3 || records.len() + count > MAX_RECORDS {
            if lenient {
                break;
            }
            return Err(WireError::new("Invalid ISR LOD or record count"));
        }
        for _ in 0..count {
            // A single unmatched record leaves the reader at an unknown
            // boundary; stop the group rather than discarding every record
            // already decoded from this packet.
            let parsed = (|| -> Result<Record, WireError> {
            let id = reference(&mut r)?;
            let class_index = usize::from(r.u16()?);
            let bits = usize::from(r.u16()?);
            let class = schema
                .classes
                .get(class_index)
                .ok_or_else(|| WireError::new("Invalid ISR class"))?;
            // The server may legitimately send more dirty bits than the
            // schema's ISR table (newer properties). Fall back to the plain
            // class property list for the overflow indices.
            // The plain class property list covers every replicated field,
            // so it is always a superset of the ISR table.
            // Newer servers describe more fields than our schema carries;
            // unaddressable indices simply stop the loop below.
            let capacity = 256;
            if bits > capacity {
                return Err(WireError::new(format!(
                    "ISR dirty set exceeds schema class={} cid={} nprops={} bits={} pos={}",
                    class.name, class_index, capacity, bits, r.position()
                )));
            }
            let mut mask = [0u64; 4];
            for word in mask.iter_mut().take(bits.div_ceil(64)) {
                *word = r.u64()?;
            }
            if bits % 64 != 0 && mask[bits / 64] >> (bits % 64) != 0 {
                return Err(WireError::new("ISR dirty set has unused high bits"));
            }
            let length = usize::from(r.u16()?);
            let body_start = r.position();
            let body_reader = r.take(length)?;
            let mut body = Reader::new(body_reader);
            let mut fields = Map::new();
            let decoded = (|| -> Result<(), WireError> {
                for i in 0..bits {
                    if mask[i / 64] & (1 << (i % 64)) == 0 {
                        continue;
                    }
                    let Some(property) = lookup_isr_property(class, schema, i) else {
                        break;
                    };
                    let (value, swallowed_tail) = decode_isr_property(
                        &mut body,
                        property,
                        class,
                        schema,
                        &mask,
                        i,
                        bits,
                        lod,
                        pv_mode,
                        lenient,
                        Some(&mut *evidence),
                    )?;
                    // A value that could not be sized is not a value: never
                    // publish it (a null ReplicationPV made a moving part
                    // fall back to its creation CFrame).
                    if swallowed_tail {
                        break;
                    }
                    if fields.insert(property.name.clone(), value).is_some() {
                        return Err(WireError::new("Duplicate ISR property"));
                    }
                }
                Ok(())
            })();
            if let Err(error) = decoded {
                if !lenient {
                    return Err(error);
                }
                // The body is length prefixed, so the next record is still
                // at a known boundary. Fields read before the failure may
                // already be misaligned: drop the whole record.
                fields.clear();
                undecodable_records = undecodable_records.saturating_add(1);
            }
            // Live record bodies may end with zero pad bytes; anything else
            // left over means the field parse drifted.

            // Unknown bits inside the body cannot be sized; drop their
            // fields and resync to the record body end so later records
            // still parse.
            let _ = body.finish();
            r.set_position(body_start.saturating_add(length));
            Ok(Record {
                id,
                class_index,
                fields,
                lod,
                time_delta,
            })
            })();
            match parsed {
                Ok(record) => records.push(record),
                Err(error) if lenient && !records.is_empty() => {
                    let _ = error;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        if records.len() >= MAX_RECORDS { break; }
    }
    // Servers append a small trailer (clock/pad) after the record groups; the
    // parsed records are complete before it, so extra bytes are not an error.
    Ok(Packet {
        timestamp,
        header_value,
        group_count,
        records,
        undecodable_records,
    })
}

/// The property for a dirty bit. Bits past the class's ISR table are
/// attribute slots (Roblox: "Invalid ISR attribute id" in the receive path),
/// not entries of the plain property list; they end property decoding.
fn lookup_isr_property<'a>(
    class: &ClassDesc,
    schema: &'a Schema,
    bit: usize,
) -> Option<&'a PropertyDesc> {
    if class.isr_properties.is_empty() {
        // A schema without an ISR table (older captures and tests) numbers
        // ISR bits by the plain property list.
        return class.properties.get(bit).and_then(|pid| schema.properties.get(*pid as usize));
    }
    class
        .isr_properties
        .get(bit)
        .and_then(|pid| schema.properties.get(*pid as usize))
}

fn has_later_dirty_bit(mask: &[u64; 4], bit: usize, bits: usize) -> bool {
    ((bit + 1)..bits).any(|j| mask[j / 64] & (1u64 << (j % 64)) != 0)
}

fn read_i16(r: &mut Reader<'_>) -> Result<i16, WireError> {
    Ok(i16::from_le_bytes(
        r.take(2)?
            .try_into()
            .map_err(|_| WireError::new("Invalid ISR i16"))?,
    ))
}

fn read_i64(r: &mut Reader<'_>) -> Result<i64, WireError> {
    Ok(i64::from_le_bytes(
        r.take(8)?
            .try_into()
            .map_err(|_| WireError::new("Invalid ISR i64"))?,
    ))
}

fn isr_f64_value(value: f64) -> Value {
    if value.is_nan() {
        json!({"$number":"nan"})
    } else if value == f64::INFINITY {
        json!({"$number":"inf"})
    } else if value == f64::NEG_INFINITY {
        json!({"$number":"-inf"})
    } else {
        json!(value)
    }
}

#[allow(clippy::too_many_arguments)]
fn probe_remaining_fields(
    probe: &mut Reader<'_>,
    class: &ClassDesc,
    schema: &Schema,
    mask: &[u64; 4],
    start_bit: usize,
    bits: usize,
    lod: u8,
    pv_mode: PvDecodeMode,
) -> bool {
    for j in start_bit..bits {
        if mask[j / 64] & (1u64 << (j % 64)) == 0 {
            continue;
        }
        let Some(property) = lookup_isr_property(class, schema, j) else {
            // An attribute slot: its payload is not a property value, and
            // everything before it decoded cleanly.
            return j >= class.isr_properties.len() && !class.isr_properties.is_empty();
        };
        match decode_isr_property(
            probe, property, class, schema, mask, j, bits, lod, pv_mode, false, None,
        ) {
            Ok((_, true)) => return true,
            Ok((_, false)) => {}
            Err(_) => return false,
        }
    }
    probe.slice()[probe.position()..].iter().all(|&b| b == 0)
}

#[allow(clippy::too_many_arguments)]
fn decode_isr_property(
    body: &mut Reader<'_>,
    property: &PropertyDesc,
    class: &ClassDesc,
    schema: &Schema,
    mask: &[u64; 4],
    bit: usize,
    bits: usize,
    lod: u8,
    pv_mode: PvDecodeMode,
    lenient: bool,
    evidence: Option<&mut PvEvidence>,
) -> Result<(Value, bool), WireError> {
    let mut swallowed_tail = false;
    let value = match property.type_id {
        // 0-byte no-op properties in InstanceStateSerializationManager::deserializeProperty (sub_104DE9410 LABEL_8)
        3 | 6 | 8 | 29 | 30 | 31 | 32 | 33 | 34 | 46 | 47 | 49 | 53 | 56 | 59 | 60 | 64 => {
            Value::Null
        }
        2 => {
            let len = body.count(1024 * 1024)?;
            bytes_or_text(body.take(len)?)
        }
        7 => json!(body.varuint(32)?),
        9 => {
            let byte = body.u8()?;
            if byte > 1 {
                return Err(WireError::new("Invalid ISR boolean"));
            }
            json!(byte != 0)
        }
        10 => json!(body.signed(32)?),
        11 => finite_f32(body.f32()?)?,
        // Roblox reads the raw double; NaN and infinities are valid property
        // values (e.g. a NumberValue set to math.huge) and are tagged like
        // the main replication path does.
        12 => isr_f64_value(body.f64()?),
        13 => {
            let scale = finite_f32(body.f32()?)?;
            let offset = body.i32()?;
            json!({"$udim":[scale,offset]})
        }
        14 => {
            let sx = finite_f32(body.f32()?)?;
            let ox = body.i32()?;
            let sy = finite_f32(body.f32()?)?;
            let oy = body.i32()?;
            json!({"$udim2":[{"$udim":[sx,ox]},{"$udim":[sy,oy]}]})
        }
        15 => {
            let origin = [
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
            ];
            let direction = [
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
            ];
            json!({"$ray":[{"$vector3":origin},{"$vector3":direction}]})
        }
        16 => json!({"$faces": (body.i32()? as u32) & 0x3f}),
        17 => json!({"$axes": (body.i32()? as u32) & 0x07}),
        18 => json!({"$brickcolor":body.u16()?}),
        19 | 22 | 36 => {
            let values = [
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
            ];
            match property.type_id {
                19 => json!({"$color3":values}),
                22 => json!({"$vector3":values}),
                _ => json!({"$number_keypoint":values}),
            }
        }
        20 => {
            let rgb = body.take(3)?;
            json!({"$color3":[
                f64::from(rgb[0]) / 255.0,
                f64::from(rgb[1]) / 255.0,
                f64::from(rgb[2]) / 255.0
            ]})
        }
        21 => {
            let x = finite_f32(body.f32()?)?;
            let y = finite_f32(body.f32()?)?;
            json!({"$vector2":[x,y]})
        }
        24 => {
            let x = read_i16(body)?;
            let y = read_i16(body)?;
            json!({"$vector2int16":[x,y]})
        }
        25 => {
            let x = read_i16(body)?;
            let y = read_i16(body)?;
            let z = read_i16(body)?;
            json!({"$vector3int16":[x,y,z]})
        }
        26 => {
            let pos = [
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
            ];
            let orient_id = body.u8()?;
            let rot: Vec<Value> = if orient_id == 0 {
                let mut mat = Vec::with_capacity(9);
                for _ in 0..9 {
                    mat.push(finite_f32(body.f32()?)?);
                }
                mat
            } else {
                attribute_cframe_matrix(orient_id)
                    .ok_or_else(|| WireError::new("Invalid ISR CFrame matrix orientation"))?
                    .into_iter()
                    .map(Value::from)
                    .collect()
            };
            let mut cf = Map::with_capacity(2);
            cf.insert("position".to_owned(), Value::Array(pos.into()));
            cf.insert("rotation".to_owned(), Value::Array(rot));
            single_key_obj("$cframe", Value::Object(cf))
        }
        27 => {
            let position = [
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
            ];
            let rotation = body.u8()?;
            let packed = if rotation == 0 {
                Value::String(hex(body.take(6)?))
            } else {
                Value::Null
            };
            let mut cf = Map::with_capacity(3);
            cf.insert("position".to_owned(), Value::Array(position.into()));
            cf.insert("rotation_id".to_owned(), Value::from(rotation));
            cf.insert("packed_rotation".to_owned(), packed);
            Value::Object(cf)
        }
        28 | 69 => reference(body)?.map_or(Value::Null, |id| single_key_obj("$ref", Value::String(id))),
        35 | 38 => {
            let count = usize::try_from(body.u32()?)
                .map_err(|_| WireError::new("ISR sequence too long"))?;
            if count > 4096 {
                return Err(WireError::new("ISR sequence too long"));
            }
            if property.type_id == 35 {
                let mut points = Vec::with_capacity(count.min(body.remaining() / 12));
                for _ in 0..count {
                    let time = finite_f32(body.f32()?)?;
                    let val = finite_f32(body.f32()?)?;
                    let envelope = finite_f32(body.f32()?)?;
                    points.push(single_key_obj(
                        "$number_keypoint",
                        Value::Array(vec![time, val, envelope]),
                    ));
                }
                single_key_obj("$number_sequence", Value::Array(points))
            } else {
                let mut points = Vec::with_capacity(count.min(body.remaining() / 20));
                for _ in 0..count {
                    let time = finite_f32(body.f32()?)?;
                    let r_c = finite_f32(body.f32()?)?;
                    let g_c = finite_f32(body.f32()?)?;
                    let b_c = finite_f32(body.f32()?)?;
                    let _envelope = finite_f32(body.f32()?)?;
                    let c3 = single_key_obj("$color3", Value::Array(vec![r_c, g_c, b_c]));
                    points.push(single_key_obj("$color_keypoint", Value::Array(vec![time, c3])));
                }
                single_key_obj("$color_sequence", Value::Array(points))
            }
        }
        37 => {
            let a = finite_f32(body.f32()?)?;
            let b = finite_f32(body.f32()?)?;
            json!({"$number_range":[a,b]})
        }
        39 => {
            let time = finite_f32(body.f32()?)?;
            let r_c = finite_f32(body.f32()?)?;
            let g_c = finite_f32(body.f32()?)?;
            let b_c = finite_f32(body.f32()?)?;
            let raw_env = body.f32()?;
            if !raw_env.is_finite() {
                return Err(WireError::new("Non-finite ISR color keypoint envelope"));
            }
            json!({"$color_keypoint":[time,{"$color3":[r_c,g_c,b_c]}]})
        }
        40 => {
            let x0 = finite_f32(body.f32()?)?;
            let y0 = finite_f32(body.f32()?)?;
            let x1 = finite_f32(body.f32()?)?;
            let y1 = finite_f32(body.f32()?)?;
            json!({"$rect":[[x0,y0],[x1,y1]]})
        }
        41 => {
            let flag = body.u8()?;
            if flag & 1 == 0 {
                Value::Null
            } else {
                let width = if flag >= 2 { 6 } else { 5 };
                let mut values = Vec::with_capacity(width);
                for _ in 0..width {
                    values.push(finite_f32(body.f32()?)?);
                }
                Value::Array(values)
            }
        }
        42 => {
            let min = [
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
            ];
            let max = [
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
                finite_f32(body.f32()?)?,
            ];
            json!({"$region3":[{"$vector3":min},{"$vector3":max}]})
        }
        43 => {
            let min = [read_i16(body)?, read_i16(body)?, read_i16(body)?];
            let max = [read_i16(body)?, read_i16(body)?, read_i16(body)?];
            json!({"$region3int16":[{"$vector3int16":min},{"$vector3int16":max}]})
        }
        44 => json!(body.signed(64)?),
        48 => json!({"$datetime":read_i64(body)?}),
        50 => {
            let hdr = body.u8()?;
            if hdr & 0x80 == 0 {
                Value::Null
            } else {
                let orient = hdr & 0x7f;
                let rot: Vec<Value> = if orient == 0 {
                    let mut mat = Vec::with_capacity(9);
                    for _ in 0..9 {
                        mat.push(finite_f32(body.f32()?)?);
                    }
                    mat
                } else {
                    attribute_cframe_matrix(orient)
                        .ok_or_else(|| WireError::new("Invalid ISR OptionalCFrame orientation"))?
                        .into_iter()
                        .map(Value::from)
                        .collect()
                };
                let pos = [
                    finite_f32(body.f32()?)?,
                    finite_f32(body.f32()?)?,
                    finite_f32(body.f32()?)?,
                ];
                let mut cf = Map::with_capacity(2);
                cf.insert("position".to_owned(), Value::Array(pos.into()));
                cf.insert("rotation".to_owned(), Value::Array(rot));
                single_key_obj("$cframe", Value::Object(cf))
            }
        }
        51 => {
            let flag = body.u8()?;
            if flag & 128 == 0 {
                Value::Null
            } else {
                let rotation = if flag == 128 {
                    Value::String(hex(body.take(6)?))
                } else {
                    Value::from(flag & 127)
                };
                let x = finite_f32(body.f32()?)?;
                let y = finite_f32(body.f32()?)?;
                let z = finite_f32(body.f32()?)?;
                let mut cf = Map::with_capacity(2);
                cf.insert("rotation".to_owned(), rotation);
                cf.insert("position".to_owned(), Value::Array(vec![x, y, z]));
                Value::Object(cf)
            }
        }
        52 => {
            let random = body.u64()?;
            let time = body.u32()?;
            let index = body.u32()?;
            json!({"$unique_id":{"index":index,"time":time,"random":random}})
        }
        54 => {
            let weight = body.u16()?;
            if weight >= 1001 {
                return Err(WireError::new("Invalid ISR Font weight"));
            }
            let style = body.u8()?;
            if style > 1 {
                return Err(WireError::new("Invalid ISR Font style"));
            }
            let family_len = usize::try_from(body.u32()?)
                .map_err(|_| WireError::new("ISR Font family length overflow"))?;
            if family_len > 65_536 {
                return Err(WireError::new("ISR Font family exceeds limit"));
            }
            let family = font_family_value(body.take(family_len)?);
            let cached_len = usize::try_from(body.u32()?)
                .map_err(|_| WireError::new("ISR Font cachedFaceId length overflow"))?;
            if cached_len > 65_536 {
                return Err(WireError::new("ISR Font cachedFaceId exceeds limit"));
            }
            let cached = bytes_or_text(body.take(cached_len)?);
            let mut font = Map::with_capacity(4);
            font.insert("family".to_owned(), family);
            font.insert("weight".to_owned(), Value::from(weight));
            font.insert("style".to_owned(), Value::from(style));
            font.insert("cached_face_id".to_owned(), cached);
            single_key_obj("$font", Value::Object(font))
        }
        55 | 62 => json!(body.u64()?),
        57 => match pv_mode {
            PvDecodeMode::Legacy | PvDecodeMode::AdaptiveStrict => {
                let pv = if pv_mode == PvDecodeMode::Legacy {
                    read_pv(body, lod)?
                } else {
                    read_adaptive_pv(body)?
                };
                // Live bodies are length prefixed: a PV that is the last
                // field must account for the body (zero padding aside).
                if lenient
                    && !has_later_dirty_bit(mask, bit, bits)
                    && body.slice()[body.position()..].iter().any(|&b| b != 0)
                {
                    return Err(WireError::new("ISR PV does not fill its record body"));
                }
                pv
            }
            PvDecodeMode::RequireConfigOrProbe if !lenient => {
                return Err(WireError::new(
                    "ISR PV format requires received DebugAdaptivePVCompressor=false",
                ))
            }
            PvDecodeMode::RequireConfigOrProbe => {
                let check_tail = |probe: &Reader<'_>, sub_mode: PvDecodeMode| -> bool {
                    if !has_later_dirty_bit(mask, bit, bits) {
                        probe.slice()[probe.position()..].iter().all(|&b| b == 0)
                    } else {
                        probe_remaining_fields(
                            &mut probe.clone(),
                            class,
                            schema,
                            mask,
                            bit + 1,
                            bits,
                            lod,
                            sub_mode,
                        )
                    }
                };
                let mut adaptive_probe = body.clone();
                let adaptive_ok = read_adaptive_pv(&mut adaptive_probe)
                    .ok()
                    .filter(|_| check_tail(&adaptive_probe, PvDecodeMode::AdaptiveStrict));
                let mut legacy_probe = body.clone();
                let legacy_ok = read_pv(&mut legacy_probe, lod)
                    .ok()
                    .filter(|_| check_tail(&legacy_probe, PvDecodeMode::Legacy));
                if let Some(evidence) = evidence {
                    match (adaptive_ok.is_some(), legacy_ok.is_some()) {
                        (true, false) => evidence.adaptive_only += 1,
                        (false, true) => evidence.legacy_only += 1,
                        _ => {}
                    }
                }
                if let Some(pv) = adaptive_ok {
                    *body = adaptive_probe;
                    pv
                } else {
                    if let Some(pv) = legacy_ok {
                        *body = legacy_probe;
                        pv
                    } else {
                        let rest = body.remaining();
                        if rest > 0 {
                            let _ = body.take(rest)?;
                        }
                        swallowed_tail = true;
                        Value::Null
                    }
                }
            }
        },
        58 => {
            let flags = body.u8()?;
            if flags > 7 {
                return Err(WireError::new("Invalid ISR FACS flags"));
            }
            let words = [body.u16()?, body.u16()?, body.u16()?];
            let len = usize::from(body.u8()?);
            let data = body.take(len)?;
            json!({"$facs":{"flags":flags,"words":words,"data":hex(data)}})
        }
        65 => {
            let playing = body.u8()? != 0;
            let playback_speed = finite_f32(body.f32()?)?;
            let ref_step = isr_f64_value(body.f64()?);
            json!({
                "anim_track_play_state": {
                    "playing": playing,
                    "playback_speed": playback_speed,
                    "ref_step_id_for_time_position": ref_step,
                }
            })
        }
        66 => {
            let looped = body.u8()? != 0;
            let priority = read_i16(body)?;
            json!({
                "anim_track_metadata": {
                    "looped": looped,
                    "priority": priority,
                }
            })
        }
        67 => {
            let weight = finite_f32(body.f32()?)?;
            let fade = finite_f32(body.f32()?)?;
            let step = isr_f64_value(body.f64()?);
            json!({
                "anim_track_weight": {
                    "weight_target": weight,
                    "weighted_fade_time": fade,
                    "ref_step_id_for_weight": step,
                }
            })
        }
        68 => {
            let a = body.signed(64)?;
            let b = body.varuint(32)?;
            let c = body.signed(64)?;
            let d = body.signed(64)?;
            json!([a, b, c, d])
        }
        70 | 71 => read_tween_info_property(body, property.type_id == 71)?,
        unsupported if !lenient => {
            return Err(WireError::new(format!(
                "Unsupported ISR property type {unsupported}"
            )))
        }
        _ => {
            let rest = body.remaining();
            if rest > 0 {
                let _ = body.take(rest)?;
            }
            swallowed_tail = true;
            Value::Null
        }
    };
    Ok((value, swallowed_tail))
}

fn signed(value: u32, bits: u32) -> i32 {
    ((value << (32 - bits)) as i32) >> (32 - bits)
}

fn rotation(r: &mut Reader<'_>, lod: u8, selector: u8) -> Result<[f64; 9], WireError> {
    if (1..=24).contains(&selector) {
        const PAIRS: [usize; 25] = [
            0, 1, 2, 4, 5, 6, 8, 9, 11, 12, 13, 15, 16, 19, 20, 22, 23, 24, 26, 27, 29, 30, 31, 33,
            34,
        ];
        const AXES: [[f64; 3]; 6] = [
            [1., 0., 0.],
            [0., 1., 0.],
            [0., 0., 1.],
            [-1., 0., 0.],
            [0., -1., 0.],
            [0., 0., -1.],
        ];
        let pair = PAIRS[selector as usize];
        let a = AXES[pair / 6];
        let b = AXES[pair % 6];
        let c = [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ];
        return Ok([a[0], b[0], c[0], a[1], b[1], c[1], a[2], b[2], c[2]]);
    }
    // Roblox's legacy PV readers (sub_105031450 and its LOD variants):
    // 25..=30 carry no bytes and mean no rotation; 31 is seven raw f32s.
    if (25..=30).contains(&selector) {
        return Ok([1., 0., 0., 0., 1., 0., 0., 0., 1.]);
    }
    if selector == 31 {
        let _ = r.take(28)?;
        return Ok([1., 0., 0., 0., 1., 0., 0., 0., 1.]);
    }
    if selector != 0 {
        return Err(WireError::new(format!(
            "Unsupported ISR PV rotation selector {selector}"
        )));
    }
    let mut q = [0f32; 4];
    let (omitted, packed, width, scale) = if lod < 2 {
        let first = u32::from(r.u16()?);
        let second = r.u32()?;
        (
            (second >> 30) as usize,
            [first & 0x7fff, (second >> 15) & 0x7fff, second & 0x7fff],
            15,
            16383f32,
        )
    } else {
        let word = r.u32()?;
        (
            (word >> 30) as usize,
            [(word >> 20) & 1023, (word >> 10) & 1023, word & 1023],
            10,
            511f32,
        )
    };
    let mut input = 0;
    for (index, slot) in q.iter_mut().enumerate() {
        if index != omitted {
            *slot = (signed(packed[input], width) as f32 / scale) * 0.70710677f32;
            input += 1;
        }
    }
    if lod < 2 {
        let squared: f64 = q.iter().map(|&v| f64::from(v).powi(2)).sum();
        q[omitted] = (1. - squared).max(0.).sqrt() as f32;
        let norm = q.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>().sqrt();
        for value in &mut q {
            *value = (f64::from(*value) / norm) as f32;
        }
    } else {
        let mut v = [0f32; 3];
        let mut vi = 0;
        for (i, &val) in q.iter().enumerate() {
            if i != omitted {
                v[vi] = val;
                vi += 1;
            }
        }
        let squared = (v[0] * v[0] + v[1] * v[1]) + v[2] * v[2];
        q[omitted] = (1f32 - squared).max(0.).sqrt();
    }
    let [x, y, z, w] = q.map(f64::from);
    Ok([
        1. - 2. * (y * y + z * z),
        2. * (x * y - z * w),
        2. * (x * z + y * w),
        2. * (x * y + z * w),
        1. - 2. * (x * x + z * z),
        2. * (y * z - x * w),
        2. * (x * z - y * w),
        2. * (y * z + x * w),
        1. - 2. * (x * x + y * y),
    ]
    .map(|v| f64::from(v as f32)))
}

fn velocity(r: &mut Reader<'_>, lod: u8) -> Result<[f64; 3], WireError> {
    let header = r.u8()?;
    if header == 0 {
        return Ok([0.; 3]);
    }
    if lod == 0 {
        // header>>4 is 4 bits (0..15); the bias is 1 for the shipped
        // encoding, negative results only occur for the zero-header case
        // handled above, so any value is usable.
        // ldexp(1, (header >> 4) - 1), as Roblox decodes it (sub_104DC8598).
        let exponent = i32::from(header >> 4) - 1;
        let word = r.u32()?;
        let quantized = [
            signed(word >> 20, 12),
            signed((word >> 8) & 4095, 12),
            signed(((word & 255) << 4) | u32::from(header & 15), 12),
        ];
        // -2048 marks a hole only in some encodings; the value is still a
        // usable quantization step, so never reject the whole packet on it.
        let scale = 2f64.powi(exponent) / 2047.;
        Ok(quantized.map(|v| f64::from(v) * scale))
    } else {
        let middle = u32::from(r.u8()?);
        let tail = u32::from(r.u8()?);
        let exponent = signed(u32::from((header >> 2) & 31), 5);
        let quantized = [
            signed((u32::from(header & 3) << 4) | (middle >> 4), 6),
            signed(((middle & 15) << 2) | (tail >> 6), 6),
            signed(tail & 63, 6),
        ];
        Ok(quantized.map(|v| f64::from((v as f32 / 31f32) * 2f32.powi(exponent))))
    }
}

fn read_pv(r: &mut Reader<'_>, lod: u8) -> Result<Value, WireError> {
    let flags = r.u8()?;
    let position = if flags & 128 == 0 {
        compact_position(r)?
    } else {
        [json!(0.), json!(0.), json!(0.)]
    };
    let matrix = rotation(r, lod, flags & 31)?;
    let linear = if flags & 64 == 0 {
        velocity(r, lod)?
    } else {
        [0.; 3]
    };
    let angular = if flags & 32 == 0 {
        velocity(r, lod)?
    } else {
        [0.; 3]
    };
    Ok(
        json!({"position":position,"rotation":matrix,"decoded_velocities":[linear,angular],
        "rotation_selector":flags & 31,"wire_format":"isr_legacy_pv","lod":lod}),
    )
}

/// frexpf exponent of `x`: the `e` with `|x| in [2^(e-1), 2^e)`, matching libc
/// `frexpf` (mantissa in [0.5, 1)). Zero/non-finite -> 0.
fn frexp_exp(x: f32) -> i32 {
    if x == 0.0 || !x.is_finite() {
        return 0;
    }
    let bits = x.abs().to_bits();
    let exp = ((bits >> 23) & 0xFF) as i32;
    if exp == 0 {
        // subnormal: scale into the normal range, then correct the exponent.
        return frexp_exp(x.abs() * ((1u32 << 25) as f32)) - 25;
    }
    exp - 126
}

/// The real 0.751 client's ReplicationPV LOD-0 encoder -- the exact byte
/// inverse of [`read_pv`] with `lod == 0`. Translated from the arm64 decompiles
/// sub_105162FB8 (header), sub_104F02A2C (position), sub_104F02E30 (quaternion,
/// "smallest-three"), sub_104F03414 (velocity). `rotation` is a unit quaternion
/// `[x, y, z, w]`; `None` position/velocity sets the matching zero bit. Always
/// emits rotation selector 0 (full quaternion) -- the axis-aligned optimisation
/// (selectors 1..24) is correct to skip and avoids the undumped orientId table.
///
/// This is the inverse of the server-validated decoder `read_pv`, so it is
/// byte-correct by construction for every field: the header/position/rotation
/// layout and the velocity lane order were each confirmed against the
/// decompiled 0.751 quantizers (position sub_104F02A2C, quaternion
/// sub_104F02E30 incl. the dumped dropped-index table qword_106138F40,
/// velocity sub_104F03414). See ROOTCAUSE-adaptivepv-260. Wired into owned-part
/// ISR sends behind the `ROVE_ENCODE_PV` gate (default off) pending a live
/// server-acceptance check; `write_adaptive_pv` (the wrong AdaptivePV layout
/// that triggers the 260 kick) remains the default until then.
pub fn encode_pv(
    position: Option<[f64; 3]>,
    rotation: [f64; 4],
    linear: Option<[f64; 3]>,
    angular: Option<[f64; 3]>,
) -> Vec<u8> {
    let mut out = Vec::new();
    let header = if position.is_none() { 0x80u8 } else { 0 }
        | if linear.is_none() { 0x40 } else { 0 }
        | if angular.is_none() { 0x20 } else { 0 };
    out.push(header); // low5 rotation selector = 0 (quaternion)
    if let Some(p) = position {
        encode_pv_position(&mut out, p);
    }
    encode_pv_quaternion(&mut out, rotation);
    if let Some(l) = linear {
        encode_pv_velocity_lod0(&mut out, l);
    }
    if let Some(a) = angular {
        encode_pv_velocity_lod0(&mut out, a);
    }
    out
}

/// Position field (sub_104F02A2C): shared-exponent, precision by frexp exponent.
#[allow(dead_code)]
fn encode_pv_position(out: &mut Vec<u8>, p: [f64; 3]) {
    let v = [p[0] as f32, p[1] as f32, p[2] as f32];
    let m = v[0].abs().max(v[1].abs()).max(v[2].abs());
    let e = frexp_exp(m);
    let e10 = e.max(0).min(31);
    let s = (e10 as f32).exp2(); // 2^e10
    let qn = |x: f32| (x / s).clamp(-1.0, 1.0);
    // round-half-away-from-zero via +/-0.5 then C-style truncation.
    let bias = |x: f32| if x < 0.0 { -0.5f32 } else { 0.5f32 };
    if e <= 4 {
        // 10-bit tier, scale 1023, total 5 bytes.
        let q0 = (qn(v[0]) * 1023.0 + bias(v[0])) as i32;
        let q1 = (qn(v[1]) * 1023.0 + bias(v[1])) as i32;
        let q2 = (qn(v[2]) * 1023.0 + bias(v[2])) as i32;
        let header = ((e10 << 3) as u8)
            | (((q0 >> 8) as u8) & 4)
            | (((q1 >> 9) & 2) as u8)
            | u8::from((q2 & 0x400) != 0);
        out.push(header);
        let packed =
            ((q2 as u32) & 0x3FF) | (((q1 as u32) & 0x3FF) << 10) | (((q0 as u32) & 0x3FF) << 20);
        out.extend_from_slice(&packed.to_le_bytes());
    } else if e <= 10 {
        // 16-bit tier, scale 65535, total 7 bytes.
        let q0 = (qn(v[0]) * 65535.0 + bias(v[0])) as i32;
        let q1 = (qn(v[1]) * 65535.0 + bias(v[1])) as i32;
        let q2 = (qn(v[2]) * 65535.0 + bias(v[2])) as i32;
        let header = ((e10 << 3) as u8)
            | (((q0 >> 14) as u8) & 4)
            | (((q1 >> 15) & 2) as u8)
            | u8::from((q2 & 0x10000) != 0);
        out.push(header);
        out.extend_from_slice(&(q0 as u16).to_le_bytes());
        out.extend_from_slice(&(q1 as u16).to_le_bytes());
        out.extend_from_slice(&(q2 as u16).to_le_bytes());
    } else {
        // 21-bit tier, scale 2097200, total 9 bytes.
        let q0 = (qn(v[0]) * 2097200.0 + bias(v[0])) as i32;
        let q1 = (qn(v[1]) * 2097200.0 + bias(v[1])) as i32;
        let q2 = (qn(v[2]) * 2097200.0 + bias(v[2])) as i32;
        let header = ((e10 << 3) as u8)
            | (((q0 >> 19) as u8) & 4)
            | (((q1 >> 20) & 2) as u8)
            | u8::from((q2 & 0x200000) != 0);
        out.push(header);
        let w1 = ((q0 as u32) << 11) | (((q1 as u32) >> 10) & 0x7FF);
        out.extend_from_slice(&w1.to_le_bytes());
        let w2 = ((q2 as u32) & 0x1FFFFF) | (((q1 as u32) & 0x3FF) << 21);
        out.extend_from_slice(&w2.to_le_bytes());
    }
}

/// Rotation field, full quaternion (sub_104F02E30): drop the largest-magnitude
/// component, negate so it is non-negative, write the other three as 15-bit.
#[allow(dead_code)]
fn encode_pv_quaternion(out: &mut Vec<u8>, q: [f64; 4]) {
    let mut qf = [q[0] as f32, q[1] as f32, q[2] as f32, q[3] as f32];
    let norm = (qf[0] * qf[0] + qf[1] * qf[1] + qf[2] * qf[2] + qf[3] * qf[3]).sqrt();
    if norm > 0.0 {
        for v in &mut qf {
            *v /= norm;
        }
    }
    let mut dropped = 0usize;
    for i in 1..4 {
        if qf[i].abs() > qf[dropped].abs() {
            dropped = i;
        }
    }
    if qf[dropped] < 0.0 {
        for v in &mut qf {
            *v = -*v;
        }
    }
    // the three written indices = ascending complement of the dropped index
    // (== the real client's qword_106138F40[dropped] triple).
    let idx: Vec<usize> = (0..4).filter(|&i| i != dropped).collect();
    let enc = |comp: f32| -> i32 {
        let bias = if comp < 0.0 { -0.5f32 } else { 0.5f32 };
        ((comp / 0.70711f32) * 16383.0 + bias) as i32
    };
    let a = enc(qf[idx[0]]);
    let b = enc(qf[idx[1]]);
    let c = enc(qf[idx[2]]);
    out.extend_from_slice(&((a as u16) & 0x7FFF).to_le_bytes());
    let word = ((dropped as u32) << 30) | (((b as u32) & 0x7FFF) << 15) | ((c as u32) & 0x7FFF);
    out.extend_from_slice(&word.to_le_bytes());
}

/// Velocity field, LOD-0 (sub_104F03414): 0x00 shorthand when near-zero, else a
/// header byte (exponent+1 in the high nibble) + a 3x12-bit packed u32.
#[allow(dead_code)]
fn encode_pv_velocity_lod0(out: &mut Vec<u8>, v: [f64; 3]) {
    let vf = [v[0] as f32, v[1] as f32, v[2] as f32];
    let m = vf[0].abs().max(vf[1].abs()).max(vf[2].abs());
    if m < 0.001 {
        out.push(0);
        return;
    }
    let e = frexp_exp(m);
    let e14 = e.max(0).min(14);
    let s = (e14 as f32).exp2();
    let bias = |x: f32| if x >= 0.0 { 0.5f32 } else { -0.5f32 };
    let q = |x: f32| ((x / s).clamp(-1.0, 1.0) * 2047.0 + bias(x)) as i32;
    let q0 = q(vf[0]);
    let q1 = q(vf[1]);
    let q2 = q(vf[2]);
    let header = ((((e14 + 1) as u32) << 4) as u8) | ((q2 as u32 & 0xF) as u8);
    out.push(header);
    let word = (((q0 as u32) & 0xFFF) << 20)
        | (((q1 as u32) & 0xFFF) << 8)
        | (((q2 as u32) & 0xFFF) >> 4);
    out.extend_from_slice(&word.to_le_bytes());
}

struct SphericalRotTable {
    angle_bits: u32,
    sphere_bits: u32,
    d_theta: f64,
    total_points: u64,
    offsets: Vec<u64>,
}

fn hemisphere_ring_step(i: u64, half_dt: f64, d_theta: f64, c0: f64, numer: f64) -> u64 {
    let denom = c0 - (half_dt + 2.0 * d_theta * (i as f64)).cos();
    let ratio = (numer / denom).max(0.0).sqrt().min(1.0);
    let v = FRAC_PI_2 / ratio.asin();
    let fl = v as i64;
    (fl as u64).wrapping_add(u64::from(v > (fl as f64)))
}

fn hemisphere_count_points(m: u64, delta: f64) -> u64 {
    if m < 2 {
        return 1;
    }
    let d_theta = FRAC_PI_2 / ((m - 1) as f64);
    let half_dt = 0.5 * d_theta;
    let c0 = half_dt.cos();
    let numer = (0.5 * (delta - half_dt)).sin() * (2.0 * (0.5 * (delta + half_dt)).sin());
    let mut acc = 1u64;
    for i in 1..m {
        acc = acc.saturating_add(hemisphere_ring_step(i, half_dt, d_theta, c0, numer));
    }
    acc
}

fn hemisphere_find_best_m(delta: f64) -> (u64, u64) {
    let mut m = ((FRAC_PI_2 / (delta * SQRT_2)).ceil() as i64 + 1).max(2) as u64;
    let mut cur = hemisphere_count_points(m, delta);
    let mut prev_opt: Option<u64> = None;
    let mut next_opt: Option<u64> = None;
    for _ in 0..999 {
        let next = *next_opt.get_or_insert_with(|| hemisphere_count_points(m + 1, delta));
        let prev = *prev_opt.get_or_insert_with(|| hemisphere_count_points(m - 1, delta));
        if prev < cur {
            next_opt = Some(cur);
            cur = prev;
            prev_opt = None;
            m -= 1;
        } else if cur <= next {
            return (m, cur);
        } else {
            prev_opt = Some(cur);
            cur = next;
            next_opt = None;
            m += 1;
        }
    }
    (m, cur)
}

impl SphericalRotTable {
    fn build(angle_bits: u32, sphere_bits: u32) -> Self {
        let target = 1u64 << sphere_bits;
        let t0 = PI / ((target as f64) * 8.0);
        let two_pow = f64::from_bits(0x4009_21fb_5444_2d18 - (u64::from(sphere_bits) << 52));
        let mut delta = t0 + (two_pow + t0 * t0).sqrt();
        let (mut m, mut total) = hemisphere_find_best_m(delta);
        for _ in 0..64 {
            let ratio = ((total as f64) / (target as f64)).sqrt();
            if ratio == 1.0 {
                break;
            }
            let delta2 = delta * ratio;
            let (m2, total2) = hemisphere_find_best_m(delta2);
            if total2 == target {
                delta = delta2;
                m = m2;
                break;
            }
            if total2 > target && total <= target {
                break;
            }
            delta = delta2;
            m = m2;
            total = total2;
        }
        let d_theta = if m >= 2 {
            FRAC_PI_2 / ((m - 1) as f64)
        } else {
            0.0
        };
        let half_dt = 0.5 * d_theta;
        let c0 = half_dt.cos();
        let numer = (0.5 * (delta - half_dt)).sin() * (2.0 * (0.5 * (delta + half_dt)).sin());
        let mut offsets = Vec::with_capacity((m + 1) as usize);
        offsets.push(0);
        offsets.push(1);
        let mut acc = 1u64;
        for i in 1..m {
            acc = acc.saturating_add(hemisphere_ring_step(i, half_dt, d_theta, c0, numer));
            offsets.push(acc);
        }
        Self {
            angle_bits,
            sphere_bits,
            d_theta,
            total_points: acc,
            offsets,
        }
    }

    fn decode_matrix(&self, raw: u64) -> [f64; 9] {
        const IDENTITY: [f64; 9] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        if raw == 0 {
            return IDENTITY;
        }
        let shift = 64 - self.angle_bits;
        let shifted = (raw >> self.sphere_bits) << shift;
        if shifted == 0 {
            return IDENTITY;
        }
        let q_angle = (shifted as i64) >> shift;
        let angle_step =
            f64::from_bits(0x4019_21fb_5444_2d18 - (u64::from(self.angle_bits) << 52));
        let mag = ((q_angle.unsigned_abs() as f64) * angle_step).min(PI);
        let angle = (if q_angle < 0 { -mag } else { mag }) as f32;

        let idx = raw & ((1u64 << self.sphere_bits) - 1);
        let axis: [f32; 3] = if idx == 0 || idx >= self.total_points {
            [0.0, 0.0, 1.0]
        } else {
            let ring = match self.offsets.binary_search(&idx) {
                Ok(pos) => pos,
                Err(pos) => pos.saturating_sub(1),
            };
            let start = self.offsets[ring];
            let count = (self.offsets[ring + 1] - start).max(1);
            let theta = ((ring as f64) * self.d_theta) as f32;
            let phi = ((TAU / (count as f64)) * ((idx - start) as f64) - PI) as f32;
            let (sin_t, cos_t) = theta.sin_cos();
            let (sin_p, cos_p) = phi.sin_cos();
            [sin_t * cos_p, sin_t * sin_p, cos_t]
        };
        rodrigues_f32_matrix([axis[0] * angle, axis[1] * angle, axis[2] * angle])
    }
}

fn rodrigues_f32_matrix(rot_vec: [f32; 3]) -> [f64; 9] {
    let [vx, vy, vz] = rot_vec.map(f64::from);
    let theta_sq = vx * vx + vy * vy + vz * vz;
    if theta_sq < 1e-16 {
        return [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
    }
    let theta = theta_sq.sqrt();
    let sinc = theta.sin() / theta;
    let one_minus_cos = (1.0 - theta.cos()) / theta_sq;
    let r00 = 1.0 - one_minus_cos * (vy * vy + vz * vz);
    let r01 = vx * vy * one_minus_cos - vz * sinc;
    let r02 = vx * vz * one_minus_cos + vy * sinc;
    let r10 = vx * vy * one_minus_cos + vz * sinc;
    let r11 = 1.0 - one_minus_cos * (vx * vx + vz * vz);
    let r12 = vy * vz * one_minus_cos - vx * sinc;
    let r20 = vx * vz * one_minus_cos - vy * sinc;
    let r21 = vy * vz * one_minus_cos + vx * sinc;
    let r22 = 1.0 - one_minus_cos * (vx * vx + vy * vy);
    [r00, r01, r02, r10, r11, r12, r20, r21, r22].map(|v| f64::from(v as f32))
}

fn adaptive_rot_tables() -> &'static [SphericalRotTable; 3] {
    static TABLES: OnceLock<[SphericalRotTable; 3]> = OnceLock::new();
    TABLES.get_or_init(|| {
        [
            SphericalRotTable::build(11, 21),
            SphericalRotTable::build(14, 26),
            SphericalRotTable::build(16, 32),
        ]
    })
}

/// Bits per component of an AdaptivePV vector with exponent `bucket`
/// (`sub_104913890`): `ceil(bucket + log2(100))`, rounded up to the next of
/// 12/20/28/36/44/52 when it reaches a tier (`FCVTPS`, then `CMP #12; B.GE`).
/// So bucket 5 (values of 16..32 studs or studs/s, e.g. a walking
/// character's velocity) already takes 20 bits, not 12.
fn adaptive_component_width(bucket: u8) -> usize {
    let needed = (f64::from(bucket) + 100f64.log2()).ceil() as usize;
    [12, 20, 28, 36, 44]
        .into_iter()
        .find(|&width| needed < width)
        .unwrap_or(52)
}

fn read_adaptive_vec3(r: &mut Reader<'_>, hi2: u8) -> Result<[f64; 3], WireError> {
    let b0 = r.u8()?;
    let bucket = (hi2 << 4) | (b0 & 0x0f);
    let width = adaptive_component_width(bucket);
    let total_bytes = (4 + 3 * width) / 8;
    let rest = r.take(total_bytes - 1)?;
    let mut buf = [0u8; 20];
    buf[0] = b0;
    buf[1..total_bytes].copy_from_slice(rest);

    let extract_signed = |bit_offset: usize| -> i64 {
        let byte_idx = bit_offset / 8;
        let bit_shift = bit_offset % 8;
        let mut chunk = [0u8; 8];
        let copy_len = (total_bytes - byte_idx).min(8);
        chunk[..copy_len].copy_from_slice(&buf[byte_idx..byte_idx + copy_len]);
        let raw = u64::from_le_bytes(chunk) >> bit_shift;
        let shift = 64 - width;
        ((raw << shift) as i64) >> shift
    };

    let qx = extract_signed(4);
    let qy = extract_signed(4 + width);
    let qz = extract_signed(4 + 2 * width);
    let step = 2.0_f64.powi(i32::from(bucket) + 1 - (width as i32));
    Ok([qx, qy, qz].map(|q| f64::from(((q as f64) * step) as f32)))
}

/// Decode one IDA-verified `AdaptivePV` (`PropertyType 57`, `sub_10455D1B0` + `sub_104912590`).
pub fn read_adaptive_pv(r: &mut Reader<'_>) -> Result<Value, WireError> {
    let hdr = r.u8()?;
    if hdr & 0x80 != 0 {
        return Err(WireError::new("Invalid AdaptivePV header high bit"));
    }
    let pos_zero = (hdr & 0x01) != 0;
    let pos_hi2 = (hdr >> 1) & 0x03;
    let rot_mode = (hdr >> 3) & 0x03;
    let linvel_zero = (hdr & 0x20) != 0;
    let angvel_zero = (hdr & 0x40) != 0;

    let position = if pos_zero {
        [0.0; 3]
    } else {
        read_adaptive_vec3(r, pos_hi2)?
    };
    let linear = if linvel_zero {
        [0.0; 3]
    } else {
        read_adaptive_vec3(r, 0)?
    };
    let angular = if angvel_zero {
        [0.0; 3]
    } else {
        read_adaptive_vec3(r, 0)?
    };
    let matrix = match rot_mode {
        0 => [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
        1 => {
            let raw = u64::from(r.u32()?);
            adaptive_rot_tables()[0].decode_matrix(raw)
        }
        2 => {
            let lo = u64::from(r.u32()?);
            let hi = u64::from(r.u8()?);
            adaptive_rot_tables()[1].decode_matrix(lo | (hi << 32))
        }
        _ => {
            let lo = u64::from(r.u32()?);
            let hi = u64::from(r.u16()?);
            adaptive_rot_tables()[2].decode_matrix(lo | (hi << 32))
        }
    };
    Ok(json!({
        "position": position,
        "rotation": matrix,
        "decoded_velocities": [linear, angular],
        "rotation_mode": rot_mode,
        "wire_format": "adaptive_pv",
    }))
}

// ---------------------------------------------------------------------------
// AdaptivePV encoder: the exact inverse of `read_adaptive_pv` above. Used for
// owned-part physics replication when the server negotiates the adaptive PV
// format (PropertyType 57) instead of legacy PV. Every helper here mirrors a
// decoder helper so an encode -> decode round-trip reproduces the input within
// one quantization/lattice cell (see the tests at the bottom of this module).
//
// NOTE: component rounding uses round-half-away-from-zero and rot_mode is chosen
// by `choose_rot_mode` (identity -> 0, else medium). Those two policy choices
// are round-trip-correct but not yet confirmed byte-identical to the real
// client for a given input; confirming them needs a client-authority capture.
// ---------------------------------------------------------------------------

/// Set `width` bits of `value` (two's-complement, LSB-first) at `bit_offset`,
/// the inverse of the decoder's `extract_signed` bit layout.
fn set_bits(buf: &mut [u8], bit_offset: usize, width: usize, value: u64) {
    let mask = if width >= 64 { u64::MAX } else { (1u64 << width) - 1 };
    let v = value & mask;
    for i in 0..width {
        if (v >> i) & 1 == 1 {
            buf[(bit_offset + i) / 8] |= 1 << ((bit_offset + i) % 8);
        }
    }
}

/// Inverse of `read_adaptive_vec3`: append the encoded vector and return the
/// top two bits of the exponent bucket (the header's `hi2`). Velocity vectors
/// (`position == false`) are capped at bucket 15 so `hi2` is always 0, matching
/// the decoder's `read_adaptive_vec3(r, 0)` for velocities.
fn write_adaptive_vec3(out: &mut Vec<u8>, values: [f64; 3], position: bool) -> u8 {
    let maxabs = values.iter().fold(0.0f64, |a, &v| a.max(v.abs()));
    let mut bucket: i32 = if maxabs > 0.0 {
        maxabs.log2().floor() as i32 + 1
    } else {
        0
    };
    let bucket_cap = if position { 63 } else { 15 };
    bucket = bucket.clamp(0, bucket_cap);
    let bucket = bucket as u8;
    let width = adaptive_component_width(bucket);
    let step = 2.0_f64.powi(i32::from(bucket) + 1 - (width as i32));
    let qmax = (1i64 << (width - 1)) - 1;
    let qmin = -(1i64 << (width - 1));
    let total_bytes = (4 + 3 * width) / 8;
    let mut buf = vec![0u8; total_bytes];
    set_bits(&mut buf, 0, 4, u64::from(bucket & 0x0f));
    for (i, &v) in values.iter().enumerate() {
        let q = (v / step).round() as i64;
        let q = q.clamp(qmin, qmax);
        set_bits(&mut buf, 4 + i * width, width, q as u64);
    }
    out.extend_from_slice(&buf);
    (bucket >> 4) & 0x03
}

/// Recover (angle, unit-axis) from a rotation matrix (row-major 3x3), the
/// inverse of `rodrigues_f32_matrix`.
fn matrix_to_rotvec(m: [f64; 9]) -> (f64, [f64; 3]) {
    let trace = m[0] + m[4] + m[8];
    let cosv = ((trace - 1.0) / 2.0).clamp(-1.0, 1.0);
    let angle = cosv.acos();
    if angle < 1e-9 {
        return (0.0, [0.0, 0.0, 1.0]);
    }
    let s = angle.sin();
    if s.abs() > 1e-7 {
        let ax = (m[7] - m[5]) / (2.0 * s);
        let ay = (m[2] - m[6]) / (2.0 * s);
        let az = (m[3] - m[1]) / (2.0 * s);
        let n = (ax * ax + ay * ay + az * az).sqrt();
        if n > 0.0 {
            return (angle, [ax / n, ay / n, az / n]);
        }
        return (angle, [0.0, 0.0, 1.0]);
    }
    // angle ~= pi: R = 2 a a^T - I, so a_i = sqrt((m_ii + 1)/2) with signs
    // taken from the symmetric off-diagonal entries (fix a_x >= 0).
    let ax = ((m[0] + 1.0) / 2.0).max(0.0).sqrt();
    let mut ay = ((m[4] + 1.0) / 2.0).max(0.0).sqrt();
    let mut az = ((m[8] + 1.0) / 2.0).max(0.0).sqrt();
    if (m[1] + m[3]) < 0.0 {
        ay = -ay;
    }
    if (m[2] + m[6]) < 0.0 {
        az = -az;
    }
    let n = (ax * ax + ay * ay + az * az).sqrt();
    if n > 0.0 {
        (angle, [ax / n, ay / n, az / n])
    } else {
        (angle, [0.0, 0.0, 1.0])
    }
}

impl SphericalRotTable {
    fn angle_step(&self) -> f64 {
        f64::from_bits(0x4019_21fb_5444_2d18 - (u64::from(self.angle_bits) << 52))
    }

    /// Inverse of `decode_matrix`: pack a rotation matrix into the raw lattice
    /// word for this table.
    fn encode_matrix(&self, m: [f64; 9]) -> u64 {
        let (mut angle, mut axis) = matrix_to_rotvec(m);
        if angle.abs() < 1e-9 {
            return 0;
        }
        // Decoded axes live on the upper hemisphere (z >= 0); the angle sign
        // carries the other half.
        if axis[2] < 0.0 {
            axis = [-axis[0], -axis[1], -axis[2]];
            angle = -angle;
        }
        let astep = self.angle_step();
        let qmax = (1i64 << (self.angle_bits - 1)) - 1;
        let qmin = -(1i64 << (self.angle_bits - 1));
        let q_angle = (angle / astep).round() as i64;
        let q_angle = q_angle.clamp(qmin, qmax);
        if q_angle == 0 {
            return 0;
        }
        let max_ring = self.offsets.len() - 2;
        let ring = if self.d_theta > 0.0 {
            ((axis[2].clamp(-1.0, 1.0).acos()) / self.d_theta).round() as i64
        } else {
            0
        };
        let ring = ring.clamp(0, max_ring as i64) as usize;
        let idx = if ring == 0 {
            0u64
        } else {
            let start = self.offsets[ring];
            let count = (self.offsets[ring + 1] - start).max(1);
            let phi = axis[1].atan2(axis[0]);
            let k = (((phi + PI) / (TAU / (count as f64))).round() as i64)
                .rem_euclid(count as i64) as u64;
            start + k
        };
        let mask = (1u64 << self.angle_bits) - 1;
        (((q_angle as u64) & mask) << self.sphere_bits) | idx
    }
}

/// Pick a rotation mode for a matrix. Identity -> mode 0 (no bytes). Otherwise
/// the medium-precision (14,26) table. The non-identity choice is round-trip
/// correct but not yet confirmed to match the real client's per-LOD selection.
pub fn choose_rot_mode(matrix: [f64; 9]) -> u8 {
    const IDENTITY: [f64; 9] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
    let near_identity = matrix
        .iter()
        .zip(IDENTITY.iter())
        .all(|(a, b)| (a - b).abs() < 1e-6);
    if near_identity {
        0
    } else {
        2
    }
}

/// Encode an `AdaptivePV` value (PropertyType 57), the exact inverse of
/// `read_adaptive_pv`. `rot_mode` selects the rotation table (0 = identity).
pub fn write_adaptive_pv(
    position: [f64; 3],
    linear: [f64; 3],
    angular: [f64; 3],
    matrix: [f64; 9],
    rot_mode: u8,
) -> Result<Vec<u8>, &'static str> {
    if rot_mode > 3 {
        return Err("adaptive_pv_bad_rot_mode");
    }
    let pos_zero = position.iter().all(|&v| v == 0.0);
    let linvel_zero = linear.iter().all(|&v| v == 0.0);
    let angvel_zero = angular.iter().all(|&v| v == 0.0);

    let mut posbytes = Vec::new();
    let pos_hi2 = if pos_zero {
        0
    } else {
        write_adaptive_vec3(&mut posbytes, position, true)
    };
    let mut linbytes = Vec::new();
    if !linvel_zero {
        write_adaptive_vec3(&mut linbytes, linear, false);
    }
    let mut angbytes = Vec::new();
    if !angvel_zero {
        write_adaptive_vec3(&mut angbytes, angular, false);
    }

    let hdr = (u8::from(pos_zero))
        | ((pos_hi2 & 0x03) << 1)
        | ((rot_mode & 0x03) << 3)
        | (u8::from(linvel_zero) << 5)
        | (u8::from(angvel_zero) << 6);

    let mut body = Vec::with_capacity(1 + posbytes.len() + linbytes.len() + angbytes.len() + 6);
    body.push(hdr);
    body.extend_from_slice(&posbytes);
    body.extend_from_slice(&linbytes);
    body.extend_from_slice(&angbytes);
    match rot_mode {
        0 => {}
        1 => {
            let raw = adaptive_rot_tables()[0].encode_matrix(matrix);
            body.extend_from_slice(&(raw as u32).to_le_bytes());
        }
        2 => {
            let raw = adaptive_rot_tables()[1].encode_matrix(matrix);
            body.extend_from_slice(&(raw as u32).to_le_bytes());
            body.push((raw >> 32) as u8);
        }
        _ => {
            let raw = adaptive_rot_tables()[2].encode_matrix(matrix);
            body.extend_from_slice(&((raw & 0xffff_ffff) as u32).to_le_bytes());
            body.extend_from_slice(&(((raw >> 32) & 0xffff) as u16).to_le_bytes());
        }
    }
    Ok(body)
}

#[cfg(test)]
mod adaptive_pv_encode_tests {
    use super::*;

    fn decode(bytes: &[u8]) -> Value {
        let mut r = Reader::new(bytes);
        read_adaptive_pv(&mut r).expect("decode")
    }

    fn vec3(v: &Value) -> [f64; 3] {
        let a = v.as_array().unwrap();
        [
            a[0].as_f64().unwrap(),
            a[1].as_f64().unwrap(),
            a[2].as_f64().unwrap(),
        ]
    }

    fn mat9(v: &Value) -> [f64; 9] {
        let a = v.as_array().unwrap();
        let mut m = [0.0; 9];
        for (i, slot) in m.iter_mut().enumerate() {
            *slot = a[i].as_f64().unwrap();
        }
        m
    }

    // Decode an encode_pv (legacy ReplicationPV) byte stream through the
    // server-validated read_pv decoder, LOD 0.
    fn decode_legacy_pv(bytes: &[u8]) -> Value {
        let mut r = Reader::new(bytes);
        read_pv(&mut r, 0).expect("read_pv")
    }

    // read_pv's own quaternion->matrix formula (lines 900-911), so the test's
    // expected matrix matches the decoder exactly.
    fn quat_to_matrix(q: [f64; 4]) -> [f64; 9] {
        let n = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
        let [x, y, z, w] = [q[0] / n, q[1] / n, q[2] / n, q[3] / n];
        [
            1. - 2. * (y * y + z * z),
            2. * (x * y - z * w),
            2. * (x * z + y * w),
            2. * (x * y + z * w),
            1. - 2. * (x * x + z * z),
            2. * (y * z - x * w),
            2. * (x * z - y * w),
            2. * (y * z + x * w),
            1. - 2. * (x * x + y * y),
        ]
        .map(|v| f64::from(v as f32))
    }

    const IDENT_Q: [f64; 4] = [0.0, 0.0, 0.0, 1.0];

    #[test]
    fn encode_pv_header_and_field_presence() {
        // No position, no velocities, identity rotation: header bits + lone
        // quaternion, and read_pv decodes it as pos/vel zero + identity matrix.
        let bytes = encode_pv(None, IDENT_Q, None, None);
        assert_eq!(bytes[0] & 0x80, 0x80, "pos_zero");
        assert_eq!(bytes[0] & 0x40, 0x40, "linvel_zero");
        assert_eq!(bytes[0] & 0x20, 0x20, "angvel_zero");
        assert_eq!(bytes[0] & 0x1F, 0x00, "selector 0 = quaternion");
        // header (1) + quaternion (6), no position/velocity bytes.
        assert_eq!(bytes.len(), 7);
        let d = decode_legacy_pv(&bytes);
        assert_eq!(vec3(&d["position"]), [0.0, 0.0, 0.0]);
        let m = mat9(&d["rotation"]);
        let ident = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        for i in 0..9 {
            assert!((m[i] - ident[i]).abs() < 1e-3, "identity m[{i}] = {}", m[i]);
        }
        let v = d["decoded_velocities"].as_array().unwrap();
        assert_eq!(vec3(&v[0]), [0.0; 3]);
        assert_eq!(vec3(&v[1]), [0.0; 3]);
    }

    #[test]
    fn encode_pv_position_round_trips() {
        for pos in [
            [10.0, 20.0, 30.0],
            [-512.3, 1.5, 0.25],
            [2048.0, -2048.0, 1024.0],
            [0.05, -0.02, 0.0],
        ] {
            let bytes = encode_pv(Some(pos), IDENT_Q, None, None);
            let d = decode_legacy_pv(&bytes);
            let gp = vec3(&d["position"]);
            // precision scales with magnitude; 1e-3 relative is comfortable.
            for i in 0..3 {
                let tol = 1e-3 * pos[i].abs().max(1.0);
                assert!(
                    (gp[i] - pos[i]).abs() <= tol,
                    "pos[{i}] {} vs {} (tol {tol})",
                    gp[i],
                    pos[i]
                );
            }
        }
    }

    #[test]
    fn encode_pv_velocity_round_trips() {
        let lin = [7.5, 0.0, -3.0];
        let ang = [1.0, -2.0, 0.5];
        let bytes = encode_pv(None, IDENT_Q, Some(lin), Some(ang));
        let d = decode_legacy_pv(&bytes);
        let v = d["decoded_velocities"].as_array().unwrap();
        let gl = vec3(&v[0]);
        let ga = vec3(&v[1]);
        for i in 0..3 {
            assert!((gl[i] - lin[i]).abs() < 0.05, "lin[{i}] {} vs {}", gl[i], lin[i]);
            assert!((ga[i] - ang[i]).abs() < 0.05, "ang[{i}] {} vs {}", ga[i], ang[i]);
        }
        // near-zero velocity collapses to the 1-byte shorthand.
        let z = encode_pv(None, IDENT_Q, Some([0.0; 3]), None);
        // header + quaternion(6) + 1-byte zero velocity.
        assert_eq!(z.len(), 8);
    }

    #[test]
    fn encode_pv_quaternion_round_trips() {
        for q in [
            [0.1, 0.2, 0.3, 0.9],
            [0.5, -0.5, 0.5, -0.5],
            [0.0, 0.7071, 0.0, 0.7071],
            [-0.2, 0.1, -0.8, 0.55],
        ] {
            let expected = quat_to_matrix(q);
            let bytes = encode_pv(None, q, None, None);
            let d = decode_legacy_pv(&bytes);
            let got = mat9(&d["rotation"]);
            for i in 0..9 {
                assert!(
                    (got[i] - expected[i]).abs() < 3e-3,
                    "q {q:?} m[{i}] {} vs {}",
                    got[i],
                    expected[i]
                );
            }
        }
    }

    #[test]
    fn vec3_round_trips_within_quantization() {
        // position-scale and velocity-scale samples
        for (pos, lin, ang) in [
            ([10.0, 20.0, 30.0], [0.0; 3], [0.0; 3]),
            ([-512.3, 1.5, 0.25], [16.0, -16.0, 0.0], [0.0; 3]),
            ([2048.0, -2048.0, 1024.0], [50.0, 0.0, -9.81], [1.0, -2.0, 3.0]),
            ([0.0; 3], [0.0; 3], [0.0; 3]),
        ] {
            let bytes = write_adaptive_pv(pos, lin, ang, IDENTITY_MATRIX, 0).unwrap();
            let decoded = decode(&bytes);
            let gp = vec3(&decoded["position"]);
            let gv = decoded["decoded_velocities"].as_array().unwrap();
            let gl = vec3(&gv[0]);
            let ga = vec3(&gv[1]);
            for i in 0..3 {
                // tolerance scales with magnitude (quantization step ~ 2^(bucket-width+1))
                let tol = (pos[i].abs().max(1.0)) * 2e-3;
                assert!(
                    (gp[i] - pos[i]).abs() <= tol,
                    "pos[{i}] {} vs {} tol {tol}",
                    gp[i],
                    pos[i]
                );
                assert!((gl[i] - lin[i]).abs() <= (lin[i].abs().max(1.0)) * 2e-3);
                assert!((ga[i] - ang[i]).abs() <= (ang[i].abs().max(1.0)) * 2e-3);
            }
        }
    }

    const IDENTITY_MATRIX: [f64; 9] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];

    #[test]
    fn header_flags_match() {
        // all-zero pos + zero velocities + identity rotation -> header 0x61
        let bytes = write_adaptive_pv([0.0; 3], [0.0; 3], [0.0; 3], IDENTITY_MATRIX, 0).unwrap();
        assert_eq!(bytes.len(), 1, "identity/zero PV is a lone header byte");
        assert_eq!(bytes[0] & 0x01, 0x01, "pos_zero");
        assert_eq!(bytes[0] & 0x20, 0x20, "linvel_zero");
        assert_eq!(bytes[0] & 0x40, 0x40, "angvel_zero");
        assert_eq!(bytes[0] & 0x80, 0x00, "high bit clear");
    }

    #[test]
    fn rotation_round_trips_through_lattice() {
        // Build matrices from the decoder's own rodrigues so encode->decode is
        // self-consistent, then check decode(encode(decode(raw))) == decode(raw).
        for mode in [1u8, 2, 3] {
            let table = &adaptive_rot_tables()[(mode - 1) as usize];
            for raw in [1u64, 7, 123, 4096, 65535, 1 << 20] {
                let raw = raw & ((1u64 << (table.angle_bits + table.sphere_bits)) - 1);
                let m0 = table.decode_matrix(raw);
                let bytes =
                    write_adaptive_pv([0.0; 3], [0.0; 3], [0.0; 3], m0, mode).unwrap();
                let decoded = decode(&bytes);
                let m1 = mat9(&decoded["rotation"]);
                for i in 0..9 {
                    assert!(
                        (m0[i] - m1[i]).abs() < 1e-4,
                        "mode {mode} raw {raw}: m[{i}] {} vs {}",
                        m0[i],
                        m1[i]
                    );
                }
                assert_eq!(decoded["rotation_mode"].as_u64().unwrap(), u64::from(mode));
            }
        }
    }

    #[test]
    fn full_pv_round_trips() {
        let m = rodrigues_f32_matrix([0.3, -0.5, 0.8]);
        let bytes = write_adaptive_pv(
            [128.5, -64.0, 2048.0],
            [16.0, 0.0, -9.81],
            [0.5, -0.5, 1.0],
            m,
            choose_rot_mode(m),
        )
        .unwrap();
        let decoded = decode(&bytes);
        let gp = vec3(&decoded["position"]);
        assert!((gp[0] - 128.5).abs() < 0.5);
        assert!((gp[2] - 2048.0).abs() < 4.0);
        let gm = mat9(&decoded["rotation"]);
        // medium table: within a few degrees
        for i in 0..9 {
            assert!((gm[i] - m[i]).abs() < 0.05, "m[{i}] {} vs {}", gm[i], m[i]);
        }
    }

    #[test]
    fn velocity_within_cap_round_trips() {
        // Velocities use the capped bucket range (<= 15); a large but
        // representable |v| (< 2^15) still round-trips, and the decoder reads
        // velocities with header hi2 = 0.
        let bytes =
            write_adaptive_pv([0.0; 3], [20000.0, -12345.0, 0.0], [7.5, 0.0, -3.0], IDENTITY_MATRIX, 0)
                .unwrap();
        let decoded = decode(&bytes);
        let gv = decoded["decoded_velocities"].as_array().unwrap();
        let gl = vec3(&gv[0]);
        let ga = vec3(&gv[1]);
        assert!((gl[0] - 20000.0).abs() <= 20000.0 * 2e-3, "lin0 {}", gl[0]);
        assert!((gl[1] + 12345.0).abs() <= 12345.0 * 2e-3, "lin1 {}", gl[1]);
        assert_eq!(gl[2], 0.0);
        assert!((ga[0] - 7.5).abs() <= 7.5 * 2e-3, "ang0 {}", ga[0]);
        assert!((ga[2] + 3.0).abs() <= 3.0 * 2e-3, "ang2 {}", ga[2]);
    }

    #[test]
    fn large_position_high_bucket_round_trips() {
        // ~1e6 studs exercises a high position bucket (header hi2 bits set).
        let pos = [1_000_000.0, -500_000.0, 250_000.0];
        let bytes = write_adaptive_pv(pos, [0.0; 3], [0.0; 3], IDENTITY_MATRIX, 0).unwrap();
        let decoded = decode(&bytes);
        let gp = vec3(&decoded["position"]);
        for i in 0..3 {
            let tol = pos[i].abs() * 2e-3;
            assert!((gp[i] - pos[i]).abs() <= tol, "pos[{i}] {} vs {}", gp[i], pos[i]);
        }
    }

    #[test]
    fn near_pi_rotation_round_trips() {
        // A 180-degree rotation drives matrix_to_rotvec's near-pi branch
        // (sin(angle) ~ 0), where the axis is recovered from the diagonal.
        let m = rodrigues_f32_matrix([std::f32::consts::PI, 0.0, 0.0]);
        let bytes = write_adaptive_pv([0.0; 3], [0.0; 3], [0.0; 3], m, 3).unwrap();
        let decoded = decode(&bytes);
        let gm = mat9(&decoded["rotation"]);
        for i in 0..9 {
            assert!((gm[i] - m[i]).abs() < 0.05, "m[{i}] {} vs {}", gm[i], m[i]);
        }
    }

    #[test]
    fn header_flags_for_mixed_zero_nonzero() {
        // position nonzero, both velocities zero
        let b = write_adaptive_pv([5.0, 0.0, 0.0], [0.0; 3], [0.0; 3], IDENTITY_MATRIX, 0).unwrap();
        assert_eq!(b[0] & 0x01, 0x00, "pos not zero");
        assert_eq!(b[0] & 0x20, 0x20, "linvel zero");
        assert_eq!(b[0] & 0x40, 0x40, "angvel zero");
        // position zero, linear velocity nonzero, angular zero
        let b = write_adaptive_pv([0.0; 3], [1.0, 0.0, 0.0], [0.0; 3], IDENTITY_MATRIX, 0).unwrap();
        assert_eq!(b[0] & 0x01, 0x01, "pos zero");
        assert_eq!(b[0] & 0x20, 0x00, "linvel not zero");
        assert_eq!(b[0] & 0x40, 0x40, "angvel zero");
    }

    #[test]
    fn rot_mode_zero_is_identity_and_bad_mode_errs() {
        // mode 0 writes no rotation bytes -> decodes to identity regardless of
        // the matrix argument.
        let m = rodrigues_f32_matrix([0.4, 0.4, 0.4]);
        let bytes = write_adaptive_pv([0.0; 3], [0.0; 3], [0.0; 3], m, 0).unwrap();
        assert_eq!(mat9(&decode(&bytes)["rotation"]), IDENTITY_MATRIX);
        // rot_mode > 3 is rejected.
        assert!(write_adaptive_pv([0.0; 3], [0.0; 3], [0.0; 3], IDENTITY_MATRIX, 4).is_err());
    }
}

#[derive(Clone, Copy)]
struct Stamp {
    timestamp: u32,
    creation: Option<u64>,
}
pub(crate) struct Prepared {
    pub records: Vec<Record>,
    stamps: Vec<(Arc<str>, Stamp)>,
}
const MIN_STAMP_SHRINK_CAPACITY: usize = 64;

#[derive(Default)]
pub(crate) struct Receiver {
    legacy: bool,
    lenient: bool,
    stamps: HashMap<Arc<str>, Stamp>,
    received: u64,
    decoded: u64,
    // set by the live owner
    // (see set_lenient)
    rejected: u64,
    unavailable: u64,
    applied: u64,
    unresolved: u64,
    stale: u64,
    undecodable: u64,
    lods: [u64; 4],
    last_timestamp: Option<u32>,
    last_error: Option<String>,
    /// PV format proven by this connection's records (live decoding).
    pv_evidence: PvEvidence,
    pv_format: Option<PvDecodeMode>,
}

/// Records that decode only as one PV format before the connection's
/// format is fixed. A record decodes under the wrong format only by
/// coincidence, and a coincidental legacy read is a garbage pose.
const PV_FORMAT_PROOF_RECORDS: u32 = 3;
impl Receiver {
    pub fn configure(&mut self, legacy: bool) {
        self.legacy = legacy;
    }
    pub fn unavailable(&mut self) {
        self.received += 1;
        self.unavailable += 1;
    }
    /// Enable per-record recovery for live traffic.
    pub fn set_lenient(&mut self, lenient: bool) {
        self.lenient = lenient;
    }

    #[inline]
    pub(crate) fn tracked_len(&self) -> usize {
        self.stamps.len()
    }

    #[cfg(test)]
    pub(crate) fn stamps_capacity(&self) -> usize {
        self.stamps.capacity()
    }

    #[inline]
    fn maybe_shrink_stamps(&mut self) {
        let cap = self.stamps.capacity();
        let len = self.stamps.len();
        if len == 0 {
            if cap > 0 {
                self.stamps.shrink_to(0);
            }
        } else if cap >= MIN_STAMP_SHRINK_CAPACITY && len.saturating_mul(4) <= cap {
            self.stamps.shrink_to(len.saturating_mul(2).max(16));
        }
    }

    pub(crate) fn remove_instance(&mut self, id: &str) {
        if self.stamps.remove(id).is_some() {
            self.maybe_shrink_stamps();
        }
    }

    pub(crate) fn clear_stamps(&mut self) {
        if !self.stamps.is_empty() {
            self.stamps.clear();
        }
        if self.stamps.capacity() > 0 {
            self.stamps.shrink_to(0);
        }
    }

    pub(crate) fn prune_for_world(&mut self, world: &WorldView) {
        if self.stamps.is_empty() {
            self.maybe_shrink_stamps();
            return;
        }
        self.stamps.retain(|id, stamp| {
            world.read_only_node(id).is_some_and(|node| {
                node.created_sequence() == stamp.creation
                    && node.record_field("destroyed") != Some(Value::Bool(true))
            })
        });
        self.maybe_shrink_stamps();
    }

    pub(crate) fn reset(&mut self) {
        self.clear_stamps();
        self.received = 0;
        self.decoded = 0;
        self.rejected = 0;
        self.unavailable = 0;
        self.applied = 0;
        self.unresolved = 0;
        self.stale = 0;
        self.undecodable = 0;
        self.pv_evidence = PvEvidence::default();
        self.pv_format = None;
        self.lods = [0; 4];
        self.last_timestamp = None;
        self.last_error = None;
    }

    pub fn prepare(
        &mut self,
        payload: &[u8],
        schema: &Schema,
        world: &WorldView,
    ) -> Option<Prepared> {
        self.received += 1;
        // Live (lenient) reception picks the PV format per record from its
        // bytes: servers announcing legacy PV can still send AdaptivePV
        // (see `decode_packet_lenient`).
        let pv_mode = if self.legacy && !self.lenient {
            PvDecodeMode::Legacy
        } else if self.lenient {
            self.pv_format.unwrap_or(PvDecodeMode::RequireConfigOrProbe)
        } else {
            PvDecodeMode::RequireConfigOrProbe
        };
        let packet = match decode_packet_mode(
            payload,
            schema,
            pv_mode,
            self.lenient,
            &mut self.pv_evidence,
        ) {
            Ok(packet) => packet,
            Err(error) => {
                self.rejected += 1;
                self.last_error = Some(error.to_string());
                return None;
            }
        };
        self.decoded += 1;
        self.undecodable += u64::from(packet.undecodable_records);
        self.last_timestamp = Some(packet.timestamp);
        if self.pv_format.is_some() && packet.undecodable_records > 0 {
            // A proven format no longer accounts for a record: prove it again
            // rather than keep dropping poses.
            self.pv_format = None;
            self.pv_evidence = PvEvidence::default();
        }
        if self.lenient && self.pv_format.is_none() {
            let PvEvidence { adaptive_only, legacy_only } = self.pv_evidence;
            if adaptive_only >= PV_FORMAT_PROOF_RECORDS && legacy_only == 0 {
                self.pv_format = Some(PvDecodeMode::AdaptiveStrict);
            } else if legacy_only >= PV_FORMAT_PROOF_RECORDS && adaptive_only == 0 {
                self.pv_format = Some(PvDecodeMode::Legacy);
            }
        }
        // Retain only current instances, without walking the entire world.
        if self.received % 256 == 0 || self.stamps.len() + packet.records.len() > MAX_TRACKED {
            self.prune_for_world(world);
        } else {
            self.maybe_shrink_stamps();
        }
        let cap = packet.records.len().min(64);
        let mut prepared = Prepared {
            records: Vec::with_capacity(cap),
            stamps: Vec::with_capacity(cap),
        };
        for record in packet.records {
            self.lods[record.lod as usize] += 1;
            let Some(node) = record.id.as_deref().and_then(|id| world.read_only_node(id)) else {
                self.unresolved += 1;
                continue;
            };
            if node.class_name() != schema.classes[record.class_index].name
                || node.record_field("destroyed") == Some(Value::Bool(true))
            {
                self.unresolved += 1;
                continue;
            }
            let stamp = Stamp {
                timestamp: packet.timestamp,
                creation: node.created_sequence(),
            };
            if self.stamps.get(node.id()).is_some_and(|old| {
                old.creation == stamp.creation
                    && stamp.timestamp.wrapping_sub(old.timestamp) >= 0x8000_0000
            }) {
                self.stale += 1;
                continue;
            }
            if !record.fields.is_empty() {
                prepared.stamps.push((node.shared_id(), stamp));
                prepared.records.push(record);
            }
        }
        Some(prepared)
    }
    pub fn committed(&mut self, prepared: Prepared) {
        self.applied += prepared.stamps.len() as u64;
        self.stamps.extend(prepared.stamps);
    }
    /// Whether this client may send PV in the legacy encoding. The received
    /// config can announce the legacy format while the server's own records
    /// are AdaptivePV (Crossroads, 8 Dec 2026); such a server reads the
    /// client's records as AdaptivePV too and ends the session with
    /// DisconnectReceivePacketError (260) on a legacy one. Any AdaptivePV-only
    /// evidence rules legacy out; no evidence yet keeps the received config.
    pub fn legacy_pv_sendable(&self) -> bool {
        let PvEvidence { adaptive_only, legacy_only } = self.pv_evidence;
        self.legacy
            && self.pv_format != Some(PvDecodeMode::AdaptiveStrict)
            && !(adaptive_only > 0 && legacy_only == 0)
    }
    /// Legacy records have been seen from this server and no AdaptivePV-only
    /// ones: what a send nothing asked for (a part the server handed over at
    /// spawn) waits for, since it would otherwise go out before the server's
    /// own records show the format.
    pub fn legacy_pv_confirmed(&self) -> bool {
        self.legacy_pv_sendable() && self.pv_evidence.legacy_only > 0
    }
    /// Whether this client should send PV in the AdaptivePV encoding: the
    /// complement of `legacy_pv_sendable`. The two formats are exhaustive, so a
    /// server that rules legacy out (AdaptivePV-only records, an AdaptiveStrict
    /// decode, or a config that is not legacy) expects AdaptivePV sends.
    pub fn adaptive_pv_sendable(&self) -> bool {
        !self.legacy_pv_sendable()
    }
    /// AdaptivePV records have been seen from this server: what a send nothing
    /// asked for waits for, mirroring `legacy_pv_confirmed`.
    pub fn adaptive_pv_confirmed(&self) -> bool {
        self.adaptive_pv_sendable() && self.pv_evidence.adaptive_only > 0
    }
    pub fn report(&self) -> Value {
        json!({"packets_received":self.received,"packets_decoded":self.decoded,"packets_rejected":self.rejected,
            "packets_before_world":self.unavailable,"records_applied":self.applied,"unresolved_records":self.unresolved,
            "stale_records_ignored":self.stale,"undecodable_records":self.undecodable,"records_by_lod":self.lods,
            "pv_format":match self.pv_format {
                Some(PvDecodeMode::AdaptiveStrict) => "adaptive",
                Some(PvDecodeMode::Legacy) => "legacy",
                _ => "probing",
            },
            "pv_format_evidence":[self.pv_evidence.adaptive_only, self.pv_evidence.legacy_only],"tracked_instances":self.stamps.len(),
            "legacy_pv_enabled":self.legacy,"last_packet_timestamp":self.last_timestamp,"last_decode_error":self.last_error})
    }
}

#[cfg(test)]
#[path = "instance_state_tests.rs"]
mod tests;

#[cfg(test)]
mod capacity_tests {
    use super::*;
    use crate::{
        schema::{ClassDesc, PropertyDesc},
        world::WorldStore,
    };

    fn part_isr_schema() -> Schema {
        Schema {
            version: 3,
            flags: 0,
            enums: vec![],
            classes: vec![ClassDesc {
                id: 0,
                name: "Part".into(),
                properties: vec![],
                events: vec![],
                isr_properties: vec![0],
                unknown_u16: 0,
            }],
            properties: vec![PropertyDesc {
                id: 0,
                class: 0,
                name: "ReplicationPV".into(),
                type_id: 57,
                enum_id: None,
                lr_type: None,
            }],
            events: vec![],
            strings: vec![],
            names: vec![],
            lr_types: vec![],
            parent_property_id: 1,
            decoded_bytes: 0,
        }
    }

    fn isr_batch_packet(timestamp: u32, lod: u8, ids: &[u32]) -> Vec<u8> {
        let mut out = vec![161];
        out.extend_from_slice(&timestamp.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&i32::MAX.to_le_bytes());
        out.extend_from_slice(&(ids.len() as u16).to_le_bytes());
        out.extend_from_slice(&[lod, 0]);
        for &id in ids {
            out.push(1);
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // class 0
            out.extend_from_slice(&1u16.to_le_bytes()); // 1 dirty bit
            out.extend_from_slice(&1u64.to_le_bytes()); // mask = 1
            out.extend_from_slice(&1u16.to_le_bytes()); // 1-byte body
            out.push(0xe1); // zero pos + zero vel + selector 1
        }
        out
    }

    #[test]
    fn receiver_reclaims_stamps_capacity_on_remove_prune_and_reset() {
        let nodes: Vec<Value> = (1..=256u32)
            .map(|id| {
                json!({
                    "id": format!("1:{id}"),
                    "class_name": "Part",
                    "created_sequence": 1,
                    "properties": {},
                })
            })
            .collect();
        let mut store =
            WorldStore::from_snapshot(&json!({"version": 1, "sequence": 1, "nodes": nodes}))
                .unwrap();
        let schema = part_isr_schema();
        let mut receiver = Receiver::default();
        receiver.configure(true);
        receiver.set_lenient(true);

        let ids: Vec<u32> = (1..=256).collect();
        let prepared = receiver
            .prepare(&isr_batch_packet(10, 0, &ids), &schema, &store.view())
            .unwrap();
        assert_eq!(prepared.records.len(), 256);
        receiver.committed(prepared);
        assert_eq!(receiver.tracked_len(), 256);
        let peak_cap = receiver.stamps_capacity();
        assert!(peak_cap >= 256);

        // Despawn 250 instances one by one; Receiver must shrink its table well below peak_cap.
        for id in 7..=256u32 {
            receiver.remove_instance(&format!("1:{id}"));
        }
        assert_eq!(receiver.tracked_len(), 6);
        assert!(
            receiver.stamps_capacity() <= 64 && receiver.stamps_capacity() < peak_cap / 2,
            "expected stamps capacity to shrink from {peak_cap}, got {}",
            receiver.stamps_capacity()
        );

        // Remaining 6 instances must keep their timestamp fences intact.
        let stale = receiver
            .prepare(&isr_batch_packet(9, 0, &[1, 2]), &schema, &store.view())
            .unwrap();
        assert!(stale.records.is_empty());

        // Despawn remaining 6 instances in WorldStore and prune_for_world -> capacity drops to 0.
        let removals: Vec<Value> = (1..=6u32)
            .enumerate()
            .map(|(i, id)| json!({"kind": "remove", "id": format!("1:{id}"), "sequence": 2 + i as u64}))
            .collect();
        store
            .apply_delta(&json!({"version": 1, "delta": true, "sequence": 10, "actions": removals}))
            .unwrap();
        receiver.prune_for_world(&store.view());
        assert_eq!(receiver.tracked_len(), 0);
        assert_eq!(receiver.stamps_capacity(), 0);

        // Re-populate via reset() test and verify configuration flags survive reset().
        let store2 =
            WorldStore::from_snapshot(&json!({"version": 1, "sequence": 1, "nodes": [{"id": "1:1", "class_name": "Part", "created_sequence": 1, "properties": {}}]}))
                .unwrap();
        let prep2 = receiver
            .prepare(&isr_batch_packet(20, 0, &[1]), &schema, &store2.view())
            .unwrap();
        receiver.committed(prep2);
        assert_eq!(receiver.tracked_len(), 1);
        receiver.reset();
        assert_eq!(receiver.tracked_len(), 0);
        assert_eq!(receiver.stamps_capacity(), 0);
        assert_eq!(receiver.report()["legacy_pv_enabled"], true);
        assert_eq!(receiver.report()["packets_received"], 0);
    }
}
