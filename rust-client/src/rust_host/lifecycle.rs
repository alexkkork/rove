//! Local script lifecycle for one official Luau VM.
//!
//! This module consumes already-admitted source catalog entries, compiles them
//! with the integrity loader, and schedules only eligible owned client scripts.
//! It never fetches scripts or authenticates a Roblox session.

use mlua::{thread::ThreadStatus, Function, Lua, MultiValue, RegistryKey, Table, Thread, Value};
use serde_json::{json, Map, Value as Json};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::{Rc, Weak},
    sync::Arc,
};

use super::{
    scheduler,
    world::{self, WorldRef},
};

const MAX_CATALOG_ENTRIES: usize = 16384;
/// Luau's message for a yield where the caller cannot yield (a metamethod or
/// a native callback): what a require that must wait for a module raises there.
const YIELD_ACROSS_BOUNDARY: &str = "attempt to yield across metamethod/C-call boundary";
// 0.751's require errors, verbatim. The longer recursion text (mentioning
// `export` and a "Require cycle:" list) is behind LuauExportValueSyntax,
// which production does not turn on.
const REQUIRED_RECURSIVELY: &str = "Requested module was required recursively";
const MODULE_LOAD_ERROR: &str = "Requested module experienced an error while loading";

/// xpcall handler for a ModuleScript's body: while the failing frames are
/// still on the stack, report the error as the module's own uncaught error
/// (MessageError and ScriptContext.Error with the ModuleScript), as Roblox
/// does, then hand the value back for the requirers' generic message.
fn module_error_report(lua: &Lua, value: Value) -> Result<Value> {
    let message = match &value {
        Value::String(text) => text.as_bytes().to_vec(),
        Value::Integer(n) => n.to_string().into_bytes(),
        Value::Number(_) => lua.coerce_string(value.clone()).ok().flatten()
            .map(|text| text.as_bytes().to_vec()).unwrap_or_default(),
        _ => b"Error occurred, no output from Luau.".to_vec(),
    };
    let mut frames = Vec::new();
    for level in 0..256 {
        let Some(frame) = lua.inspect_stack(level, |debug| {
            let source = debug.source();
            if source.what == "C" { return None; }
            let short = source.short_src.as_deref().unwrap_or("").to_owned();
            if short.starts_with("__mlua_") || short == "[C]" { return None; }
            let line = debug.current_line().map_or(-1, |line| line as i64);
            let name = debug.names().name.as_deref().unwrap_or("").to_owned();
            Some((short, line, name))
        }) else { break };
        if let Some(frame) = frame {
            frames.push(frame);
            if frames.len() >= 64 { break; }
        }
    }
    super::scheduler::queue_error_report(lua, lua.current_thread(), super::scheduler::ScriptError { message, frames });
    Ok(value)
}
const MAX_CATALOG_BYTES: usize = 16 * 1024 * 1024;
/// Largest script Source or bytecode handled (see `bytecode_format::MAX_BYTES`).
const MAX_SOURCE: usize = crate::bytecode_format::MAX_BYTES;
const MAX_BUNDLE_ENTRIES: usize = 256;
const MAX_BUNDLE_BYTES: usize = 2 * 1024 * 1024;
const MAX_LOCAL_SOURCES_BYTES: usize = 4 * 1024 * 1024;
const MAX_COMPILED_SCRIPT_CLOSURES: usize = 4096;
const MAX_COMPILED_SCRIPT_BYTES: usize = 64 * 1024 * 1024;
const BUILTIN_PROVENANCE: &str = "pinned_builtin_luau_0_705";
const BUILTIN_COMMIT: &str = "93c83a46d7c6c1b040e58e82ef167340a7db1aef";

type Result<T> = mlua::Result<T>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModuleState {
    Loading,
    Loaded,
    Failed,
}

struct ModuleEntry {
    state: ModuleState,
    value: Option<RegistryKey>,
    environment: Option<RegistryKey>,
    error: Option<String>,
    owner_thread: Option<usize>,
    waiters: Vec<Thread>,
    waiting_for: Option<String>,
    /// Full name when the load began, for the status report.
    label: Box<str>,
}

struct ScriptEntry {
    id: String,
    thread: Option<Thread>,
    environment: RegistryKey,
    state: String,
    error: Option<String>,
    active: bool,
    /// The Actor the script was under when it started, if any. Destroying
    /// that Actor stops the script even after the script has moved out of it.
    start_actor: Option<String>,
}

#[path = "script_coverage.rs"]
pub(super) mod script_coverage;

struct CompiledScriptClosure {
    instrumented: bool,
    admitted_digest: String,
    chunk_name: String,
    admitted_bytes: usize,
    function: RegistryKey,
    environment: RegistryKey,
}

/// The classes `reconcile` starts and stops.
const RECONCILED_CLASSES: &[&str] = &["Script", "LocalScript"];

#[derive(PartialEq, Eq)]
struct ReconcileStamp {
    world_ptr: usize,
    sequence: u64,
    actor_runnable_revision: u64,
    joint_topology_revision: u64,
    node_count: usize,
    script_count: usize,
    catalog_gen_ptr: usize,
    lifecycle_revision: u64,
    initial_ready: bool,
    replicated_first_ready: bool,
    templates_ready: bool,
    actor_id: Option<String>,
    local_player: Option<String>,
    character: Option<String>,
}

#[derive(Default)]
struct Lifecycle {
    #[allow(dead_code)]
    world: Option<Weak<RefCell<world::World>>>,
    local_sources: Map<String, Json>,
    builtins: Vec<Arc<Json>>,
    builtin_sources: HashMap<String, Arc<Json>>,
    modules: HashMap<String, ModuleEntry>,
    scripts: HashMap<String, ScriptEntry>,
    self_destroyed: HashSet<String>,
    compiled_script_closures: HashMap<String, CompiledScriptClosure>,
    /// Each compiled script's chunk name (its full name when it was
    /// compiled), kept after the closure cache drops it: a logged error's
    /// "Script '...'" lines name the script as it is now.
    chunk_names: HashMap<String, String>,
    origins: HashMap<String, String>,
    actor_id: Option<String>,
    initial_ready: bool,
    templates_ready: bool,
    bootstrap_errors: Vec<String>,
    lifecycle_revision: u64,
    reconcile_stamp: Option<ReconcileStamp>,
    cached_status: Option<Json>,
    #[cfg(test)]
    reconcile_scan_count: usize,
}

impl Lifecycle {
    #[inline]
    fn bump_revision(&mut self) {
        self.lifecycle_revision = self.lifecycle_revision.wrapping_add(1);
        self.reconcile_stamp = None;
        self.cached_status = None;
    }

    #[inline]
    fn invalidate_status(&mut self) {
        self.cached_status = None;
    }

    fn status_json_cached(&mut self) -> Json {
        self.status_ref().clone()
    }

    fn status_ref(&mut self) -> &Json {
        if self.cached_status.is_none() {
            self.cached_status = Some(status_json(self));
        }
        self.cached_status.as_ref().unwrap()
    }
}

fn err(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

fn hex_decode(value: &str) -> Result<Vec<u8>> {
    if value.len() % 2 != 0 {
        return Err(err("invalid bytecode encoding"));
    }
    let mut output = Vec::with_capacity(value.len() / 2);
    for pair in value.as_bytes().chunks_exact(2) {
        let digit = |byte: u8| (byte as char).to_digit(16).map(|v| v as u8);
        let (Some(hi), Some(lo)) = (digit(pair[0]), digit(pair[1])) else {
            return Err(err("invalid bytecode encoding"));
        };
        output.push((hi << 4) | lo);
    }
    Ok(output)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn validate_original_bytecode(entry: &Json) -> Result<()> {
    let Some(original) = entry.get("original_bytecode_hex") else {
        return Ok(());
    };
    let normalized = entry
        .get("bytecode_hex")
        .and_then(Json::as_str)
        .ok_or_else(|| err("invalid original bytecode metadata"))?;
    let original = original
        .as_str()
        .ok_or_else(|| err("invalid original bytecode metadata"))?;
    let original_sha = entry
        .get("original_sha256")
        .and_then(Json::as_str)
        .ok_or_else(|| err("invalid original bytecode metadata"))?;
    let normalized_sha = entry
        .get("normalized_sha256")
        .and_then(Json::as_str)
        .ok_or_else(|| err("invalid original bytecode metadata"))?;
    if original.is_empty()
        || original.len() > 256 * 1024
        || normalized.is_empty()
        || normalized.len() > 256 * 1024
    {
        return Err(err("invalid original bytecode size"));
    }
    if sha256_hex(&hex_decode(original)?) != original_sha {
        return Err(err("original bytecode digest mismatch"));
    }
    if sha256_hex(&hex_decode(normalized)?) != normalized_sha {
        return Err(err("normalized bytecode digest mismatch"));
    }
    Ok(())
}

/// Admission rules for one catalog entry (unchanged from whole-catalog
/// validation; now applied per script so an update only checks what changed).
fn validate_entry(id: &str, entry: &Json) -> Result<()> {
    if id.is_empty() || id.len() > 256 {
        return Err(err("script catalog contains an invalid instance id"));
    }
    if !entry.is_object() {
        return Err(err("invalid script code entry"));
    }
    if entry.get("source").is_some_and(|s| !s.is_string()) {
        return Err(err("script source must be text when present"));
    }
    if entry.get("bytecode_provenance").is_some() || entry.get("bytecode_compiler_commit").is_some() {
        return Err(err(
            "builtin bytecode metadata is reserved for the pinned player script bundle",
        ));
    }
    if entry
        .get("source")
        .and_then(Json::as_str)
        .is_some_and(|s| s.len() > MAX_SOURCE)
    {
        return Err(err("invalid script source"));
    }
    if let Some(bytecode) = entry.get("bytecode_hex") {
        let hex = bytecode
            .as_str()
            .ok_or_else(|| err("invalid script bytecode"))?;
        let verified = entry.get("signature_verified").and_then(Json::as_bool) == Some(true);
        let small = !verified
            && entry.get("provenance").and_then(Json::as_str) == Some("session_small_bytecode")
            && entry.get("admission").and_then(Json::as_str)
                == Some("pinned_session_rsb_luau13_14_no_trailer_under_256")
            && hex.len() >= 4
            && hex.len() < 512
            && (hex.starts_with("0d03") || hex.starts_with("0e03"));
        if (!verified && !small) || hex.len() > 256 * 1024 || hex.len() % 2 != 0 {
            return Err(err("unverified or oversized script bytecode"));
        }
        let _ = hex_decode(hex)?;
    }
    validate_original_bytecode(entry)
}

fn validate_catalog(value: &Json) -> Result<()> {
    let entries = value
        .as_object()
        .ok_or_else(|| err("script catalog must be an object"))?;
    if entries.len() > MAX_CATALOG_ENTRIES {
        return Err(err("invalid script source catalog"));
    }
    let mut bytes = 0usize;
    for (id, entry) in entries {
        validate_entry(id, entry)?;
        bytes = bytes.saturating_add(crate::script_catalog::stored_len(entry));
        if bytes > MAX_CATALOG_BYTES {
            return Err(err("invalid script source catalog"));
        }
    }
    Ok(())
}

/// A whole catalog (initial snapshot): validated, then one shared entry per script.
pub(crate) fn catalog_entries(value: &Json) -> Result<HashMap<String, Arc<world::CatalogEntry>>> {
    validate_catalog(value)?;
    let mut out = HashMap::new();
    for (id, entry) in value.as_object().into_iter().flatten() {
        out.insert(id.clone(), Arc::new(world::CatalogEntry::from_json(entry.clone()).map_err(err)?));
    }
    Ok(out)
}

/// Apply a catalog update in place: either a whole catalog, or a change-only
/// update (`$catalog_delta`) that validates and touches just those scripts.
pub(crate) fn apply_catalog_update(catalog: &mut world::ScriptCatalog, value: &Json) -> Result<()> {
    if value.get(crate::script_catalog::DELTA_MARKER).and_then(Json::as_bool) != Some(true) {
        *catalog = Arc::new(catalog_entries(value)?);
        return Ok(());
    }
    let upsert = value.get("upsert").and_then(Json::as_object).ok_or_else(|| err("invalid script catalog update"))?;
    let remove = value.get("remove").and_then(Json::as_array).ok_or_else(|| err("invalid script catalog update"))?;
    for (id, entry) in upsert {
        validate_entry(id, entry)?;
    }
    let map = Arc::make_mut(catalog);
    for id in remove {
        if let Some(id) = id.as_str() {
            map.remove(id);
        }
    }
    for (id, entry) in upsert {
        map.insert(id.clone(), Arc::new(world::CatalogEntry::from_json(entry.clone()).map_err(err)?));
    }
    if map.len() > MAX_CATALOG_ENTRIES {
        return Err(err("invalid script source catalog"));
    }
    Ok(())
}

fn validate_builtin_bundle(value: &Json) -> Result<()> {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or_else(|| err("pinned builtin bundle root is unavailable"))?;
    let matches = crate::runtime_sources::builtin_player_scripts_match(repo_root, value)
        .map_err(|e| err(format!("cannot verify pinned builtin scripts: {e}")))?;
    if !matches {
        return Err(err(
            "builtin player script bundle differs from the pinned local bundle",
        ));
    }
    let entries = value
        .as_array()
        .ok_or_else(|| err("invalid builtin player script bundle"))?;
    if entries.len() > MAX_BUNDLE_ENTRIES
        || serde_json::to_vec(value)
            .map_err(mlua::Error::external)?
            .len()
            > MAX_BUNDLE_BYTES
    {
        return Err(err("invalid builtin player script bundle"));
    }
    for item in entries {
        let path = item
            .get("path")
            .and_then(Json::as_array)
            .ok_or_else(|| err("invalid builtin script path"))?;
        if path.is_empty()
            || path.len() > 16
            || path
                .iter()
                .any(|part| part.as_str().is_none_or(|s| s.is_empty() || s.len() > 128))
        {
            return Err(err("invalid builtin script path"));
        }
        let class = item
            .get("class_name")
            .and_then(Json::as_str)
            .ok_or_else(|| err("invalid builtin script class"))?;
        if !matches!(class, "LocalScript" | "ModuleScript" | "Folder") {
            return Err(err("invalid builtin script class"));
        }
        if class != "Folder"
            && item
                .get("source")
                .and_then(Json::as_str)
                .is_none_or(|s| s.len() > MAX_SOURCE)
        {
            return Err(err("invalid builtin script source"));
        }
        if item.get("bytecode_hex").is_some() {
            let source = item
                .get("source")
                .and_then(Json::as_str)
                .ok_or_else(|| err("invalid pinned builtin bytecode provenance"))?;
            let encoded = item
                .get("bytecode_hex")
                .and_then(Json::as_str)
                .ok_or_else(|| err("invalid pinned builtin bytecode provenance"))?;
            if item.get("bytecode_provenance").and_then(Json::as_str) != Some(BUILTIN_PROVENANCE)
                || item.get("bytecode_compiler_commit").and_then(Json::as_str)
                    != Some(BUILTIN_COMMIT)
                || item.get("bytecode_version").and_then(Json::as_u64) != Some(6)
                || item.get("bytecode_type_version").and_then(Json::as_u64) != Some(3)
                || !item
                    .get("repository_path")
                    .and_then(Json::as_str)
                    .is_some_and(|p| p.starts_with("scripts/PlayerScripts/"))
                || encoded.len() > 1024 * 1024
                || item.get("source_sha256").and_then(Json::as_str)
                    != Some(sha256_hex(source.as_bytes()).as_str())
            {
                return Err(err("invalid pinned builtin bytecode provenance"));
            }
            let bytes = hex_decode(encoded)?;
            if bytes.len() < 2
                || bytes[0] != 6
                || bytes[1] != 3
                || item.get("bytecode_sha256").and_then(Json::as_str)
                    != Some(sha256_hex(&bytes).as_str())
            {
                return Err(err("pinned builtin bytecode hash or header mismatch"));
            }
        }
    }
    Ok(())
}

fn validate_builtin_entry(item: &Json) -> Result<()> {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or_else(|| err("pinned builtin bundle root is unavailable"))?;
    let found = crate::runtime_sources::builtin_player_script_contains(repo_root, item)
        .map_err(|e| err(format!("cannot verify pinned builtin scripts: {e}")))?;
    if found {
        Ok(())
    } else {
        Err(err("builtin script differs from the pinned local bundle"))
    }
}

fn script_environment(lua: &Lua, instance: Value) -> Result<Table> {
    let env = lua.create_table()?;
    env.set("script", instance)?;
    let metatable = lua.create_table()?;
    let engine: Table = lua.globals().get::<Function>("getrenv")?.call(())?;
    // `game` and `workspace`, and their deprecated spellings `Game` and
    // `Workspace` (the same objects), are plain entries of Roblox's globals
    // table. They can arrive after the engine table was made (its __index
    // finds them until then); once there, a script reads them without a
    // metamethod call, which matters at the C-call limit (Luraph calls
    // game:GetService there). Only the host's Instances are copied: getgenv()
    // writes through to these globals, and on Roblox an executor's
    // getgenv().game = x never reaches a game script (the engine table is
    // shared by every game script).
    for (name, aliases) in [("game", ["game", "Game"]), ("workspace", ["workspace", "Workspace"])] {
        let live = lua.globals().raw_get::<Value>(name)?;
        if world::instance_id(&live).is_none() {
            continue;
        }
        for alias in aliases {
            if engine.raw_get::<Value>(alias)?.to_pointer() != live.to_pointer() {
                let readonly = engine.is_readonly();
                engine.set_readonly(false);
                engine.raw_set(alias, live.clone())?;
                engine.set_readonly(readonly);
            }
        }
    }
    metatable.set("__index", engine)?;
    // Roblox: getmetatable(getfenv()) is "The metatable is locked" and
    // setmetatable on it fails ("cannot change a protected metatable").
    metatable.set("__metatable", "The metatable is locked")?;
    env.set_metatable(Some(metatable))?;
    // Roblox scripts start in a safe environment (builtins are fastcalls)
    // until getfenv/setfenv deoptimizes it.
    super::closures::raw_vm_debug::mark_environment_safe(lua, env.clone())?;
    Ok(env)
}

fn is_engine_global(name: &str) -> bool {
    matches!(name,
        "_VERSION" | "assert" | "collectgarbage" | "error" | "gcinfo" | "getfenv"
        | "ipairs" | "next" | "pairs" | "pcall" | "print" | "rawequal" | "rawget"
        | "rawlen" | "rawset" | "select" | "setfenv" | "setmetatable" | "tonumber"
        | "tostring" | "type" | "typeof" | "unpack" | "warn" | "xpcall"
        | "bit32" | "buffer" | "coroutine" | "debug" | "math" | "os" | "string" | "table"
        | "utf8" | "vector" | "Axes" | "BrickColor" | "CFrame" | "Color3" | "ColorSequence"
        | "ColorSequenceKeypoint" | "DateTime" | "Enum" | "Faces" | "FloatCurveKey" | "Font" | "Instance"
        | "NumberRange" | "NumberSequence" | "NumberSequenceKeypoint" | "OverlapParams"
        | "PathWaypoint" | "Path2DControlPoint" | "PhysicalProperties" | "Random" | "Ray" | "RaycastParams" | "Rect"
        | "Region3" | "Region3int16" | "RotationCurveKey" | "SharedTable" | "TweenInfo" | "UDim" | "UDim2"
        | "User" | "Vector2" | "Vector2int16" | "Vector3" | "Vector3int16"
        | "game" | "workspace" | "settings" | "UserSettings" | "shared"
        | "require" | "task" | "time" | "tick" | "elapsedTime" | "wait" | "spawn" | "delay"
        // Roblox's script globals also include these; libraries like Janitor
        // call newproxy(true) + getmetatable at load time.
        | "getmetatable" | "newproxy" | "version" | "stats" | "ypcall" | "printidentity"
        | "CatalogSearchParams" | "Content" | "ValueCurveKey" | "SecurityCapabilities" | "DockWidgetPluginGuiInfo"
        | "Game" | "Workspace" | "Wait" | "Spawn" | "Delay" | "Version" | "ElapsedTime")
}

fn engine_debug_table(lua: &Lua, source: Table) -> Result<Table> {
    let out = lua.create_table()?;
    for pair in source.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let Some(name) = key.as_string().and_then(|s| s.to_str().ok()) else {
            continue;
        };
        // Scripts see the regular Luau debug surface. Host inspection tools,
        // stack mutation and function internals stay in the executor VM.
        if matches!(
            name.as_ref(),
            "info" | "traceback" | "profilebegin" | "profileend" | "resetmemorycategory" | "setmemorycategory"
                | "getmemorycategory" | "dumpheap" | "dumprefs" | "tracerefs" | "loadmodule" | "dumpcodesize"
        ) {
            out.raw_set(key.clone(), value.clone())?;
        }
    }
    Ok(out)
}

fn engine_environment(lua: &Lua) -> Result<Table> {
    let globals = lua.globals();
    let engine = lua.create_table()?;
    // The values the engine table shares with the executor globals: executor
    // code keeps reading those names from the engine table (see
    // source_helpers::executor_job_environment).
    let shared = lua.create_table()?;
    for pair in globals.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let Some(name) = key.as_string().and_then(|s| s.to_str().ok()) else {
            continue;
        };
        if !is_engine_global(name.as_ref()) || name == "_G" || matches!(name.as_ref(), "game" | "workspace" | "Game" | "Workspace") {
            continue;
        }
        if name == "debug" {
            if let Value::Table(debug) = value {
                engine.raw_set(key.clone(), engine_debug_table(lua, debug)?)?;
            }
        } else {
            engine.raw_set(key.clone(), value.clone())?;
            shared.raw_set(key.clone(), value.clone())?;
        }
    }
    // Globals a game script sees on Roblox that Rove's VM doesn't define
    // (checked on a server; sUNC's getrenv test lists them by type).
    let engine_extras: Table = lua
        .load(
            r#"
            local out = {}
            out.Stats = stats
            local function constructor(text)
                return { new = function()
                    local p = newproxy(true)
                    getmetatable(p).__tostring = function() return text end
                    return p
                end }
            end
            out.PluginDrag = constructor("Sender: MimeType: Data: MouseIcon: DragIcon: HotSpot:0, 0")
            out.CellId = constructor("{false}, {0, 0, 0}")
            return out
            "#,
        )
        .set_name("=[C]")
        .eval()?;
    // These constructors are written as anonymous Luau functions, so
    // debug.info reports an empty name where Roblox reports "new" (and an
    // obfuscator's native-function check reads it). Wrap each in a named C
    // closure, as native_executor_globals does for the executor's own
    // built-ins (checked on a server: C functions in read-only tables, like
    // every other datatype's).
    for key in ["PluginDrag", "CellId"] {
        if let Ok(Value::Table(datatype)) = engine_extras.raw_get::<Value>(key) {
            if let Ok(Value::Function(new)) = datatype.raw_get::<Value>("new") {
                datatype.raw_set("new", super::closures::wrap_builtin(lua, new, "new")?)?;
            }
            // Roblox's datatype tables are frozen (table.isfrozen is true).
            datatype.set_readonly(true);
        }
    }
    for pair in engine_extras.pairs::<Value, Value>() {
        let (key, value) = pair?;
        if engine.raw_get::<Value>(key.clone())?.is_nil() {
            engine.raw_set(key, value)?;
        }
    }
    // PluginManager and loadstring are C functions on Roblox like every other
    // global (checked on a server: debug.info gives "[C]", -1 and the name,
    // and setfenv on them fails). Luraph's built-in check walks the globals
    // it knows, and a Luau-written stand-in made the protected script spin
    // until its time limit. PluginManager is the host function (a game script
    // lacks the Plugin capability, so it raises Roblox's message).
    if let Value::Function(plugin_manager) = globals.raw_get::<Value>("PluginManager")? {
        engine.raw_set("PluginManager", plugin_manager)?;
    }
    let loadstring = lua.create_function(|_, _: mlua::MultiValue| -> Result<()> {
        Err(mlua::Error::RuntimeError("loadstring() is not available".into()))
    })?;
    super::closures::set_cname(lua, &loadstring, "loadstring")?;
    engine.raw_set("loadstring", loadstring)?;
    lua.set_named_registry_value("rove.engine_globals", engine.clone())?;
    lua.set_named_registry_value("rove.engine_shared", shared)?;
    // Roblox gives game scripts a shared `_G` table separate from the engine
    // globals table and from the executor's `_G`.
    engine.raw_set("_G", lua.create_table()?)?;
    // DataModel and Workspace can arrive after the Lua host is initialized.
    // Keep these service globals live without falling through to executor APIs.
    let metatable = lua.create_table()?;
    // A native function: every `game` and `workspace` a game script reads
    // that was not resolved when it loaded comes through here.
    let index: Function = unsafe {
        unsafe extern "C-unwind" {
            fn rove_vm_make_engine_env_index(state: *mut mlua::ffi::lua_State);
        }
        lua.exec_raw((globals,), |state| rove_vm_make_engine_env_index(state))?
    };
    metatable.set("__index", index)?;
    engine.set_metatable(Some(metatable))?;
    Ok(engine)
}

fn source_item(lifecycle: &Lifecycle, ctx: &WorldRef, id: &str) -> Result<Json> {
    let catalog = ctx.borrow().script_catalog.clone();
    if let Some(item) = lifecycle.local_sources.get(id).filter(|item| has_script_code(item)) {
        return Ok(item.clone());
    }
    if let Some(node) = ctx.borrow().nodes.get(id) {
        if let Some(source) = node.local_overrides.get("Source").and_then(Json::as_str) {
            return Ok(json!({"source":source,"authored_override":true}));
        }
    }
    if let Some(item) = lifecycle.builtin_sources.get(id).filter(|item| has_script_code(item)) {
        return Ok(item.as_ref().clone());
    }
    // Catalog keys are network ids (`1:...`); received nodes get a `local:`
    // VM id, so map through the projected record before giving up.
    let network_key = ctx
        .borrow()
        .nodes
        .get(id)
        .and_then(|n| n.projected.as_ref().map(|p| p.id().to_owned()));
    if let Some(item) = network_key
        .as_deref()
        .and_then(|key| catalog.get(key))
        .filter(|item| item.has_code())
    {
        return Ok(item.to_json());
    }
    if let Some(item) = catalog.get(id).filter(|item| item.has_code()) {
        return Ok(item.to_json());
    }
    // A copy made by Clone() runs the code its source had then, even once
    // that source is gone (see `record_clone`).
    if let Some(item) = ctx.borrow().clone_code.get(id) {
        return Ok(item.to_json());
    }
    // Fall back to a received/local `Source` property when the catalog has no
    // admitted code entry (for example snapshot/delta fixtures or live scripts
    // whose container signature uses a newer format than the V1 catalog key).
    let node_source = |node_id: &str| -> Option<Json> {
        let world = ctx.borrow();
        let node = world.nodes.get(node_id)?;
        let received_source = node
            .projected
            .as_ref()
            .and_then(|p| p.property("Source").ok().flatten())
            .and_then(|v| received_source_item(&v));
        node.properties
            .get("Source")
            .and_then(received_source_item)
            .or(received_source)
    };
    if !lifecycle.origins.contains_key(id) {
        if let Some(item) = node_source(id) {
            return Ok(item);
        }
    }
    let world_origin = |id: &str| ctx.borrow().clone_origins.get(id).cloned();
    let mut origin = lifecycle
        .origins
        .get(id)
        .cloned()
        .or_else(|| origin_through_ancestor(ctx, lifecycle, id))
        .or_else(|| world_origin(id));
    for _ in 0..64 {
        let Some(current) = origin else {
            break;
        };
        if let Some(item) = lifecycle
            .local_sources
            .get(&current)
            .filter(|item| has_script_code(item))
            .cloned()
            .or_else(|| catalog.get(&current).filter(|item| item.has_code()).map(|item| item.to_json()))
            // A received origin is catalogued under its network id.
            .or_else(|| {
                let key = ctx.borrow().nodes.get(&current).and_then(|n| n.projected.as_ref().map(|p| p.id().to_owned()))?;
                catalog.get(&key).filter(|item| item.has_code()).map(|item| item.to_json())
            })
            .or_else(|| lifecycle.builtin_sources.get(&current).map(|a| a.as_ref()).filter(|item| has_script_code(item)).cloned())
            // An origin whose code came as its own received Source/bytecode
            // (Blox Fruits' StarterPlayerScripts modules): a clone runs it too.
            // (Only when the catalog has no entry for it: an entry without
            // code means the text must stay hidden.)
            .or_else(|| {
                let network = ctx.borrow().nodes.get(&current).and_then(|n| n.projected.as_ref().map(|p| p.id().to_owned()));
                let catalogued = catalog.get(&current).is_some() || network.is_some_and(|key| catalog.get(&key).is_some());
                // Bytecode isn't readable text, so it's fine either way.
                let item = node_source(&current).filter(has_script_code)?;
                if catalogued && item.get("bytecode_hex").and_then(Json::as_str).is_none_or(str::is_empty) {
                    None
                } else {
                    Some(item)
                }
            })
        {
            return Ok(item);
        }
        origin = lifecycle.origins.get(&current).cloned().or_else(|| world_origin(&current));
    }
    // Once the source is gone, a copy runs the Source that Clone() copied
    // into it. Only bytecode, for the protected-text reason above. This
    // covers what catalog pins miss: copies an Actor's VM makes, and copies
    // of a module with no admitted entry (Steal An Egg's late controller
    // TundraBossController.Fight has an unrecognized signature envelope).
    if lifecycle.origins.contains_key(id) {
        if let Some(item) = node_source(id)
            .filter(|item| item.get("bytecode_hex").and_then(Json::as_str).is_some_and(|hex| !hex.is_empty()))
        {
            return Ok(item);
        }
    }
    Err(err("code_unavailable"))
}

/// The origin of a script inside a copied tree whose own origin wasn't
/// recorded (its children weren't in the world yet when the copy was mapped):
/// the nearest ancestor with an origin, then the same child names down from
/// that origin. Blox Fruits' PlayerScripts.LightingLayers.PropertyMap had no
/// code this way while StarterPlayerScripts' copy had it.
fn origin_through_ancestor(ctx: &WorldRef, lifecycle: &Lifecycle, id: &str) -> Option<String> {
    let mut names = Vec::new();
    let mut current = id.to_owned();
    for _ in 0..32 {
        let (name, parent) = {
            let world = ctx.borrow();
            let name = world.nodes.header_name(&current)?.into_owned();
            let parent = world.nodes.parent(&current).flatten()?;
            (name, parent.to_owned())
        };
        names.push(name);
        if let Some(origin) = lifecycle.origins.get(&parent) {
            let mut node = origin.clone();
            for name in names.iter().rev() {
                node = find_named_child(ctx, &node, name)?;
            }
            return Some(node);
        }
        current = parent;
    }
    None
}

/// Whether the script (or the received script it was copied from, as
/// StarterPlayerScripts are copied into PlayerScripts) came from the server
/// with no code at all: its catalog entry is `code_unavailable` (the received
/// Source/Bytecode held no bytes) and it has no Source text of its own. Code
/// that Rove holds back or hasn't verified yet carries another reason.
fn arrived_without_code(lifecycle: &Lifecycle, ctx: &WorldRef, id: &str) -> bool {
    let mut current = Some(id.to_owned());
    for hop in 0..64 {
        let Some(node_id) = current else {
            return false;
        };
        let entry = {
            let world = ctx.borrow();
            let Some(node) = world.nodes.get(&node_id) else {
                return false;
            };
            if property(node, "Source").and_then(|v| v.as_str().map(|s| !s.is_empty())) == Some(true) {
                return false;
            }
            let key = node.projected.as_ref().map(|p| p.id().to_owned());
            key.as_deref()
                .and_then(|key| world.script_catalog.get(key))
                .or_else(|| world.script_catalog.get(&node_id))
                .cloned()
        };
        if let Some(entry) = entry {
            return !entry.has_code()
                && entry.to_json().get("reason").and_then(Json::as_str) == Some("code_unavailable");
        }
        current = lifecycle.origins.get(&node_id).cloned().or_else(|| {
            if hop == 0 { origin_through_ancestor(ctx, lifecycle, &node_id) } else { None }
        });
    }
    false
}

fn has_actor_ancestor(world: &world::World, id: &str) -> bool {
    let mut cursor = world.nodes.parent(id).flatten();
    for _ in 0..512 {
        let Some(current) = cursor else { return false };
        if world.nodes.class_name(&current) == Some("Actor") {
            return true;
        }
        cursor = world.nodes.parent(&current).flatten();
    }
    false
}

fn hex_encode_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn bytes_from_hex_object(value: &Json) -> Option<Vec<u8>> {
    let hex = value.get("$bytes_hex")?.as_str()?;
    if hex.len() > MAX_SOURCE * 2 || hex.len() % 2 != 0 {
        return None;
    }
    hex_decode(hex).ok()
}

fn prepare_unpacked_container(raw: &[u8]) -> Option<Json> {
    if raw.is_empty() || raw.len() > MAX_SOURCE {
        return None;
    }
    let unpacked = crate::program_check::unpack_container(raw).ok()?;
    if unpacked.is_empty() || unpacked.len() > MAX_SOURCE {
        return None;
    }
    let normalized = crate::bytecode_format::normalize(&unpacked, Some(203))
        .or_else(|_| crate::bytecode_format::normalize(&unpacked, None))
        .map(|n| n.bytes)
        .unwrap_or_else(|_| unpacked.clone());
    Some(json!({
        "bytecode_hex": hex_encode_bytes(&normalized),
        "original_bytecode_hex": hex_encode_bytes(&unpacked),
        "normalized_sha256": sha256_hex(&normalized),
        "original_sha256": sha256_hex(&unpacked),
    }))
}

fn prepare_received_bytecode(raw: &[u8]) -> Option<Json> {
    if raw.is_empty() || raw.len() > MAX_SOURCE {
        return None;
    }
    if let Some(item) = prepare_unpacked_container(raw) {
        return Some(item);
    }
    if looks_like_bytecode(raw) {
        let normalized = crate::bytecode_format::normalize(raw, None)
            .map(|n| n.bytes)
            .unwrap_or_else(|_| raw.to_vec());
        return Some(json!({
            "bytecode_hex": hex_encode_bytes(&normalized),
            "original_bytecode_hex": hex_encode_bytes(raw),
            "normalized_sha256": sha256_hex(&normalized),
            "original_sha256": sha256_hex(raw),
        }));
    }
    None
}

fn received_source_item(value: &Json) -> Option<Json> {
    if let Some(source) = value
        .as_str()
        .filter(|source| !source.is_empty() && source.len() <= MAX_SOURCE)
    {
        if let Some(item) = prepare_received_bytecode(source.as_bytes()) {
            return Some(item);
        }
        return Some(json!({"source": source}));
    }
    if let Some(raw) = bytes_from_hex_object(value).filter(|raw| !raw.is_empty()) {
        if let Some(item) = prepare_received_bytecode(&raw) {
            return Some(item);
        }
        if let Ok(text) = std::str::from_utf8(&raw) {
            if !text.is_empty() {
                return Some(json!({"source": text}));
            }
        }
        return Some(json!({"bytecode_hex": hex_encode_bytes(&raw)}));
    }
    if let Some([first_val, second_val]) = value.as_array().map(Vec::as_slice) {
        let (Some(first), Some(second)) = (
            bytes_from_hex_object(first_val),
            bytes_from_hex_object(second_val),
        ) else {
            return None;
        };
        let total = first.len().saturating_add(second.len());
        if total == 0 || total > MAX_SOURCE {
            return None;
        }
        let joined = [first.as_slice(), second.as_slice()].concat();
        for candidate in [joined.as_slice(), first.as_slice(), second.as_slice()] {
            if let Some(item) = prepare_unpacked_container(candidate) {
                return Some(item);
            }
        }
        for candidate in [joined.as_slice(), first.as_slice(), second.as_slice()] {
            if looks_like_bytecode(candidate) {
                if let Ok(normalized) = crate::bytecode_format::normalize(candidate, None) {
                    return Some(json!({
                        "bytecode_hex": hex_encode_bytes(&normalized.bytes),
                        "original_bytecode_hex": hex_encode_bytes(candidate),
                        "normalized_sha256": sha256_hex(&normalized.bytes),
                        "original_sha256": sha256_hex(candidate),
                    }));
                }
            }
        }
        if let Some(item) = prepare_received_bytecode(&joined) {
            return Some(item);
        }
        if let Ok(text) = std::str::from_utf8(&joined) {
            if !text.is_empty() {
                return Some(json!({"source": text}));
            }
        }
    }
    None
}

fn has_script_code(item: &Json) -> bool {
    item.get("source").and_then(Json::as_str).is_some()
        || item.get("bytecode_hex").and_then(Json::as_str).is_some_and(|hex| !hex.is_empty())
}

/// The full name a logged error's "Script '...'" line gives a frame whose
/// chunk is `source`: Roblox names the script as it is when the error is
/// logged (checked on a server: a module renamed and parented to nil after
/// loading logs `Script 'Second', Line 69`), while the message and
/// ScriptContext.Error keep the name it had when it was compiled. None when
/// the chunk is no script's, or when scripts compiled under that name now
/// have different names.
pub(crate) fn current_script_name(lua: &Lua, source: &str) -> Option<String> {
    let state = lua.app_data_ref::<Rc<RefCell<Lifecycle>>>()?.clone();
    let ctx = lua.app_data_ref::<WorldRef>()?.clone();
    let lifecycle = state.try_borrow().ok()?;
    let world = ctx.try_borrow().ok()?;
    let mut found: Option<String> = None;
    for (id, chunk) in &lifecycle.chunk_names {
        if chunk.strip_prefix('=') != Some(source) {
            continue;
        }
        let name = world::instance_full_name(&world, id).ok()?;
        match &found {
            Some(other) if *other != name => return None,
            _ => found = Some(name),
        }
    }
    found
}

/// Preserve the source lineage for an Instance:Clone() result without changing
/// whether the original script was admitted by this VM.
pub(super) fn record_clone(lua: &Lua, source_id: &str, clone_id: &str) -> Result<()> {
    let Some(state) = lua
        .app_data_ref::<Rc<RefCell<Lifecycle>>>()
        .map(|state| state.clone())
    else {
        return Ok(());
    };
    let mut guard = state.borrow_mut();
    guard.origins.insert(clone_id.to_owned(), source_id.to_owned());
    guard.bump_revision();
    // Code registered for the source stays in this VM's sources for the whole
    // session, and the copy finds it through its lineage.
    let registered = guard.local_sources.get(source_id).is_some_and(has_script_code);
    drop(guard);
    if let Some(ctx) = lua.app_data_ref::<WorldRef>().map(|ctx| ctx.clone()) {
        if let Ok(mut world) = ctx.try_borrow_mut() {
            // A received script's code is catalogued under its network id,
            // and an Actor VM's world may not hold the source node to
            // translate one: record the catalog key while it is at hand.
            let key = world.nodes.get(source_id)
                .and_then(|node| node.projected.as_ref().map(|p| p.id().to_owned()))
                .filter(|key| world.script_catalog.contains_key(key))
                .unwrap_or_else(|| source_id.to_owned());
            // Bounded like the catalog: a game cloning scripts forever keeps
            // only the lineage this VM already holds past the cap.
            if world.clone_origins.len() < 1 << 16 {
                Arc::make_mut(&mut world.clone_origins).insert(clone_id.to_owned(), key.clone());
            }
            // The copy holds the code its source has now (a copy of a copy,
            // the code that copy was made with), so it keeps it when the
            // source is destroyed and its catalog entry dropped.
            let code = if registered {
                None
            } else {
                world.script_catalog.get(&key)
                    .or_else(|| world.clone_code.get(source_id))
                    .filter(|entry| entry.has_code())
                    .cloned()
            };
            if let Some(code) = code {
                if world.clone_code.len() < 1 << 16 {
                    Arc::make_mut(&mut world.clone_code).insert(clone_id.to_owned(), code);
                }
            }
        }
    }
    Ok(())
}

/// Received `Source` can be raw Luau bytecode rather than text; detect the
/// chunk signature so it is loaded instead of fed to the text compiler.
pub(super) fn looks_like_bytecode(bytes: &[u8]) -> bool {
    // Versions the VM loads (3..=14); from version 4 the second byte is the
    // type-info version (1..=3). Text never starts with these control bytes.
    bytes.len() > 4
        && match bytes[0] {
            3 => true,
            4..=14 => (1..=3).contains(&bytes[1]),
            _ => false,
        }
}

fn compile_item(lua: &Lua, name: &str, item: &Json, env: &Table) -> Result<Function> {
    if let Some(source) = item.get("source").and_then(Json::as_str) {
        if item.get("bytecode_provenance").is_none() && looks_like_bytecode(source.as_bytes()) {
            return super::integrity::load_bytecode_in(lua, name, &[], source.as_bytes(), Some(env));
        }
        if item.get("bytecode_provenance").is_some() {
            validate_builtin_entry(item)?;
            let bytes = hex_decode(
                item.get("bytecode_hex")
                    .and_then(Json::as_str)
                    .ok_or_else(|| err("pinned builtin bytecode missing"))?,
            )?;
            return super::integrity::load_bytecode_in(lua, name, source.as_bytes(), &bytes, Some(env));
        }
        return super::integrity::load_source_in(lua, name, source, env);
    }
    let encoded = item
        .get("bytecode_hex")
        .and_then(Json::as_str)
        .ok_or_else(|| {
            err(item
                .get("reason")
                .and_then(Json::as_str)
                .unwrap_or("code_unavailable"))
        })?;
    let bytecode = hex_decode(encoded)?;
    super::integrity::load_bytecode_in(lua, name, &[], &bytecode, Some(env))
}

fn compile_for_instance(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    instance: Value,
    state: &Rc<RefCell<Lifecycle>>,
) -> Result<(Function, Table)> {
    let class = ctx
        .borrow()
        .nodes
        .class_name(id)
        .map(ToOwned::to_owned)
        .ok_or_else(|| err("script is not in this world"))?;
    if !matches!(class.as_str(), "LocalScript" | "Script" | "ModuleScript") {
        return Err(err("script Instance required"));
    }
    let item = source_item(&state.borrow(), ctx, id)?;
    let chunk_name = {
        let world = ctx.borrow();
        format!("={}", world::instance_full_name(&world, id)?)
    };
    let admitted_data = serde_json::to_vec(&item).map_err(mlua::Error::external)?;
    let admitted_digest = sha256_hex(&admitted_data);
    {
        let lifecycle = state.borrow();
        let running = lifecycle.scripts.get(id).is_some_and(|entry| entry.active);
        let required = lifecycle.modules.get(id).is_some_and(|entry| {
            matches!(entry.state, ModuleState::Loaded | ModuleState::Failed)
        });
        if let Some(cached) = lifecycle.compiled_script_closures.get(id) {
            // An already-started script or a completed require keeps the exact
            // admitted Proto it ran. Otherwise a digest change invalidates the
            // compile cache before the next start.
            if (cached.admitted_digest == admitted_digest && cached.chunk_name == chunk_name)
                || running
                || required
            {
                let function = lua.registry_value(&cached.function)?;
                let environment = lua.registry_value(&cached.environment)?;
                return Ok((function, environment));
            }
        }
    }
    let (cached_bytes, current_bytes, current_count) = {
        let lifecycle = state.borrow();
        let cached = lifecycle
            .compiled_script_closures
            .get(id)
            .map_or(0, |entry| entry.admitted_bytes);
        let total = lifecycle
            .compiled_script_closures
            .values()
            .map(|entry| entry.admitted_bytes)
            .sum::<usize>();
        (cached, total, lifecycle.compiled_script_closures.len())
    };
    let new_count = current_count + usize::from(cached_bytes == 0);
    let new_bytes = current_bytes.saturating_sub(cached_bytes).saturating_add(admitted_data.len());
    if admitted_data.len() > MAX_COMPILED_SCRIPT_BYTES {
        return Err(err("compiled script closure cache limit exceeded"));
    }
    if new_count > MAX_COMPILED_SCRIPT_CLOSURES || new_bytes > MAX_COMPILED_SCRIPT_BYTES {
        // Big games have thousands of scripts: drop other cached closures
        // (they compile again if asked for) instead of refusing this one.
        let mut lifecycle = state.borrow_mut();
        let mut count = new_count;
        let mut bytes = new_bytes;
        let victims: Vec<String> = lifecycle
            .compiled_script_closures
            .iter()
            .filter(|(key, _)| key.as_str() != id)
            .map(|(key, entry)| (key.clone(), entry.admitted_bytes))
            .take_while(|(_, size)| {
                let over = count > MAX_COMPILED_SCRIPT_CLOSURES || bytes > MAX_COMPILED_SCRIPT_BYTES;
                if over {
                    count -= 1;
                    bytes = bytes.saturating_sub(*size);
                }
                over
            })
            .map(|(key, _)| key)
            .collect();
        for key in victims {
            lifecycle.compiled_script_closures.remove(&key);
        }
    }

    let env = script_environment(lua, instance)?;
    // Loaded into its environment, so its imports resolve against it.
    let covered = script_coverage::eligible(lua, ctx, id, &item);
    let function = if let Some(source) = covered {
        super::integrity::load_authored_source(lua, &chunk_name, source.as_bytes(), true, Some(&env))?
    } else {
        compile_item(lua, &chunk_name, &item, &env)?
    };
    if !function.set_environment(env.clone())? {
        return Err(err("could not set script environment"));
    }
    // Prebuilt DUPCLOSURE constants still hold the load environment.
    unsafe {
        unsafe extern "C-unwind" {
            fn rove_vm_rebind_constant_closures(state: *mut mlua::ffi::lua_State);
        }
        lua.exec_raw::<()>((function.clone(),), |state| {
            rove_vm_rebind_constant_closures(state);
            mlua::ffi::lua_pop(state, 1);
        })?;
    }
    let function_key = lua.create_registry_value(function.clone())?;
    let environment_key = lua.create_registry_value(env.clone())?;
    state.borrow_mut().chunk_names.insert(id.to_owned(), chunk_name.clone());
    state.borrow_mut().compiled_script_closures.insert(
        id.to_owned(),
        CompiledScriptClosure {
            instrumented: covered.is_some(),
            admitted_digest,
            chunk_name,
            admitted_bytes: admitted_data.len(),
            function: function_key,
            environment: environment_key,
        },
    );
    Ok((function, env))
}

/// Report only whether a live Actor VM owns this running script. Environment
/// tables stay inside their originating Lua state and are never returned to
/// the caller's VM.
fn is_running_in_actor_vm(lua: &Lua, id: &str) -> Result<bool> {
    if !super::actors::has_live_vms(lua) {
        return Ok(false);
    }
    let mut found = false;
    super::actors::for_each_actor(lua, |_, actor_lua, _, _| {
        if found {
            return Ok(());
        }
        let Some(actor_state) = actor_lua.app_data_ref::<Rc<RefCell<Lifecycle>>>() else {
            return Ok(());
        };
        let actor_state = actor_state.borrow();
        let script_running = actor_state.scripts.get(id).is_some_and(|entry| {
            entry.active
                && entry.thread.as_ref().is_some_and(|thread| {
                    thread.status() != ThreadStatus::Finished
                        && thread.status() != ThreadStatus::Error
                })
        });
        let module_running = actor_state.modules.get(id).is_some_and(|entry| {
            entry.state == ModuleState::Loading && entry.owner_thread.is_some()
        });
        found = script_running || module_running;
        Ok(())
    })?;
    Ok(found)
}

fn property(node: &world::Node, name: &str) -> Option<Json> {
    world::node_property(node, name)
}

fn ref_id(value: Option<Json>) -> Option<String> {
    let value = value?;
    value
        .as_str()
        .map(str::to_owned)
        .or_else(|| value.get("$ref").and_then(Json::as_str).map(str::to_owned))
}

fn enum_number(value: Option<Json>) -> Option<i64> {
    let value = value?;
    value.as_i64().or_else(|| {
        value
            .get("$enum")
            .and_then(|e| e.get("value"))
            .and_then(Json::as_i64)
    })
}

/// Whether a node or one of its ancestors is a DataModel / an Actor, remembered for one
/// reconcile pass. Valid only while the node epoch is unchanged.
#[derive(Default)]
struct AncestorMemo {
    epoch: Option<u64>,
    data_model: HashMap<String, bool>,
    actor: HashMap<String, bool>,
}

impl AncestorMemo {
    fn sync(&mut self, world: &world::World) {
        let epoch = world.nodes.epoch();
        if self.epoch != Some(epoch) {
            self.epoch = Some(epoch);
            self.data_model.clear();
            self.actor.clear();
        }
    }

    /// `has_ancestor_class(world, id, class)` for "DataModel" or "Actor".
    fn has_ancestor_class(&mut self, world: &world::World, id: &str, class: &str) -> bool {
        self.sync(world);
        let known = if class == "Actor" { &mut self.actor } else { &mut self.data_model };
        let mut cursor = world.nodes.parent(id).flatten();
        let limit = world.nodes.len();
        let mut path: Vec<String> = Vec::new();
        let answer = loop {
            let Some(current) = cursor else { break false };
            if let Some(&hit) = known.get(&current) {
                break hit;
            }
            let Some(node_class) = world.nodes.class_name(&current) else {
                path.push(current);
                break false;
            };
            if node_class == class {
                path.push(current);
                break true;
            }
            if path.len() > limit {
                // A cycle: answer as the plain walk does, remember nothing.
                return false;
            }
            cursor = world.nodes.parent(&current).flatten();
            path.push(current);
        };
        for node in path {
            known.insert(node, answer);
        }
        answer
    }
}

/// ReplicatedFirst has finished replicating (replication tag 12), or the whole
/// initial world has (tag 13 comes after it).
pub(super) fn replicated_first_ready(world: &world::World) -> bool {
    world.snapshot.get("replicated_first_complete").and_then(Json::as_bool) == Some(true)
        || world.snapshot.get("initial_replication_complete").and_then(Json::as_bool) == Some(true)
}

pub(super) fn in_replicated_first(world: &world::World, id: &str) -> bool {
    let mut cursor = world.nodes.parent(id).flatten();
    let mut steps = 0usize;
    while let Some(current) = cursor {
        if world.nodes.class_name(&current) == Some("ReplicatedFirst") {
            return world.nodes.parent(&current).flatten().is_some_and(|parent| {
                world.nodes.class_name(&parent) == Some("DataModel")
            });
        }
        steps += 1;
        if steps > world.nodes.len() {
            return false;
        }
        cursor = world.nodes.parent(&current).flatten();
    }
    false
}

fn current_local_player_str(world: &world::World) -> Option<&str> {
    world
        .snapshot
        .get("local_player")
        .and_then(Json::as_str)
        .filter(|id| world.nodes.is_live(id) && world.nodes.class_name(id) == Some("Player"))
}

fn current_character_for_player(world: &world::World, player_id: Option<&str>) -> Option<String> {
    let player_id = player_id?;
    world
        .nodes
        .with_node(player_id, |node| ref_id(property(node, "Character")))
        .flatten()
}

fn local_player_and_character(ctx: &WorldRef) -> (Option<String>, Option<String>) {
    let world = ctx.borrow();
    let player = current_local_player_str(&world).map(str::to_owned);
    let character = current_character_for_player(&world, player.as_deref());
    (player, character)
}

/// The nearest Actor above `id`, if any.
fn nearest_actor(world: &world::World, id: &str) -> Option<String> {
    let mut cursor = world.nodes.parent(id).flatten();
    for _ in 0..world.nodes.len() {
        let current = cursor?;
        if world.nodes.class_name(&current) == Some("Actor") {
            return Some(current);
        }
        cursor = world.nodes.parent(&current).flatten();
    }
    None
}

fn eligible_in(
    world: &world::World,
    actor_id: Option<&str>,
    id: &str,
    player: Option<&str>,
    character: Option<&str>,
    memo: &mut AncestorMemo,
) -> (bool, &'static str) {
    let Some((destroyed, disabled, class_kind, run_context_client, first_parent)) =
        world.nodes.with_node(id, |node| {
            let disabled = property(node, "Disabled").and_then(|v| v.as_bool()) == Some(true)
                || property(node, "Enabled").and_then(|v| v.as_bool()) == Some(false);
            let class_kind = match node.class_name.as_str() {
                "LocalScript" => 1u8,
                "Script" => 2u8,
                _ => 0u8,
            };
            let run_context_client =
                class_kind == 2 && enum_number(property(node, "RunContext")) == Some(2);
            (
                node.destroyed,
                disabled,
                class_kind,
                run_context_client,
                node.parent.clone(),
            )
        })
    else {
        return (false, "missing_instance");
    };
    if destroyed {
        return (false, "destroyed");
    }
    if !(memo.has_ancestor_class(world, id, "DataModel")
        || world.nodes.class_name(id) == Some("DataModel"))
    {
        return (false, "outside_game");
    }
    if disabled {
        return (false, "disabled");
    }
    // A LocalScript under an Actor in ReplicatedFirst starts in the client's
    // main state, not an Actor state (the sUNC game checks this three ways:
    // its _G writes land in getrenv()._G, its require shows in the main
    // getloadedmodules, and it is no running actor script).
    let replicated_first_local = class_kind == 1 && in_replicated_first(world, id);
    if let Some(actor_id) = actor_id {
        if replicated_first_local {
            return (false, "replicated_first_local_script");
        }
        if class_kind != 1 && !run_context_client {
            return (false, "actor_class_or_runcontext");
        }
        let mut cursor = first_parent;
        let limit = world.nodes.len();
        let mut steps = 0usize;
        while let Some(current) = cursor {
            let Some(parent_class) = world.nodes.class_name(&current) else {
                break;
            };
            if parent_class == "Actor" {
                return if current == actor_id {
                    (true, "eligible")
                } else {
                    (false, "different_actor")
                };
            }
            steps += 1;
            if steps > limit {
                break;
            }
            cursor = world.nodes.parent(&current).flatten();
        }
        return (false, "no_actor_ancestor");
    }
    if !replicated_first_local && memo.has_ancestor_class(world, id, "Actor") {
        return (false, "actor_owned");
    }
    if class_kind == 2 {
        return if run_context_client {
            (true, "eligible")
        } else {
            (false, "script_runcontext_not_client")
        };
    }
    if class_kind != 1 {
        return (false, "unsupported_class");
    }
    let mut cursor = first_parent;
    let limit = world.nodes.len();
    let mut steps = 0usize;
    while let Some(parent_id) = cursor {
        let Some(parent_class) = world.nodes.class_name(&parent_id) else {
            break;
        };
        let parent_parent = world.nodes.parent(&parent_id).flatten();
        if parent_class == "ReplicatedFirst" || Some(parent_id.as_str()) == character {
            return (true, "eligible");
        }
        if Some(parent_id.as_str()) == player {
            return (false, "local_script_outside_client_container");
        }
        if parent_parent.as_deref() == player
            && matches!(
                parent_class,
                "PlayerScripts" | "PlayerGui" | "Backpack"
            )
        {
            return (true, "eligible");
        }
        steps += 1;
        if steps > limit {
            break;
        }
        cursor = parent_parent;
    }
    (false, "local_script_outside_client_container")
}

#[cfg_attr(not(test), allow(dead_code))]
fn eligible(
    ctx: &WorldRef,
    actor_id: Option<&str>,
    id: &str,
    player: Option<&str>,
    character: Option<&str>,
) -> (bool, &'static str) {
    let world = ctx.borrow();
    eligible_in(&world, actor_id, id, player, character, &mut AncestorMemo::default())
}

fn cancel_thread(lua: &Lua, thread: &Thread) -> Result<()> {
    if !thread.is_resumable() {
        return Ok(());
    }
    let task: Table = lua.globals().get("task")?;
    let cancel: Function = task.get("cancel")?;
    cancel.call::<()>(thread.clone())
}

/// Apply the script-owner cleanup performed by Instance:Destroy(). The
/// currently executing owner coroutine survives its own Destroy; all other
/// queued work from the destroyed script owners is closed immediately.
pub(super) fn destroy_script_instances(lua: &Lua, ids: &[String]) -> Result<()> {
    let self_destroyed = scheduler::destroy_script_owners(lua, ids)?;
    if !self_destroyed.is_empty() {
        if let Some(state) = lua
            .app_data_ref::<Rc<RefCell<Lifecycle>>>()
            .map(|state| state.clone())
        {
            let mut guard = state.borrow_mut();
            guard.self_destroyed.extend(self_destroyed);
            guard.bump_revision();
        }
    }
    Ok(())
}

fn status_json(state: &Lifecycle) -> Json {
    let mut result = json!({"local_scripts":0,"running":0,"completed":0,"failed":0,"blocked":0,"stopped":0,
        "modules_loaded":0,"modules_loading":0,"modules_failed":0,"bootstrap_errors":state.bootstrap_errors.len(),"details":[]});
    for entry in state.scripts.values() {
        if let Some(count) = result
            .get_mut(&entry.state)
            .and_then(|value| value.as_u64())
        {
            result[&entry.state] = json!(count + 1);
        }
        result["local_scripts"] = json!(result["local_scripts"].as_u64().unwrap_or(0) + 1);
        if let Some(details) = result["details"].as_array_mut() {
            if details.len() < 128 {
                details.push(json!({"id":entry.id,"state":entry.state,"error":entry.error}));
            }
        }
    }
    for (id, entry) in &state.modules {
        let key = match entry.state {
            ModuleState::Loading => "modules_loading",
            ModuleState::Loaded => "modules_loaded",
            ModuleState::Failed => "modules_failed",
        };
        result[key] = json!(result[key].as_u64().unwrap_or(0) + 1);
        if matches!(entry.state, ModuleState::Failed) {
            if let Some(details) = result["details"].as_array_mut() {
                if details.len() < 128 {
                    details
                        .push(json!({"module":id,"name":&*entry.label,"state":"failed","error":entry.error.as_deref()}));
                }
            }
        }
    }
    // A module still loading names what it requires in turn (a stalled
    // start shows its chain), and how many threads wait on it.
    let mut loading: Vec<_> = state.modules.iter()
        .filter(|(_, entry)| matches!(entry.state, ModuleState::Loading))
        .collect();
    loading.sort_by(|a, b| a.1.label.cmp(&b.1.label));
    if let Some(details) = result["details"].as_array_mut() {
        for (id, entry) in loading.into_iter().take(64) {
            let waiting_for = entry.waiting_for.as_ref()
                .map(|other| state.modules.get(other).map_or_else(|| other.clone(), |m| m.label.to_string()));
            details.push(json!({"module":id,"name":&*entry.label,"state":"loading",
                "waiting_for":waiting_for,"waiters":entry.waiters.len()}));
        }
    }
    result
}

/// Install per-VM lifecycle state and helpers. Source metadata is validated at
/// admission; execution still goes through `integrity::load_source/bytecode`.
pub fn install(lua: &Lua, ctx: &WorldRef) -> Result<()> {
    // Read only the keys needed; never clone the whole snapshot. The builtin
    // bundle moves out of the snapshot into shared entries (one copy).
    let bundle = {
        let mut world = ctx.borrow_mut();
        world.note_snapshot_write();
        world.snapshot.remove("builtin_player_scripts")
    };
    let builtins: Vec<Arc<Json>> = match bundle {
        Some(value) => {
            validate_builtin_bundle(&value)?;
            match value {
                Json::Array(items) => items.into_iter().map(Arc::new).collect(),
                _ => Vec::new(),
            }
        }
        None => Vec::new(),
    };
    let (initial_ready, actor_id) = {
        let world = ctx.borrow();
        let snapshot = &world.snapshot;
        (
            snapshot
                .get("initial_replication_complete")
                .and_then(Json::as_bool)
                .unwrap_or(true),
            snapshot.get("actor_id").and_then(Json::as_str).map(str::to_owned),
        )
    };
    let mut state = Lifecycle {
        world: Some(Rc::downgrade(ctx)),
        builtins,
        initial_ready,
        actor_id,
        ..Lifecycle::default()
    };
    if let Some(id) = super::actors::actor_id(lua) {
        state.actor_id = Some(id);
    }
    let state = Rc::new(RefCell::new(state));
    lua.set_app_data(state.clone());
    let globals = lua.globals();
    let env = globals.clone();
    globals.set(
        "getrenv",
        lua.create_function(move |_, ()| Ok(env.clone()))?,
    )?;

    let weak_world = Rc::downgrade(ctx);
    let require_state = state.clone();
    let begin_require = lua.create_function(move |lua, (module, yieldable): (Value, bool)| {
            // Roblox's messages (checked on a Roblox server) for what is no module: nil, a
            // table or another class, and a string path without a valid prefix.
            const INVALID: &str = "Attempted to call require with invalid argument(s).";
            let module = match &module {
                Value::Nil | Value::Table(_) => return Err(err(INVALID)),
                Value::String(path) => {
                    let path = path.to_string_lossy();
                    if !["./", "../", "@"].iter().any(|prefix| path.starts_with(prefix)) {
                        return Err(err(format!(
                            "error requiring \"{path}\": require path must start with a valid prefix: ./, ../, or @"
                        )));
                    }
                    let ctx = weak_world
                        .upgrade()
                        .ok_or_else(|| err("world has been released"))?;
                    let from = requiring_script(lua)?;
                    resolve_require_path(lua, &ctx, &path, &from)?
                }
                _ => module,
            };
            if !world::instance_belongs_to(
                &module,
                &weak_world
                    .upgrade()
                    .ok_or_else(|| err("world has been released"))?,
            ) {
                // Roblox (checked): a value that is no Instance (a signal, function,
                // buffer, thread, EnumItem, userdata) is an invalid argument.
                if world::instance_id(&module).is_none()
                    && !matches!(
                        module,
                        Value::Integer(_) | Value::Number(_) | Value::Boolean(_) | Value::String(_)
                    )
                {
                    return Err(err(INVALID));
                }
                // A real 0.751 client refuses asset-id requires outright
                // (read on a real 0.751 client, 23 Dec 2026: require(5) is
                // "require(assetId) cannot be called from a client.  assetId = 5",
                // two spaces). The id is the number as an integer asset id.
                let asset = match &module {
                    Value::Integer(n) => Some(*n),
                    Value::Number(n) if n.is_finite() => Some(n.trunc() as i64),
                    _ => None,
                };
                if let Some(asset) = asset {
                    return Err(err(format!(
                        "require(assetId) cannot be called from a client.  assetId = {asset}"
                    )));
                }
                return Err(err("require expects a ModuleScript Instance from this VM"));
            }
            let id = world::instance_id(&module)
                .ok_or_else(|| err("require expects a ModuleScript Instance"))?;
            let ctx = weak_world
                .upgrade()
                .ok_or_else(|| err("world has been released"))?;
            if ctx
                .borrow()
                .nodes
                .get(&id)
                .is_none_or(|n| n.class_name != "ModuleScript")
            {
                return Err(err(INVALID));
            }
            // 0.751 (sub_10152B14C): a ParentLocked module with no Parent
            // (destroyed) warns on every require and is then required as usual.
            let destroyed = {
                let world = ctx.borrow();
                world.nodes.parent_locked(&id) && world.nodes.parent(&id).flatten().is_none()
            };
            if destroyed {
                super::source_helpers::engine_warning_with_stack(
                    lua,
                    "require() should not be called on a destroyed ModuleScript, this will become an error in the future",
                )?;
            }
            let caller = lua.current_thread();
            let caller_key = caller.to_pointer() as usize;
            let existing = {
                let mut state = require_state.borrow_mut();
                let owner_module = state
                    .modules
                    .iter()
                    .find_map(|(module_id, entry)| (entry.owner_thread == Some(caller_key)).then(|| module_id.clone()));
                if let Some(module_state) = state.modules.get(&id).map(|entry| entry.state) {
                    match module_state {
                        ModuleState::Loaded => {
                            let entry = state.modules.get(&id).ok_or_else(|| err("module cache entry is incomplete"))?;
                            Some((true, Some(lua.registry_value::<Value>(entry.value.as_ref().ok_or_else(|| err("module cache entry is incomplete"))?)?), None))
                        }
                        ModuleState::Failed => {
                            let entry = state.modules.get(&id).ok_or_else(|| err("module cache entry is incomplete"))?;
                            Some((true, None, Some(entry.error.clone().unwrap_or_else(|| "module failed".into()))))
                        }
                        ModuleState::Loading => {
                            if state.modules.get(&id).and_then(|entry| entry.owner_thread) == Some(caller_key) {
                                return Err(err(REQUIRED_RECURSIVELY));
                            }
                            if let Some(owner_id) = owner_module.as_ref() {
                                let mut cursor = Some(id.as_str());
                                let mut seen = HashSet::new();
                                while let Some(current) = cursor {
                                    if current == owner_id {
                                        return Err(err(REQUIRED_RECURSIVELY));
                                    }
                                    if !seen.insert(current.to_owned()) {
                                        break;
                                    }
                                    cursor = state.modules.get(current).and_then(|candidate| candidate.waiting_for.as_deref());
                                }
                                if let Some(owner) = state.modules.get_mut(owner_id) {
                                    owner.waiting_for = Some(id.clone());
                                }
                            }
                            if !yieldable {
                                return Err(err(YIELD_ACROSS_BOUNDARY));
                            }
                            if let Some(entry) = state.modules.get_mut(&id) {
                                entry.waiters.retain(|thread| scheduler::is_waiting(lua, thread));
                                entry.waiters.push(caller.clone());
                            }
                            None
                        }
                    }
                } else {
                    let label = world::instance_full_name(&ctx.borrow(), &id)
                        .map(String::into_boxed_str)
                        .unwrap_or_else(|_| id.clone().into_boxed_str());
                    state.modules.insert(id.clone(), ModuleEntry {
                        state: ModuleState::Loading,
                        value: None,
                        environment: None,
                        error: None,
                        owner_thread: None,
                        // The coroutine that first requests the module is a
                        // waiter too; completion resumes it with the cached
                        // result just like later concurrent callers.
                        waiters: vec![caller.clone()],
                        waiting_for: None,
                        label,
                    });
                    state.invalidate_status();
                    if let Some(owner_id) = owner_module {
                        if let Some(owner) = state.modules.get_mut(&owner_id) {
                            owner.waiting_for = Some(id.clone());
                        }
                    }
                    Some((false, None, None))
                }
            };
            if let Some((true, value, failure)) = existing {
                return Ok((true, value.unwrap_or(Value::Nil), failure));
            }
            if existing.is_some() {
                let (function, environment) = match compile_for_instance(lua, &ctx, &id, module.clone(), &require_state) {
                    Ok(compiled) => compiled,
                    Err(error) => {
                        let mut message = match &error {
                            mlua::Error::RuntimeError(message) => message.clone(),
                            other => other.to_string(),
                        };
                        // A ModuleScript a script made has empty Source, which
                        // returns nothing (Roblox's message, checked).
                        if message == "code_unavailable"
                            && ctx.borrow().nodes.server_owned(&id) == Some(false)
                        {
                            message = "Module code did not return exactly one value".to_owned();
                        }
                        let mut guard = require_state.borrow_mut();
                        if let Some(entry) = guard.modules.get_mut(&id) {
                            entry.state = ModuleState::Failed;
                            entry.error = Some(message.clone());
                            entry.waiters.clear();
                        }
                        guard.invalidate_status();
                        return Ok((true, Value::Nil, Some(message)));
                    }
                };
                let environment_key = lua.create_registry_value(environment)?;
                let environment_key = Rc::new(RefCell::new(Some(environment_key)));
                let done_environment = environment_key.clone();
                let state_on_done = require_state.clone();
                let module_id = id.clone();
                let done = lua.create_function(move |lua, result: MultiValue| {
                    let Some(environment_key) = done_environment.borrow_mut().take() else {
                        return Ok(());
                    };
                    let mut values = result.into_iter();
                    let succeeded = matches!(values.next(), Some(Value::Boolean(true)));
                    let returned: Vec<Value> = values.collect();
                    let (resume, response) = {
                        let mut state = state_on_done.borrow_mut();
                        let mut response = MultiValue::new();
                        let success = succeeded && returned.len() == 1;
                        let waiters = {
                            let Some(entry) = state.modules.get_mut(&module_id) else { return Ok(()); };
                            if success {
                                let value = returned.into_iter().next().unwrap_or(Value::Nil);
                                entry.value = Some(lua.create_registry_value(value.clone())?);
                                entry.state = ModuleState::Loaded;
                                entry.error = None;
                                response.push_back(Value::Boolean(true));
                                response.push_back(value);
                            } else {
                                // 0.751 gives every requirer one of these two
                                // (sub_10152B14C, module state 2); the module's
                                // own error went to the output when it was raised.
                                let message = if succeeded {
                                    "Module code did not return exactly one value"
                                } else {
                                    MODULE_LOAD_ERROR
                                }.to_owned();
                                entry.state = ModuleState::Failed;
                                entry.error = Some(message.clone());
                                response.push_back(Value::Boolean(false));
                                response.push_back(Value::String(lua.create_string(message)?));
                            }
                            entry.environment = Some(environment_key);
                            entry.owner_thread = None;
                            std::mem::take(&mut entry.waiters)
                        };
                        for candidate in state.modules.values_mut() {
                            if candidate.waiting_for.as_deref() == Some(module_id.as_str()) {
                                candidate.waiting_for = None;
                            }
                        }
                        state.invalidate_status();
                        (waiters, response)
                    };
                    // Checked on a Roblox server: when a module that yielded
                    // finishes, its requirers resume at once, in request
                    // order, ahead of work queued while the module ran.
                    for thread in resume {
                        if scheduler::is_waiting(lua, &thread) {
                            scheduler::resume(lua, thread.clone(), response.clone())?;
                            scheduler::run_now(lua, &thread);
                        }
                    }
                    Ok(())
                })?;
                let runner: Function = lua.load("return function(run, done, fail) local result=table.pack(xpcall(run, fail)); done(table.unpack(result,1,result.n)) end").set_name("=[C]").eval()?;
                let mut args = MultiValue::new();
                args.push_back(Value::Function(function));
                args.push_back(Value::Function(done));
                args.push_back(Value::Function(lua.create_function(module_error_report)?));
                match scheduler::enqueue_module(lua, runner, args, &id, module.clone()) {
                    Ok(thread) => {
                        if let Some(entry) = require_state.borrow_mut().modules.get_mut(&id) {
                            entry.owner_thread = Some(thread.to_pointer() as usize);
                        }
                        // Roblox runs a required module at once, inside the
                        // require call: a module that does not yield has
                        // finished (and its task.defer calls are queued) before
                        // require returns. Only a yielding module makes the
                        // caller wait for its completion.
                        scheduler::run_now(lua, &thread);
                        let mut guard = require_state.borrow_mut();
                        let finished = guard.modules.get_mut(&id).and_then(|entry| match entry.state {
                            ModuleState::Loading => None,
                            ModuleState::Loaded => Some(
                                entry
                                    .value
                                    .as_ref()
                                    .map(|key| lua.registry_value::<Value>(key))
                                    .transpose()
                                    .map(|value| (value.unwrap_or(Value::Nil), None)),
                            ),
                            ModuleState::Failed => Some(Ok((
                                Value::Nil,
                                Some(entry.error.clone().unwrap_or_else(|| "module failed".into())),
                            ))),
                        });
                        if let Some(finished) = finished {
                            let (value, failure) = finished?;
                            return Ok((true, value, failure));
                        }
                        if !yieldable {
                            if let Some(entry) = guard.modules.get_mut(&id) {
                                entry.waiters.retain(|thread| thread.to_pointer() != caller.to_pointer());
                            }
                            return Err(err(YIELD_ACROSS_BOUNDARY));
                        }
                    }
                    Err(error) => {
                        let mut guard = require_state.borrow_mut();
                        if let Some(entry) = guard.modules.get_mut(&id) {
                            entry.state = ModuleState::Failed;
                            entry.error = Some(error.to_string());
                            entry.waiters.clear();
                        }
                        guard.invalidate_status();
                        return Ok((true, Value::Nil, Some(error.to_string())));
                    }
                }
            }
            scheduler::park(lua, &caller)?;
            Ok((false, Value::Nil, None))
        })?;
    let require_factory: Function = lua.load(
        "return function(begin) return function(module)\n\
            local ready, value, failure = begin(module, coroutine.isyieldable())\n\
            if ready then if failure ~= nil then error(failure, 2) end; return value end\n\
            local result = table.pack(coroutine.yield())\n\
            if not result[1] then error(result[2] or 'ModuleScript failed', 2) end\n\
            return result[2]\n\
        end end"
    )
    // Roblox's require is native: no frame of this glue may show in a
    // traceback (it printed "src/rust_host/lifecycle.rs:<line>:4" before).
    .set_name("=[C]")
    .eval()?;
    globals.set("require", require_factory.call::<Function>(begin_require)?)?;

    let weak_world = Rc::downgrade(ctx);
    let get_closure_state = state.clone();
    let get_script_closure = lua.create_function(move |lua, value: Value| -> Result<Value> {
        let ctx = weak_world
            .upgrade()
            .ok_or_else(|| err("world has been released"))?;
        if !world::instance_belongs_to(&value, &ctx) {
            return Err(err("getscriptclosure expects an Instance from this VM"));
        }
        let id = world::instance_id(&value).ok_or_else(|| err("script Instance required"))?;
        match compile_for_instance(lua, &ctx, &id, value, &get_closure_state) {
            Ok((function, _)) => {
                // Clone the closure through the VM API, preserving its
                // admitted Proto and environment without consulting a
                // mutable executor-global function.
                let clone: Function = unsafe {
                    lua.exec_raw((function,), |state| {
                        let slot = mlua::ffi::lua_gettop(state);
                        mlua::ffi::lua_clonefunction(state, slot);
                        mlua::ffi::lua_getfenv(state, slot);
                        mlua::ffi::lua_setfenv(state, -2);
                        mlua::ffi::lua_remove(state, slot);
                    })?
                };
                Ok(Value::Function(clone))
            }
            Err(mlua::Error::RuntimeError(message)) if message == "code_unavailable" => {
                Ok(Value::Nil)
            }
            Err(error) => Err(error),
        }
    })?;
    super::closures::mark_executor_closure(lua, &get_script_closure)?;
    globals.set("getscriptclosure", get_script_closure.clone())?;
    globals.set("getscriptfunction", get_script_closure)?;

    let weak_world = Rc::downgrade(ctx);
    let module_state = state.clone();
    let get_loaded_modules = lua.create_function(move |lua, ()| {
        let ids: Vec<String> = module_state
            .borrow()
            .modules
            .iter()
            .filter(|(_, e)| e.state == ModuleState::Loaded)
            .map(|(id, _)| id.clone())
            .collect();
        let ctx = weak_world
            .upgrade()
            .ok_or_else(|| err("world has been released"))?;
        let out = lua.create_table_with_capacity(ids.len(), 0)?;
        for (i, id) in ids.into_iter().enumerate() {
            out.raw_set(i + 1, world::instance(lua, &ctx, &id)?)?;
        }
        Ok(out)
    })?;
    super::closures::mark_executor_closure(lua, &get_loaded_modules)?;
    globals.set("getloadedmodules", get_loaded_modules)?;
    let weak_world = Rc::downgrade(ctx);
    let running_state = state.clone();
    let get_running_scripts = lua.create_function(move |lua, ()| {
        let mut ids: HashSet<String> = running_state
            .borrow()
            .modules
            .iter()
            .filter(|(_, e)| e.state == ModuleState::Loading)
            .map(|(id, _)| id.clone())
            .collect();
        ids.extend(
            running_state
                .borrow()
                .scripts
                .iter()
                .filter(|(id, e)| {
                    e.active
                        && e.thread.as_ref().is_some_and(|t| match t.status() {
                            ThreadStatus::Error => false,
                            // A script whose main body returned still runs
                            // (its connections live on) unless it sits in an
                            // Actor (sUNC: "Wow?" in ReplicatedFirst is listed,
                            // bleepbloop.suncinit in an Actor is not).
                            ThreadStatus::Finished => weak_world.upgrade().is_some_and(|ctx| {
                                let world = ctx.borrow();
                                world.nodes.is_live(id.as_str()) && !has_actor_ancestor(&world, id)
                            }),
                            _ => true,
                        })
                })
                .map(|(id, _)| id.clone()),
        );
        // getrunningscripts is scoped to this VM's global state. Include
        // its actual active scheduler-owned threads and deduplicate them
        // against the lifecycle's running-entry map.
        ids.extend(super::script_threads::running_script_ids(lua)?);
        let ctx = weak_world
            .upgrade()
            .ok_or_else(|| err("world has been released"))?;
        // Any unfinished thread whose environment belongs to a script means
        // that script still runs (a suspended coroutine it made counts).
        let live: Table = unsafe {
            unsafe extern "C-unwind" {
                fn rove_vm_live_thread_scripts(state: *mut mlua::ffi::lua_State) -> std::ffi::c_int;
            }
            lua.exec_raw::<Table>((), |state| {
                rove_vm_live_thread_scripts(state);
            })?
        };
        for value in live.sequence_values::<Value>() {
            let value = value?;
            if !world::instance_belongs_to(&value, &ctx) {
                continue;
            }
            if let Some(id) = world::instance_id(&value) {
                let world = ctx.borrow();
                if world.nodes.is_live(&id)
                    && matches!(world.nodes.class_name(&id), Some("Script" | "LocalScript" | "ModuleScript"))
                {
                    ids.insert(id);
                }
            }
        }
        ids.retain(|id| ctx.borrow().nodes.contains_key(id));
        let out = lua.create_table_with_capacity(ids.len(), 0)?;
        for (i, id) in ids.into_iter().enumerate() {
            out.raw_set(i + 1, world::instance(lua, &ctx, &id)?)?;
        }
        Ok(out)
    })?;
    super::closures::mark_executor_closure(lua, &get_running_scripts)?;
    globals.set("getrunningscripts", get_running_scripts)?;
    let weak_world = Rc::downgrade(ctx);
    let state_for_env = state.clone();
    let get_senv = lua.create_function(move |lua, value: Value| {
        let ctx = weak_world
            .upgrade()
            .ok_or_else(|| err("world has been released"))?;
        if !world::instance_belongs_to(&value, &ctx) {
            return Err(err("script Instance required"));
        }
        let id = world::instance_id(&value).ok_or_else(|| err("script Instance required"))?;
        if !ctx.borrow().nodes.get(&id).is_some_and(|node| {
            !node.destroyed
                && matches!(node.class_name.as_str(), "Script" | "LocalScript" | "ModuleScript")
        }) {
            return Err(err("script Instance required"));
        }
        let state = state_for_env.borrow();
        let found = if let Some(entry) = state.modules.get(&id).and_then(|e| e.environment.as_ref()) {
            Some(lua.registry_value::<Value>(entry)?)
        } else if let Some(entry) = state.scripts.get(&id) {
            Some(lua.registry_value::<Value>(&entry.environment)?)
        } else {
            None
        };
        drop(state);
        if let Some(environment) = found {
            // The executor may now put anything in the script's environment
            // (getsenv(s).print = f): the script reads its globals from the
            // table again instead of using the ones resolved when it loaded.
            if let Value::Table(table) = &environment {
                super::closures::raw_vm_debug::mark_environment_unsafe(lua, table.clone())?;
            }
            return Ok(environment);
        }
        if is_running_in_actor_vm(lua, &id)? {
            return Ok(Value::Nil);
        }
        Err(err("script has no instantiated environment"))
    })?;
    super::closures::mark_executor_closure(lua, &get_senv)?;
    globals.set("getsenv", get_senv)?;

    let weak_world = Rc::downgrade(ctx);
    let register_state = state.clone();
    let register = lua.create_function(move |_, (instance, source): (Value, String)| {
        let ctx = weak_world
            .upgrade()
            .ok_or_else(|| err("world has been released"))?;
        if !world::instance_belongs_to(&instance, &ctx) {
            return Err(err("script Instance required"));
        }
        if source.len() > MAX_SOURCE {
            return Err(err("script source exceeds 8 MiB"));
        }
        let id = world::instance_id(&instance).ok_or_else(|| err("script Instance required"))?;
        if ctx.borrow().nodes.get(&id).is_none_or(|n| {
            !matches!(
                n.class_name.as_str(),
                "LocalScript" | "ModuleScript" | "Script"
            )
        }) {
            return Err(err("script Instance required"));
        }
        let mut state = register_state.borrow_mut();
        let mut proposed = state.local_sources.clone();
        proposed.insert(
            id.clone(),
            json!({"source":source,"authored_override":true}),
        );
        if serde_json::to_vec(&Json::Object(proposed.clone()))
            .map_err(mlua::Error::external)?
            .len()
            > MAX_LOCAL_SOURCES_BYTES
        {
            return Err(err("local source catalog exceeds 4 MiB"));
        }
        state.local_sources = proposed;
        state.bump_revision();
        Ok(())
    })?;
    install_core_scripts(lua, ctx, &state)?;
    let client: Table = globals.get("client").unwrap_or(lua.create_table()?);
    client.set("registerScriptSource", register)?;
    let status_state = state.clone();
    client.set(
        "scriptStatus",
        lua.create_function(move |lua, ()| {
            let status = status_state.borrow_mut().status_json_cached();
            super::values::from_json(lua, &status)
        })?,
    )?;
    globals.set("client", client)?;
    let engine = engine_environment(lua)?;
    let get_renv = lua.create_function(move |_, ()| Ok(engine.clone()))?;
    super::closures::mark_executor_closure(lua, &get_renv)?;
    globals.set("getrenv", get_renv)?;
    Ok(())
}

/// Returns script text only when the VM's existing source-admission rules
/// already make it available (authored, local, pinned, or explicitly cataloged).
/// Callers should not use this to turn bytecode-only or protected scripts into
/// readable source.
pub(super) fn script_code(lua: &Lua, ctx: &WorldRef, value: Value) -> Result<Json> {
    if !world::instance_belongs_to(&value, ctx) {
        return Err(err("script Instance required"));
    }
    let id = world::instance_id(&value).ok_or_else(|| err("script Instance required"))?;
    let class = ctx
        .borrow()
        .nodes
        .class_name(&id)
        .map(ToOwned::to_owned)
        .ok_or_else(|| err("script Instance required"))?;
    if !matches!(class.as_str(), "Script" | "LocalScript" | "ModuleScript") {
        return Err(err("script Instance required"));
    }
    let state = lua
        .app_data_ref::<Rc<RefCell<Lifecycle>>>()
        .ok_or_else(|| err("script lifecycle is not installed"))?
        .clone();
    let borrowed = state.borrow();
    let result = source_item(&borrowed, ctx, &id);
    drop(borrowed);
    result
}

/// Return the recorded source-instance ID for a client-side clone. This is
/// diagnostic metadata only; callers must not use it to claim server identity.
pub(super) fn replication_origin_id(lua: &Lua, id: &str) -> Option<String> {
    lua.app_data_ref::<Rc<RefCell<Lifecycle>>>()
        .and_then(|state| state.borrow().origins.get(id).cloned())
}

/// Set the actor scope explicitly when constructing an Actor-owned Luau VM.
pub fn set_actor_id(lua: &Lua, actor_id: Option<String>) -> Result<()> {
    let state = lua
        .app_data_ref::<Rc<RefCell<Lifecycle>>>()
        .ok_or_else(|| err("script lifecycle is not installed"))?
        .clone();
    let mut guard = state.borrow_mut();
    guard.actor_id = actor_id;
    guard.bump_revision();
    Ok(())
}

/// `CoreGui.RobloxGui.Modules`: the client's own interface modules. A real
/// client has this tree from the moment the DataModel exists, so it is built
/// with the VM: `RobloxGui` and its `Modules` folder always, and in it the
/// modules the content folder provides (see `core_scripts`; none without it).
/// Their code is registered like the pinned PlayerScripts: `Source` reads stay
/// empty, and require, getscriptclosure and getscriptbytecode compile the text.
fn install_core_scripts(lua: &Lua, ctx: &WorldRef, state: &Rc<RefCell<Lifecycle>>) -> Result<()> {
    let modules = super::core_scripts::shipped();
    // An Actor VM sees the tree its root VM made; it only learns the code.
    let may_create = state.borrow().actor_id.is_none();
    let Some(core_gui) = world::instance_id(&world::ensure_client_service(lua, ctx, "CoreGui")?) else {
        return Ok(());
    };
    let child = |parent: &str, name: &str, class: &str| -> Result<Option<String>> {
        if let Some(existing) = find_named_child(ctx, parent, name) {
            return Ok(world::is_a(ctx, &existing, class).then_some(existing));
        }
        if !may_create {
            return Ok(None);
        }
        let value = world::create_instance(lua, ctx, class, None)?;
        let id = world::instance_id(&value).ok_or_else(|| err("could not create a CoreGui Instance"))?;
        world::set_property(lua, ctx, &id, "Name", json!(name))?;
        world::set_property(lua, ctx, &id, "Parent", json!({"$ref":parent}))?;
        Ok(Some(id))
    };
    let Some(roblox_gui) = child(&core_gui, "RobloxGui", "ScreenGui")? else {
        return Ok(());
    };
    child(&roblox_gui, "Modules", "Folder")?;
    install_core_gui_objects(lua, ctx, &core_gui, &roblox_gui, may_create)?;
    'modules: for module in modules.iter() {
        let mut parent = roblox_gui.clone();
        let mut names = module.path.split('/').peekable();
        while let Some(name) = names.next() {
            let class = if names.peek().is_some() { "Folder" } else { "ModuleScript" };
            match child(&parent, name, class)? {
                Some(id) => parent = id,
                None => continue 'modules,
            }
        }
        let mut guard = state.borrow_mut();
        guard.builtin_sources.insert(parent, module.item.clone());
        guard.bump_revision();
    }
    Ok(())
}

/// What the client's CoreScripts make in CoreGui as an experience starts (see
/// `core_gui_objects`), beside `RobloxGui.Modules`. An object that is already there under
/// its name is left as it is.
fn install_core_gui_objects(
    lua: &Lua,
    ctx: &WorldRef,
    core_gui: &str,
    roblox_gui: &str,
    may_create: bool,
) -> Result<()> {
    use super::core_gui_objects::{Parent, OBJECTS};
    if !may_create {
        return Ok(());
    }
    for object in OBJECTS {
        let parent = match object.parent {
            Parent::CoreGui => core_gui.to_owned(),
            Parent::RobloxGui => roblox_gui.to_owned(),
            Parent::TopLevel(name) => match find_named_child(ctx, core_gui, name) {
                Some(id) => id,
                None => continue,
            },
        };
        if find_named_child(ctx, &parent, object.name).is_some() {
            continue;
        }
        let value = world::create_internal_instance(lua, ctx, object.class, None)?;
        let id = world::instance_id(&value).ok_or_else(|| err("could not create a CoreGui Instance"))?;
        world::set_property(lua, ctx, &id, "Name", json!(object.name))?;
        for (key, value) in object.properties {
            world::set_property(lua, ctx, &id, key, value.json())?;
        }
        world::set_property(lua, ctx, &id, "Parent", json!({"$ref":parent}))?;
        if object.name == super::core_gui_objects::DIALOG_LAYER && matches!(object.parent, Parent::CoreGui) {
            ctx.borrow_mut().engine_dialog_layer = Some(id);
        }
    }
    Ok(())
}

fn find_named_child(ctx: &WorldRef, parent: &str, name: &str) -> Option<String> {
    world::children(ctx, parent).into_iter().find(|id| {
        ctx.borrow()
            .nodes
            .name_matches(id, name)
    })
}

fn map_clone_origins(
    ctx: &WorldRef,
    state: &mut Lifecycle,
    source: &str,
    clone: &str,
    depth: usize,
) {
    if depth > 128 {
        return;
    }
    state.origins.insert(clone.to_owned(), source.to_owned());
    state.bump_revision();
    let source_children = world::children(ctx, source);
    let clone_children = world::children(ctx, clone);
    for (a, b) in source_children.iter().zip(clone_children.iter()) {
        map_clone_origins(ctx, state, a, b, depth + 1);
    }
}

fn mirror_children(
    lua: &Lua,
    ctx: &WorldRef,
    state: &Rc<RefCell<Lifecycle>>,
    source: Option<String>,
    target: Option<String>,
    respect_archivable: bool,
) -> Result<()> {
    let (Some(source), Some(target)) = (source, target) else {
        return Ok(());
    };
    let children = world::children(ctx, &source);
    for child in children {
        let name = ctx
            .borrow()
            .nodes
            .header_name(&child)
            .map(std::borrow::Cow::into_owned)
            .unwrap_or_default();
        if find_named_child(ctx, &target, &name).is_some() {
            continue;
        }
        match world::clone_instance_tree(lua, ctx, &child, respect_archivable) {
            Ok(Value::UserData(clone)) => {
                let clone_value = Value::UserData(clone);
                let clone_id = world::instance_id(&clone_value)
                    .ok_or_else(|| err("cloned template is not an Instance"))?;
                world::set_property(lua, ctx, &clone_id, "Parent", json!({"$ref":target}))?;
                map_clone_origins(ctx, &mut state.borrow_mut(), &child, &clone_id, 0);
            }
            Ok(Value::Nil) => {}
            Ok(_) => return Err(err("Clone returned a non-Instance value")),
            Err(e) => {
                let mut guard = state.borrow_mut();
                guard.bootstrap_errors.push(format!("template {name}: {e}"));
                guard.invalidate_status();
            }
        }
    }
    Ok(())
}

fn install_builtins(
    lua: &Lua,
    ctx: &WorldRef,
    state: &Rc<RefCell<Lifecycle>>,
    target: &str,
) -> Result<()> {
    let entries = state.borrow().builtins.clone();
    // Places on Roblox's newer PlayerScripts layout (content PlayerScripts.rbxp)
    // carry the PlayerModule in StarterPlayer, started by its own RunContext
    // Client PlayerScriptsLoader; the server then installs no PlayerModule or
    // PlayerScriptsLoader into StarterPlayerScripts (InstallDefaultScripts).
    // Adding the classic pair as well ran two ControlModules and two cameras.
    let starter_player_module = {
        let starter_player = ctx.borrow().services.get("StarterPlayer").cloned();
        starter_player.is_some_and(|id| {
            find_named_child(ctx, &id, "PlayerModule")
                .is_some_and(|module| world::is_a(ctx, &module, "ModuleScript"))
        })
    };
    let mut overridden: HashSet<String> = world::children(ctx, target)
        .into_iter()
        .filter_map(|id| {
            ctx.borrow()
                .nodes
                .header_name(&id)
                .map(std::borrow::Cow::into_owned)
        })
        .collect();
    if starter_player_module {
        overridden.insert("PlayerModule".to_owned());
        overridden.insert("PlayerScriptsLoader".to_owned());
    }
    let mut created: HashMap<String, String> = HashMap::new();
    for entry in entries {
        let path: Vec<String> = entry["path"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap().to_owned())
            .collect();
        if overridden.contains(&path[0]) {
            // The server's default PlayerModule tree reaches StarterPlayerScripts
            // without bytecode for its stock modules (a real client has them built
            // in), so a copied stock module with no code runs the pinned builtin at
            // the same path. Forked modules that carry code keep it (MM2's
            // CameraModule). Adopt Me: PlayerScriptsLoader's require(PlayerModule)
            // failed with "Module code did not return exactly one value".
            let existing = path.iter().try_fold(target.to_owned(), |parent, name| {
                find_named_child(ctx, &parent, name)
            });
            if let Some(existing) = existing {
                let class = entry["class_name"].as_str().unwrap_or_default();
                if world::is_a(ctx, &existing, class)
                    && source_item(&state.borrow(), ctx, &existing).is_err()
                {
                    let mut guard = state.borrow_mut();
                    guard.builtin_sources.insert(existing, entry.clone());
                    guard.bump_revision();
                }
            }
            continue;
        }
        for index in 0..path.len() {
            let key = path[..=index].join("/");
            if created.contains_key(&key) {
                continue;
            }
            let parent = if index == 0 {
                target.to_owned()
            } else {
                created
                    .get(&path[..index].join("/"))
                    .cloned()
                    .ok_or_else(|| err("pinned builtin script parent is missing"))?
            };
            let class = if index + 1 == path.len() {
                entry["class_name"].as_str().unwrap()
            } else {
                "Folder"
            };
            let value = world::create_instance(lua, ctx, class, None)?;
            let id = world::instance_id(&value)
                .ok_or_else(|| err("could not create builtin script Instance"))?;
            world::set_property(lua, ctx, &id, "Name", json!(path[index]))?;
            world::set_property(lua, ctx, &id, "Parent", json!({"$ref":parent}))?;
            created.insert(key.clone(), id.clone());
            if index + 1 == path.len() {
                let mut guard = state.borrow_mut();
                guard.builtin_sources.insert(id, entry.clone());
                guard.bump_revision();
            }
        }
    }
    Ok(())
}

fn prepare_templates(lua: &Lua, ctx: &WorldRef, state: &Rc<RefCell<Lifecycle>>) -> Result<()> {
    if state.borrow().templates_ready || state.borrow().actor_id.is_some() {
        return Ok(());
    }
    // PlayerScripts exists as soon as the LocalPlayer does on a real client,
    // before ReplicatedFirst scripts run (they move things into it: the sUNC
    // game's poopydoopy/bleepbloop scripts); its StarterPlayerScripts copies
    // still arrive once the game has loaded.
    if !state.borrow().initial_ready {
        if let (Some(player), _) = local_player_and_character(ctx) {
            let has = world::children(ctx, &player)
                .into_iter()
                .any(|id| ctx.borrow().nodes.get(&id).is_some_and(|n| n.class_name == "PlayerScripts"));
            if !has {
                world::create_internal_node(lua, ctx, "PlayerScripts", Some(&player), Map::new())?;
            }
        }
        return Ok(());
    }
    let (player, character) = local_player_and_character(ctx);
    let Some(player) = player else {
        return Ok(());
    };
    let existing_player_scripts = world::children(ctx, &player).into_iter().find(|id| {
        ctx.borrow()
            .nodes
            .get(id)
            .is_some_and(|n| n.class_name == "PlayerScripts")
    });
    let player_scripts = match existing_player_scripts {
        Some(id) => Some(id),
        None => {
            let container = world::create_internal_node(
                lua,
                ctx,
                "PlayerScripts",
                Some(&player),
                Map::new(),
            )?;
            Some(world::instance_id(&container).ok_or_else(|| {
                err("engine PlayerScripts container was not created as an Instance")
            })?)
        }
    };
    let player_gui = world::children(ctx, &player).into_iter().find(|id| {
        ctx.borrow()
            .nodes
            .get(id)
            .is_some_and(|n| n.class_name == "PlayerGui")
    });
    let backpack = world::children(ctx, &player).into_iter().find(|id| {
        ctx.borrow()
            .nodes
            .get(id)
            .is_some_and(|n| n.class_name == "Backpack")
    });
    let (starter_player, starter_gui, starter_pack) = {
        let world = ctx.borrow();
        (
            world.services.get("StarterPlayer").cloned(),
            world.services.get("StarterGui").cloned(),
            world.services.get("StarterPack").cloned(),
        )
    };
    let starter_scripts = starter_player
        .as_ref()
        .and_then(|id| find_named_child(ctx, id, "StarterPlayerScripts"));
    let starter_character = starter_player
        .as_ref()
        .and_then(|id| find_named_child(ctx, id, "StarterCharacterScripts"));
    // StarterPlayerScripts is copied whole, Archivable or not: the server
    // installs the default PlayerModule and PlayerScriptsLoader there with
    // Archivable false and merges a game's forked modules into that tree.
    // Live MM2: its forked CameraModule (Archivable, with a ScriptGuid) sits
    // in the non-archivable PlayerModule and returns the CameraModule object,
    // which its MouseLockLoader indexes (`cameras.activeMouseLockController`).
    // Skipping non-archivable children replaced that tree with the pinned
    // builtin copy (whose CameraModule returns {}) and broke such games.
    mirror_children(lua, ctx, state, starter_scripts, player_scripts.clone(), false)?;
    // Roblox docs: StarterPlayerScripts is copied into PlayerScripts by the client when
    // the player joins, but StarterGui, StarterPack and StarterCharacterScripts are
    // copied when the character spawns, by the server, which replicates the copies.
    // For a Player the server sent, copying them here too made every ResetOnSpawn
    // ScreenGui appear twice in PlayerGui (seen live in NDS) and ran its LocalScripts
    // twice; a real client starts with an empty PlayerGui until the server fills it.
    let server_player = ctx.borrow().nodes.server_owned(&player) == Some(true);
    if !server_player {
        mirror_children(lua, ctx, state, starter_character, character, true)?;
        mirror_children(lua, ctx, state, starter_gui, player_gui, true)?;
        mirror_children(lua, ctx, state, starter_pack, backpack, true)?;
    }
    if let Some(target) = player_scripts {
        install_builtins(lua, ctx, state, &target)?;
    }
    state.borrow_mut().templates_ready = true;
    Ok(())
}

fn refresh_running_script_statuses(state: &mut Lifecycle) {
    let mut changed = false;
    for entry in state.scripts.values_mut() {
        if entry.active && entry.state == "running" {
            match entry.thread.as_ref().map(Thread::status) {
                Some(ThreadStatus::Finished) => {
                    entry.state = "completed".into();
                    changed = true;
                }
                Some(ThreadStatus::Error) => {
                    entry.state = "failed".into();
                    entry.error = Some("script task failed".into());
                    changed = true;
                }
                _ => {}
            }
        }
    }
    if changed {
        state.invalidate_status();
    }
}

/// Reconcile eligible local scripts after replication or a local instance change.
pub fn reconcile(lua: &Lua, ctx: &WorldRef) -> Result<Json> {
    let state = reconcile_scripts(lua, ctx)?;
    let status = state.borrow_mut().status_json_cached();
    Ok(status)
}

/// The early pass reconciles exactly the same state but has no consumer
/// for the potentially large status tree. The post-frame pass exports it.
pub(super) fn reconcile_only(lua: &Lua, ctx: &WorldRef) -> Result<()> {
    reconcile_scripts(lua, ctx).map(drop)
}

/// The in-process driver already owns its last successfully observed
/// status. Only a matching value can be omitted from an internal reply.
pub(super) fn reconcile_changed(
    lua: &Lua,
    ctx: &WorldRef,
    known: Option<&Json>,
) -> Result<Option<Json>> {
    let state = reconcile_scripts(lua, ctx)?;
    let mut state = state.borrow_mut();
    let current = state.status_ref();
    Ok((known != Some(current)).then(|| current.clone()))
}

fn reconcile_scripts(lua: &Lua, ctx: &WorldRef) -> Result<Rc<RefCell<Lifecycle>>> {
    let state = lua
        .app_data_ref::<Rc<RefCell<Lifecycle>>>()
        .ok_or_else(|| err("script lifecycle is not installed"))?
        .clone();
    let (can_fast_path, snapshot_ready) = {
        let world = ctx.borrow();
        let snapshot_ready = world
            .snapshot
            .get("initial_replication_complete")
            .and_then(Json::as_bool);
        let guard = state.borrow();
        let effective_ready = snapshot_ready.unwrap_or(guard.initial_ready);
        let player_str = current_local_player_str(&world);
        let needs_templates = effective_ready
            && !guard.templates_ready
            && guard.actor_id.is_none()
            && player_str.is_some();
        let fast = !needs_templates
            && guard.reconcile_stamp.as_ref().is_some_and(|stamp| {
                stamp.world_ptr == Rc::as_ptr(ctx) as usize
                    && (guard.actor_id.is_none()
                        || (stamp.sequence == world.sequence
                            && stamp.joint_topology_revision == world.joint_topology_revision
                            && stamp.node_count == world.nodes.len()))
                    && stamp.actor_runnable_revision == world.actor_runnable_revision
                    && stamp.script_count == world.nodes.class_count(RECONCILED_CLASSES)
                    && stamp.catalog_gen_ptr
                        == Arc::as_ptr(&world.script_catalog_generation) as usize
                    && stamp.lifecycle_revision == guard.lifecycle_revision
                    && stamp.initial_ready == effective_ready
                    && stamp.replicated_first_ready == replicated_first_ready(&world)
                    && stamp.templates_ready == guard.templates_ready
                    && stamp.actor_id == guard.actor_id
                    && stamp.local_player.as_deref() == player_str
                    && stamp.character == current_character_for_player(&world, player_str)
            });
        (fast, snapshot_ready)
    };
    if can_fast_path {
        refresh_running_script_statuses(&mut state.borrow_mut());
        return Ok(state);
    }

    if let Some(ready) = snapshot_ready {
        let mut guard = state.borrow_mut();
        if guard.initial_ready != ready {
            guard.initial_ready = ready;
        }
    }
    prepare_templates(lua, ctx, &state)?;
    {
        let world = ctx.borrow();
        let mut guard = state.borrow_mut();
        #[cfg(test)]
        {
            guard.reconcile_scan_count = guard.reconcile_scan_count.saturating_add(1);
        }
        if !guard.compiled_script_closures.is_empty() {
            // A script whose main body has finished no longer holds its main
            // function on Roblox, so the collector frees it; keeping it cached
            // left it visible to getgc/filtergc (sUNC's NaN-constant filtergc
            // found a finished ReplicatedStorage script's chunk).
            let finished: HashSet<String> = guard
                .scripts
                .iter()
                .filter(|(_, e)| {
                    e.thread.as_ref().is_some_and(|t| {
                        matches!(t.status(), ThreadStatus::Finished | ThreadStatus::Error)
                    })
                })
                .map(|(id, _)| id.clone())
                .collect();
            guard.compiled_script_closures.retain(|id, _| {
                world.nodes.is_live(id)
                    && !finished.contains(id)
                    && matches!(
                        world.nodes.class_name(id),
                        Some("Script" | "LocalScript" | "ModuleScript")
                    )
            });
        }
    }
    let (player, character) = local_player_and_character(ctx);
    let actor = state.borrow().actor_id.clone();
    let has_any_scripts = {
        let world = ctx.borrow();
        !state.borrow().scripts.is_empty()
            || world.nodes.first_live_id_of_class("LocalScript").is_some()
            || world.nodes.first_live_id_of_class("Script").is_some()
    };
    if has_any_scripts {
        // Same table-ordered IDs as a matching_class scan, cached between pumps.
        // The node map keeps each class's ids current, so no world scan per pump (the
        // ordered list was rebuilt whenever a script was created). Scripts that
        // become ready together start in world order, as on Roblox: Bee Swarm's
        // ControlScript must set MasterControl.ControlState before the later
        // ClientSessionInit disables it.
        let mut script_ids: Vec<String> = ctx.borrow().nodes.class_ids_unordered(&["Script", "LocalScript"]);
        world::sort_in_world_order(ctx, &mut script_ids);
        let mut ancestors = AncestorMemo::default();
        // Scripts destroyed or disabled in this pass.
        let mut ended_scripts: Vec<String> = Vec::new();
        for id in script_ids {
            let (should_run, keep_running, reason, disabled, actor_gone) = {
                let world = ctx.borrow();
                // Roblox ends a script with the Actor it started under: the
                // sUNC game's ALIVE.NopeFaker moves itself out of its Actor
                // (Parent = nil), destroys the Actor and then reports on a
                // remote every second; on a real client it never reports,
                // while scripts that only set their Parent to nil keep running.
                let actor_gone = state
                    .borrow()
                    .scripts
                    .get(&id)
                    .filter(|entry| entry.active)
                    .and_then(|entry| entry.start_actor.as_deref())
                    .is_some_and(|actor_id| {
                        world.nodes.with_node(actor_id, |node| node.destroyed).unwrap_or(true)
                    });
                // A real client starts client scripts once the game has loaded,
                // except those in ReplicatedFirst: they start as soon as
                // ReplicatedFirst has finished replicating (the client's script
                // start check reads ReplicatedFirst's IsFinishedReplicating flag
                // for them), so loading screens run while the world loads.
                let initial_ready = state.borrow().initial_ready
                    || (replicated_first_ready(&world) && in_replicated_first(&world, &id));
                let (eligible_flag, reason) = eligible_in(
                    &world,
                    actor.as_deref(),
                    &id,
                    player.as_deref(),
                    character.as_deref(),
                    &mut ancestors,
                );
                let disabled = world
                    .nodes
                    .with_node(&id, |n| {
                        n.destroyed
                            || property(n, "Disabled").and_then(|v| v.as_bool()) == Some(true)
                            || property(n, "Enabled").and_then(|v| v.as_bool()) == Some(false)
                    })
                    .unwrap_or(true);
                (
                    eligible_flag && initial_ready,
                    // The load gate only delays starts: a ReplicatedFirst script
                    // already running keeps running if it moves before the game
                    // has loaded. A running script that sets its own Parent to
                    // nil keeps running too, as on Roblox (only Destroy or
                    // disabling stops it); the sUNC game's looping
                    // `script.Parent = nil` scripts rely on it.
                    // Moving into an Actor or any other place doesn't stop it
                    // either (the sUNC game's "Wow?" script hops through a new
                    // Actor and back).
                    // Only when the script itself has no parent: a script
                    // inside a removed model (a character's Animate) stops.
                    eligible_flag
                        || (reason == "outside_game" && world.nodes.parent(&id).flatten().is_none()),
                    if initial_ready {
                        reason
                    } else {
                        "initial_replication_incomplete"
                    },
                    disabled,
                    actor_gone,
                )
            };
            let (active, self_destroy_continuation) = {
                let guard = state.borrow();
                (
                    guard.scripts.get(&id).is_some_and(|e| e.active),
                    guard.self_destroyed.contains(&id),
                )
            };
            // The Actor's end reaches the thread that destroyed it too.
            if active && (actor_gone || ((!keep_running || disabled) && !self_destroy_continuation)) {
                if let Some(thread) = state
                    .borrow()
                    .scripts
                    .get(&id)
                    .and_then(|e| e.thread.clone())
                {
                    cancel_thread(lua, &thread)?;
                }
                if disabled || actor_gone {
                    ended_scripts.push(id.clone());
                }
                let mut guard = state.borrow_mut();
                if actor_gone {
                    guard.self_destroyed.remove(&id);
                }
                if let Some(entry) = guard.scripts.get_mut(&id) {
                    entry.active = false;
                    entry.thread = None;
                    entry.state = "stopped".into();
                    entry.error = Some(if disabled {
                        "disabled".into()
                    } else if actor_gone {
                        "actor destroyed".into()
                    } else {
                        reason.into()
                    });
                }
                guard.invalidate_status();
            }
            let already_active = state.borrow().scripts.get(&id).is_some_and(|e| e.active);
            if should_run && !disabled && !already_active {
                let instance = world::instance(lua, ctx, &id)?;
                match compile_for_instance(lua, ctx, &id, instance, &state) {
                    Ok((function, environment)) => {
                        let thread = scheduler::enqueue_owned_shared(
                            lua,
                            function,
                            MultiValue::new(),
                            Arc::from(format!("script:{id}")),
                        )?;
                        // On Roblox the script's thread uses the script
                        // environment as its globals: getfenv(0) and
                        // getfenv(print) return it (and deoptimize it), and
                        // coroutines it creates inherit it.
                        super::source_helpers::set_thread_environment(
                            lua,
                            &thread,
                            environment.clone(),
                        )?;
                        let key = lua.create_registry_value(environment)?;
                        let start_actor = nearest_actor(&ctx.borrow(), &id);
                        let mut guard = state.borrow_mut();
                        guard.scripts.insert(
                            id.clone(),
                            ScriptEntry {
                                id: id.clone(),
                                thread: Some(thread),
                                environment: key,
                                state: "running".into(),
                                error: None,
                                active: true,
                                start_actor,
                            },
                        );
                        guard.invalidate_status();
                    }
                    Err(error) => {
                        let mut text = error.to_string();
                        let mut unavailable = text.contains("code_unavailable")
                            || text.contains("code unavailable")
                            || text.contains("verification_pending");
                        // A script the server sent without any code fails to
                        // load on a real client, once: the console gets one
                        // MessageError that is just the chunk name (the
                        // script's full name), with no stack, and the script
                        // isn't tried again. The sUNC game has five such
                        // LocalScripts (ReplicatedFirst.bleepbloop."///Inform
                        // Me pls////" and others); every MacSploit capture
                        // (7 Dec) logs exactly those five names, and they are
                        // exactly the scripts Rove received no code for.
                        let mut load_failure = None;
                        if text.contains("code_unavailable")
                            && arrived_without_code(&state.borrow(), ctx, &id)
                        {
                            let chunk_name = {
                                let world = ctx.borrow();
                                format!("={}", world::instance_full_name(&world, &id)?)
                            };
                            let message = super::source_helpers::chunk_id(&chunk_name);
                            text = message.clone();
                            unavailable = false;
                            load_failure = Some(message);
                        }
                        let classification = if unavailable { "blocked" } else { "failed" };
                        let env_key = lua.create_registry_value(lua.create_table()?)?;
                        let mut guard = state.borrow_mut();
                        guard.scripts.insert(
                            id.clone(),
                            ScriptEntry {
                                id: id.clone(),
                                thread: None,
                                environment: env_key,
                                state: classification.into(),
                                error: Some(text),
                                active: !unavailable,
                                start_actor: None,
                            },
                        );
                        guard.invalidate_status();
                        drop(guard);
                        if let Some(message) = load_failure {
                            super::source_helpers::log_load_error(lua, &message)?;
                        }
                    }
                }
            }
        }
        if !ended_scripts.is_empty() {
            // Destroyed or disabled: as on Roblox, every thread such a script
            // started and every connection it made end with it, so its
            // handlers stop firing (and no longer index the destroyed
            // character they were written for).
            scheduler::destroy_script_owners(lua, &ended_scripts)?;
            let owners = ended_scripts.iter().map(|id| format!("script:{id}")).collect();
            super::signals::disconnect_script_connections(lua, &owners)?;
        }
    }
    {
        let world = ctx.borrow();
        let final_player = current_local_player_str(&world).map(str::to_owned);
        let final_character = current_character_for_player(&world, final_player.as_deref());
        let mut guard = state.borrow_mut();
        refresh_running_script_statuses(&mut guard);
        guard.reconcile_stamp = Some(ReconcileStamp {
            world_ptr: Rc::as_ptr(ctx) as usize,
            sequence: world.sequence,
            actor_runnable_revision: world.actor_runnable_revision,
            joint_topology_revision: world.joint_topology_revision,
            node_count: world.nodes.len(),
            script_count: world.nodes.class_count(RECONCILED_CLASSES),
            catalog_gen_ptr: Arc::as_ptr(&world.script_catalog_generation) as usize,
            lifecycle_revision: guard.lifecycle_revision,
            initial_ready: guard.initial_ready,
            replicated_first_ready: replicated_first_ready(&world),
            templates_ready: guard.templates_ready,
            actor_id: guard.actor_id.clone(),
            local_player: final_player,
            character: final_character,
        });
    }
    Ok(state)
}

/// Validate a catalog (whole or change-only) and apply it to this VM's world.
/// Session deltas are already applied by `World::apply_delta`; those calls
/// only need `catalog_changed`.
pub fn update_sources(lua: &Lua, delta: &Json) -> Result<()> {
    if delta.get("script_sources").is_none()
        && (delta.get("actions").is_some() || delta.get("sequence").is_some())
    {
        return Ok(());
    }
    let value = delta.get("script_sources").unwrap_or(delta);
    let state = lua
        .app_data_ref::<Rc<RefCell<Lifecycle>>>()
        .ok_or_else(|| err("script lifecycle is not installed"))?
        .clone();
    let world = state.borrow().world.as_ref().and_then(Weak::upgrade);
    match world {
        Some(world) => {
            let mut catalog = world.borrow().script_catalog.clone();
            apply_catalog_update(&mut catalog, value)?;
            world.borrow_mut().script_catalog = catalog;
        }
        None => {
            let mut scratch: world::ScriptCatalog = Arc::new(HashMap::new());
            apply_catalog_update(&mut scratch, value)?;
        }
    }
    state.borrow_mut().bump_revision();
    Ok(())
}

/// The world's catalog changed (a session delta or Actor sync): scripts
/// waiting for code get another look on the next reconcile.
pub fn catalog_changed(lua: &Lua) {
    if let Some(state) = lua.app_data_ref::<Rc<RefCell<Lifecycle>>>().map(|s| s.clone()) {
        state.borrow_mut().bump_revision();
    }
}

#[cfg(test)]
mod reconcile_fast_path_tests {
    use super::*;
    use crate::rust_host::{scheduler, world::World};

    #[test]
    fn reconcile_fast_path_skips_world_scans_until_script_topology_or_state_changes() {
        let mut nodes = vec![
            json!({"id":"game","class_name":"DataModel","name":"game","server_owned":true}),
            json!({"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","server_owned":true}),
            json!({"id":"rf","class_name":"ReplicatedFirst","name":"ReplicatedFirst","parent":"game","server_owned":true}),
            json!({"id":"ls","class_name":"LocalScript","name":"Boot","parent":"rf","server_owned":true}),
            json!({"id":"extra","class_name":"LocalScript","name":"Extra","parent":"rf","server_owned":true,"properties":{"Disabled":true}}),
        ];
        for i in 0..250 {
            nodes.push(json!({"id":format!("p{i}"),"class_name":"Part","name":"Part","parent":"ws","properties":{"Anchored":true}}));
        }
        let snapshot = json!({
            "version": 1,
            "sequence": 1,
            "initial_replication_complete": true,
            "nodes": nodes,
            "script_sources": {
                "ls": {"source": "_G.boot_runs = (_G.boot_runs or 0) + 1"},
                "extra": {"source": "_G.extra_runs = (_G.extra_runs or 0) + 1"}
            }
        });
        let world = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
        let lua = Lua::new();
        super::super::integrity::install(&lua).unwrap();
        let sched = Rc::new(RefCell::new(scheduler::Scheduler::new()));
        scheduler::install(&lua, &sched).unwrap();
        super::super::world::install(&lua, &world).unwrap();
        super::super::source_helpers::install(&lua, &world).unwrap();
        install(&lua, &world).unwrap();

        reconcile_only(&lua, &world).unwrap();
        let lifecycle = lua.app_data_ref::<Rc<RefCell<Lifecycle>>>().unwrap().clone();
        assert!(lifecycle.borrow().cached_status.is_none());
        let status = reconcile(&lua, &world).unwrap();
        assert_eq!(status["running"], 1);
        assert_eq!(reconcile_changed(&lua, &world, Some(&status)).unwrap(), None);
        assert_eq!(reconcile_changed(&lua, &world, None).unwrap().as_ref(), Some(&status));
        assert_eq!(lifecycle.borrow().reconcile_scan_count, 1);

        // Repeated idle frames must hit the fast path without rescanning world nodes,
        // while still transitioning finished script coroutines to `completed`.
        scheduler::step(
            &lua,
            &sched,
            std::time::Instant::now(),
            std::time::Duration::from_millis(20),
        );
        reconcile_only(&lua, &world).unwrap();
        assert!(lifecycle.borrow().cached_status.is_none());
        let finished = reconcile_changed(&lua, &world, Some(&status)).unwrap().unwrap();
        assert_eq!(finished["completed"], 1);
        assert_eq!(reconcile_changed(&lua, &world, Some(&finished)).unwrap(), None);
        for _ in 0..32 {
            let s = reconcile(&lua, &world).unwrap();
            assert_eq!(s["completed"], 1);
        }
        assert_eq!(
            lifecycle.borrow().reconcile_scan_count,
            1,
            "unchanged world must skip script reconciliation scans"
        );

        // Enabling the disabled script bumps actor_runnable_revision and starts it.
        world::set_property(&lua, &world, "extra", "Disabled", json!(false)).unwrap();
        let status = reconcile(&lua, &world).unwrap();
        assert_eq!(status["running"], 1);
        assert_eq!(status["completed"], 1);
        assert_eq!(lifecycle.borrow().reconcile_scan_count, 2);

        for _ in 0..16 {
            reconcile(&lua, &world).unwrap();
        }
        assert_eq!(lifecycle.borrow().reconcile_scan_count, 2);

        // Received batches of unrelated instances keep the fast path; scripts and what
        // holds them still reconcile.
        let mut sequence = world.borrow().sequence;
        let mut receive = |actions: Json| {
            let mut actions = actions;
            for action in actions.as_array_mut().unwrap() {
                sequence += 1;
                action["sequence"] = json!(sequence);
            }
            world
                .borrow_mut()
                .apply_delta(&json!({"version":1,"delta":true,"sequence":sequence,"actions":actions}), None)
                .unwrap();
            reconcile(&lua, &world).unwrap();
            lifecycle.borrow().reconcile_scan_count
        };
        assert_eq!(receive(json!([{"kind":"create","node":{"id":"p_new","class_name":"Part","name":"Part","parent":"ws"}}])), 2);
        assert_eq!(receive(json!([{"kind":"remove","id":"p0"}])), 2);
        assert_eq!(receive(json!([{"kind":"set","id":"p1","fields":{"Parent":{"$ref":"rf"}}}])), 2);
        assert_eq!(receive(json!([{"kind":"create","node":{"id":"holder","class_name":"Folder","name":"Holder","parent":"ws"}}])), 2);
        // The script moves out of ReplicatedFirst, then what now holds it moves back.
        assert_eq!(receive(json!([{"kind":"set","id":"extra","fields":{"Parent":{"$ref":"holder"}}}])), 3);
        assert_eq!(receive(json!([{"kind":"set","id":"holder","fields":{"Parent":{"$ref":"rf"}}}])), 4);
        // Removing what holds a script reconciles too.
        assert_eq!(receive(json!([{"kind":"remove","id":"holder"}])), 5);
    }

    /// The real client starts ReplicatedFirst's client scripts once
    /// ReplicatedFirst has replicated (tag 12), and every other client script
    /// only when the game has loaded (tag 13), when game.Loaded fires.
    #[test]
    fn replicated_first_scripts_start_before_the_game_has_loaded() {
        let snapshot = json!({
            "version": 1,
            "sequence": 1,
            "initial_replication_complete": false,
            "local_player": "player",
            "nodes": [
                {"id":"game","class_name":"DataModel","name":"game","server_owned":true},
                {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","server_owned":true},
                {"id":"players","class_name":"Players","name":"Players","parent":"game","server_owned":true},
                {"id":"player","class_name":"Player","name":"Tester","parent":"players"},
                {"id":"rf","class_name":"ReplicatedFirst","name":"ReplicatedFirst","parent":"game","server_owned":true},
                {"id":"loading","class_name":"LocalScript","name":"Loading","parent":"rf","server_owned":true},
                {"id":"inner","class_name":"Folder","name":"Inner","parent":"rf","server_owned":true},
                {"id":"client","class_name":"Script","name":"ClientRun","parent":"inner","server_owned":true,
                    "properties":{"RunContext":2}},
                {"id":"pg","class_name":"PlayerGui","name":"PlayerGui","parent":"player"},
                {"id":"hud","class_name":"LocalScript","name":"Hud","parent":"pg","server_owned":true}
            ],
            "script_sources": {
                "loading": {"source": "game.Loaded:Wait()"},
                "client": {"source": "local x = 1"},
                "hud": {"source": "local y = 2"}
            }
        });
        let world = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
        let lua = Lua::new();
        super::super::integrity::install(&lua).unwrap();
        let sched = Rc::new(RefCell::new(scheduler::Scheduler::new()));
        scheduler::install(&lua, &sched).unwrap();
        super::super::world::install(&lua, &world).unwrap();
        super::super::source_helpers::install(&lua, &world).unwrap();
        install(&lua, &world).unwrap();
        let mut sequence = 1;
        // Apply a receipt with these load fields, run the scheduler, and report
        // each script's state.
        let mut receive = |extra: Json| -> HashMap<String, String> {
            sequence += 1;
            let mut delta = json!({"version":1,"delta":true,"sequence":sequence,"actions":[]});
            for (key, value) in extra.as_object().unwrap() {
                delta[key] = value.clone();
            }
            world::apply_delta_with_lua(&lua, &world, &delta, None).unwrap();
            reconcile(&lua, &world).unwrap();
            scheduler::step(&lua, &sched, std::time::Instant::now(), std::time::Duration::from_millis(20));
            let status = reconcile(&lua, &world).unwrap();
            status["details"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| (row["id"].as_str().unwrap().to_owned(), row["state"].as_str().unwrap().to_owned()))
                .collect()
        };

        assert!(receive(json!({})).is_empty(), "nothing starts before ReplicatedFirst has replicated");

        let early = receive(json!({"replicated_first_complete": true}));
        assert_eq!(early.get("loading").map(String::as_str), Some("running"), "{early:?}");
        assert_eq!(early.get("client").map(String::as_str), Some("completed"), "{early:?}");
        assert!(!early.contains_key("hud"), "{early:?}");

        let loaded = receive(json!({"initial_replication_complete": true}));
        assert_eq!(loaded.get("loading").map(String::as_str), Some("completed"), "game.Loaded fired: {loaded:?}");
        assert_eq!(loaded.get("hud").map(String::as_str), Some("completed"), "{loaded:?}");
        assert_eq!(loaded.get("client").map(String::as_str), Some("completed"), "{loaded:?}");
    }
}

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "script_closure_tests.rs"]
mod script_closure_tests;

#[cfg(test)]
#[path = "lifecycle_shared_tests.rs"]
mod lifecycle_shared_tests;

#[cfg(test)]
#[path = "lifecycle_legacy_tests.rs"]
mod lifecycle_legacy_tests;

/// Whether a chunk name is one of Rove's own Luau chunks, which stand in for
/// native code: the "=[C]" glue (require's own among them), mlua's "=__mlua_"
/// helpers, "=rove-" chunks and Luau loaded unnamed (named after its Rust
/// source line). The same rule as the VM's (rove_host_chunk, vendor/luau ldo.cpp).
fn host_chunk(source: &[u8]) -> bool {
    source == b"=[C]"
        || source.starts_with(b"=__mlua_")
        || source.starts_with(b"=rove-")
        || (source.starts_with(b"@") && source.windows(4).any(|part| part == b".rs:"))
}

/// The requiring script of a require by string: the `script` global of the
/// function that called require. Roblox resolves "./", "../" and "@self" from
/// the script that contains the require call, so a module's function that
/// requires its sibling resolves from that module even when another module or
/// script calls it (Fisch's SimpleFetchQuests.lib requires "../fishing/mutations"
/// inside functions its callers run). That is the nearest Luau function on the
/// stack: native frames (pcall, the require closure) and the host's own Luau
/// glue are passed over, as Luau's require passes over C frames. Its
/// environment comes from lua_getfenv, which leaves it a safe environment
/// (getfenv deoptimizes the one it returns), and `script` is read raw from it
/// or from the tables its __index chain names, never through a metamethod.
/// Nil when there is no such function or it has no `script`.
fn requiring_script(lua: &Lua) -> Result<Value> {
    use mlua::ffi;
    unsafe {
        lua.exec_raw::<Value>((), |state| {
            let base = ffi::lua_gettop(state);
            let mut found = false;
            // Level 0 is this protected call, 1 the begin callback, 2 the glue.
            for level in 0..64 {
                let mut info: ffi::lua_Debug = std::mem::zeroed();
                if ffi::lua_getinfo(state, level, c"sf".as_ptr(), &mut info) == 0 {
                    break;
                }
                let native = info.what.is_null() || std::ffi::CStr::from_ptr(info.what).to_bytes() == b"C";
                let host = !info.source.is_null() && host_chunk(std::ffi::CStr::from_ptr(info.source).to_bytes());
                if native || host {
                    ffi::lua_settop(state, base);
                    continue;
                }
                ffi::lua_getfenv(state, -1);
                ffi::lua_remove(state, -2);
                // A script that runs under a proxy environment
                // (setmetatable({}, {__index = getfenv()})) still finds its own.
                for _ in 0..8 {
                    if ffi::lua_type(state, -1) != ffi::LUA_TTABLE {
                        break;
                    }
                    if ffi::lua_rawgetfield(state, -1, c"script".as_ptr()) != ffi::LUA_TNIL {
                        found = true;
                        break;
                    }
                    ffi::lua_settop(state, -2);
                    if ffi::lua_getmetatable(state, -1) == 0 {
                        break;
                    }
                    ffi::lua_rawgetfield(state, -1, c"__index".as_ptr());
                    // Keep only the __index value: [table, metatable, __index].
                    ffi::lua_remove(state, -2);
                    ffi::lua_remove(state, -2);
                }
                break;
            }
            if found {
                ffi::lua_insert(state, base + 1);
                ffi::lua_settop(state, base + 1);
            } else {
                ffi::lua_settop(state, base);
                ffi::lua_pushnil(state);
            }
        })
    }
}

/// Roblox's require by string: the path is read from the requiring script (`from`, the
/// `script` of the function that called require, else the running thread's script).
/// "./" starts at the script's parent, "../" at its grandparent, "@self" at the script
/// itself and "@game" at the DataModel; each further component is a child name, or ".."
/// for the parent. Brookhaven's framework and its ripple package require siblings this way.
fn resolve_require_path(lua: &Lua, ctx: &WorldRef, path: &str, from: &Value) -> Result<Value> {
    let fail = |why: String| err(format!("error requiring \"{path}\": {why}"));
    // Executed code's nil-parented LocalScript (its `script`) is never a game
    // module's requiring script.
    let executor_script = lua
        .named_registry_value::<Value>(super::source_helpers::EXECUTOR_SCRIPT_KEY)
        .ok()
        .and_then(|script| world::instance_id(&script));
    let script = world::instance_id(from)
        .filter(|_| world::instance_belongs_to(from, ctx))
        .filter(|id| executor_script.as_deref() != Some(id.as_str()))
        .or_else(|| {
            super::script_threads::script_for_thread(lua, &lua.current_thread())
                .as_ref()
                .and_then(world::instance_id)
        });
    let parent_of = |id: &str| ctx.borrow().nodes.parent(id).flatten();
    let mut parts = path.split('/');
    let first = parts.next().unwrap_or_default();
    let mut current = match first {
        "@game" => world::preferred_game(&ctx.borrow()),
        "@self" | "." | ".." => {
            let script = script.ok_or_else(|| fail("could not get the requiring script".into()))?;
            match first {
                "@self" => Some(script),
                "." => parent_of(&script),
                _ => parent_of(&script).and_then(|p| parent_of(&p)),
            }
        }
        alias => return Err(fail(format!("@{} is not a valid alias", alias.trim_start_matches('@')))),
    };
    for part in parts {
        let Some(at) = current.take() else { break };
        current = match part {
            "" | "." => Some(at),
            ".." => parent_of(&at),
            name => {
                let child = ctx.borrow().first_child_named(&at, name);
                match child {
                    Some(child) => Some(child),
                    None => return Err(fail(format!("could not resolve child component \"{name}\""))),
                }
            }
        };
    }
    let target = current.ok_or_else(|| fail("could not resolve the path".into()))?;
    world::instance(lua, ctx, &target)
}
