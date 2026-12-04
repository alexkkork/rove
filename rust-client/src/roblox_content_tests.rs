use super::*;
use std::fs;

/// A content folder made by a test, removed when the test ends.
pub(crate) struct TestContent {
    pub root: PathBuf,
    pub set: Set,
}

impl TestContent {
    /// Writes `files` as a set under a new folder; the set pins exactly them.
    pub(crate) fn new(tag: &str, folder: &str, files: &[(&str, &str)]) -> Self {
        let root = std::env::temp_dir().join(format!("rove-content-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut pinned = Vec::new();
        for (path, text) in files {
            let at = root.join(folder).join(path);
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            fs::write(&at, text).unwrap();
            pinned.push(File {
                path: (*path).to_owned(),
                bytes: text.len() as u64,
                sha256: format!("{:x}", Sha256::digest(text.as_bytes())),
            });
        }
        Self { root, set: Set { folder: folder.to_owned(), files: pinned } }
    }

    pub(crate) fn path(&self, file: &str) -> PathBuf {
        self.root.join(&self.set.folder).join(file)
    }
}

impl Drop for TestContent {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// The content folder of this machine (`ROBLOX_CONTENT_DIR`) when it holds
/// the manifest's set `name` intact. Tests of Roblox's real files call this
/// and return early without it: the files are not in the repository.
pub(crate) fn installed(name: &str, test: &str) -> Option<PathBuf> {
    let root = std::env::var_os("ROBLOX_CONTENT_DIR").map(PathBuf::from);
    let found = root.as_deref().map(|root| read(root, set(name).expect("a set of the manifest")));
    match (root, found) {
        (Some(root), Some(Ok(_))) => Some(root),
        (_, found) => {
            let why = match found {
                None => "ROBLOX_CONTENT_DIR is not set".to_owned(),
                Some(Err(Unusable::Absent)) => "the content folder does not hold it".to_owned(),
                Some(Err(Unusable::Wrong(why))) => why,
                Some(Ok(_)) => unreachable!(),
            };
            eprintln!("SKIPPED {test}: needs Roblox's {name} files ({why}); see tools/fetch-roblox-content.py");
            None
        }
    }
}

#[test]
fn the_manifest_pins_every_file_of_every_set() {
    let manifest: Manifest = serde_json::from_str(include_str!("roblox_content_manifest.json")).unwrap();
    assert!(manifest.sets.contains_key("core-scripts"));
    assert!(manifest.sets.contains_key("core-scripts-removed"));
    assert!(manifest.sets.contains_key("avatar-scripts"));
    let mut folders = std::collections::HashSet::new();
    for (name, set) in &manifest.sets {
        assert!(plain_path(&set.folder), "{name}");
        assert!(folders.insert(set.folder.as_str()), "{name} shares a folder");
        assert!(!set.files.is_empty(), "{name}");
        let mut paths = std::collections::HashSet::new();
        for file in &set.files {
            assert!(plain_path(&file.path) && file.path.ends_with(".lua"), "{name} {}", file.path);
            assert!(paths.insert(file.path.as_str()), "{name} lists {} twice", file.path);
            assert!(file.bytes > 0 && file.bytes <= MAX_FILE_BYTES, "{name} {}", file.path);
            assert!(
                file.sha256.len() == 64 && file.sha256.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                "{name} {}",
                file.path
            );
        }
    }
}

#[test]
fn a_set_is_read_only_when_every_file_is_the_pinned_one() {
    let files = [("a.lua", "return 1\n"), ("deep/er/b.lua", "return 'two'\r\n")];
    let content = TestContent::new("read", "scripts/1.2.3", &files);
    let read_now = || read(&content.root, &content.set);
    assert_eq!(
        read_now().unwrap(),
        files.iter().map(|(path, text)| (path.to_string(), text.to_string())).collect::<Vec<_>>()
    );

    // the folder is not there
    assert_eq!(read(&content.root.join("elsewhere"), &content.set), Err(Unusable::Absent));
    assert!(load(Some(&content.root.join("elsewhere")), "core-scripts").is_empty());
    assert!(load(None, "core-scripts").is_empty());
    assert!(load(Some(&content.root), "no such set").is_empty());

    // one byte differs, the size does not
    fs::write(content.path("a.lua"), "return 2\n").unwrap();
    assert!(matches!(read_now(), Err(Unusable::Wrong(why)) if why.starts_with("a.lua ")));
    // the size differs
    fs::write(content.path("a.lua"), "return 1\n\n").unwrap();
    assert!(matches!(read_now(), Err(Unusable::Wrong(_))));
    fs::write(content.path("a.lua"), "return 1\n").unwrap();
    assert!(read_now().is_ok());

    // a file is missing
    fs::remove_file(content.path("deep/er/b.lua")).unwrap();
    assert!(matches!(read_now(), Err(Unusable::Wrong(why)) if why.starts_with("deep/er/b.lua ")));

    // a link to the same text outside the folder is not a file of the folder
    #[cfg(unix)]
    {
        fs::write(content.root.join("outside.lua"), "return 'two'\r\n").unwrap();
        std::os::unix::fs::symlink(content.root.join("outside.lua"), content.path("deep/er/b.lua")).unwrap();
        assert!(matches!(read_now(), Err(Unusable::Wrong(why)) if why.ends_with("is outside the folder")));
    }

    // a manifest cannot name a file outside its folder
    let mut escaping = content.set.clone();
    escaping.files[0].path = "../outside.lua".to_owned();
    assert!(matches!(read(&content.root, &escaping), Err(Unusable::Wrong(_))));
}
