//! Roblox's own scripts, read from the content folder at run time.
//!
//! Neither this repository nor the binary holds any of Roblox's script text.
//! The scripts Rove gives a client world are files in the content folder
//! (`ROBLOX_CONTENT_DIR`, the folder that also holds the fonts), in a folder
//! per set named after the client version they come from, for example
//! `core-scripts/0.745.0.7451137/Modules/Common/CommonUtil.lua`.
//! `roblox_content_manifest.json` lists every file of every set with its size
//! and SHA-256, and `tools/fetch-roblox-content.py` downloads them.
//!
//! A set is used whole or not at all: when its folder is absent, or a file is
//! missing or is not byte for byte the pinned one, the world simply goes
//! without that set. Nothing fails.

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    sync::OnceLock,
};

/// No script of a set is anywhere near this size.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Deserialize)]
struct Manifest {
    sets: HashMap<String, Set>,
}

/// One set of files: a folder below the content folder and what it must hold.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Set {
    pub folder: String,
    pub files: Vec<File>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct File {
    /// Below the set's folder, with `/` between the parts.
    pub path: String,
    pub bytes: u64,
    /// Lower-case hex.
    pub sha256: String,
}

/// Why a set is not used.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Unusable {
    /// Its folder is not there: the usual case on a machine without it.
    Absent,
    /// The folder is there and something in it is not the pinned file.
    Wrong(String),
}

/// The set of that name in the manifest.
pub(crate) fn set(name: &str) -> Option<&'static Set> {
    static SETS: OnceLock<HashMap<String, Set>> = OnceLock::new();
    SETS.get_or_init(|| {
        serde_json::from_str::<Manifest>(include_str!("roblox_content_manifest.json"))
            .map(|manifest| manifest.sets)
            .unwrap_or_default()
    })
    .get(name)
}

/// The text of every file of `set` under `root`, in the manifest's order, as
/// `(path, text)`. Every file has to be there and match, or none is returned.
pub(crate) fn read(root: &Path, set: &Set) -> Result<Vec<(String, String)>, Unusable> {
    if !plain_path(&set.folder) {
        return Err(Unusable::Wrong(format!("{} is not a folder name", set.folder)));
    }
    let folder = match root.join(&set.folder).canonicalize() {
        Ok(folder) if folder.is_dir() => folder,
        _ => return Err(Unusable::Absent),
    };
    set.files.iter().map(|file| Ok((file.path.clone(), read_file(&folder, file)?))).collect()
}

fn read_file(folder: &Path, file: &File) -> Result<String, Unusable> {
    let wrong = |what: &str| Unusable::Wrong(format!("{} {what}", file.path));
    if !plain_path(&file.path) || file.bytes > MAX_FILE_BYTES {
        return Err(wrong("is not a usable manifest entry"));
    }
    let path: PathBuf = folder.join(&file.path).canonicalize().map_err(|_| wrong("is missing"))?;
    // A link out of the folder is not a file of the folder.
    if !path.starts_with(folder) {
        return Err(wrong("is outside the folder"));
    }
    let opened = std::fs::File::open(&path).map_err(|_| wrong("cannot be read"))?;
    let metadata = opened.metadata().map_err(|_| wrong("cannot be read"))?;
    if !metadata.is_file() || metadata.len() != file.bytes {
        return Err(wrong("is not the pinned size"));
    }
    let mut bytes = Vec::with_capacity(file.bytes as usize);
    opened.take(file.bytes + 1).read_to_end(&mut bytes).map_err(|_| wrong("cannot be read"))?;
    if bytes.len() as u64 != file.bytes || format!("{:x}", Sha256::digest(&bytes)) != file.sha256 {
        return Err(wrong("is not the pinned file"));
    }
    String::from_utf8(bytes).map_err(|_| wrong("is not text"))
}

fn plain_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 512
        && !path.contains(['\0', '\\', ':'])
        && path.split('/').all(|part| !part.is_empty() && part != "." && part != "..")
}

/// The files of the manifest's set `name` under the content folder `root`, or
/// nothing when the set cannot be used. A folder that is there but wrong is
/// worth one line to whoever runs the process; an absent one is not.
pub(crate) fn load(root: Option<&Path>, name: &str) -> Vec<(String, String)> {
    let (Some(root), Some(set)) = (root, set(name)) else {
        return Vec::new();
    };
    match read(root, set) {
        Ok(files) => files,
        Err(Unusable::Absent) => Vec::new(),
        Err(Unusable::Wrong(why)) => {
            eprintln!("Roblox content {} is not used: {why}", root.join(&set.folder).display());
            Vec::new()
        }
    }
}

#[cfg(test)]
#[path = "roblox_content_tests.rs"]
pub(crate) mod tests;
