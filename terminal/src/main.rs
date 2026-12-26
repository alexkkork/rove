mod actions;
mod app;
mod artwork;
mod backend;
#[cfg(feature = "embedded-worker")]
mod save_game;
mod editor;
mod fuzzy;
mod graph;
mod images;
// Reuse the small OS reader without compiling the world/transport libraries.
#[path = "../../client-core/src/memory.rs"]
#[allow(dead_code)]
mod memory;
// The shared budget module refers to this name for its process-memory reader.
// An embedded worker uses the actual core crate instead.
#[cfg(not(feature = "embedded-worker"))]
extern crate self as rove_client_core;
// Keep the shared budget policy without linking the VM into the display.
#[path = "../../rust-client/src/memory_budget.rs"]
#[allow(dead_code)]
mod memory_budget;
mod search;
// The real Roblox client's User-Agent with the live version, from the session
// worker's own module: the engine's copy in an embedded build, the same file
// by path otherwise.
#[cfg(feature = "embedded-worker")]
use headless_luau::client_version;
#[cfg(not(feature = "embedded-worker"))]
#[path = "../../rust-client/src/client_version.rs"]
#[allow(dead_code)]
mod client_version;
mod syntax;
mod theme;
mod ui;

// The heap-profile feature (off by default) keeps the system allocator for heaptrack.
#[cfg(not(feature = "heap-profile"))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

use backend::{Options, Target};
use std::{
    io::{self, IsTerminal},
    path::PathBuf,
};

const MAX_SESSION_SECONDS: u64 = 30 * 24 * 60 * 60;
#[cfg(feature = "embedded-worker")]
const _: () = assert!(MAX_SESSION_SECONDS == headless_luau::live_session::MAX_SESSION_SECONDS);

const HELP: &str = "rove terminal — live RAM, game search, and Luau\n\n  terminal/run.sh [--credential-file FILE] [--place-id ID]\n  terminal/run.sh --offline\n\n  --seconds 1..2592000    session duration (default: 3600)\n  --lua-memory-mib 8..512 Luau allocator cap (default: 512)\n  --no-physics           disable own-character physics\n  --lightweight          omit visual/audio asset properties\n  --afk                  lightweight, ask streaming servers for their minimum radius, and run 10 script frames a second while idle\n  --afk-fps 2..30        --afk with this idle frame rate\n  --join-only            AFK mode: join and stay connected with no Luau VM and almost no world kept\n  --proxy-file FILE      send everything through the proxy URL in FILE (SOCKS5 with UDP for joins)\n  --proxy-check          with --proxy-file: test the proxy (TCP, UDP, exit address), print JSON, exit\n  --job-id UUID          join this public server of the place\n  --private-link URL     join a private server share link\n  --save-game DIR        join, save everything, package it as a zip in DIR, leave\n  --purchases JSON       let this client buy developer products within a policy (also ROVE_PURCHASES; off by default)\n  --search NAME          print public Roblox search results\n  --images MODE          auto (default), blocks, off; kitty/iterm2/sixel override\n\n  Ctrl+K actions · F2 search · Alt+1/2/3 views · Ctrl+T theme · Ctrl+Q quit\n  Enter runs Luau · Alt+Enter adds a line · :run PATH loads a script\n\nWhole-client RAM uses a 128 MB soft budget, growing by 10 MB with a 10 MB buffer.\nThis includes the dashboard and is separate from the Luau script cap.\n\nSet ROVE_COOKIE_FILE or pass --credential-file. Cookies are never typed in the UI.";

fn main() {
    // Live sessions queue updates for objects that haven't arrived yet instead
    // of stopping the engine (see rove.rs); ROVE_TOLERATE_UNKNOWN_SETS=0 opts out.
    if std::env::var_os("ROVE_TOLERATE_UNKNOWN_SETS").is_none() {
        // Single-threaded here, before any worker thread starts.
        std::env::set_var("ROVE_TOLERATE_UNKNOWN_SETS", "1");
    }
    if let Err(error) = run() {
        eprintln!("rove: {error}");
        std::process::exit(1);
    }
}
fn run() -> Result<(), String> {
    let mut options = Options::default();
    let mut target = None;
    let mut worker = false;
    let mut query = None;
    let mut image_mode = images::Mode::Auto;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!("{HELP}");
                return Ok(());
            }
            "--worker" => worker = true,
            "--images" => {
                image_mode = images::Mode::parse(&args.next().ok_or("Missing image mode")?)?
            }
            "--offline" => target = Some(Target::Sandbox),
            "--no-physics" => options.physics = false,
            "--lightweight" => options.lightweight = true,
            "--afk" => options.afk = true,
            "--join-only" => options.join_only = true,
            "--proxy-check" => options.proxy_check = true,
            "--proxy-file" => {
                options.proxy_file = Some(PathBuf::from(args.next().ok_or("Missing proxy file path")?))
            }
            "--afk-fps" => {
                options.afk = true;
                options.afk_fps = Some(
                    args.next()
                        .ok_or("Missing AFK frame rate")?
                        .parse()
                        .ok()
                        .filter(|v| (2..=30).contains(v))
                        .ok_or("AFK frame rate must be 2..30")?,
                )
            }
            "--credential-file" => {
                options.credential_file = Some(PathBuf::from(
                    args.next().ok_or("Missing credential file path")?,
                ))
            }
            "--place-id" => {
                target = Some(Target::Game(
                    search::direct(&args.next().ok_or("Missing place ID")?)
                        .ok_or("Invalid place ID")?,
                ))
            }
            "--seconds" => {
                options.seconds = args
                    .next()
                    .ok_or("Missing duration")?
                    .parse()
                    .ok()
                    .filter(|v| (1..=MAX_SESSION_SECONDS).contains(v))
                    .ok_or("Duration must be 1..2592000 seconds (30 days)")?
            }
            "--lua-memory-mib" => {
                options.memory_mib = args
                    .next()
                    .ok_or("Missing memory limit")?
                    .parse()
                    .ok()
                    .filter(|v| (8..=512).contains(v))
                    .ok_or("Luau memory limit must be 8..512 MiB")?
            }
            "--search" => query = Some(args.next().ok_or("Missing search query")?),
            "--job-id" => {
                options.job_id = Some(args.next().ok_or("Missing server (job) id")?)
            }
            "--save-game" => {
                options.save_game = Some(PathBuf::from(
                    args.next().ok_or("Missing save folder")?,
                ))
            }
            "--purchases" => {
                options.purchases = Some(args.next().ok_or("Missing purchase policy (JSON)")?)
            }
            "--private-link" => {
                target = Some(Target::PrivateLink(
                    args.next().ok_or("Missing private server link")?,
                ))
            }
            _ => return Err(format!("Unknown option {arg}. Use --help.")),
        }
    }
    if options.join_only && (options.save_game.is_some() || options.purchases.is_some()) {
        return Err("--join-only runs no scripts and keeps no world: it can't save a game or buy anything".into());
    }
    if options.proxy_check && options.proxy_file.is_none() {
        return Err("--proxy-check needs --proxy-file".into());
    }
    if worker {
        // A proxy check joins nothing.
        let target = target.or(options.proxy_check.then_some(Target::Sandbox));
        return backend::worker(target.ok_or("Worker needs a target")?, options);
    }
    if let Some(query) = query {
        for game in search::search(&query)? {
            println!(
                "{}\t{}\t{} playing\t{}",
                game.place_id,
                game.name,
                game.players.unwrap_or(0),
                game.creator
            );
        }
        return Ok(());
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(
            "Open a terminal window to use the dashboard (or use --search / --help)".into(),
        );
    }
    let old_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        ui::restore();
        old_hook(info);
    }));
    let mut terminal = ui::enter().map_err(|e| e.to_string())?;
    let _guard = ui::TerminalGuard;
    let config = images::Config::detect(image_mode);
    let mut app = app::App::new(options, target);
    app.images = std::cell::RefCell::new(images::Images::new(config));
    let result = app.run(&mut terminal).map_err(|e| e.to_string());
    app.images.borrow().cleanup();
    result
}

#[cfg(test)]
mod help_tests {
    /// The help names the Luau cap a session really starts with.
    #[test]
    fn help_states_the_default_luau_memory_cap() {
        let default = super::Options::default().memory_mib;
        assert!(
            super::HELP.contains(&format!("Luau allocator cap (default: {default})")),
            "{}",
            super::HELP
        );
    }
}
