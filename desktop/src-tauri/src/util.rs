//! Small filesystem and time helpers. Everything Rove writes holds account
//! data or scripts, so directories are owner-only (0700) and secret files are
//! created 0600 and replaced atomically.
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Create `dir` (and parents) and make it owner-only.
pub fn private_dir(dir: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("Could not protect {}: {e}", dir.display()))?;
    }
    Ok(dir.to_path_buf())
}

/// Write a private file: a fresh 0600 temporary file, then an atomic rename.
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| {
        let mut file = options.open(&tmp).map_err(|e| e.to_string())?;
        file.write_all(bytes).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        fs::rename(&tmp, path).map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|e| format!("Could not save {}: {e}", path.display()))
}

/// Create a new 0600 file that must not exist yet (used for one-launch handoffs).
/// On Windows it gets the private DACL the session worker insists on.
pub fn create_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    #[cfg(windows)]
    let opened = crate::windows_private::create_file(path);
    #[cfg(not(windows))]
    let opened = {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)
    };
    let folder = path.parent().unwrap_or(path);
    let mut file = opened.map_err(|e| handoff_error(folder, e))?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| handoff_error(folder, e))
}

/// The folder for one-launch sign-in handoffs. On Unix it is an ordinary 0700
/// folder. On Windows it is created (or an older Rove's folder repaired) with
/// the private ACL the worker checks: only you, SYSTEM and Administrators.
pub fn private_handoff_dir(dir: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        crate::windows_private::private_dir(dir).map_err(|e| handoff_error(dir, e))
    }
    #[cfg(not(windows))]
    {
        private_dir(dir).map(drop)
    }
}

fn handoff_error(folder: &Path, e: std::io::Error) -> String {
    format!(
        "Could not prepare the sign-in handoff in {}: {e}. Quit Rove, delete that folder, \
         and open Rove again; it is made again with private permissions.",
        folder.display()
    )
}

pub fn read_json(path: &Path) -> Option<serde_json::Value> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn write_json(path: &Path, value: &serde_json::Value) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    write_private_atomic(path, &bytes)
}

/// Deep-merge `patch` into `base` (objects merge, everything else replaces).
pub fn merge(base: &mut serde_json::Value, patch: &serde_json::Value) {
    match (base, patch) {
        (serde_json::Value::Object(base), serde_json::Value::Object(patch)) => {
            for (key, value) in patch {
                merge(base.entry(key.clone()).or_insert(serde_json::Value::Null), value);
            }
        }
        (base, patch) => *base = patch.clone(),
    }
}
