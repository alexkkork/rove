//! Local RemoteEvent and RemoteFunction bridge for the Rust-owned Luau host.
//!
//! This module only records work for the existing session transport. It never
//! sends a packet itself and only accepts received, server-owned Instances.

use super::{
    scheduler::{self, SchedulerRef, TaskOutcome},
    signals, values,
    world::{self, WorldRef},
};
use mlua::{Function, Lua, MultiValue, Table, Value};
use rove_client_core::runtime_delta::normalize_remote_variant;
use serde_json::{json, Value as Json};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
};

const MAX_ARGUMENTS: usize = 256;
const MAX_QUEUE_ROWS: usize = 64;
const MAX_QUEUE_BYTES: usize = 64 * 1024 * 1024;
/// FireServer calls one script step may queue. Roblox has no per-frame cap:
/// a script that reports every console line (sUNC sends its ~85 result lines
/// in one burst) or batches game events fires far more than 64 at once, and
/// the ones past the old limit errored, so the server got a partial stream.
const MAX_EVENT_QUEUE_ROWS: usize = 2048;
/// FireServer/InvokeServer rows (JSON) the VM hands the session. A row's JSON
/// can be several times its wire size (a "\n" string doubles, binary goes as
/// hex), so these sit well above SEND_WIRE_BYTES.
const MAX_EVENT_QUEUE_BYTES: usize = 128 * 1024 * 1024;
const MAX_ROW_BYTES: usize = 64 * 1024 * 1024;
/// Rove's only limit on what a FireServer/InvokeServer carries: its size on
/// the wire, a little under the transport's frame limit (client-core
/// channels::MAX_FRAME, 8 MiB; rpc.rs SEND_MAX_BODY). Roblox itself allows
/// 100,000,000 bytes of strings, so a call between the two fails in Rove with
/// "Remote argument exceeds byte limit" where Roblox would send it.
const SEND_WIRE_BYTES: usize = 8 * 1024 * 1024 - 64 * 1024;
const MAX_ARGUMENT_BYTES: usize = 65_536;
/// How deep a FireServer/InvokeServer table may nest in Rove (each level is a
/// few recursive frames on the VM thread's stack). Roblox allows 298.
const SEND_MAX_DEPTH: usize = 100;
/// Data the server sends is bounded by the network layer already; Roblox
/// delivers large tables (inventories, shop data) to clients. These only stop
/// pathological JSON, measured on the (larger) JSON form.
const MAX_RECEIVED_BYTES: usize = 32 * 1024 * 1024;
const MAX_RECEIVED_ITEMS: usize = 1_000_000;
const MAX_ITEMS: usize = 10_000;
const MAX_DEPTH: usize = 16;
/// The host actor IO router reserves a separate JSON-safe token lane for Actor
/// VM calls, keeping root VM IDs disjoint across the session.
const ACTOR_REQUEST_ID_BASE: u64 = 1u64 << 52;

pub type RemoteStateRef = Rc<RefCell<RemoteState>>;

#[derive(Default)]
pub struct RemoteState {
    next_request: u64,
    pending: HashMap<u64, PendingCall>,
    callbacks: HashMap<String, BoundCallback>,
    callback_runner: Option<Function>,
    invocations: Vec<IncomingCall>,
    /// Server events that reached a RemoteEvent before anything listened,
    /// in arrival order, with the count dropped past the limit.
    queued_events: HashMap<String, (std::collections::VecDeque<HeldEvent>, u32)>,
    /// The RemoteEvent whose backlog is being handed out: what nobody takes
    /// then is gone, never queued again.
    flushing: Option<String>,
}

/// A server event held until something listens. 0.751 reads the packet when
/// it arrives and holds the argument tuple, whose Instance values are strong
/// references: an Instance the client had then still reaches the listener if
/// it was destroyed in between, and one it did not have is already nil.
struct HeldEvent {
    arguments: Json,
    /// Instances the client had when the event arrived.
    held: HashSet<String>,
    /// Their handles, so a destroyed one is not forgotten while held.
    _pins: Vec<Value>,
}

/// 0.751's FInt RemoteEventDelayedQueueLimit (sub_1040F2E98).
const DELAYED_QUEUE_LIMIT: usize = 256;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DeltaEventReport {
    pub received: usize,
    pub queued_invocations: usize,
    pub unresolved: usize,
    pub rejected_payloads: usize,
}

#[derive(Debug)]
enum EventDeliveryError {
    Runtime(mlua::Error),
    Payload {
        index: usize,
        failure: RemoteJsonFailure,
    },
}

#[derive(Debug)]
struct RemoteJsonFailure {
    path: String,
    shape: String,
    reason: String,
}

fn top_level_json_shape(value: &Json) -> String {
    match value {
        Json::Null => "null".to_owned(),
        Json::Bool(_) => "boolean".to_owned(),
        Json::Number(_) => "number".to_owned(),
        Json::String(_) => "string".to_owned(),
        Json::Array(_) => "array".to_owned(),
        Json::Object(map) if map.len() == 1 => {
            let tag = map.keys().next().map(String::as_str).unwrap_or("object");
            let clean = tag
                .chars()
                .take(64)
                .map(|ch| if ch.is_ascii_alphanumeric() || matches!(ch, '$' | '_' | '-') { ch } else { '?' })
                .collect::<String>();
            format!("tag {clean}")
        }
        Json::Object(_) => "object".to_owned(),
    }
}

fn remote_argument_diagnostic(
    direction: &str,
    method: &str,
    index: usize,
    failure: &RemoteJsonFailure,
) -> String {
    format!(
        "{direction} {method} rejected argument #{index}: {} at {} (type {})",
        failure.reason, failure.path, failure.shape
    )
}

pub(super) fn record_remote_diagnostic(lua: &Lua, text: &str) {
    // This writes directly to the bounded host console queue. It deliberately
    // avoids calling the replaceable global `warn` or firing MessageOut while
    // processing authenticated transport input.
    let _ = super::source_helpers::record_host_warning(lua, text);
}

#[derive(Default)]
struct ByteCountWriter {
    bytes: usize,
}

impl std::io::Write for ByteCountWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.bytes = self.bytes.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn json_encoded_len(value: &Json) -> usize {
    let mut counter = ByteCountWriter::default();
    let _ = serde_json::to_writer(&mut counter, value);
    counter.bytes
}

fn validate_remote_arguments(
    ctx: &WorldRef,
    values: &[Json],
) -> Result<(), (usize, RemoteJsonFailure)> {
    validate_remote_arguments_held(ctx, values, &HashSet::new())
}

fn validate_remote_arguments_held(
    ctx: &WorldRef,
    values: &[Json],
    held: &HashSet<String>,
) -> Result<(), (usize, RemoteJsonFailure)> {
    if values.len() > MAX_ARGUMENTS {
        return Err((
            MAX_ARGUMENTS + 1,
            RemoteJsonFailure {
                path: "$".to_owned(),
                shape: "argument-count limit".to_owned(),
                reason: "remote argument limit exceeded".to_owned(),
            },
        ));
    }
    let mut remaining = MAX_RECEIVED_ITEMS;
    let mut bytes = 0usize;
    for (index, value) in values.iter().enumerate() {
        if let Err(failure) = validate_remote_json_detailed(value, 0, &mut remaining, "$".to_owned(), true) {
            return Err((index + 1, failure));
        }
        if validate_received_refs_held(ctx, value, held).is_err() {
            return Err((index + 1, RemoteJsonFailure {
                path: "$".to_owned(),
                shape: top_level_json_shape(value),
                reason: "invalid or unavailable Remote Instance reference".to_owned(),
            }));
        }
        bytes = bytes.saturating_add(json_encoded_len(value));
        if bytes > MAX_RECEIVED_BYTES {
            return Err((index + 1, RemoteJsonFailure {
                path: "$".to_owned(),
                shape: top_level_json_shape(value),
                reason: "remote argument byte limit exceeded".to_owned(),
            }));
        }
    }
    Ok(())
}

fn remote_variant_budget(
    value: &Json,
    depth: usize,
    items: &mut usize,
    path: String,
) -> Result<(), RemoteJsonFailure> {
    if depth > MAX_DEPTH {
        return Err(remote_json_failure(value, path, "remote value nesting exceeds limit"));
    }
    if *items == 0 {
        return Err(remote_json_failure(value, path, "remote value item limit exceeded"));
    }
    *items -= 1;
    match value {
        Json::Array(values) => {
            for (index, child) in values.iter().enumerate() {
                remote_variant_budget(
                    child,
                    depth + 1,
                    items,
                    child_remote_path(&path, &format!("[{}]", index + 1)),
                )?;
            }
        }
        Json::Object(values) => {
            for (key, child) in values {
                remote_variant_budget(
                    child,
                    depth + 1,
                    items,
                    child_remote_path(&path, &format!(".{key}")),
                )?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Normalize raw typed values at the last boundary before they enter a
/// RemoteEvent callback. The shared receipt normalizer handles the usual path;
/// this bounded, idempotent step also covers events delivered through an
/// alternate receipt path. Values already normalized take the cheap borrow
/// path, and unsupported type IDs remain explicit unsupported values.
fn normalize_received_remote_arguments(
    values: &[Json],
) -> Result<Option<Vec<Json>>, (usize, RemoteJsonFailure)> {
    // Typed values can sit inside plain arrays/tables too (not only as whole
    // arguments); any of them means the tuple needs normalizing.
    fn has_variant(value: &Json, depth: usize) -> bool {
        if depth > 32 {
            return false;
        }
        match value {
            Json::Object(map) => {
                map.contains_key("$remote_variant") || map.values().any(|v| has_variant(v, depth + 1))
            }
            Json::Array(items) => items.iter().any(|v| has_variant(v, depth + 1)),
            _ => false,
        }
    }
    let Some((index, _)) = values
        .iter()
        .enumerate()
        .find(|(_, value)| has_variant(value, 0))
    else {
        return Ok(None);
    };
    if values.len() > MAX_ARGUMENTS {
        return Err((
            MAX_ARGUMENTS + 1,
            RemoteJsonFailure {
                path: "$".to_owned(),
                shape: "argument-count limit".to_owned(),
                reason: "remote argument limit exceeded".to_owned(),
            },
        ));
    }
    let encoded_bytes = values.iter().fold(0usize, |total, value| {
        total.saturating_add(json_encoded_len(value))
    });
    if encoded_bytes > MAX_RECEIVED_BYTES {
        return Err((
            index + 1,
            RemoteJsonFailure {
                path: "$".to_owned(),
                shape: top_level_json_shape(&values[index]),
                reason: "remote argument byte limit exceeded".to_owned(),
            },
        ));
    }
    let mut remaining = MAX_RECEIVED_ITEMS;
    for (index, value) in values.iter().enumerate() {
        if let Err(failure) = remote_variant_budget(value, 0, &mut remaining, "$".to_owned()) {
            return Err((index + 1, failure));
        }
    }
    values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            normalize_nested_variants(value, 0).map_err(|reason| {
                (
                    index + 1,
                    RemoteJsonFailure {
                        path: "$".to_owned(),
                        shape: top_level_json_shape(value),
                        reason: format!("invalid typed remote value: {reason}"),
                    },
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// Normalize typed remote values wherever they appear in a received value.
fn normalize_nested_variants(value: &Json, depth: usize) -> Result<Json, String> {
    if depth > 32 {
        return Err("remote value nesting exceeds limit".into());
    }
    match value {
        Json::Object(map) if map.contains_key("$remote_variant") => normalize_remote_variant(value, 0),
        Json::Object(map) => map
            .iter()
            .map(|(k, v)| Ok((k.clone(), normalize_nested_variants(v, depth + 1)?)))
            .collect::<Result<serde_json::Map<_, _>, String>>()
            .map(Json::Object),
        Json::Array(items) => items
            .iter()
            .map(|v| normalize_nested_variants(v, depth + 1))
            .collect::<Result<Vec<_>, String>>()
            .map(Json::Array),
        other => Ok(other.clone()),
    }
}

struct PendingCall {
    node: String,
    thread: mlua::Thread,
}
#[derive(Clone)]
struct BoundCallback {
    function: Function,
    policy: scheduler::TaskPolicy,
    /// The thread that set the callback. A server's request runs it in a
    /// thread made from this one, as Roblox does: a LocalScript's
    /// OnClientInvoke runs as that script, at its identity, and not as the
    /// session pump that delivered the request (identity 8, `checkcaller()`
    /// true, the executor's globals).
    creator: mlua::Thread,
}

struct IncomingCall {
    node: String,
    request_id: i32,
    arguments: Json,
    thread: Option<mlua::Thread>,
    callback: Option<BoundCallback>,
    error: Option<String>,
}

fn app_state(lua: &Lua) -> mlua::Result<RemoteStateRef> {
    lua.app_data_ref::<RemoteStateRef>()
        .map(|state| state.clone())
        .ok_or_else(|| mlua::Error::RuntimeError("remote bridge is not installed".into()))
}
fn error(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}
fn node_info(ctx: &WorldRef, id: &str) -> mlua::Result<(String, bool, bool)> {
    let world = ctx.borrow();
    let class_name = world
        .nodes
        .class_name(id)
        .ok_or_else(|| error("Instance is not present in this world"))?;
    let server_owned = world.nodes.server_owned(id).unwrap_or(false);
    let destroyed = !world.nodes.is_live(id);
    Ok((class_name.to_owned(), server_owned, destroyed))
}
fn received_node(ctx: &WorldRef, id: &str, expected: &[&str]) -> mlua::Result<()> {
    let (class, server_owned, destroyed) = node_info(ctx, id)?;
    if destroyed || !server_owned || !expected.contains(&class.as_str()) {
        return Err(error(format!(
            "received {} receiver required",
            expected.join(" or ")
        )));
    }
    Ok(())
}
/// Whether the server has the Instance `id` names: one it sent this client
/// that is still in the client's tree.
fn server_has_instance(ctx: &WorldRef, id: &str) -> bool {
    let world = ctx.borrow();
    world.nodes.is_live(id) && world.nodes.server_owned(id) == Some(true)
}

struct Budget {
    bytes_left: usize,
    items_left: usize,
    ancestors: HashSet<usize>,
    /// A FireServer/InvokeServer: Roblox's own conversion rules apply (the
    /// Lua stack limit, see ROBLOX_BRIDGE_STACK), and `bytes_left` counts the
    /// bytes the call takes on the wire instead of its JSON size.
    send: bool,
}
impl Budget {
    fn new() -> Self {
        Budget {
            bytes_left: MAX_ARGUMENT_BYTES,
            items_left: MAX_ITEMS,
            ancestors: HashSet::new(),
            send: false,
        }
    }
    fn send() -> Self {
        Budget {
            bytes_left: SEND_WIRE_BYTES,
            items_left: ROBLOX_SEND_VALUES as usize,
            ancestors: HashSet::new(),
            send: true,
        }
    }
    fn take_bytes(&mut self, bytes: usize) -> mlua::Result<()> {
        if bytes > self.bytes_left {
            return Err(error("Remote argument exceeds byte limit"));
        }
        self.bytes_left -= bytes;
        Ok(())
    }
}
/// What a value other than a table takes in Rove's wire encoding of a remote
/// call (client-core rpc.rs `variant_with_schema`), rounded up: nil 1 byte, a
/// boolean 2, a number 9, a string its bytes plus a type byte and a length of
/// at most 5. Engine datatypes are small and bounded; twice their JSON form
/// plus 64 covers every one of them.
fn send_wire_len(value: &Json) -> usize {
    match value {
        Json::Null => 1,
        Json::Bool(_) => 2,
        Json::Number(_) => 9,
        Json::String(text) => 6 + text.len(),
        Json::Object(map) if map.len() == 1 => {
            let (tag, body) = map.iter().next().unwrap();
            match (tag.as_str(), body.as_str()) {
                ("$bytes_hex" | "$buffer_hex", Some(hex)) => 12 + hex.len() / 2,
                _ => 64 + 2 * json_encoded_len(value),
            }
        }
        _ => 64 + 2 * json_encoded_len(value),
    }
}
/// A non-finite double as remote JSON: `{"$number":"inf"|"-inf"}`, or for a
/// NaN its exact bits, `{"$nan":"<16 hex digits>"}`. A 0.751 client writes a
/// number's eight bytes as they are (no canonical NaN), so the sign and
/// payload of a NaN a script made reach the server unchanged.
fn nonfinite_json(bits: u64) -> Json {
    let value = f64::from_bits(bits);
    if value == f64::INFINITY {
        json!({"$number": "inf"})
    } else if value == f64::NEG_INFINITY {
        json!({"$number": "-inf"})
    } else {
        json!({"$nan": format!("{bits:016x}")})
    }
}

/// A float32 component as remote JSON: the number, an infinity tag, or a
/// NaN's exact bits (`{"$nan":"<8 hex digits>"}`).
fn float32_json(value: f32) -> Json {
    if value.is_finite() {
        Json::from(f64::from(value))
    } else if value == f32::INFINITY {
        json!({"$number": "inf"})
    } else if value == f32::NEG_INFINITY {
        json!({"$number": "-inf"})
    } else {
        json!({"$nan": format!("{:08x}", value.to_bits())})
    }
}

// Python's reflection bridge recognizes only Luau's explicit newproxy tag.
// Unknown engine userdata must not silently turn into nil.
fn is_newproxy(lua: &Lua, value: &Value) -> mlua::Result<bool> {
    unsafe {
        lua.exec_raw((value.clone(),), |state| {
            let slot = mlua::ffi::lua_gettop(state);
            let yes = mlua::ffi::lua_userdatatag(state, slot) == mlua::ffi::LUA_UTAG_LIMIT + 1;
            mlua::ffi::lua_settop(state, slot - 1);
            mlua::ffi::lua_pushboolean(state, i32::from(yes));
        })
    }
}
fn encode_remote(
    lua: &Lua,
    ctx: &WorldRef,
    value: &Value,
    depth: usize,
    height: usize,
    budget: &mut Budget,
) -> mlua::Result<Json> {
    // Roblox converts a table nested up to 298 deep (the Lua stack limit
    // stops the next level); Rove's recursive encoder follows SEND_MAX_DEPTH
    // levels, and a deeper call gets Roblox's outcome from `roblox_send`.
    let max_depth = if budget.send { SEND_MAX_DEPTH } else { MAX_DEPTH };
    if depth > max_depth || budget.items_left == 0 {
        return Err(error("Remote value nesting or item limit exceeded"));
    }
    budget.items_left -= 1;
    match value {
        Value::Table(table) => encode_table(lua, ctx, table, depth, height, budget),
        // A 0.751 client turns a thread or light userdata into an empty value
        // and a function into a value with no network type (sub_1013FFC98,
        // sub_104F86138), and writes either as nil (sub_104FF6C60): the server
        // gets nil, and FireServer raises nothing.
        Value::Thread(_) | Value::Function(_) | Value::LightUserData(_) if budget.send => {
            budget.take_bytes(1)?;
            Ok(Json::Null)
        }
        Value::Thread(_) | Value::Function(_) | Value::Error(_) | Value::LightUserData(_) => {
            Err(error("Remote argument datatype is not yet supported"))
        }
        // NaN and the infinities go on the wire as the double they are; the
        // JSON keeps a NaN's exact bits (see `nonfinite_json`).
        Value::Number(n) if !n.is_finite() => {
            let json = nonfinite_json(n.to_bits());
            budget.take_bytes(if budget.send { 9 } else { json_encoded_len(&json) })?;
            Ok(json)
        }
        // A Vector3's float32 components, non-finite ones included, exactly.
        Value::Vector(v) => {
            let json = json!({"$vector3": [float32_json(v.x()), float32_json(v.y()), float32_json(v.z())]});
            budget.take_bytes(if budget.send { 13 } else { json_encoded_len(&json) })?;
            Ok(json)
        }
        Value::UserData(_) if is_newproxy(lua, value)? => {
            if budget.send {
                budget.take_bytes(1)?;
            }
            Ok(Json::Null)
        }
        Value::UserData(_) if world::instance_id(value).is_some() => {
            if budget.send {
                budget.take_bytes(32)?;
            }
            if !world::instance_belongs_to(value, ctx) {
                return Err(error(
                    "Remote argument Instance belongs to a different world",
                ));
            }
            let json = values::to_json(lua, value)?;
            let id = json
                .get("$ref")
                .and_then(Json::as_str)
                .ok_or_else(|| error("Remote Instance argument was not received"))?;
            // Roblox sends an Instance the server does not have as nil and the
            // call goes on (create.roblox.com/docs/scripting/events/remote,
            // "Non-replicated instances"): a Part or ScreenGui a LocalScript
            // made, one it destroyed, or the client's own Camera
            // (workspace.CurrentCamera). An argument becomes nil, a dictionary
            // loses that key and an array gets a hole.
            if !server_has_instance(ctx, id) {
                return Ok(json!({"$ref": null}));
            }
            Ok(json)
        }
        // A send's strings and buffers are bounded by the call's wire bytes
        // alone (the general value capture stops at 96 KiB).
        Value::String(text) if budget.send => {
            let bytes = text.as_bytes();
            budget.take_bytes(6 + bytes.len())?;
            Ok(match std::str::from_utf8(&bytes) {
                Ok(text) => Json::String(text.to_owned()),
                Err(_) => json!({"$bytes_hex": values::hex_encode(&bytes)}),
            })
        }
        Value::Buffer(buffer) if budget.send => {
            let bytes = buffer.to_vec();
            budget.take_bytes(12 + bytes.len())?;
            Ok(json!({"$buffer_hex": values::hex_encode(&bytes)}))
        }
        _ => {
            let json = match value {
                Value::UserData(data) if data.is::<super::cframe::CFrameUd>() => remote_cframe_json(data)?,
                _ => values::to_json(lua, value)?,
            };
            let mut supported_items = MAX_ITEMS;
            if budget.send {
                // Strings and buffers are bounded by the call's wire bytes.
                validate_remote_json_detailed(&json, 0, &mut supported_items, "$".to_owned(), true)
                    .map_err(|failure| error(failure.reason))?;
                budget.take_bytes(send_wire_len(&json))?;
            } else {
                validate_remote_json(&json, depth, &mut supported_items)?;
                budget.take_bytes(json_encoded_len(&json))?;
            }
            check_wire_datatype(&json)?;
            Ok(json)
        }
    }
}
/// A CFrame as the script sees it: its position and rotation matrix, each
/// component's float32 bits exact (`float32_json`). One read from a server
/// part keeps the server's wire form for property writes (a rotation id or a
/// packed quaternion, no matrix), which a remote call has no form for, so
/// FireServer(part.CFrame) raised "invalid remote CFrame".
fn remote_cframe_json(data: &mlua::AnyUserData) -> mlua::Result<Json> {
    let cframe = data.borrow::<super::cframe::CFrameUd>()?;
    let component = |n: f64| float32_json(n as f32);
    Ok(json!({"$cframe": {
        "position": cframe.position().map(component).to_vec(),
        "rotation": cframe.rotation().map(component).to_vec(),
    }}))
}
fn encode_table(
    lua: &Lua,
    ctx: &WorldRef,
    table: &Table,
    depth: usize,
    height: usize,
    budget: &mut Budget,
) -> mlua::Result<Json> {
    #[derive(PartialEq, Eq, Hash)]
    enum DictKey {
        Text(String),
        BytesHex(String),
    }

    let pointer = table.to_pointer() as usize;
    if !budget.ancestors.insert(pointer) {
        return Err(error("tables cannot be cyclic"));
    }
    let result = (|| {
        let length = table.raw_len();
        if length > budget.items_left {
            return Err(error("Remote array exceeds item limit"));
        }
        if budget.send {
            // The container's type byte and item count.
            budget.take_bytes(6)?;
        }
        if length > 0 {
            // Roblox pushes each item onto the Lua stack before converting it.
            if budget.send && height + 1 >= ROBLOX_BRIDGE_STACK {
                return Err(error(ROBLOX_BRIDGE_STACK_ERROR));
            }
            let mut array = Vec::with_capacity(length);
            for i in 1..=length {
                array.push(encode_remote(
                    lua,
                    ctx,
                    &table.raw_get::<Value>(i)?,
                    depth + 1,
                    height + 1,
                    budget,
                )?);
            }
            Ok(json!({"$remote_array":array}))
        } else {
            let mut entries: Vec<Json> = Vec::new();
            // Each converted key and the entry that holds it.
            let mut seen: HashMap<DictKey, usize> = HashMap::new();
            for pair in table.clone().pairs::<Value, Value>() {
                let (key, value) = pair?;
                let (unique, encoded_key) = match key {
                    Value::String(s) => {
                        let bytes = s.as_bytes();
                        budget.take_bytes(bytes.len() + if budget.send { 5 } else { 0 })?;
                        match std::str::from_utf8(&bytes) {
                            Ok(text) => {
                                let owned = text.to_owned();
                                (DictKey::Text(owned.clone()), Json::String(owned))
                            }
                            Err(_) => {
                                let hex: String =
                                    bytes.iter().map(|b| format!("{b:02x}")).collect();
                                (
                                    DictKey::BytesHex(hex.clone()),
                                    json!({"$bytes_hex": hex}),
                                )
                            }
                        }
                    }
                    // Roblox converts a key that is not a string to one
                    // (create.roblox.com/docs/scripting/events/remote,
                    // "Non-string indices"), as tostring writes it: 1.5 is
                    // "1.5" (Rove cut it to "1"), math.huge "inf", true
                    // "true" and an Instance its Name.
                    Value::Integer(_) | Value::Number(_) | Value::Boolean(_) => {
                        let text = match &key {
                            Value::Boolean(b) => b.to_string(),
                            _ => lua
                                .coerce_string(key.clone())?
                                .map(|s| s.to_string_lossy())
                                .ok_or_else(|| error("Remote dictionary key datatype is not yet supported"))?,
                        };
                        budget.take_bytes(text.len() + if budget.send { 5 } else { 0 })?;
                        (DictKey::Text(text.clone()), Json::String(text))
                    }
                    Value::UserData(_) if world::instance_id(&key).is_some() => {
                        let id = world::instance_id(&key).unwrap_or_default();
                        let name = ctx
                            .borrow()
                            .nodes
                            .header_name(&id)
                            .map(|name| name.into_owned())
                            .ok_or_else(|| error("Remote dictionary key datatype is not yet supported"))?;
                        budget.take_bytes(name.len() + if budget.send { 5 } else { 0 })?;
                        (DictKey::Text(name.clone()), Json::String(name))
                    }
                    _ => return Err(error("Remote dictionary key datatype is not yet supported")),
                };
                // Roblox has the key and the value on the Lua stack here.
                if budget.send && height + 2 >= ROBLOX_BRIDGE_STACK {
                    return Err(error(ROBLOX_BRIDGE_STACK_ERROR));
                }
                let encoded_value = encode_remote(lua, ctx, &value, depth + 1, height + 2, budget)?;
                // Keys that meet after the conversion (two Parts both named
                // "Part", or 1.5 and "1.5") are one key of the dictionary
                // Roblox builds: the later entry's value replaces the
                // earlier one's, and the call goes on.
                match seen.get(&unique) {
                    Some(&index) => entries[index] = json!([encoded_key, encoded_value]),
                    None => {
                        seen.insert(unique, entries.len());
                        entries.push(json!([encoded_key, encoded_value]));
                    }
                }
                if entries.len() > budget.items_left {
                    return Err(error("Remote dictionary exceeds item limit"));
                }
            }
            if entries.is_empty() {
                Ok(json!({"$remote_array":[]}))
            } else {
                Ok(json!({"$remote_map":entries}))
            }
        }
    })();
    budget.ancestors.remove(&pointer);
    result
}
/// An engine datatype goes to the server only in a form the session can
/// write: the session's own encoder checks it here, in the call, so a value
/// it could not write fails the call instead of ending the session later
/// ("remote-reply-encode-failed").
fn check_wire_datatype(value: &Json) -> mlua::Result<()> {
    let Some(map) = value.as_object().filter(|map| map.len() == 1) else {
        return Ok(());
    };
    let tag = map.keys().next().map(String::as_str).unwrap_or("");
    if !tag.starts_with('$')
        || matches!(
            tag,
            "$number" | "$nan" | "$bytes_hex" | "$buffer_hex" | "$ref" | "$enum" | "$remote_array" | "$remote_map"
        )
    {
        return Ok(());
    }
    rove_client_core::rpc::check_remote_datatype(value).map_err(|failure| error(failure.to_string()))
}

fn validate_remote_json(value: &Json, depth: usize, items: &mut usize) -> mlua::Result<()> {
    validate_remote_json_detailed(value, depth, items, "$".to_owned(), false)
        .map_err(|failure| error(failure.reason))
}

fn child_remote_path(path: &str, component: &str) -> String {
    let candidate = format!("{path}{component}");
    candidate.chars().take(96).collect()
}

fn remote_json_failure(value: &Json, path: String, reason: &str) -> RemoteJsonFailure {
    RemoteJsonFailure {
        path,
        shape: top_level_json_shape(value),
        reason: reason.to_owned(),
    }
}

fn validate_remote_json_detailed(
    value: &Json,
    depth: usize,
    items: &mut usize,
    path: String,
    received: bool,
) -> Result<(), RemoteJsonFailure> {
    if depth > MAX_DEPTH || *items == 0 {
        return Err(remote_json_failure(value, path, "Remote value nesting or item limit exceeded"));
    }
    *items -= 1;
    match value {
        Json::Null | Json::Bool(_) | Json::String(_) | Json::Number(_) => Ok(()),
        Json::Array(values) => {
            if values.len() > MAX_ITEMS {
                return Err(remote_json_failure(value, path, "Remote array exceeds item limit"));
            }
            for (index, item) in values.iter().enumerate() {
                validate_remote_json_detailed(
                    item,
                    depth + 1,
                    items,
                    child_remote_path(&path, &format!("[{}]", index + 1)),
                    received,
                )?;
            }
            Ok(())
        }
        Json::Object(map) if map.len() == 1 => {
            let (tag, body) = map.iter().next().unwrap();
            match tag.as_str() {
                "$ref" => {
                    if body.is_string() || body.is_null() {
                        Ok(())
                    } else {
                        Err(remote_json_failure(value, path, "invalid Remote Instance reference"))
                    }
                }
                "$bytes_hex" | "$buffer_hex" => {
                    let Some(s) = body.as_str() else {
                        return Err(remote_json_failure(value, path, "invalid binary remote value"));
                    };
                    // What the server sends is bounded by MAX_RECEIVED_BYTES as a whole:
                    // a Roblox client takes far larger strings and buffers in remote
                    // results (Pet Simulator 99's InvokeServer replies).
                    let limit = if received {
                        MAX_RECEIVED_BYTES
                    } else if tag == "$buffer_hex" {
                        131_072
                    } else {
                        MAX_ARGUMENT_BYTES * 2
                    };
                    if s.len() > limit
                        || s.len() % 2 != 0
                        || !s.bytes().all(|b| b.is_ascii_hexdigit())
                    {
                        return Err(remote_json_failure(value, path, "Remote binary value exceeds byte limit"));
                    }
                    Ok(())
                }
                "$vector3" | "$color3" => validate_numbers(body, 3)
                    .map_err(|_| remote_json_failure(value, path, "invalid remote vector or color")),
                "$vector2" | "$number_range" => validate_numbers(body, 2)
                    .map_err(|_| remote_json_failure(value, path, "invalid remote vector or range")),
                "$udim" => {
                    if validate_numbers(body, 2).is_err() {
                        return Err(remote_json_failure(value, path, "invalid remote UDim"));
                    }
                    let scale = body.as_array().and_then(|v| v.get(1)).and_then(Json::as_f64)
                        .ok_or_else(|| remote_json_failure(value, path.clone(), "invalid remote UDim"))?;
                    if scale.fract() == 0.0 && scale >= i32::MIN as f64 && scale <= i32::MAX as f64
                    {
                        Ok(())
                    } else {
                        Err(remote_json_failure(value, path, "invalid remote UDim"))
                    }
                }
                "$udim2" | "$rect" => {
                    let Some(parts) = body.as_array().filter(|v| v.len() == 2) else {
                        return Err(remote_json_failure(value, path, "invalid remote value"));
                    };
                    validate_remote_json_detailed(&parts[0], depth + 1, items, child_remote_path(&path, ".first"), received)?;
                    validate_remote_json_detailed(&parts[1], depth + 1, items, child_remote_path(&path, ".second"), received)
                }
                "$cframe" => {
                    let (Some(p), Some(r)) = (body.get("position"), body.get("rotation")) else {
                        return Err(remote_json_failure(value, path, "invalid remote CFrame"));
                    };
                    // Twelve float32 components, NaN and the infinities
                    // included, as a real client writes them (CFrame.new(0/0,
                    // 0, 0), or the NaN rotation of CFrame.lookAt(p, p)).
                    if validate_numbers(p, 3).is_err() || validate_numbers(r, 9).is_err() {
                        Err(remote_json_failure(value, path, "invalid remote CFrame"))
                    } else {
                        Ok(())
                    }
                }
                "$brickcolor" => {
                    let Some(n) = body.as_f64() else {
                        return Err(remote_json_failure(value, path, "invalid remote BrickColor"));
                    };
                    if n.is_finite() && n.fract() == 0.0 && (0.0..=65535.0).contains(&n) {
                        Ok(())
                    } else {
                        Err(remote_json_failure(value, path, "invalid remote BrickColor"))
                    }
                }
                "$datetime" | "$datetime_us" => {
                    let Some(n) = body.as_f64() else {
                        return Err(remote_json_failure(value, path, "invalid remote DateTime"));
                    };
                    let scale = if tag == "$datetime" { 1.0 } else { 1000.0 };
                    if n.is_finite()
                        && n.fract() == 0.0
                        && (-17_987_443_200_000.0 * scale..=253_402_300_799_999.0 * scale + (scale - 1.0)).contains(&n)
                    {
                        Ok(())
                    } else {
                        Err(remote_json_failure(value, path, "invalid remote DateTime"))
                    }
                }
                "$enum" => {
                    if body.get("type").and_then(Json::as_str).is_some()
                        && body.get("value").and_then(Json::as_i64).is_some()
                    {
                        Ok(())
                    } else {
                        Err(remote_json_failure(value, path, "invalid remote EnumItem"))
                    }
                }
                "$remote_array" => {
                    let Some(array) = body.as_array() else {
                        return Err(remote_json_failure(value, path, "invalid remote array"));
                    };
                    if array.len() > MAX_ITEMS {
                        return Err(remote_json_failure(value, path, "Remote array exceeds item limit"));
                    }
                    for (index, item) in array.iter().enumerate() {
                        validate_remote_json_detailed(item, depth + 1, items, child_remote_path(&path, &format!("[{}]", index + 1)), received)?;
                    }
                    Ok(())
                }
                "$remote_map" => {
                    let Some(entries) = body.as_array() else {
                        return Err(remote_json_failure(value, path, "invalid remote dictionary"));
                    };
                    if entries.len() > MAX_ITEMS {
                        return Err(remote_json_failure(value, path, "Remote dictionary exceeds item limit"));
                    }
                    for (index, entry) in entries.iter().enumerate() {
                        let Some(pair) = entry.as_array().filter(|v| v.len() == 2) else {
                            return Err(remote_json_failure(value, child_remote_path(&path, &format!("{{entry {}}}", index + 1)), "invalid remote dictionary entry"));
                        };
                        if !pair[0].is_string()
                            && pair[0].get("$bytes_hex").and_then(Json::as_str).is_none()
                        {
                            return Err(remote_json_failure(&pair[0], child_remote_path(&path, &format!("{{entry {} key}}", index + 1)), "invalid remote dictionary key"));
                        }
                        validate_remote_json_detailed(&pair[1], depth + 1, items, child_remote_path(&path, &format!("{{entry {} value}}", index + 1)), received)?;
                    }
                    Ok(())
                }
                _ => match engine_datatype_shape(tag, body) {
                    Some(true) => Ok(()),
                    Some(false) => Err(remote_json_failure(value, path, "invalid remote engine datatype")),
                    None if tag.starts_with('$') => Err(remote_json_failure(value, path, "unsupported remote value")),
                    None => validate_remote_json_detailed(body, depth + 1, items, child_remote_path(&path, ".value"), received),
                },
            }
        }
        Json::Object(map) => {
            if map.len() > MAX_ITEMS {
                return Err(remote_json_failure(value, path, "Remote dictionary exceeds item limit"));
            }
            for (index, child) in map.values().enumerate() {
                validate_remote_json_detailed(child, depth + 1, items, child_remote_path(&path, &format!("{{entry {} value}}", index + 1)), received)?;
            }
            Ok(())
        }
    }
}
/// Whether the client has `id` as a received Instance, or held it when the
/// event carrying it arrived (`held`) and still has its record.
fn ref_received(world: &world::World, id: &str, held: &HashSet<String>) -> bool {
    if world.nodes.is_live(id) {
        return world.nodes.server_owned(id) == Some(true);
    }
    held.contains(id) && world.nodes.server_owned(id) == Some(true)
}

/// Roblox hands a remote's receiver nil for an Instance it does not have: one that is
/// streamed out, parented to nil or kept in a server-only container such as
/// ServerStorage (create.roblox.com/docs/scripting/events/remote, "Argument limitations":
/// "If you pass an Instance ... that doesn't exist on the receiving end, it is nil").
/// The rest of the call arrives as sent: an argument becomes nil, a dictionary loses that
/// key and an array gets a hole. Returns the rewritten tuple, or None when every reference
/// names an instance this client received.
fn nil_unreceived_refs(ctx: &WorldRef, values: &[Json]) -> Option<Vec<Json>> {
    nil_unreceived_refs_held(ctx, values, &HashSet::new())
}

fn nil_unreceived_refs_held(ctx: &WorldRef, values: &[Json], held: &HashSet<String>) -> Option<Vec<Json>> {
    fn unreceived(world: &world::World, value: &Json, held: &HashSet<String>) -> bool {
        match value {
            Json::Object(map) if map.len() == 1 && map.contains_key("$ref") => {
                map.get("$ref").and_then(Json::as_str).is_some_and(|id| !ref_received(world, id, held))
            }
            Json::Array(items) => items.iter().any(|item| unreceived(world, item, held)),
            Json::Object(map) => map.values().any(|item| unreceived(world, item, held)),
            _ => false,
        }
    }
    fn rewrite(world: &world::World, value: &Json, held: &HashSet<String>) -> Json {
        match value {
            Json::Object(map) if map.len() == 1 && map.contains_key("$ref") => {
                if unreceived(world, value, held) { Json::Null } else { value.clone() }
            }
            Json::Array(items) => Json::Array(items.iter().map(|item| rewrite(world, item, held)).collect()),
            Json::Object(map) => Json::Object(
                map.iter().map(|(key, item)| (key.clone(), rewrite(world, item, held))).collect(),
            ),
            _ => value.clone(),
        }
    }
    let world = ctx.borrow();
    if !values.iter().any(|value| unreceived(&world, value, held)) {
        return None;
    }
    Some(values.iter().map(|value| rewrite(&world, value, held)).collect())
}

/// Every `$ref` id in `value`, in order.
fn collect_refs(value: &Json, out: &mut Vec<String>) {
    match value {
        Json::Object(map) if map.len() == 1 && map.contains_key("$ref") => {
            if let Some(id) = map.get("$ref").and_then(Json::as_str) {
                out.push(id.to_owned());
            }
        }
        Json::Array(items) => items.iter().for_each(|item| collect_refs(item, out)),
        Json::Object(map) => map.values().for_each(|item| collect_refs(item, out)),
        _ => {}
    }
}

fn validate_received_refs(ctx: &WorldRef, value: &Json) -> mlua::Result<()> {
    validate_received_refs_held(ctx, value, &HashSet::new())
}

fn validate_received_refs_held(ctx: &WorldRef, value: &Json, held: &HashSet<String>) -> mlua::Result<()> {
    match value {
        Json::Object(map) if map.len() == 1 && map.contains_key("$ref") => {
            if let Some(id) = map.get("$ref").and_then(Json::as_str) {
                if !ref_received(&ctx.borrow(), id, held) {
                    return Err(error("Remote argument Instance was not received"));
                }
            }
        }
        Json::Array(items) => {
            for item in items {
                validate_received_refs_held(ctx, item, held)?;
            }
        }
        Json::Object(map) => {
            for item in map.values() {
                validate_received_refs_held(ctx, item, held)?;
            }
        }
        _ => {}
    }
    Ok(())
}
/// `count` float32 components: numbers, or the non-finite tags a real
/// client's raw float32 writes carry (`remote_float`).
fn validate_numbers(value: &Json, count: usize) -> mlua::Result<()> {
    if float_list(value, count) {
        Ok(())
    } else {
        Err(error("invalid remote engine datatype"))
    }
}
/// A NaN's exact bits as `$nan` carries them: 8 hex digits for a float, 16
/// for a double.
fn nan_hex(hex: &str) -> bool {
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    match hex.len() {
        8 => u32::from_str_radix(hex, 16).is_ok_and(|bits| f32::from_bits(bits).is_nan()),
        16 => u64::from_str_radix(hex, 16).is_ok_and(|bits| f64::from_bits(bits).is_nan()),
        _ => false,
    }
}
/// `{"$number":"nan"|"inf"|"-inf"}` or `{"$nan":"<hex bits>"}`.
fn nonfinite_tag(value: &Json) -> bool {
    let Some(map) = value.as_object().filter(|m| m.len() == 1) else {
        return false;
    };
    match map.iter().next() {
        Some((tag, Json::String(text))) if tag == "$number" => {
            matches!(text.as_str(), "nan" | "inf" | "-inf")
        }
        Some((tag, Json::String(hex))) if tag == "$nan" => nan_hex(hex),
        _ => false,
    }
}
/// One float32 component: a number (one beyond float32 range is the
/// infinity a real client's float would hold) or a non-finite tag.
fn remote_float(value: &Json) -> bool {
    match value.as_f64() {
        Some(number) => number.is_finite(),
        None => nonfinite_tag(value),
    }
}
fn float_list(value: &Json, count: usize) -> bool {
    value
        .as_array()
        .is_some_and(|values| values.len() == count && values.iter().all(remote_float))
}
/// An integer component in `lo..=hi` (JSON may spell it as `-10.0`).
fn remote_int(value: &Json, lo: i64, hi: i64) -> bool {
    value
        .as_f64()
        .is_some_and(|n| n.fract() == 0.0 && n >= lo as f64 && n <= hi as f64)
}
fn int_list(value: &Json, count: usize, lo: i64, hi: i64) -> bool {
    value
        .as_array()
        .is_some_and(|values| values.len() == count && values.iter().all(|v| remote_int(v, lo, hi)))
}
/// `value`, or the body of `{tag: body}`: datatypes nest their parts either way.
fn untag<'a>(value: &'a Json, tag: &str) -> &'a Json {
    value
        .as_object()
        .filter(|m| m.len() == 1)
        .and_then(|m| m.get(tag))
        .unwrap_or(value)
}
/// A string field: text, or `{"$bytes_hex": ...}` for bytes that are no UTF-8.
fn remote_text(value: &Json) -> bool {
    value.is_string()
        || value
            .get("$bytes_hex")
            .and_then(Json::as_str)
            .is_some_and(|hex| hex.len() % 2 == 0 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}
/// The datatypes a 0.751 client serializes that Rove's encoders write as
/// fixed-shape tags (see client-core rpc.rs `engine_variant`): a body of the
/// right shape, or None when `tag` is none of them.
fn engine_datatype_shape(tag: &str, body: &Json) -> Option<bool> {
    const POINTS: std::ops::RangeInclusive<usize> = 2..=4096;
    let i16_range = (i16::MIN as i64, i16::MAX as i64);
    Some(match tag {
        "$number" => body.as_str().is_some_and(|text| matches!(text, "nan" | "inf" | "-inf")),
        "$nan" => body.as_str().is_some_and(nan_hex),
        "$ray" | "$region3" => body.as_array().is_some_and(|parts| {
            parts.len() == 2 && parts.iter().all(|p| float_list(untag(p, "$vector3"), 3))
        }),
        "$vector2int16" => int_list(body, 2, i16_range.0, i16_range.1),
        "$vector3int16" => int_list(body, 3, i16_range.0, i16_range.1),
        "$region3int16" => body.as_array().is_some_and(|parts| {
            parts.len() == 2
                && parts.iter().all(|p| int_list(untag(p, "$vector3int16"), 3, i16_range.0, i16_range.1))
        }),
        "$faces" => remote_int(body, 0, 63),
        "$axes" => remote_int(body, 0, 7),
        "$number_keypoint" => float_list(body, 3),
        "$color_keypoint" => color_keypoint(body),
        "$number_sequence" => body.as_array().is_some_and(|points| {
            POINTS.contains(&points.len())
                && points.iter().all(|p| float_list(untag(p, "$number_keypoint"), 3))
        }),
        "$color_sequence" => body.as_array().is_some_and(|points| {
            POINTS.contains(&points.len()) && points.iter().all(|p| color_keypoint(untag(p, "$color_keypoint")))
        }),
        "$font" => body.as_object().is_some_and(|font| {
            font.keys().all(|k| matches!(k.as_str(), "family" | "weight" | "style" | "cached_face_id"))
                && font.get("family").is_some_and(remote_text)
                && font.get("weight").is_some_and(|w| remote_int(w, 0, u16::MAX as i64))
                && font.get("style").is_some_and(|s| remote_int(s, 0, 1))
                && font.get("cached_face_id").is_none_or(|c| c.is_null() || remote_text(c))
        }),
        "$physical_properties" => {
            body.is_null()
                || body
                    .as_array()
                    .is_some_and(|parts| matches!(parts.len(), 5 | 6) && parts.iter().all(remote_float))
        }
        "$path_waypoint" => body.as_object().is_some_and(|point| {
            point.keys().all(|k| matches!(k.as_str(), "position" | "action" | "label" | "label_hex"))
                && point.get("position").is_some_and(|p| float_list(p, 3))
                && point.get("action").is_some_and(|a| remote_int(a, 0, 2))
                && point.get("label").is_none_or(remote_text)
                && point.get("label_hex").is_none_or(|h| {
                    h.as_str().is_some_and(|h| h.len() % 2 == 0 && h.bytes().all(|b| b.is_ascii_hexdigit()))
                })
        }),
        // Rove's TweenInfo, [time, style, direction, repeat_count, reverses,
        // delay_time], or the named fields the network decoder gives.
        "$tween_info" => match body {
            Json::Array(fields) => {
                fields.len() == 6
                    && remote_float(&fields[0])
                    && remote_int(&fields[1], 0, 12)
                    && remote_int(&fields[2], 0, 2)
                    && remote_int(&fields[3], i32::MIN as i64, i32::MAX as i64)
                    && fields[4].is_boolean()
                    && remote_float(&fields[5])
            }
            Json::Object(info) => {
                info.keys().all(|k| {
                    matches!(
                        k.as_str(),
                        "time" | "delay_time" | "repeat_count" | "easing_style" | "easing_direction"
                            | "reverses" | "params" | "curve"
                    )
                }) && info.get("time").is_some_and(remote_float)
                    && info.get("delay_time").is_some_and(remote_float)
                    && info.get("repeat_count").is_some_and(|n| remote_int(n, i32::MIN as i64, i32::MAX as i64))
                    && info.get("easing_style").is_some_and(|n| remote_int(n, 0, 12))
                    && info.get("easing_direction").is_some_and(|n| remote_int(n, 0, 2))
                    && info.get("reverses").is_some_and(Json::is_boolean)
            }
            _ => false,
        },
        _ => return None,
    })
}
fn color_keypoint(body: &Json) -> bool {
    body.as_array().is_some_and(|parts| {
        parts.len() == 2 && remote_float(&parts[0]) && float_list(untag(&parts[1], "$color3"), 3)
    })
}
pub(super) fn encode_args(lua: &Lua, ctx: &WorldRef, args: &MultiValue) -> mlua::Result<Vec<Json>> {
    if args.len() > MAX_ARGUMENTS {
        return Err(error("RemoteEvent argument or queue limit exceeded"));
    }
    let mut budget = Budget::new();
    args.iter()
        .map(|v| encode_remote(lua, ctx, v, 0, 0, &mut budget))
        .collect()
}
/// A FireServer/InvokeServer's arguments, converted as a Roblox client
/// converts them: any number of arguments, tables as deep and as large as the
/// Lua stack limit and Roblox's send limits allow, with a table item failing
/// "Max lua stack size reached" where Roblox's does (`self` and every argument
/// are on the stack). The only limit of Rove's own is the call's size on the
/// wire, SEND_WIRE_BYTES.
fn encode_send_args(lua: &Lua, ctx: &WorldRef, args: &MultiValue) -> mlua::Result<Vec<Json>> {
    let mut budget = Budget::send();
    let height = 1 + args.len();
    budget.take_bytes(5)?;
    args.iter()
        .map(|v| encode_remote(lua, ctx, v, 0, height, &mut budget))
        .collect()
}
/// What one FireServer/InvokeServer may carry on a Roblox client: Roblox's
/// live client settings (6 Dec 2026) set DFIntClientSendEventStringDataLimitBytes
/// to 100,000,000 and DFIntClientSendEventVariantCountLimit to 5,000,000, and
/// a table may hold fewer than DFIntReplicatorVariantContainerCountLimit
/// (16,777,215) items.
const ROBLOX_SEND_STRING_BYTES: u64 = 100_000_000;
const ROBLOX_SEND_VALUES: u64 = 5_000_000;
const ROBLOX_CONTAINER_ITEMS: usize = 16_777_215;
/// Roblox converts a table argument by pushing each item onto the calling
/// function's Lua stack (an array item takes one slot, a dictionary entry
/// two: key and value) and fails once the stack holds 301 values, counting
/// `self` and every argument (0.749 client, the Lua-to-Variant table bridge).
const ROBLOX_BRIDGE_STACK: usize = 301;
const ROBLOX_BRIDGE_STACK_ERROR: &str = "Max lua stack size reached";

/// What a Roblox client does with arguments Rove's own encoder refused.
enum RobloxSend {
    /// Roblox converts and sends them; Rove's transport limits are the cause.
    Sends,
    /// Converting them fails in the call, with this message.
    Fails(&'static str),
    /// The call is queued and the replicator's write throws this, which
    /// disconnects the client.
    Disconnects(String),
}

/// How a Roblox client handles these arguments. It converts them in the call:
/// a table's items go onto the Lua stack (see ROBLOX_BRIDGE_STACK), so with
/// many arguments any non-empty table fails ("Max lua stack size reached",
/// checked on a Roblox server: 298 arguments of `{1}` pass, 299 fail; `{x=1}`
/// and `{{1}}` fail at 298, `{{{1}}}` at 297; empty tables and plain values
/// never do; one argument nested 299 tables deep fails). The call then returns
/// (FireServer) or waits (InvokeServer) and the replicator checks the send
/// limits while it writes the call: after each value it compares the string
/// bytes written so far (string values, not dictionary keys) and the values
/// written so far, and throws "Replicator send variant: Total string data size
/// exceed limit! (N)" or "... Variant count exceeded limit! (N)"; a table with
/// too many items throws "Too many items in ValueArray (write)" before its
/// items. Roblox's send job catches the exception and disconnects the client
/// with DisconnectSendPacketError (262). Cyclic arguments, or ones nested
/// deeper than Rove follows, are left to Rove's encoder (`Sends`).
fn roblox_send(args: &MultiValue) -> RobloxSend {
    struct Walk {
        strings: u64,
        values: u64,
        over: Option<String>,
        ancestors: HashSet<usize>,
    }
    enum Stop {
        Bridge,
        Unsure,
    }
    fn walk(value: &Value, height: usize, depth: usize, w: &mut Walk) -> Result<(), Stop> {
        w.values += 1;
        match value {
            Value::String(text) => w.strings += text.as_bytes().len() as u64,
            Value::Table(table) => {
                let pointer = table.to_pointer() as usize;
                if depth > MAX_DEPTH * 32 || !w.ancestors.insert(pointer) {
                    return Err(Stop::Unsure);
                }
                let result = (|| {
                    let length = table.raw_len();
                    if length > 0 {
                        if height + 1 >= ROBLOX_BRIDGE_STACK {
                            return Err(Stop::Bridge);
                        }
                        if length >= ROBLOX_CONTAINER_ITEMS && w.over.is_none() {
                            w.over = Some("Too many items in ValueArray (write)".into());
                        }
                        for index in 1..=length {
                            let item = table.raw_get::<Value>(index).map_err(|_| Stop::Unsure)?;
                            walk(&item, height + 1, depth + 1, w)?;
                        }
                    } else {
                        let mut items = Vec::new();
                        for pair in table.clone().pairs::<Value, Value>() {
                            let (_, item) = pair.map_err(|_| Stop::Unsure)?;
                            if height + 2 >= ROBLOX_BRIDGE_STACK {
                                return Err(Stop::Bridge);
                            }
                            items.push(item);
                        }
                        if items.len() >= ROBLOX_CONTAINER_ITEMS && w.over.is_none() {
                            w.over = Some("Too many items in ValueTable (write)".into());
                        }
                        for item in &items {
                            walk(item, height + 2, depth + 1, w)?;
                        }
                    }
                    Ok(())
                })();
                w.ancestors.remove(&pointer);
                result?;
            }
            _ => {}
        }
        if w.over.is_none() {
            if w.strings > ROBLOX_SEND_STRING_BYTES {
                w.over = Some(format!(
                    "Replicator send variant: Total string data size exceed limit! ({})",
                    w.strings as u32
                ));
            } else if w.values > ROBLOX_SEND_VALUES {
                w.over = Some(format!(
                    "Replicator send variant: Variant count exceeded limit! ({})",
                    w.values as u32
                ));
            }
        }
        Ok(())
    }
    let mut w = Walk { strings: 0, values: 0, over: None, ancestors: HashSet::new() };
    // `self` and the arguments are on the stack while each argument converts.
    let height = 1 + args.len();
    for value in args.iter() {
        match walk(value, height, 0, &mut w) {
            Ok(()) => {}
            Err(Stop::Bridge) => return RobloxSend::Fails(ROBLOX_BRIDGE_STACK_ERROR),
            Err(Stop::Unsure) => return RobloxSend::Sends,
        }
    }
    match w.over {
        Some(message) => RobloxSend::Disconnects(message),
        None => RobloxSend::Sends,
    }
}

/// The arguments of a FireServer/InvokeServer: encoded for the transport, or
/// what a Roblox client does instead of sending them. The encoder applies
/// Roblox's conversion (including the Lua stack limit) itself, so a call it
/// accepts is one Roblox sends; only a call it refuses is walked again to
/// tell Roblox's outcome (a conversion error, or a send that disconnects)
/// from a limit of Rove's own transport.
enum SendArguments {
    Encoded(Vec<Json>),
    /// Roblox's own error for the call, raised as it is.
    Fails(&'static str),
    Disconnects(String),
}
fn send_arguments(lua: &Lua, ctx: &WorldRef, args: &MultiValue) -> mlua::Result<SendArguments> {
    match encode_send_args(lua, ctx, args) {
        Ok(values) => Ok(SendArguments::Encoded(values)),
        Err(failure) => match roblox_send(args) {
            RobloxSend::Fails(message) => Ok(SendArguments::Fails(message)),
            RobloxSend::Disconnects(message) => Ok(SendArguments::Disconnects(message)),
            RobloxSend::Sends => Err(failure),
        },
    }
}
fn effect_len(ctx: &WorldRef, key: &str) -> usize {
    ctx.borrow()
        .effects
        .get(key)
        .and_then(Json::as_array)
        .map_or(0, Vec::len)
}
// Count append-only prefixes once. Writers that replace or remove rows
// invalidate the prefix; ordinary appends from other producers need no hook.
#[derive(Default, Clone, Debug)]
pub(super) struct QueueBytes {
    pub(super) events: (usize, usize),
    calls: (usize, usize),
}

fn effect_bytes(ctx: &WorldRef, key: &str) -> usize {
    let mut w = ctx.borrow_mut();
    let w = &mut *w;
    let counter = match key {
        "remote_server_events" => &mut w.remote_bytes.events,
        "remote_server_calls" => &mut w.remote_bytes.calls,
        _ => unreachable!(),
    };
    let rows = w.effects.get(key).and_then(Json::as_array).map_or(&[][..], Vec::as_slice);
    if rows.len() < counter.0 { *counter = (0, 0); }
    for row in &rows[counter.0..] {
        counter.1 = counter.1.saturating_add(json_encoded_len(row));
    }
    counter.0 = rows.len();
    counter.1
}
/// A save-game session's log of the remote calls this client sent.
fn log_outgoing(ctx: &WorldRef, method: &str, id: &str, arguments: &Json) {
    let path = {
        let world = ctx.borrow();
        let mut parts = Vec::new();
        let mut at = Some(id.to_owned());
        while let Some(node) = at.take() {
            if parts.len() >= 64 {
                break;
            }
            let Some(name) = world.nodes.header_name(&node) else { break };
            if world.nodes.class_name(&node) == Some("DataModel") {
                break;
            }
            parts.push(name.into_owned());
            at = world.nodes.parent_str(&node).flatten().map(|p| p.into_owned());
        }
        parts.reverse();
        parts.join(".")
    };
    crate::save_game::log_remote(json!({"dir": "out", "method": method, "remote": path, "arguments": arguments}));
}


fn fire_server(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    // Real 0.751 client (24 Dec 2026): FireServer on a RemoteEvent or
    // UnreliableRemoteEvent the server never sent (made by a client script,
    // parented anywhere or nowhere) or one that is destroyed returns nothing
    // and raises nothing. No server instance can receive it, so nothing goes
    // on the wire.
    let (_, server_owned, destroyed) = node_info(ctx, id)?;
    if !server_owned || destroyed {
        return Ok(MultiValue::new());
    }
    received_node(ctx, id, &["RemoteEvent", "UnreliableRemoteEvent"])?;
    let queued = effect_len(ctx, "remote_server_events");
    if queued >= MAX_EVENT_QUEUE_ROWS {
        return Err(error("RemoteEvent argument or queue limit exceeded"));
    }
    let arguments = match send_arguments(lua, ctx, &args)? {
        SendArguments::Encoded(values) => values,
        SendArguments::Fails(message) => return Err(error(message)),
        SendArguments::Disconnects(message) => {
            crate::session_control::request_send_error(message);
            return Ok(MultiValue::new());
        }
    };
    let mut event = json!({"node":id,"arguments":arguments});
    // The remote spy shows the calling script (null: Rove's own executor).
    if crate::net_inspector::spy_on() {
        event["script"] = json!(super::closures::raw_vm_debug::calling_script_id(lua));
    }
    let size = json_encoded_len(&event);
    if size > MAX_ROW_BYTES
        || effect_bytes(ctx, "remote_server_events").saturating_add(size) > MAX_EVENT_QUEUE_BYTES
    {
        return Err(error("RemoteEvent byte queue limit exceeded"));
    }
    if crate::save_game::enabled() {
        log_outgoing(ctx, "FireServer", id, &event["arguments"]);
    }
    world::emit(ctx, "remote_server_events", event);
    let mut w = ctx.borrow_mut();
    w.remote_bytes.events.0 += 1;
    w.remote_bytes.events.1 += size;
    Ok(MultiValue::new())
}
fn invoke_server(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    received_node(ctx, id, &["RemoteFunction"])?;
    prune_inactive_callers(lua, ctx)?;
    if effect_len(ctx, "remote_server_calls") >= MAX_QUEUE_ROWS {
        return Err(error("RemoteFunction argument or pending limit exceeded"));
    }
    let encoded = match send_arguments(lua, ctx, &args) {
        Ok(SendArguments::Encoded(values)) => Some(values),
        Ok(SendArguments::Fails(message)) => return Err(error(message)),
        Ok(SendArguments::Disconnects(message)) => {
            // As on Roblox: the call waits for an answer that never comes,
            // and the session ends with the replicator's send error.
            crate::session_control::request_send_error(message);
            None
        }
        Err(e) => return Err(error(format!("InvokeServer arguments: {e}"))),
    };
    if crate::save_game::enabled() {
        if let Some(values) = &encoded {
            log_outgoing(ctx, "InvokeServer", id, &Json::from(values.clone()));
        }
    }
    let state = app_state(lua)?;
    let (request_id, thread) = {
        let mut state = state.borrow_mut();
        if state.pending.len() >= 512 {
            return Err(error("RemoteFunction argument or pending limit exceeded"));
        }
        if state.next_request >= ACTOR_REQUEST_ID_BASE {
            return Err(error("RemoteFunction token exhausted"));
        }
        state.next_request = state.next_request.max(1);
        let request = state.next_request;
        state.next_request += 1;
        let thread = lua.current_thread();
        state.pending.insert(
            request,
            PendingCall {
                node: id.to_owned(),
                thread: thread.clone(),
            },
        );
        (request, thread)
    };
    let call = match encoded {
        Some(arguments) => {
            let mut call = json!({"node":id,"request_id":request_id,"arguments":arguments});
            if crate::net_inspector::spy_on() {
                call["script"] = json!(super::closures::raw_vm_debug::calling_script_id(lua));
            }
            let size = json_encoded_len(&call);
            if size > MAX_ROW_BYTES
                || effect_bytes(ctx, "remote_server_calls").saturating_add(size) > MAX_QUEUE_BYTES
            {
                state.borrow_mut().pending.remove(&request_id);
                return Err(error("RemoteFunction byte queue limit exceeded"));
            }
            Some(call)
        }
        None => None,
    };
    if scheduler::park(lua, &thread).is_err() {
        state.borrow_mut().pending.remove(&request_id);
        return Err(error(
            "InvokeServer requires a scheduled persistent client thread",
        ));
    }
    if let Some(call) = call {
        world::emit(ctx, "remote_server_calls", call);
    }
    let mut marker = MultiValue::new();
    marker.push_back(Value::Integer(request_id as i64));
    Ok(marker)
}

/// RemoteFunction.InvokeServer is one native method, as on Roblox: the same
/// C function for every RemoteFunction (`a.InvokeServer == b.InvokeServer`,
/// iscclosure true), acting on the `self` it is called with. Rove built a new
/// Lua closure on every access, which a script can tell apart from Roblox's
/// method and which a hookfunction on the method never reached.
fn invoke_server_getter(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<Value>> {
    const KEY: &str = "rove.remote_function_invoke_server";
    // Reading the method never fails (Instance.new("RemoteFunction").InvokeServer
    // is the same function); only a received RemoteFunction gets an answer.
    let (class, _, _) = node_info(ctx, id)?;
    if class != "RemoteFunction" {
        return Ok(None);
    }
    if let Ok(method) = lua.named_registry_value::<Function>(KEY) {
        return Ok(Some(Value::Function(method)));
    }
    let weak = Rc::downgrade(ctx);
    let begin = lua.create_function(move |lua, (target, args): (Value, MultiValue)| {
        let ctx = weak
            .upgrade()
            .ok_or_else(|| error("world has been released"))?;
        let not_method = || error("Expected ':' not '.' calling member function InvokeServer");
        let id = world::instance_id(&target)
            .filter(|_| world::instance_belongs_to(&target, &ctx))
            .ok_or_else(not_method)?;
        let (class, owned, destroyed) = node_info(&ctx, &id)?;
        if class != "RemoteFunction" {
            return Err(not_method());
        }
        if !owned || destroyed {
            // Real 0.751 client (24 Dec 2026): InvokeServer on a RemoteFunction
            // the server never sent, or one that is destroyed, waits for an
            // answer that never comes.
            scheduler::park(lua, &lua.current_thread())
                .map_err(|_| error("InvokeServer requires a scheduled persistent client thread"))?;
            return Ok(MultiValue::new());
        }
        invoke_server(lua, &ctx, &id, args)
    })?;
    let factory: Function = lua.load(
        "return function(begin)\n\
            return function(self, ...)\n\
                if not coroutine.isyieldable() then error('RemoteFunction:InvokeServer must run in a yieldable coroutine', 2) end\n\
                begin(self, ...)\n\
                local result = table.pack(coroutine.yield())\n\
                if not result[1] then error(result[2] or 'InvokeServer failed', 0) end\n\
                return table.unpack(result, 2, result.n)\n\
            end\n\
        end",
    ).set_name("=[C]").eval()?;
    let method = super::closures::wrap_builtin(lua, factory.call::<Function>(begin)?, "InvokeServer")?;
    lua.set_named_registry_value(KEY, method.clone())?;
    Ok(Some(Value::Function(method)))
}

pub fn install(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    if lua.app_data_ref::<RemoteStateRef>().is_none() {
        lua.set_app_data(Rc::new(RefCell::new(RemoteState::default())));
    }
    let state = app_state(lua)?;
    if state.borrow().callback_runner.is_none() {
        let runner = lua
            .load(
                "local invoke = pcall\n\
                 return function(callback, ...) return invoke(callback, ...) end",
            ).set_name("=[C]")
            .eval::<Function>()?;
        state.borrow_mut().callback_runner = Some(runner);
    }
    world::register_method(ctx, "RemoteEvent", "FireServer", fire_server);
    world::register_method(ctx, "UnreliableRemoteEvent", "FireServer", fire_server);
    world::register_getter(ctx, "InvokeServer", invoke_server_getter);
    world::register_getter(ctx, "OnClientEvent", on_client_event_getter);
    world::register_getter(ctx, "OnClientInvoke", on_client_invoke_getter);
    world::register_setter(ctx, "OnClientInvoke", set_on_client_invoke);
    Ok(())
}

fn on_client_invoke_getter(_lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<Value>> {
    if node_info(ctx, id)?.0 == "RemoteFunction" {
        return Err(error("OnClientInvoke is a callback member of RemoteFunction; you can only set the callback value, get is not available"));
    }
    Ok(None)
}
fn on_client_event_getter(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<Value>> {
    let (class, _, _) = node_info(ctx, id)?;
    if class != "RemoteEvent" && class != "UnreliableRemoteEvent" {
        return Ok(None);
    }
    // Local instances expose the signal too, and so do destroyed ones (real
    // 0.751 client, 24 Dec 2026). Only network delivery and FireServer
    // require a server-owned endpoint (checked by received_node).
    Ok(Some(signals::signal(lua, ctx, id, "OnClientEvent")?))
}
fn set_on_client_invoke(lua: &Lua, ctx: &WorldRef, id: &str, value: Value) -> mlua::Result<bool> {
    if node_info(ctx, id)?.0 != "RemoteFunction" {
        return Ok(false);
    }
    let state = app_state(lua)?;
    let callback = match value {
        Value::Nil => None,
        Value::Function(function) => Some(BoundCallback {
            function,
            policy: scheduler::current_policy(lua),
            creator: lua.current_thread(),
        }),
        _ => return Err(error("OnClientInvoke must be a function or nil")),
    };
    let mut state = state.borrow_mut();
    if let Some(callback) = callback {
        state.callbacks.insert(id.to_owned(), callback.clone());
        for call in state.invocations.iter_mut().filter(|call| call.node == id) {
            call.callback = Some(callback.clone());
        }
    } else {
        state.callbacks.remove(id);
        for call in state.invocations.iter_mut().filter(|call| call.node == id) {
            call.callback = None;
        }
    }
    Ok(true)
}

/// Return the actual callback previously assigned through Instance.OnClientInvoke.
/// Local service adapters use this for reflection helpers without duplicating
/// or exposing the private per-VM callback table.
pub fn get_on_client_invoke(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<Function>> {
    if node_info(ctx, id)?.0 != "RemoteFunction" {
        return Ok(None);
    }
    let state = app_state(lua)?;
    let callback = state.borrow().callbacks.get(id).map(|callback| callback.function.clone());
    Ok(callback)
}

/// Resolve a held event's Instance references the way 0.751 does on arrival:
/// one the client does not have becomes nil now, one it has is pinned.
fn hold_event(lua: &Lua, ctx: &WorldRef, arguments: &Json) -> mlua::Result<HeldEvent> {
    let unread = || HeldEvent { arguments: arguments.clone(), held: HashSet::new(), _pins: Vec::new() };
    let Some(values) = arguments.as_array() else { return Ok(unread()) };
    // A payload Rove cannot read is held as it came; delivery reports it.
    let normalized = match normalize_received_remote_arguments(values) {
        Ok(normalized) => normalized,
        Err(_) => return Ok(unread()),
    };
    let values = normalized.as_deref().unwrap_or(values);
    let mut refs = Vec::new();
    values.iter().for_each(|value| collect_refs(value, &mut refs));
    if refs.is_empty() {
        return Ok(unread());
    }
    let values = nil_unreceived_refs(ctx, values).unwrap_or_else(|| values.to_vec());
    let mut held = HashSet::new();
    let mut pins = Vec::new();
    for id in refs {
        let received = ref_received(&ctx.borrow(), &id, &HashSet::new());
        if received && !held.contains(&id) {
            pins.push(world::instance(lua, ctx, &id)?);
            held.insert(id);
        }
    }
    Ok(HeldEvent { arguments: Json::Array(values), held, _pins: pins })
}

fn queue_client_event(lua: &Lua, ctx: &WorldRef, id: &str, arguments: &Json) -> mlua::Result<()> {
    let Ok(state) = app_state(lua) else { return Ok(()) };
    let dropped = {
        let mut state = state.borrow_mut();
        if state.flushing.as_deref() == Some(id) {
            return Ok(());
        }
        let (events, dropped) = state.queued_events.entry(id.to_owned()).or_default();
        if events.len() < DELAYED_QUEUE_LIMIT {
            drop(state);
            let event = hold_event(lua, ctx, arguments)?;
            let state = app_state(lua)?;
            let mut state = state.borrow_mut();
            state.queued_events.entry(id.to_owned()).or_default().0.push_back(event);
            return Ok(());
        }
        *dropped = dropped.saturating_add(1);
        *dropped
    };
    // sub_1040F318C: logged as an error at each power of two dropped.
    if dropped.is_power_of_two() {
        let name = world::instance_full_name(&ctx.borrow(), id).unwrap_or_else(|_| "unknown instance".into());
        super::source_helpers::engine_log(
            lua,
            ctx,
            format!("Remote event invocation queue exhausted for {name}; did you forget to implement OnClientEvent? ({dropped} events dropped)").as_bytes(),
            "MessageError",
        )?;
    }
    Ok(())
}

pub(super) fn has_queued_client_events(lua: &Lua, id: &str) -> bool {
    app_state(lua).is_ok_and(|state| state.borrow().queued_events.contains_key(id))
}

/// A listener arrived on `id`'s OnClientEvent: hand it the events that came
/// before, in order (each one a normal delivery).
pub(super) fn flush_queued_client_events(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<()> {
    let Ok(state) = app_state(lua) else { return Ok(()) };
    let Some((events, _)) = state.borrow_mut().queued_events.remove(id) else { return Ok(()) };
    let outer = state.borrow_mut().flushing.replace(id.to_owned());
    let mut result = Ok(());
    // Held events reach the new connection from the next resumption, never
    // inside Connect, even in an Immediate place: Jailbreak's Postie kicks a
    // client that answers before the game sets its callback (539f1715).
    super::immediate_signals::deferred_scope(lua, || {
        for event in events {
            match fire_client_event_held(lua, ctx, id, &event.arguments, &event.held) {
                Ok(()) => {}
                Err(EventDeliveryError::Runtime(error)) => {
                    result = Err(error);
                    break;
                }
                Err(EventDeliveryError::Payload { index, failure }) => {
                    let message = remote_argument_diagnostic(
                        "server-to-client", "RemoteEvent.OnClientEvent", index, &failure,
                    );
                    record_remote_diagnostic(lua, &message);
                }
            }
        }
    });
    state.borrow_mut().flushing = outer;
    result
}

/// Fire an event that came from the already authenticated session transport.
pub fn fire_client_event(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    arguments: &Json,
) -> mlua::Result<()> {
    fire_client_event_inner(lua, ctx, id, arguments).map_err(|failure| match failure {
        EventDeliveryError::Runtime(error) => error,
        EventDeliveryError::Payload { index, failure } => {
            error(remote_argument_diagnostic("server-to-client", "RemoteEvent.OnClientEvent", index, &failure))
        }
    })
}

fn fire_client_event_inner(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    arguments: &Json,
) -> Result<(), EventDeliveryError> {
    fire_client_event_held(lua, ctx, id, arguments, &HashSet::new())
}

/// Deliver an event; `held` names the Instances it held from its arrival.
fn fire_client_event_held(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    arguments: &Json,
    held: &HashSet<String>,
) -> Result<(), EventDeliveryError> {
    received_node(ctx, id, &["RemoteEvent", "UnreliableRemoteEvent"])
        .map_err(EventDeliveryError::Runtime)?;
    let values = arguments
        .as_array()
        .ok_or_else(|| EventDeliveryError::Runtime(error("invalid RemoteEvent argument tuple")))?;
    // 0.751 holds an event that arrives before anything listens (up to
    // RemoteEventDelayedQueueLimit) and gives the backlog to the first
    // Connect or Wait (Adopt Me's ClientData waits for ReplicateInitData,
    // which the server sends before that Wait starts). Decoding waits for
    // delivery, so a payload Rove cannot read stops nothing here.
    if !signals::has_receivers(lua, ctx, id, "OnClientEvent")
        .map_err(EventDeliveryError::Runtime)?
    {
        // A disabled connection still counts as a listener: no queue then.
        if !signals::has_connections(lua, ctx, id, "OnClientEvent").map_err(EventDeliveryError::Runtime)? {
            queue_client_event(lua, ctx, id, arguments).map_err(EventDeliveryError::Runtime)?;
        }
        return Ok(());
    }
    let normalized_values = normalize_received_remote_arguments(values)
        .map_err(|(index, failure)| EventDeliveryError::Payload { index, failure })?;
    let values = normalized_values.as_deref().unwrap_or(values);
    let delivered = nil_unreceived_refs_held(ctx, values, held);
    let values = delivered.as_deref().unwrap_or(values);
    if let Err((index, failure)) = validate_remote_arguments_held(ctx, values, held) {
        return Err(EventDeliveryError::Payload { index, failure });
    }
    let mut args = MultiValue::new();
    for (index, value) in values.iter().enumerate() {
        args.push_back(
            values::from_json(lua, value).map_err(|_| EventDeliveryError::Payload {
                index: index + 1,
                failure: RemoteJsonFailure {
                    path: "$".to_owned(),
                    shape: top_level_json_shape(value),
                    reason: "remote value decoder rejected payload".to_owned(),
                },
            })?,
        );
    }
    signals::fire(lua, ctx, id, "OnClientEvent", args).map_err(EventDeliveryError::Runtime)
}

/// Queue an authenticated server request to the LocalScript OnClientInvoke
/// callback. The owning host calls `step_client_invocations` from its scheduler
/// pump and sends the returned rows through its existing session bridge.
pub fn queue_client_invocation(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    request_id: i32,
    arguments: Json,
) -> mlua::Result<()> {
    received_node(ctx, id, &["RemoteFunction"])?;
    let args = arguments
        .as_array()
        .filter(|v| v.len() <= MAX_ARGUMENTS)
        .ok_or_else(|| error("invalid RemoteOnInvokeClient request"))?;
    let (arguments, delivered) = match nil_unreceived_refs(ctx, args) {
        Some(values) => (Json::Array(values.clone()), Some(values)),
        None => (arguments.clone(), None),
    };
    let args = delivered.as_deref().unwrap_or(args);
    let argument_error = match validate_remote_arguments(ctx, args) {
        Ok(()) => None,
        Err((index, failure)) => Some(remote_argument_diagnostic(
            "server-to-client", "RemoteFunction.RemoteOnInvokeClient", index, &failure,
        )),
    };
    if let Some(message) = argument_error.as_deref() {
        record_remote_diagnostic(lua, message);
    }
    let state = app_state(lua)?;
    let mut state = state.borrow_mut();
    if state
        .invocations
        .iter()
        .any(|call| call.node == id && call.request_id == request_id)
    {
        return Err(error("duplicate pending remote invocation"));
    }
    if state.invocations.len() >= 512 {
        return Err(error("remote invocation limit exceeded"));
    }
    let callback = state.callbacks.get(id).cloned();
    state.invocations.push(IncomingCall {
        node: id.to_owned(),
        request_id,
        arguments,
        thread: None,
        callback,
        error: argument_error,
    });
    Ok(())
}

/// Apply server event actions from a validated replication delta. `previous`
/// filters duplicate events when the same delta is retried; it must be sampled
/// before World::apply_delta advances its sequence.
pub fn process_delta_events(
    lua: &Lua,
    ctx: &WorldRef,
    delta: &Json,
    previous_sequence: u64,
) -> mlua::Result<DeltaEventReport> {
    let actions = delta
        .get("actions")
        .and_then(Json::as_array)
        .ok_or_else(|| error("world delta actions must be an array"))?;
    let mut report = DeltaEventReport::default();
    for action in actions {
        if action.get("kind").and_then(Json::as_str) != Some("event") {
            continue;
        }
        let sequence = action
            .get("sequence")
            .and_then(Json::as_u64)
            .ok_or_else(|| error("server event sequence is missing"))?;
        if sequence <= previous_sequence {
            continue;
        }
        report.received += 1;
        let id = action
            .get("id")
            .and_then(Json::as_str)
            .ok_or_else(|| error("server event Instance id is missing"))?;
        let name = action
            .get("name")
            .and_then(Json::as_str)
            .ok_or_else(|| error("server event name is missing"))?;
        let args = action
            .get("arguments")
            .and_then(Json::as_array)
            .ok_or_else(|| error("server event arguments must be an array"))?;
        if super::player_lifecycle::consumes_event(lua, ctx, sequence, id, name, args) {
            continue;
        }
        let Ok((class, _, destroyed)) = node_info(ctx, id) else {
            report.unresolved += 1;
            continue;
        };
        if destroyed {
            report.unresolved += 1;
            continue;
        }
        if class == "MarketplaceService" {
            // A purchase prompt the server opened (under a purchase policy).
            super::purchase_prompts::server_prompt(lua, ctx, id, name, args)?;
        }
        if class == "RemoteFunction" && name == "RemoteOnInvokeClient" {
            if args.len() != 2 {
                return Err(error("invalid RemoteOnInvokeClient request"));
            }
            let request = args[0]
                .as_i64()
                .filter(|v| i32::try_from(*v).is_ok())
                .ok_or_else(|| error("remote request ID exceeds int32"))?;
            queue_client_invocation(lua, ctx, id, request as i32, args[1].clone())?;
            report.queued_invocations += 1;
        } else if (class == "RemoteEvent" || class == "UnreliableRemoteEvent")
            && name == "OnClientEvent"
        {
            super::text_chat::record_legacy(lua, ctx, id, &Json::Array(args.clone()));
            match fire_client_event_inner(lua, ctx, id, &Json::Array(args.clone())) {
                Ok(()) => {}
                Err(EventDeliveryError::Runtime(error)) => return Err(error),
                Err(EventDeliveryError::Payload { index, failure }) => {
                    let message = remote_argument_diagnostic(
                        "server-to-client", "RemoteEvent.OnClientEvent", index, &failure,
                    );
                    record_remote_diagnostic(lua, &message);
                    report.rejected_payloads += 1;
                }
            }
        } else if class == "TextChatService" && super::text_chat::RECEIVE_EVENTS.contains(&name) {
            // Chat from the server (other players' messages and our own).
            // A message Rove can't read is reported, never fatal.
            if let Err(e) = super::text_chat::receive(lua, ctx, name, args) {
                record_remote_diagnostic(lua, &format!("TextChatService.{name}: {e}"));
                report.rejected_payloads += 1;
            }
            if signals::has_receivers(lua, ctx, id, name)? {
                let mut values = MultiValue::new();
                for value in args {
                    values.push_back(values::from_json(lua, value)?);
                }
                signals::fire(lua, ctx, id, name, values)?;
            }
        } else if matches!(class.as_str(), "Seat" | "VehicleSeat")
            && matches!(name, "RemoteCreateSeatWeld" | "RemoteDestroySeatWeld")
        {
            super::seats::receive(lua, ctx, id, name == "RemoteCreateSeatWeld")?;
        } else if class == "Animator" && name == "OnCombinedUpdate" {
            // Another client's animation track, relayed by the server.
            super::playback::receive_combined_update(lua, ctx, id, args)?;
        } else if signals::has_receivers(lua, ctx, id, name)? {
            let mut values = MultiValue::new();
            for value in args {
                values.push_back(values::from_json(lua, value)?);
            }
            signals::fire(lua, ctx, id, name, values)?;
        }
    }
    cleanup_destroyed_instances(lua, ctx)?;
    Ok(report)
}

/// Check only remotes holding VM state. An unrelated world instance cannot
/// require remote cleanup, and most receive ticks have no active remotes.
pub fn cleanup_destroyed_instances(lua: &Lua, ctx: &WorldRef) -> mlua::Result<usize> {
    let state = app_state(lua)?;
    let ids = {
        let state = state.borrow();
        let world = ctx.borrow();
        state.callbacks.keys().map(String::as_str)
            .chain(state.pending.values().map(|call| call.node.as_str()))
            .chain(state.invocations.iter().map(|call| call.node.as_str()))
            .filter(|id| {
                !world.nodes.is_live(id) || world.nodes.class_name(id) != Some("RemoteFunction")
            })
            .map(str::to_owned)
            .collect::<HashSet<_>>()
    };
    let mut cleaned = 0;
    for id in ids {
        cleaned += cleanup_instance(lua, ctx, &id)?;
    }
    Ok(cleaned)
}

/// Current client-side RemoteFunction calls waiting for a matching host reply.
/// IDs come from actual queued InvokeServer operations.
pub fn active_requests(lua: &Lua) -> mlua::Result<Json> {
    let state = app_state(lua)?;
    let state = state.borrow();
    let mut ids: Vec<u64> = state.pending.keys().copied().collect();
    ids.sort_unstable();
    Ok(json!(ids))
}

/// Remove pending InvokeServer bookkeeping when the scheduler has already
/// completed, failed, or cancelled its parked coroutine. Destroyed instances
/// are handled by `cleanup_destroyed_instances` separately.
pub fn prune_inactive_requests(
    lua: &Lua,
    ctx: &WorldRef,
    _scheduler_ref: &SchedulerRef,
) -> mlua::Result<usize> {
    prune_inactive_callers(lua, ctx)
}

pub(super) fn prune_inactive_callers(lua: &Lua, ctx: &WorldRef) -> mlua::Result<usize> {
    let Some(state) = lua.app_data_ref::<RemoteStateRef>().map(|state| state.clone()) else {
        return Ok(0);
    };
    let mut stale = HashSet::new();
    state.borrow_mut().pending.retain(|request, call| {
        let active = scheduler::is_waiting(lua, &call.thread);
        if !active {
            stale.insert(*request);
        }
        active
    });
    if stale.is_empty() {
        return Ok(0);
    }
    let mut world = ctx.borrow_mut();
    world.remote_bytes.calls = (0, 0);
    if let Some(Json::Array(calls)) = world.effects.get_mut("remote_server_calls") {
        calls.retain(|call| {
            call.get("request_id")
                .and_then(Json::as_u64)
                .is_none_or(|request| !stale.contains(&request))
        });
    }
    Ok(stale.len())
}

/// Resume queued OnClientInvoke callbacks under the normal frame budget.
/// Returned rows match `remote_client_replies` consumed by the session owner.
pub fn dispatch_client_invocations(lua: &Lua, _ctx: &WorldRef) -> mlua::Result<()> {
    let state = app_state(lua)?;
    let runner = state
        .borrow()
        .callback_runner
        .clone()
        .ok_or_else(|| error("RemoteFunction callback runner is unavailable"))?;
    let pending: Vec<(usize, BoundCallback, Json)> = state
        .borrow()
        .invocations
        .iter()
        .enumerate()
        .filter_map(|(index, call)| {
            (call.thread.is_none() && call.error.is_none())
                .then(|| {
                    call.callback
                        .clone()
                        .map(|callback| (index, callback, call.arguments.clone()))
                })
                .flatten()
        })
        .collect();
    for (index, callback, encoded_args) in pending {
        let array = encoded_args
            .as_array()
            .ok_or_else(|| error("invalid RemoteOnInvokeClient arguments"))?;
        let mut args = MultiValue::with_capacity(array.len() + 1);
        args.push_back(Value::Function(callback.function));
        for value in array {
            args.push_back(values::from_json(lua, value)?);
        }
        let thread = scheduler::enqueue_with_policy_from(
            lua,
            runner.clone(),
            args,
            callback.policy,
            &callback.creator,
        )?;
        if let Some(call) = state.borrow_mut().invocations.get_mut(index) {
            if call.thread.is_none() {
                call.thread = Some(thread);
            }
        }
    }
    Ok(())
}

/// Retire an Actor's unbound copy only after the root VM produced the actual
/// reply. Bound/running Actor callbacks retain their local side effects.
pub(crate) fn retire_answered_unbound_invocations(
    lua: &Lua,
    answered: &HashSet<(String, i32)>,
) -> mlua::Result<usize> {
    let state=app_state(lua)?;
    let mut state=state.borrow_mut();
    let before=state.invocations.len();
    state.invocations.retain(|call| !(call.callback.is_none() && call.thread.is_none()
        && call.error.is_none() && answered.contains(&(call.node.clone(),call.request_id))));
    Ok(before-state.invocations.len())
}

/// Collect completed OnClientInvoke callbacks after the ordinary scheduler
/// frame. This preserves yielding callbacks and keeps all VM work in one pump.
pub fn collect_client_invocations(
    lua: &Lua,
    ctx: &WorldRef,
    scheduler_ref: &SchedulerRef,
) -> mlua::Result<Vec<Json>> {
    let state = app_state(lua)?;
    let mut replies = Vec::new();
    let mut state = state.borrow_mut();
    let mut index = 0;
    while index < state.invocations.len() {
        if let Some(message) = state.invocations[index].error.take() {
            let call = state.invocations.remove(index);
            replies.push(
                json!({"node":call.node,"request_id":call.request_id,"ok":false,"error":message}),
            );
            continue;
        }
        let Some(thread) = state.invocations[index].thread.as_ref() else {
            index += 1;
            continue;
        };
        let Some(outcome) = scheduler::take_outcome(scheduler_ref, thread) else {
            index += 1;
            continue;
        };
        let call = state.invocations.remove(index);
        let (ok, values_json, err) = match outcome {
            TaskOutcome::Completed(mut values_out) => {
                let succeeded = match values_out.pop_front() {
                    Some(Value::Boolean(succeeded)) => succeeded,
                    _ => {
                        replies.push(json!({
                            "node":call.node,
                            "request_id":call.request_id,
                            "ok":false,
                            "error":"RemoteFunction callback produced an invalid result envelope"
                        }));
                        continue;
                    }
                };
                if !succeeded {
                    let message = match values_out.pop_front() {
                        Some(Value::String(message)) => message.to_string_lossy().to_string(),
                        Some(Value::Integer(value)) => value.to_string(),
                        Some(Value::Number(value)) => value.to_string(),
                        Some(Value::Error(error)) => error.to_string(),
                        // Don't invoke an authored __tostring outside the
                        // callback's scheduler/CPU budget while draining replies.
                        Some(_) => "RemoteFunction callback failed with a non-string error".into(),
                        None => "RemoteFunction callback failed".into(),
                    };
                    (
                        false,
                        Json::Null,
                        Some(message.chars().take(4096).collect()),
                    )
                } else {
                    let mut values_json = Vec::with_capacity(values_out.len());
                    let mut remaining = MAX_ITEMS;
                    let mut budget = Budget::new();
                    let mut failed = None;
                    for value in values_out.iter() {
                        match encode_remote(lua, ctx, value, 0, 0, &mut budget) {
                            Ok(v) => {
                                if let Err(e) = validate_remote_json(&v, 0, &mut remaining) {
                                    failed = Some(e.to_string());
                                    break;
                                }
                                values_json.push(v);
                            }
                            Err(e) => {
                                failed = Some(e.to_string());
                                break;
                            }
                        }
                    }
                    if let Some(e) = failed {
                        (false, Json::Null, Some(e))
                    } else {
                        (true, Json::Array(values_json), None)
                    }
                }
            }
            TaskOutcome::Error(message) => (
                false,
                Json::Null,
                Some(message.chars().take(4096).collect()),
            ),
            TaskOutcome::Cancelled => (
                false,
                Json::Null,
                Some("RemoteFunction callback was cancelled".into()),
            ),
            TaskOutcome::TimedOut(_) => (
                false,
                Json::Null,
                Some("RemoteFunction callback exceeded its CPU budget".into()),
            ),
            TaskOutcome::Yielded(_) => {
                index += 1;
                state.invocations.insert(index.saturating_sub(1), call);
                continue;
            }
        };
        let mut reply = json!({"node":call.node,"request_id":call.request_id,"ok":ok});
        if ok {
            reply["values"] = values_json;
        } else {
            reply["error"] = json!(err.unwrap_or_else(|| "RemoteFunction callback failed".into()));
        }
        replies.push(reply);
    }
    Ok(replies)
}

/// Match only the pending request ID and receiver from the host response. Bad
/// batches are rejected before any waiter is resumed.
pub fn complete_server_results(
    lua: &Lua,
    ctx: &WorldRef,
    responses: &[Json],
) -> mlua::Result<usize> {
    if responses.len() > 128 {
        return Err(error("invalid RemoteFunction response batch"));
    }
    let state = app_state(lua)?;
    let mut parsed = Vec::new();
    let pending_calls: HashMap<u64, (String, mlua::Thread)> = state
        .borrow()
        .pending
        .iter()
        .map(|(request, pending)| (*request, (pending.node.clone(), pending.thread.clone())))
        .collect();
    let mut diagnostics = Vec::new();
    {
        let mut seen = HashSet::new();
        for response in responses {
            let request = response
                .get("request_id")
                .and_then(Json::as_u64)
                .ok_or_else(|| error("invalid RemoteFunction response request_id"))?;
            let node = response
                .get("node")
                .and_then(Json::as_str)
                .ok_or_else(|| error("invalid RemoteFunction response node"))?;
            if !seen.insert((request, node.to_owned())) {
                continue;
            }
            let Some((pending_node, thread)) = pending_calls.get(&request) else {
                continue;
            };
            if pending_node != node {
                continue;
            }
            let ok = response
                .get("ok")
                .and_then(Json::as_bool)
                .ok_or_else(|| error("invalid RemoteFunction response status"))?;
            let mut args = MultiValue::new();
            if ok {
                let values_json = response
                    .get("values")
                    .and_then(Json::as_array)
                    .ok_or_else(|| error("invalid RemoteFunction return tuple"))?;
                let delivered = nil_unreceived_refs(ctx, values_json);
                let values_json = delivered.as_ref().unwrap_or(values_json);
                let mut items = MAX_RECEIVED_ITEMS;
                let mut invalid_result = (values_json.len() > MAX_ARGUMENTS).then(|| {
                    remote_argument_diagnostic("server-to-client", "RemoteFunction.InvokeServer result", MAX_ARGUMENTS + 1,
                        &RemoteJsonFailure { path: "$".to_owned(), shape: "argument-count limit".to_owned(), reason: "return tuple exceeds argument limit".to_owned() })
                });
                let mut bytes = 0usize;
                for (index, value) in values_json.iter().enumerate().take(MAX_ARGUMENTS) {
                    if invalid_result.is_some() {
                        break;
                    }
                    let detailed = validate_remote_json_detailed(value, 0, &mut items, "$".to_owned(), true);
                    bytes = bytes.saturating_add(json_encoded_len(value));
                    if let Err(failure) = detailed {
                        invalid_result = Some(remote_argument_diagnostic(
                            "server-to-client",
                            "RemoteFunction.InvokeServer result",
                            index + 1,
                            &failure,
                        ));
                        break;
                    }
                    if validate_received_refs(ctx, value).is_err() || bytes > MAX_RECEIVED_BYTES {
                        invalid_result = Some(remote_argument_diagnostic(
                            "server-to-client", "RemoteFunction.InvokeServer result", index + 1,
                            &RemoteJsonFailure {
                                path: "$".to_owned(),
                                shape: top_level_json_shape(value),
                                reason: if bytes > MAX_RECEIVED_BYTES { "remote argument byte limit exceeded" } else { "invalid or unavailable Remote Instance reference" }.to_owned(),
                            },
                        ));
                        break;
                    }
                    match values::from_json(lua, value) {
                        Ok(value) => args.push_back(value),
                        Err(_) => {
                            invalid_result = Some(remote_argument_diagnostic(
                                "server-to-client",
                                "RemoteFunction.InvokeServer result",
                                index + 1,
                                &RemoteJsonFailure {
                                    path: "$".to_owned(),
                                    shape: top_level_json_shape(value),
                                    reason: "remote value decoder rejected payload".to_owned(),
                                },
                            ));
                            break;
                        }
                    }
                }
                if let Some(message) = invalid_result {
                    diagnostics.push(message.clone());
                    args = MultiValue::new();
                    args.push_back(Value::Boolean(false));
                    args.push_back(Value::String(lua.create_string(&message)?));
                } else {
                    args.push_front(Value::Boolean(true));
                }
            } else {
                let message = response
                    .get("error")
                    .and_then(Json::as_str)
                    .ok_or_else(|| error("invalid RemoteFunction error result"))?;
                args.push_back(Value::Boolean(false));
                args.push_back(Value::String(
                    lua.create_string(&message.chars().take(4096).collect::<String>())?,
                ));
            }
            parsed.push((request, thread.clone(), args));
        }
    }
    for diagnostic in diagnostics {
        record_remote_diagnostic(lua, &diagnostic);
    }
    for (_, thread, args) in &parsed {
        if scheduler::is_waiting(lua, thread) {
            scheduler::resume(lua, thread.clone(), args.clone())?;
        }
    }
    let mut state = state.borrow_mut();
    for (request, _, _) in &parsed {
        state.pending.remove(request);
    }
    Ok(parsed.len())
}

/// Transfer the queued server-side remote effects to the session owner. Each
/// returned row is removed exactly once; packet delivery remains the owner's
/// responsibility.
pub fn drain_outbound(ctx: &WorldRef) -> Json {
    let mut world = ctx.borrow_mut();
    world.remote_bytes = Default::default();
    let events = world
        .effects
        .remove("remote_server_events")
        .unwrap_or_else(|| Json::Array(Vec::new()));
    let calls = world
        .effects
        .remove("remote_server_calls")
        .unwrap_or_else(|| Json::Array(Vec::new()));
    json!({"remote_server_events":events,"remote_server_calls":calls})
}

/// Release per-instance callback and request records after the engine removes
/// the corresponding received node.
pub fn cleanup_instance(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<usize> {
    let state = app_state(lua)?;
    let (pending, invocation_count) = {
        let mut state = state.borrow_mut();
        state.callbacks.remove(id);
        let mut invocation_count = 0;
        for call in state.invocations.iter_mut().filter(|call| call.node == id) {
            call.callback = None;
            call.error = Some("RemoteFunction was destroyed during invocation".into());
            invocation_count += 1;
        }
        let pending: Vec<(u64, mlua::Thread)> = state
            .pending
            .iter()
            .filter_map(|(request, call)| {
                (call.node == id).then_some((*request, call.thread.clone()))
            })
            .collect();
        for (request, _) in &pending {
            state.pending.remove(request);
        }
        (pending, invocation_count)
    };
    for (request, thread) in &pending {
        let mut args = MultiValue::new();
        args.push_back(Value::Boolean(false));
        args.push_back(Value::String(
            lua.create_string("RemoteFunction was destroyed during InvokeServer")?,
        ));
        if scheduler::is_waiting(lua, thread) {
            scheduler::resume(lua, thread.clone(), args)?;
        }
        let mut w = ctx.borrow_mut();
        w.remote_bytes.calls = (0, 0);
        if let Some(rows) = w.effects.get_mut("remote_server_calls")
            .and_then(Json::as_array_mut)
        {
            rows.retain(|row| row.get("request_id").and_then(Json::as_u64) != Some(*request));
        }
    }
    Ok(invocation_count + pending.len())
}

#[cfg(test)]
#[path = "remotes_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "remotes_held_tests.rs"]
mod held_tests;

#[cfg(test)]
#[path = "remote_values_tests.rs"]
mod value_tests;
