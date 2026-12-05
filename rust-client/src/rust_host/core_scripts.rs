//! The CoreScript modules under `CoreGui.RobloxGui.Modules`.
//!
//! A Roblox client keeps its own interface code in CoreGui: the ScreenGui
//! `RobloxGui` holds a `Modules` folder of ModuleScripts. Game scripts cannot
//! see CoreGui, but an executor's scripts can, and they read it (parenting
//! their interface to `CoreGui.RobloxGui`, walking its modules with
//! `getscriptclosure`). Rove always gives CoreGui its `RobloxGui` with a
//! `Modules` folder. The modules in it are Roblox's own files, which are not
//! Rove's to distribute: they are read from the content folder
//! (`crate::roblox_content`, set `core-scripts`), one small, dependency-light
//! part of the client's tree, `Modules.Common`, at the pinned client version.
//! Each `.lua` file is a ModuleScript and each directory a Folder, as in the
//! client. Without those files `Modules` is empty.
//!
//! A second, optional set, `core-scripts-removed` (the folder
//! `core-scripts/removed`), holds modules Roblox has since removed from the
//! client, at the last text it published. Scripts written against older
//! clients still name them: the UNC environment check reads
//! `Modules.Common.Constants` for its getscriptclosure test, and Roblox removed
//! that module in client 0.657 (January 2025), so on a current client that
//! check fails with "Constants is not a valid member". With that folder in
//! place such scripts find the module; without it CoreGui has exactly the
//! pinned client's modules. Whoever runs Rove chooses by placing the folder.

use serde_json::{json, Value as Json};
use std::{path::Path, sync::Arc};

/// One ModuleScript below `CoreGui.RobloxGui`.
pub(super) struct Module {
    /// Its place in the tree, `Modules/Common/CommonUtil`: the last name is the
    /// ModuleScript and the ones before it are Folders.
    pub path: String,
    /// What the script-code lookup answers for it (`Lifecycle::builtin_sources`).
    pub item: Arc<Json>,
}

/// The modules the content folder `root` provides.
pub(super) fn modules_in(root: Option<&Path>) -> Vec<Module> {
    let pinned = modules(crate::roblox_content::load(root, "core-scripts"));
    if pinned.is_empty() {
        return pinned;
    }
    with_removed(pinned, modules(crate::roblox_content::load(root, "core-scripts-removed")))
}

/// The client's modules and, beside them, the removed ones. A removed module
/// never takes the place of one the pinned client has, and there are none
/// without the client's own tree (they require modules of it).
pub(super) fn with_removed(mut pinned: Vec<Module>, removed: Vec<Module>) -> Vec<Module> {
    if pinned.is_empty() {
        return pinned;
    }
    for module in removed {
        if pinned.iter().all(|kept| kept.path != module.path) {
            pinned.push(module);
        }
    }
    pinned
}

/// `files` are `(path with .lua, text)` as the client's CoreScripts folder has them.
pub(super) fn modules(files: Vec<(String, String)>) -> Vec<Module> {
    files
        .into_iter()
        .filter_map(|(file, source)| {
            let path = file.strip_suffix(".lua")?.to_owned();
            let item = Arc::new(json!({
                "class_name": "ModuleScript",
                "source": source,
                "repository_path": format!("scripts/CoreScripts/{file}"),
            }));
            Some(Module { path, item })
        })
        .collect()
}

/// The modules of this process: the content folder is read once.
#[cfg(not(test))]
pub(super) fn shipped() -> Arc<Vec<Module>> {
    static SHIPPED: std::sync::OnceLock<Arc<Vec<Module>>> = std::sync::OnceLock::new();
    SHIPPED
        .get_or_init(|| {
            Arc::new(modules_in(crate::engine_services::local_text::default_content_root().as_deref()))
        })
        .clone()
}

#[cfg(test)]
thread_local! {
    /// What the VMs a test makes on its own thread find. Empty unless the test
    /// says otherwise, so no lib test depends on this machine's content folder.
    pub(super) static TEST_MODULES: std::cell::RefCell<Arc<Vec<Module>>> = Default::default();
}

#[cfg(test)]
pub(super) fn shipped() -> Arc<Vec<Module>> {
    TEST_MODULES.with(|modules| modules.borrow().clone())
}

#[cfg(test)]
#[path = "core_scripts_tests.rs"]
mod tests;
