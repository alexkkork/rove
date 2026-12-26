//! the rust client pieces, plus the bridge to the pinned official luau vm.
extern crate self as headless_luau;
/// Public base for Roblox website asset links, including the trailing slash.
pub(crate) const PUBLIC_WEB_ROOT: &str = "https://www.roblox.com/";
pub(crate) const EXECUTOR_NAME: &str = "rove";
pub(crate) const EXECUTOR_VERSION: &str = "1.00";
/// `request()`'s User-Agent, `Name/Version` as Luarmor's executor guide asks
/// (game:HttpGet sends Roblox's own, `Roblox/WinInet`).
pub const EXECUTOR_USER_AGENT: &str = "Rove/1.00";
/// The User-Agent of `game:HttpGet`/`HttpPost`. Luarmor's loader is fetched
/// with it, and Luarmor accepted Rove with exactly this value, the one its
/// executor guide names; with another one its loader kicks with "Your
/// executor is not supported by Luarmor". It is deliberately not the join's
/// own User-Agent (`client_version::AGENT_PREFIX`, the macOS client's).
pub const GAME_HTTP_USER_AGENT: &str = "Roblox/WinInet";
pub mod account_auth;
pub mod allocation;
pub mod client_version;
pub mod supported_version;
pub mod asset_crypto;
mod animation_queue;
pub mod bytecode_format;
pub mod capture_replay;
pub mod dashboard;
/// Where a worker's network traffic leaves: directly or through its account's proxy (features wave A).
pub mod egress;
/// Live control of a running session: world view, player input and chat (features wave A).
pub mod live_ops;
/// The live 3D view's stream format (render/format, features wave C), shared with the renderer.
#[path = "../../render/format/src/lib.rs"]
pub mod scene_format;
mod codecs;
mod json_bounds;
#[cfg(test)]
mod json_map_tests;
pub mod connection_probe;
mod decompiler;
pub mod executor_identity;
pub mod session_control;
pub mod purchases;
pub mod net_inspector;
pub mod engine_attributes;
// Only the legacy C++ host installs callback tables. The Rust host calls the
// shared engine operations directly and must not link those old entry points.
#[cfg(not(feature = "rust-host"))]
pub mod engine_bridge;
pub mod engine_classes;
pub mod engine_color3;
pub mod engine_datatypes;
pub mod engine_datetime;
pub mod engine_physical_properties;
pub mod engine_services;
mod engine_text_measure;
pub mod engine_vector2;
pub mod engine_world_projection;
pub mod engine_world_view;
mod host_io;
pub mod input_bridge;
pub mod join_cli;
pub mod join_coordinator;
mod player_join_data;
mod character_children;
pub mod live_physics;
pub(crate) mod collision_world;
pub(crate) mod humanoid_motion;
mod live_ping;
mod receive_lag;
pub mod live_runtime;
pub mod live_session;
pub mod login;
pub mod movement_math;
mod movement_queue;
pub mod native;
mod network;
mod memory_diagnostics;
mod memory_maintenance;
pub mod memory_budget;
pub mod physics_codec;
pub mod physics_properties;
pub(crate) mod physical_config;
pub mod physics_sender;
mod owned_part_poses;
mod owned_part_dynamics;
mod owned_part_scene;
mod character_contacts;
mod contact_reports;
mod send_sleep;
mod isr_sender;
mod input_sender;
mod datagram_reassembly;
mod isr_clock;
mod received_world_ready;
pub mod ping_responder;
mod platform_content;
pub mod program_check;
pub mod render_assets;
pub mod render_projection;
mod roblox_content;
pub mod runtime_owner;
pub mod runtime_sources;
pub mod save_game;
#[cfg(feature = "rust-host")]
pub mod rust_host;
pub mod session_integrity;
pub mod session_ui;
mod test_limits;
pub mod ui_preview;
pub mod ui_server;
pub mod animation_assets;

mod script_catalog;

mod stage_timing;
mod streaming_state;
mod stream_prefetch;
mod attribute_receipts;
