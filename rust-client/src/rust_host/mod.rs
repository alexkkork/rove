//! the rust-owned engine and host around the official luau vm.
//! rust-host is the default; the old host is an explicit comparison build.

pub use rove_runtime_sys::mlua as lua_api;

pub mod actor_io;
mod utf8_ext;
mod purchase_prompts;
mod smooth_damp;
mod avatar;
mod avatar_collision;
#[cfg(test)]
mod stream_prefetch_tests;
pub mod actor_shadow;
mod actor_movement;
pub mod actors;
pub(crate) mod arg_cast;
pub(crate) mod method_params;
mod loggers;
pub(crate) mod attribute_events;
mod audio_attenuation;
mod authored_budget;
mod binary_model;
pub mod bindables;
mod custom_events;
mod callback_members;
mod encoding_service;
pub(crate) mod property_events;
pub mod camera;
pub mod capture_host;
pub mod rating_host;
pub mod client_data;
pub mod cframe;
mod fast_paths;
pub(crate) mod client_0751;
pub(crate) mod client_replication;
pub mod closures;
pub(crate) mod collection_events;
mod color3_ctors;
mod compat_members;
mod core_gui_objects;
mod core_scripts;
pub(crate) mod ctor_args;
pub(crate) mod curves;
mod decompile_binding;
pub mod drawing;
mod editable;
mod visual_effects;
pub mod enums;
pub mod errors;
pub(crate) mod frame_phases;
pub mod geometry;
pub mod gui;
pub(crate) mod hierarchy_events;
pub mod host_io_bindings;
pub(crate) mod humanoid_health;
pub(crate) mod humanoid_state;
mod instance_place;
mod seats;
mod engine_methods;
pub mod idle;
pub mod input;
pub mod input_actions;
/// Mouse input at screen points: GUI hit testing and the real client's event order (features wave A).
pub mod input_screen;
pub mod instance_cache;
pub mod instance_helpers;
pub mod integrity;
pub mod interactions;
pub(crate) mod joint_graph;
pub mod lifecycle;
/// Native requests of the app's live control (`live_<group>_<verb>`, features wave A).
pub mod live;
pub mod live_chat;
/// Native `live_explore_<verb>` requests: the game explorer (features wave C).
pub mod live_explore;
pub mod live_input;
/// Native `live_scene_<verb>` requests: the 3D view's scene stream (features wave C).
pub mod live_scene;
#[cfg(test)]
mod live_scene_tests;
pub mod live_world;
#[cfg(test)]
mod live_input_tests;
#[cfg(test)]
mod live_world_tests;
mod material_history;
mod material_service;
mod method_security;
pub mod misc_values;
mod scoped_user;
pub mod movement;
pub mod numeric;
pub mod pathfinding;
mod terrain_runs;
pub mod playback;
pub(crate) mod player_lifecycle;
pub(crate) mod program_context;
pub mod remotes;
pub mod render_steps;
pub mod scheduler;
pub mod script_threads;
pub mod sequences;
mod signal_lib;
pub mod service_requests;
pub mod text_chat;
pub mod services;
pub(crate) use material_service::fields::{override_default, override_field};
mod assembly_history;
pub mod session;
pub(crate) mod gc_pacing;
pub mod shared_tables;
pub mod signals;
pub(crate) mod immediate_signals;
pub(crate) mod removal_view;
pub(crate) mod event_pins;
pub mod source_helpers;
mod runtime_identity;
mod script_bytes;
mod derived_reads;
mod reflected_signals;
mod reflection;
pub(crate) mod write_rules;
#[cfg(test)]
mod write_rules_tests;
mod saved_properties;
mod emotes;
mod audio_wiring;
pub mod standalone;
pub(crate) mod styling;
pub mod temporal;
pub mod value_types;
pub mod values;
pub mod property_map;
mod clone_cache;
pub mod record_base;
pub mod small_map;
pub mod override_map;
pub mod world;
pub(crate) mod web_lookup;
pub(crate) mod world_aliases;
mod wrap_preview;

pub fn install_bindings(lua: &mlua::Lua, ctx: &world::WorldRef) -> mlua::Result<()> {
    gc_pacing::configure(lua);
    runtime_identity::install(lua, ctx)?;
    errors::install(lua)?;
    integrity::install(lua)?;
    enums::install(lua)?;
    enums::warm_api_tables();
    numeric::install(lua)?;
    cframe::install(lua)?;
    closures::install(lua)?;
    frame_phases::install(lua)?;
    value_types::install(lua)?;
    sequences::install(lua)?;
    temporal::install(lua)?;
    signals::install(lua, ctx)?;
    idle::install(lua, ctx)?;
    world::install(lua, ctx)?;
    frame_phases::install_world(ctx);
    curves::install(lua, ctx)?;
    bindables::install(lua, ctx)?;
    callback_members::install(lua, ctx)?;
    misc_values::install(lua, ctx)?;
    scoped_user::install(lua, ctx)?;
    geometry::install(lua, ctx)?;
    movement::install(lua, ctx)?;
    joint_graph::install(ctx);
    input::install(lua, ctx)?;
    render_steps::install(lua, ctx)?;
    input_actions::install(lua, ctx)?;
    gui::install(lua, ctx)?;
    camera::install(lua, ctx)?;
    drawing::install(lua, ctx)?;
    playback::install(lua, ctx)?;
    services::install(lua, ctx)?;
    editable::install(ctx);
    client_0751::install(lua, ctx)?;
    compat_members::install(ctx);
    pathfinding::install(lua, ctx)?;
    service_requests::install(lua, ctx)?;
    source_helpers::install(lua, ctx)?;
    signal_lib::install(lua)?;
    decompile_binding::install(lua, ctx)?;
    host_io_bindings::install(lua, ctx)?;
    remotes::install(lua, ctx)?;
    instance_helpers::install(lua, ctx)?;
    interactions::install(lua, ctx)?;
    reflected_signals::install(lua, ctx)?;
    purchase_prompts::install(lua, ctx)?;
    styling::install(lua, ctx)?;
    text_chat::install(lua, ctx)?;
    reflection::install(lua, ctx)?;
    encoding_service::install(ctx);
    saved_properties::install_accessories(ctx);
    emotes::install(ctx);
    avatar::install(ctx);
    audio_attenuation::install(ctx);
    audio_wiring::install(ctx);
    engine_methods::install(ctx);
    shared_tables::install(lua, ctx, shared_tables::SharedTableRegistry::default())?;
    lifecycle::install(lua, ctx)?;
    script_bytes::install(lua, ctx)?;
    derived_reads::install(ctx);
    script_threads::install(lua)?;
    utf8_ext::install(lua)?;
    // Roblox's deprecated global spellings, still present there: Game,
    // Workspace, Wait, Delay, Spawn, ypcall, elapsedTime and ElapsedTime.
    // The API dump tables behind Roblox's member and type checks load once
    // per process; do it here rather than inside a script's time budget.
    let _ = (
        enums::api_known(),
        enums::api_property_type("Part", "Size"),
        enums::api_class_is_service("Workspace"),
    );
    install_legacy_globals(lua)?;
    // Roblox locks the string metatable: getmetatable("") is
    // "The metatable is locked" (indexing strings still works).
    if let Ok(Some(mt)) = lua
        .load("return getmetatable('')").set_name("=[C]")
        .eval::<Option<mlua::Table>>()
    {
        let readonly = mt.is_readonly();
        mt.set_readonly(false);
        mt.raw_set("__metatable", "The metatable is locked")?;
        mt.set_readonly(readonly);
    }
    // Built-ins that Rove writes in Luau (task.wait, wait, spawn, delay,
    // require) become named C closures: debug.info showed their Rust source
    // path and line where Roblox reports "[C]", -1 and the name.
    let globals = lua.globals();
    if let Ok(task) = globals.get::<mlua::Table>("task") {
        if let Ok(mlua::Value::Function(f)) = task.get::<mlua::Value>("wait") {
            if f.info().what != "C" {
                task.set("wait", closures::wrap_builtin(lua, f, "wait")?)?;
            }
        }
    }
    let mut tables = vec![globals.clone()];
    if let Ok(getrenv) = globals.get::<mlua::Function>("getrenv") {
        if let Ok(renv) = getrenv.call::<mlua::Table>(()) {
            tables.push(renv);
        }
    }
    for table in &tables {
        for name in ["wait", "spawn", "delay", "require"] {
            if let Ok(mlua::Value::Function(f)) = table.raw_get::<mlua::Value>(name) {
                if f.info().what != "C" {
                    table.raw_set(name, closures::wrap_builtin(lua, f, name)?)?;
                }
            }
        }
    }
    native_executor_globals(lua, &globals)?;
    // Built-ins report their names to debug.info / debug.getinfo, as in
    // Roblox (obfuscators check that print, Vector3.new ... look native).
    // Canonical names first, where one function sits under several keys.
    let debug: mlua::Table = globals
        .get::<Option<mlua::Table>>("debug")?
        .unwrap_or(lua.create_table()?);
    let canonical = lua.create_table()?;
    for key in [
        "getinfo",
        "getupvalue",
        "getupvalues",
        "setupvalue",
        "getmetatable",
        "setmetatable",
        "getregistry",
        "setstack",
        "validlevel",
        "getconstants",
        "getprotos",
        "getstack",
    ] {
        if let Ok(v) = debug.raw_get::<mlua::Value>(key) {
            canonical.raw_set(key, v)?;
        }
    }
    closures::name_unnamed(lua, canonical)?;
    // Globals Roblox registers twice (stats / Stats, version / Version) are
    // separate functions there, each reporting its own key as its name.
    // The same in the table game scripts read their globals from, which has
    // its own Stats, Version, elapsedTime and ElapsedTime.
    for table in &tables {
        for pair in [["stats", "Stats"], ["version", "Version"]] {
            for key in pair {
                if let Ok(mlua::Value::Function(f)) = table.raw_get::<mlua::Value>(key) {
                    let one = lua.create_table()?;
                    one.raw_set(key, f)?;
                    closures::name_aliases(lua, one.clone())?;
                    table.raw_set(key, one.raw_get::<mlua::Value>(key)?)?;
                }
            }
        }
        closures::name_unnamed(lua, table.clone())?;
    }
    // Roblox's built-in libraries are read-only ("attempt to modify a
    // readonly table"); obfuscators such as Luraph test it. _G, shared and
    // the script environment stay writable.
    // So are the datatype tables (Luraph runs setmetatable(Instance, nil)
    // and expects it to fail).
    const READONLY: &[&str] = &[
        "string", "table", "math", "coroutine", "bit32", "buffer", "utf8", "os", "debug", "task", "vector",
        "Instance", "Vector3", "Vector2", "CFrame", "Color3", "UDim", "UDim2", "Rect", "Random", "BrickColor",
        "TweenInfo", "NumberRange", "NumberSequence", "NumberSequenceKeypoint", "ColorSequence",
        "ColorSequenceKeypoint", "Ray", "Region3", "Region3int16", "Vector2int16", "Vector3int16",
        "PhysicalProperties", "Faces", "Axes", "DateTime", "Font", "OverlapParams", "RaycastParams",
        "PathWaypoint", "Path2DControlPoint", "CatalogSearchParams", "DockWidgetPluginGuiInfo",
        "FloatCurveKey", "RotationCurveKey", "Content", "ValueCurveKey", "SecurityCapabilities", "SharedTable", "User",
    ];
    let mut envs = vec![globals.clone()];
    if let Ok(getrenv) = globals.get::<mlua::Function>("getrenv") {
        if let Ok(renv) = getrenv.call::<mlua::Table>(()) {
            envs.push(renv);
        }
    }
    for env in &envs {
        for name in READONLY {
            if let Ok(library) = env.raw_get::<mlua::Table>(*name) {
                library.set_readonly(true);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "api_probe_tests.rs"]
mod api_probe_tests;
#[cfg(test)]
#[path = "../asset_crypto_live_tests.rs"]
mod asset_crypto_live_tests;
#[cfg(test)]
mod bindables_tests;
#[cfg(test)]
mod unsent_defaults_tests;
#[cfg(test)]
mod destroyed_api_tests;
#[cfg(test)]
mod remotes_wire_values_tests;
#[cfg(test)]
mod closures_tests;
#[cfg(test)]
mod env_fidelity_tests;
#[cfg(test)]
mod errors_tests;
#[cfg(test)]
mod executor_members_tests;
#[cfg(test)]
mod host_helper_closures_tests;
#[cfg(test)]
mod host_io_tests;
#[cfg(test)]
mod host_tests;
#[cfg(test)]
#[path = "input_actions_tests.rs"]
mod input_actions_tests;
#[cfg(test)]
mod instance_helpers_tests;
#[cfg(test)]
mod numeric_tests;
#[cfg(test)]
mod pathfinding_tests;
#[cfg(test)]
mod preemption_depth_tests;
#[cfg(test)]
mod host_call_preemption_tests;
#[cfg(test)]
mod native_stack_tests;
#[cfg(test)]
mod services_tests;
#[cfg(test)]
mod editable_tests;
#[cfg(test)]
mod visual_effects_tests;
#[cfg(test)]
mod signals_tests;
#[cfg(test)]
mod immediate_signals_tests;
#[cfg(test)]
mod snapshot_reads_tests;
#[cfg(test)]
mod removal_view_tests;
#[cfg(test)]
mod receipt_frame_order_tests;
#[cfg(test)]
mod receipt_order_tests;
#[cfg(test)]
mod waiter_scan_tests;
#[cfg(test)]
mod localization_rows_tests;
#[cfg(test)]
mod api_lookup_tests;
#[cfg(test)]
mod removal_view_index_tests;
#[cfg(test)]
mod event_pins_tests;
#[cfg(test)]
mod topbar_inset_tests;
#[cfg(test)]
mod mass_lifecycle_tests;
#[cfg(test)]
mod debug_load_queries_tests;
#[cfg(test)]
mod connected_parts_tests;
#[cfg(test)]
mod bindable_lifecycle_tests;
#[cfg(test)]
mod non_finite_writes_tests;
#[cfg(test)]
mod gui_layout_memory_tests;
#[cfg(test)]
mod gui_layout_rules_tests;
#[cfg(test)]
mod gui_real_probe_tests;
#[cfg(test)]
mod event_pins_session_tests;
#[cfg(test)]
mod event_pins_tag_tests;
#[cfg(test)]
mod native_fast_paths_tests;
#[cfg(test)]
mod metatable_swap_tests;
#[cfg(test)]
mod script_run_tests;
#[cfg(test)]
#[path = "size_probe_tests.rs"]
mod size_probe_tests;
#[cfg(test)]
mod world_tests;
#[cfg(test)]
mod wrapper_compaction_tests;
#[cfg(test)]
mod derived_reads_tests;
#[cfg(test)]
mod received_values_tests;
#[cfg(test)]
mod lightweight_assets_tests;
#[cfg(test)]
mod physics_props_tests;
#[cfg(test)]
#[path = "instance_new_creatable_tests.rs"]
mod instance_new_creatable_tests;
#[cfg(test)]
mod instance_new_fidelity_tests;
#[cfg(test)]
mod value_text_fidelity_tests;
#[cfg(test)]
mod text_metrics_fidelity_tests;
#[cfg(test)]
mod engine_surface_fidelity_tests;
#[cfg(test)]
mod cas_core_actions_tests;

/// Executor functions that Rove writes in Luau (request, http_request,
/// http.request, HttpGet, HttpPost and game:HttpGet's function,
/// getconnections, firesignal, fireproximityprompt, decompile, saveinstance,
/// consoleinput ...) become named C closures, as every one of them is on a
/// real executor. As Lua functions they reported iscclosure(f) == false and
/// debug.info(f, "s") == "local-host-io", which is how a script tells a
/// hooked or replaced function from the executor's own: sUNC sends its
/// results with request() only when request looks genuine, and took its
/// fallback path in Rove. One function under several names stays one
/// function (request == http_request == http.request).
fn native_executor_globals(lua: &mlua::Lua, globals: &mlua::Table) -> mlua::Result<()> {
    let mut wrapped: std::collections::HashMap<usize, mlua::Function> = std::collections::HashMap::new();
    let mut nativize = |table: &mlua::Table, key: &str, name: &str| -> mlua::Result<()> {
        let mlua::Value::Function(f) = table.raw_get::<mlua::Value>(key)? else { return Ok(()) };
        if f.info().what == "C" {
            return Ok(());
        }
        let pointer = f.to_pointer() as usize;
        let native = match wrapped.get(&pointer) {
            Some(native) => native.clone(),
            None => {
                // request() reads its options in its own (hidden) Luau frame,
                // so an __index on them sees request as its caller, as with an
                // executor's C function.
                let native = if name == "request" {
                    closures::wrap_builtin_hidden(lua, f, name)?
                } else {
                    closures::wrap_builtin(lua, f, name)?
                };
                closures::mark_executor_closure(lua, &native)?;
                wrapped.insert(pointer, native.clone());
                native
            }
        };
        table.raw_set(key, native)
    };
    for (key, name) in [
        ("request", "request"), ("http_request", "request"),
        ("HttpGet", "HttpGet"), ("httpget", "HttpGet"), ("__game_http_get", "HttpGet"),
        ("HttpPost", "HttpPost"), ("httppost", "HttpPost"), ("__game_http_post", "HttpPost"),
        ("getconnections", "getconnections"), ("firesignal", "firesignal"),
        ("fireproximityprompt", "fireproximityprompt"), ("decompile", "decompile"),
        ("saveinstance", "saveinstance"), ("saveplace", "saveinstance"), ("synsaveinstance", "saveinstance"),
        ("rconsoleinput", "rconsoleinput"), ("consoleinput", "rconsoleinput"),
    ] {
        nativize(globals, key, name)?;
    }
    if let Ok(http) = globals.raw_get::<mlua::Table>("http") {
        for (key, name) in [("request", "request"), ("HttpGet", "HttpGet"), ("HttpPost", "HttpPost")] {
            nativize(&http, key, name)?;
        }
    }
    // WebSocket.connect (and its aliases) was the last Luau one: debug.info named
    // "local-host-io" where MacSploit's WebSocket functions are [C].
    for library in ["WebSocket", "Websocket", "websocket", "ws"] {
        if let Ok(table) = globals.raw_get::<mlua::Table>(library) {
            for key in ["connect", "Connect"] {
                nativize(&table, key, "connect")?;
            }
        }
    }
    Ok(())
}

fn install_legacy_globals(lua: &mlua::Lua) -> mlua::Result<()> {
    let globals = lua.globals();
    let mut envs = vec![globals.clone()];
    if let Ok(getrenv) = globals.get::<mlua::Function>("getrenv") {
        if let Ok(renv) = getrenv.call::<mlua::Table>(()) {
            envs.push(renv);
        }
    }
    let started = std::time::Instant::now();
    for env in &envs {
        for (alias, name) in [
            ("Game", "game"),
            ("Workspace", "workspace"),
            ("ypcall", "pcall"),
        ] {
            if env.raw_get::<mlua::Value>(alias)?.is_nil() {
                let value = env.raw_get::<mlua::Value>(name)?;
                if !value.is_nil() {
                    env.raw_set(alias, value)?;
                }
            }
        }
        for (alias, name) in [("Wait", "wait"), ("Delay", "delay"), ("Spawn", "spawn")] {
            if env.raw_get::<mlua::Value>(alias)?.is_nil() {
                if let mlua::Value::Function(f) = env.raw_get::<mlua::Value>(name)? {
                    let copy = if f.info().what == "C" {
                        f
                    } else {
                        closures::wrap_builtin(lua, f, alias)?
                    };
                    env.raw_set(alias, copy)?;
                }
            }
        }
        for name in ["elapsedTime", "ElapsedTime"] {
            if env.raw_get::<mlua::Value>(name)?.is_nil() {
                env.raw_set(
                    name,
                    lua.create_function(move |_, ()| Ok(started.elapsed().as_secs_f64()))?,
                )?;
            }
        }
    }
    Ok(())
}
