// A visitor's workspace: the folder their clients' writefile/readfile use
// (ROVE_WORKSPACE_DIR), browsable and editable from the web app. It lives in
// their saved profile, so it outlasts tabs and sessions; rove-web deletes it
// when the profile has not been opened for WORKSPACE_KEEP_DAYS.

use base64::Engine as _;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

type Res<T> = Result<T, String>;

pub const WORKSPACE_KEEP_DAYS: u64 = 7;
// The same limits the client enforces on its workspace.
pub const MAX_FILE: u64 = 100 * 1024 * 1024;
pub const MAX_TOTAL: u64 = 256 * 1024 * 1024;
const MAX_ENTRIES: usize = 512;
/// Files up to this size open in the editor; larger ones download.
const MAX_INLINE: u64 = 4 * 1024 * 1024;

/// A workspace-relative path, the way the client normalizes it.
pub fn clean(input: &str) -> Res<String> {
    if input.len() > 1024 || input.contains('\0') || input.starts_with('/') || input.contains(':') {
        return Err("That path isn't inside your workspace".into());
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in input.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => return Err("That path isn't inside your workspace".into()),
            p if p.starts_with(".rove-tmp-") => return Err("That name is reserved".into()),
            p => parts.push(p),
        }
    }
    Ok(parts.join("/"))
}

fn named(input: &str) -> Res<String> {
    let path = clean(input)?;
    if path.is_empty() {
        return Err("Pick a file name".into());
    }
    Ok(path)
}

pub struct Workspace {
    root: PathBuf,
}

struct Entry {
    path: String,
    folder: bool,
    size: u64,
    modified: u64,
}

impl Workspace {
    pub fn open(root: PathBuf) -> Res<Self> {
        std::fs::create_dir_all(&root).map_err(|e| format!("Couldn't open your workspace: {e}"))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn full(&self, rel: &str) -> PathBuf {
        let mut p = self.root.clone();
        for part in rel.split('/').filter(|p| !p.is_empty()) {
            p.push(part);
        }
        p
    }

    /// Refuse to act through anything but plain folders (no links out).
    fn check_parents(&self, rel: &str) -> Res<()> {
        let mut p = self.root.clone();
        let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
        for part in parts.iter().take(parts.len().saturating_sub(1)) {
            p.push(part);
            match std::fs::symlink_metadata(&p) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return Err(format!("{part} is a file, not a folder")),
                Err(_) => return Ok(()),
            }
        }
        Ok(())
    }

    fn entries(&self) -> Vec<Entry> {
        let mut out = Vec::new();
        let mut stack = vec![(self.root.clone(), String::new())];
        while let Some((dir, rel)) = stack.pop() {
            let Ok(read) = std::fs::read_dir(&dir) else { continue };
            for e in read.flatten() {
                if out.len() >= MAX_ENTRIES * 2 {
                    return out;
                }
                let Ok(name) = e.file_name().into_string() else { continue };
                if name.starts_with(".rove-tmp-") {
                    continue;
                }
                let Ok(m) = std::fs::symlink_metadata(e.path()) else { continue };
                let path = if rel.is_empty() { name } else { format!("{rel}/{name}") };
                let modified = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as u64);
                if m.is_dir() {
                    stack.push((e.path(), path.clone()));
                    out.push(Entry { path, folder: true, size: 0, modified });
                } else if m.is_file() {
                    out.push(Entry { path, folder: false, size: m.len(), modified });
                }
            }
        }
        out
    }

    fn used(&self) -> (u64, usize) {
        let e = self.entries();
        (e.iter().map(|e| e.size).sum(), e.len())
    }

    pub fn list(&self) -> Value {
        let mut entries = self.entries();
        entries.sort_by(|a, b| a.path.to_lowercase().cmp(&b.path.to_lowercase()));
        let used: u64 = entries.iter().map(|e| e.size).sum();
        json!({
            "entries": entries.iter().map(|e| json!({
                "path": e.path, "kind": if e.folder { "folder" } else { "file" },
                "size": e.size, "modified": e.modified,
            })).collect::<Vec<_>>(),
            "used": used, "limit": MAX_TOTAL, "file_limit": MAX_FILE,
            "keep_days": WORKSPACE_KEEP_DAYS,
        })
    }

    /// The file for the editor: text when it is UTF-8, otherwise base64.
    pub fn read(&self, path: &str) -> Res<Value> {
        let path = named(path)?;
        let full = self.full(&path);
        let m = std::fs::symlink_metadata(&full).map_err(|_| "That file doesn't exist")?;
        if !m.is_file() {
            return Err("That's a folder".into());
        }
        if m.len() > MAX_INLINE {
            return Ok(json!({"path": path, "size": m.len(), "too_large": true}));
        }
        let bytes = std::fs::read(&full).map_err(|e| e.to_string())?;
        Ok(match String::from_utf8(bytes) {
            Ok(text) => json!({"path": path, "size": m.len(), "text": text}),
            Err(e) => json!({"path": path, "size": m.len(),
                "base64": base64::engine::general_purpose::STANDARD.encode(e.as_bytes())}),
        })
    }

    pub fn bytes(&self, path: &str) -> Res<(String, Vec<u8>)> {
        let path = named(path)?;
        let full = self.full(&path);
        let m = std::fs::symlink_metadata(&full).map_err(|_| "That file doesn't exist")?;
        if !m.is_file() {
            return Err("That's a folder".into());
        }
        Ok((path, std::fs::read(&full).map_err(|e| e.to_string())?))
    }

    pub fn write(&self, path: &str, bytes: &[u8]) -> Res<Value> {
        let path = named(path)?;
        self.check_parents(&path)?;
        let full = self.full(&path);
        let old = match std::fs::symlink_metadata(&full) {
            Ok(m) if m.is_file() => Some(m.len()),
            Ok(_) => return Err("A folder has that name".into()),
            Err(_) => None,
        };
        if bytes.len() as u64 > MAX_FILE {
            return Err("Files can be up to 100 MB".into());
        }
        let (used, count) = self.used();
        if used - old.unwrap_or(0) + bytes.len() as u64 > MAX_TOTAL {
            return Err("Your workspace is full (256 MB)".into());
        }
        if old.is_none() && count >= MAX_ENTRIES {
            return Err("Your workspace has the most files it can hold (512)".into());
        }
        let dir = full.parent().ok_or("bad path")?;
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let tmp = dir.join(format!(".rove-tmp-web-{}", uuid::Uuid::new_v4().simple()));
        std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &full).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            e.to_string()
        })?;
        Ok(json!({"path": path, "size": bytes.len()}))
    }

    pub fn mkdir(&self, path: &str) -> Res<Value> {
        let path = named(path)?;
        self.check_parents(&path)?;
        if self.full(&path).is_file() {
            return Err("A file has that name".into());
        }
        if self.used().1 >= MAX_ENTRIES {
            return Err("Your workspace has the most files it can hold (512)".into());
        }
        std::fs::create_dir_all(self.full(&path)).map_err(|e| e.to_string())?;
        Ok(json!({"path": path}))
    }

    pub fn rename(&self, from: &str, to: &str) -> Res<Value> {
        let (from, to) = (named(from)?, named(to)?);
        if to == from || to.starts_with(&format!("{from}/")) {
            return Err("Pick a different name".into());
        }
        self.check_parents(&to)?;
        let (src, dst) = (self.full(&from), self.full(&to));
        std::fs::symlink_metadata(&src).map_err(|_| "That file doesn't exist")?;
        if std::fs::symlink_metadata(&dst).is_ok() {
            return Err("Something already has that name".into());
        }
        if let Some(dir) = dst.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        std::fs::rename(&src, &dst).map_err(|e| e.to_string())?;
        Ok(json!({"path": to}))
    }

    pub fn delete(&self, path: &str) -> Res<Value> {
        let path = named(path)?;
        let full = self.full(&path);
        let m = std::fs::symlink_metadata(&full).map_err(|_| "That file doesn't exist")?;
        if m.is_dir() {
            std::fs::remove_dir_all(&full)
        } else {
            std::fs::remove_file(&full)
        }
        .map_err(|e| e.to_string())?;
        Ok(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_stay_inside_and_files_round_trip() {
        let root = std::env::temp_dir().join(format!("rove-web-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = Workspace::open(root.clone()).unwrap();
        for bad in ["../x", "/etc/passwd", "a/../../x", "C:/x", ".rove-tmp-1"] {
            assert!(ws.write(bad, b"x").is_err(), "{bad}");
        }
        ws.write("saves/a.txt", b"hello").unwrap();
        assert_eq!(ws.read("saves\\a.txt").unwrap()["text"], "hello");
        ws.rename("saves", "keep").unwrap();
        assert!(ws.read("keep/a.txt").is_ok());
        ws.write("keep/bin.dat", &[0xff, 0, 1]).unwrap();
        assert!(ws.read("keep/bin.dat").unwrap()["base64"].is_string());
        let list = ws.list();
        assert_eq!(list["entries"].as_array().unwrap().len(), 3);
        ws.delete("keep").unwrap();
        assert_eq!(ws.list()["entries"].as_array().unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }
}
