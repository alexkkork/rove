//! Uses the pinned Tovek backend to turn bytecode into source text.
//! The output is just text; running it is up to the caller.
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    sync::{Condvar, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};

const MAX_BYTECODE: usize = 512 * 1024;
const MAX_SOURCE: u64 = 4 * 1024 * 1024;

fn supported_header(bytecode: &[u8]) -> bool {
    if bytecode.len() < 2 || !(4..=14).contains(&bytecode[0]) {
        return false;
    }
    // Luau versions 4 through 14 store a type-information version in byte 1.
    // The pinned parser accepts versions 0 through 3, including version 0.
    bytecode[1] <= 3
}
struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temporary() -> Result<Temporary, String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..100 {
        let path = std::env::temp_dir().join(format!(
            "rove-decompile-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&path) {
            Ok(()) => return Ok(Temporary(path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("decompiler workspace: {e}")),
        }
    }
    Err("could not allocate decompiler workspace".into())
}

pub fn decompile(value: &Value) -> Result<Value, String> {
    let encoded = value["BytecodeBase64"]
        .as_str()
        .ok_or("bytecode must be Base64 text")?;
    if encoded.len() > MAX_BYTECODE.div_ceil(3) * 4 {
        return Err("bytecode exceeds 512 KiB".into());
    }
    let bytecode = STANDARD
        .decode(encoded)
        .map_err(|_| "invalid bytecode Base64")?;
    if bytecode.len() > MAX_BYTECODE || !supported_header(&bytecode) {
        return Err("unsupported or oversized Luau bytecode".into());
    }
    let source = decompile_bytecode(&bytecode)?;
    Ok(json!({"Source":source}))
}

/// Decompile a bounded bytecode payload locally. This returns reconstructed
/// source text only; callers must not execute the result implicitly.
///
/// Results are kept per bytecode (a place repeats the same script many times), and a
/// request for bytecode that a background prefetch is already decompiling waits for it.
pub fn decompile_bytecode(bytecode: &[u8]) -> Result<String, String> {
    if bytecode.len() > MAX_BYTECODE || !supported_header(bytecode) {
        return Err("unsupported or oversized Luau bytecode".into());
    }
    let key: [u8; 32] = Sha256::digest(bytecode).into();
    let (lock, ready) = cache();
    {
        let mut state = lock.lock().map_err(|_| "decompiler cache lock failed")?;
        loop {
            if let Some(done) = state.done.get(&key) {
                return done.clone();
            }
            if !state.running.contains(&key) {
                state.running.insert(key);
                break;
            }
            let (next, waited) = ready
                .wait_timeout(state, Duration::from_secs(20))
                .map_err(|_| "decompiler cache lock failed")?;
            state = next;
            if waited.timed_out() {
                // The other run is stuck; do this one without it.
                drop(state);
                return run_tovek(bytecode);
            }
        }
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_tovek(bytecode)))
        .unwrap_or_else(|_| Err("decompiler failed".into()));
    let mut state = lock.lock().map_err(|_| "decompiler cache lock failed")?;
    state.running.remove(&key);
    // A timeout can be load, not the script; let a later request try again.
    let keep = !matches!(&result, Err(e) if e == "decompiler timed out");
    let size = result.as_ref().map_or(64, String::len);
    if keep && state.bytes + size <= CACHE_BYTES {
        state.bytes += size;
        state.done.insert(key, result.clone());
    }
    ready.notify_all();
    result
}

/// The cached source for this bytecode, if it was already decompiled successfully.
/// Never starts work and never waits.
pub fn cached_source(bytecode: &[u8]) -> Option<String> {
    let key: [u8; 32] = Sha256::digest(bytecode).into();
    let (lock, _) = cache();
    let state = lock.lock().ok()?;
    state.done.get(&key).and_then(|done| done.as_ref().ok().cloned())
}

/// Queue scripts' bytecode for background decompiling on a few worker threads, so a save
/// that asks for every script in turn finds them done. Returns how many were queued.
pub fn prefetch(bytecodes: Vec<Vec<u8>>) -> usize {
    let (lock, _) = cache();
    let Ok(mut state) = lock.lock() else { return 0 };
    let mut queued = 0;
    for bytecode in bytecodes {
        if bytecode.len() > MAX_BYTECODE || !supported_header(&bytecode) {
            continue;
        }
        let key: [u8; 32] = Sha256::digest(&bytecode).into();
        if state.done.contains_key(&key) || state.running.contains(&key) || !state.queued.insert(key) {
            continue;
        }
        if state.queue.len() >= MAX_QUEUED {
            state.queued.remove(&key);
            break;
        }
        state.queue.push_back(bytecode);
        queued += 1;
    }
    let wanted = PREFETCH_WORKERS.min(state.queue.len());
    while state.workers < wanted {
        state.workers += 1;
        thread::spawn(|| loop {
            let (lock, _) = cache();
            let next = {
                let Ok(mut state) = lock.lock() else { return };
                match state.queue.pop_front() {
                    Some(bytecode) => {
                        let key: [u8; 32] = Sha256::digest(&bytecode).into();
                        state.queued.remove(&key);
                        bytecode
                    }
                    None => {
                        state.workers -= 1;
                        return;
                    }
                }
            };
            let _ = decompile_bytecode(&next);
        });
    }
    queued
}

const CACHE_BYTES: usize = 128 * 1024 * 1024;
const MAX_QUEUED: usize = 50_000;
const PREFETCH_WORKERS: usize = 4;

#[derive(Default)]
struct Cache {
    done: HashMap<[u8; 32], Result<String, String>>,
    running: HashSet<[u8; 32]>,
    queued: HashSet<[u8; 32]>,
    queue: VecDeque<Vec<u8>>,
    bytes: usize,
    workers: usize,
}

fn cache() -> &'static (Mutex<Cache>, Condvar) {
    static CACHE: OnceLock<(Mutex<Cache>, Condvar)> = OnceLock::new();
    CACHE.get_or_init(|| (Mutex::new(Cache::default()), Condvar::new()))
}

/// The pinned Tovek binary, located and checked against its checksum once per process
/// (hashing the 10 MB file on every call cost tens of milliseconds per script).
fn pinned_binary() -> Result<PathBuf, String> {
    static BINARY: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    BINARY.get_or_init(locate_binary).clone()
}

fn locate_binary() -> Result<PathBuf, String> {
    // Installed workers live under runtime/build; find their project first so
    // removing a staging build directory does not break this runtime API.
    let installed = std::env::current_exe().ok().and_then(|exe| {
        exe.ancestors()
            .skip(1)
            .take(4)
            .find(|p| p.join("vendor/decompiler-installation.json").is_file())
            .map(|p| p.to_path_buf())
    });
    let root = installed.unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_owned()
    });
    let manifest: Value = serde_json::from_slice(
        &fs::read(root.join("vendor/decompiler-installation.json"))
            .map_err(|_| "install the pinned Tovek backend first")?,
    )
    .map_err(|_| "invalid decompiler manifest")?;
    // One pinned build per platform (the Mac and the Linux servers); older
    // manifests have only the top-level entry.
    let platform = format!(
        "{}-{}",
        if cfg!(target_os = "macos") { "macos" } else { std::env::consts::OS },
        std::env::consts::ARCH
    );
    // Only a manifest without a per-platform table falls back to its
    // top-level entry; one that has a table but no build for this platform
    // has none (the top-level build is for another OS, e.g. on Windows).
    let pinned = match manifest.get("platforms") {
        Some(table) => table
            .get(&platform)
            .ok_or_else(|| format!("no pinned Tovek build for {platform}"))?,
        None => &manifest,
    };
    let binary = root.join(
        pinned["binary"]
            .as_str()
            .unwrap_or("vendor/Tovek/target/fastrel/luau-lifter"),
    );
    let contents = fs::read(&binary).map_err(|_| "pinned Tovek binary is unavailable")?;
    if !native_executable(&contents) {
        return Err(format!("pinned Tovek binary is not a {platform} executable"));
    }
    if format!("{:x}", Sha256::digest(&contents))
        != pinned["binary_sha256"]
            .as_str()
            .ok_or("missing decompiler checksum")?
    {
        return Err("decompiler checksum mismatch".into());
    }
    Ok(binary)
}

/// Whether `contents` starts like an executable this OS can run.
fn native_executable(contents: &[u8]) -> bool {
    if cfg!(windows) {
        contents.starts_with(b"MZ")
    } else if cfg!(target_os = "macos") {
        matches!(
            contents.get(..4),
            Some([0xcf, 0xfa, 0xed, 0xfe]) | Some([0xca, 0xfe, 0xba, 0xbe]) | Some([0xfe, 0xed, 0xfa, 0xcf])
        )
    } else {
        contents.starts_with(b"\x7fELF")
    }
}

fn run_tovek(bytecode: &[u8]) -> Result<String, String> {
    let binary = pinned_binary()?;
    let temp = temporary()?;
    let input = temp.0.join("input.luac");
    let output = temp.0.join("output.luau");
    let errors = temp.0.join("errors.txt");
    fs::write(&input, bytecode).map_err(|e| e.to_string())?;
    let mut child = Command::new(binary)
        .arg(input)
        .arg("--strict-no-synthetic-control")
        .stdin(Stdio::null())
        .stdout(fs::File::create(&output).map_err(|e| e.to_string())?)
        .stderr(fs::File::create(&errors).map_err(|e| e.to_string())?)
        .spawn()
        .map_err(|e| e.to_string())?;
    let started = Instant::now();
    loop {
        let over_limit = fs::metadata(&output)
            .map(|v| v.len() > MAX_SOURCE)
            .unwrap_or(false)
            || fs::metadata(&errors)
                .map(|v| v.len() > 65536)
                .unwrap_or(false);
        if over_limit || started.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(if over_limit {
                "decompiler output exceeds limit"
            } else {
                "decompiler timed out"
            }
            .into());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return Err("decompiler rejected this script".into());
                }
                break;
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.to_string());
            }
        }
    }
    let source = fs::read_to_string(&output).map_err(|_| "decompiler output is not UTF-8")?;
    // A NUL inside a string constant is written as its escape, which Luau reads back the same.
    let source = if source.contains('\0') { source.replace('\0', "\\0") } else { source };
    if source.len() as u64 > MAX_SOURCE || source.trim().is_empty() {
        return Err("decompiler returned invalid or oversized source".into());
    }
    Ok(format!(
        "-- Reconstructed locally by Tovek V2.7; original source may differ.\n{source}"
    ))
}

#[cfg(test)]
mod tests {
    use super::supported_header;

    #[test]
    fn results_are_cached_and_prefetch_fills_the_cache() {
        if super::pinned_binary().is_err() {
            eprintln!("pinned Tovek binary not installed here; skipping");
            return;
        }
        let compile = |text: &str| mlua::chunk::Compiler::new().compile(text.as_bytes()).unwrap();
        let one = compile("local value = 41\nreturn value + 1\n");
        assert!(super::cached_source(&one).is_none());
        let first = super::decompile_bytecode(&one).expect("decompiles");
        assert_eq!(super::cached_source(&one).as_deref(), Some(first.as_str()));
        assert_eq!(super::decompile_bytecode(&one).unwrap(), first);

        let many: Vec<Vec<u8>> = (0..12).map(|i| compile(&format!("return {i} * 3 + 7\n"))).collect();
        let queued = super::prefetch([many.clone(), many.clone()].concat());
        assert_eq!(queued, 12, "duplicates are queued once");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while many.iter().any(|b| super::cached_source(b).is_none()) {
            assert!(std::time::Instant::now() < deadline, "prefetch did not finish");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(super::prefetch(many.clone()), 0, "done bytecode is not queued again");
    }

    #[test]
    fn header_matches_pinned_tovek_parser_versions() {
        assert!(supported_header(&[4, 0]));
        assert!(supported_header(&[6, 3]));
        assert!(supported_header(&[14, 3]));
        assert!(!supported_header(&[3, 3]));
        assert!(!supported_header(&[15, 3]));
        assert!(!supported_header(&[6, 4]));
        assert!(!supported_header(&[6]));
    }
}
