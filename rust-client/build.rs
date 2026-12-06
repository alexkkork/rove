use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

fn track_runtime(path: &Path) {
    for entry in fs::read_dir(path).expect("runtime sources unavailable") {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            if !matches!(
                entry.file_name().to_str(),
                Some("build" | "launcher" | "tests" | "__pycache__")
            ) {
                track_runtime(&path);
            }
        } else if path.file_name().and_then(|v| v.to_str()) == Some("CMakeLists.txt")
            || matches!(
                path.extension().and_then(|v| v.to_str()),
                Some("cpp" | "h" | "hpp" | "inc" | "json" | "cmake" | "py")
            )
        {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}

fn checked(command: &mut Command) {
    let status = command.status().expect("could not start native build tool");
    assert!(status.success(), "native build failed: {command:?}");
}

/// The reflection tables the engine reads from the pinned API dump, as plain
/// integer arrays plus one string arena (see `rust_host::enums::api`). They sit
/// in the binary's read-only data, so every worker process on a machine shares
/// one copy, and nothing is parsed at startup. Each string is packed as
/// `offset << 8 | len` into the arena; `u32::MAX` is "none".
fn generate_api_tables(root: &Path) {
    use std::collections::{BTreeMap, BTreeSet, HashMap};
    use std::fmt::Write as _;
    let dump_path = root.join("vendor/roblox-player-scripts-745/API-Dump.json");
    println!("cargo:rerun-if-changed={}", dump_path.display());
    let text = fs::read_to_string(&dump_path).expect("pinned API dump unavailable");
    let dump: serde_json::Value = serde_json::from_str(&text).expect("pinned API dump is not JSON");

    #[derive(Default)]
    struct Member {
        kind: u32,
        property_type: Option<(String, String)>,
        enum_name: Option<String>,
        parameters: Option<Vec<(String, String)>>,
    }
    #[derive(Default)]
    struct Class {
        service: bool,
        members: BTreeMap<String, Member>,
    }
    // Merged the way the old per-table loaders did: a later declaration of the
    // same class or member overwrites what each table took from an earlier one.
    let mut classes: BTreeMap<String, Class> = BTreeMap::new();
    let mut names: BTreeSet<String> = BTreeSet::new();
    let add_name = |names: &mut BTreeSet<String>, value: &serde_json::Value| {
        if let Some(text) = value.as_str() {
            names.insert(text.to_owned());
        }
    };
    for class in dump["Classes"].as_array().into_iter().flatten() {
        add_name(&mut names, &class["Name"]);
        for member in class["Members"].as_array().into_iter().flatten() {
            add_name(&mut names, &member["Name"]);
            add_name(&mut names, &member["ValueType"]["Name"]);
            add_name(&mut names, &member["ReturnType"]["Name"]);
            for parameter in member["Parameters"].as_array().into_iter().flatten() {
                add_name(&mut names, &parameter["Type"]["Name"]);
            }
        }
        let Some(class_name) = class["Name"].as_str() else { continue };
        let entry = classes.entry(class_name.to_owned()).or_default();
        if class["Tags"].as_array().is_some_and(|tags| tags.iter().any(|t| t.as_str() == Some("Service"))) {
            entry.service = true;
        }
        for member in class["Members"].as_array().into_iter().flatten() {
            let Some(name) = member["Name"].as_str() else { continue };
            let slot = entry.members.entry(name.to_owned()).or_default();
            let read_only =
                member["Tags"].as_array().is_some_and(|tags| tags.iter().any(|tag| tag == "ReadOnly"));
            slot.kind = match member["MemberType"].as_str() {
                Some("Function") => 2,
                Some("Event") => 3,
                Some("Callback") => 4,
                _ if read_only => 1,
                _ => 0,
            };
            let category = member.get("ValueType").and_then(|v| v.get("Category")).and_then(|v| v.as_str());
            let type_name = member.get("ValueType").and_then(|v| v.get("Name")).and_then(|v| v.as_str());
            if member["MemberType"] == "Property" {
                if let (Some(category), Some(type_name)) = (category, type_name) {
                    slot.property_type = Some((category.to_owned(), type_name.to_owned()));
                }
            }
            if let (Some("Enum"), Some(type_name)) = (category, type_name) {
                slot.enum_name = Some(type_name.to_owned());
            }
            if member["MemberType"] == "Event" {
                slot.parameters = Some(
                    member["Parameters"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|parameter| {
                            (
                                parameter["Name"].as_str().unwrap_or_default().to_owned(),
                                parameter
                                    .get("Type")
                                    .and_then(|v| v.get("Name"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or_default()
                                    .to_owned(),
                            )
                        })
                        .collect(),
                );
            }
        }
    }
    for item in dump["Enums"].as_array().into_iter().flatten() {
        add_name(&mut names, &item["Name"]);
        for entry in item["Items"].as_array().into_iter().flatten() {
            add_name(&mut names, &entry["Name"]);
        }
    }

    let mut arena = String::new();
    let mut interned: HashMap<String, u32> = HashMap::new();
    let mut pack = |text: &str| -> u32 {
        if let Some(&packed) = interned.get(text) {
            return packed;
        }
        assert!(text.len() < 255 && arena.len() < (1 << 24), "API dump string too long to pack");
        let packed = (arena.len() as u32) << 8 | text.len() as u32;
        arena.push_str(text);
        interned.insert(text.to_owned(), packed);
        packed
    };
    const NONE: u32 = u32::MAX;
    let mut class_rows = String::new();
    let mut member_rows = String::new();
    let mut parameter_rows = String::new();
    let (mut member_count, mut parameter_count) = (0u32, 0u32);
    for (name, class) in &classes {
        let start = member_count;
        for (member_name, member) in &class.members {
            let (category, type_name) = match &member.property_type {
                Some((category, type_name)) => (pack(category), pack(type_name)),
                None => (NONE, NONE),
            };
            let enum_name = member.enum_name.as_deref().map_or(NONE, &mut pack);
            let (first, count) = match &member.parameters {
                Some(list) => {
                    let first = parameter_count;
                    for (parameter, type_name) in list {
                        let _ = write!(parameter_rows, "[{},{}],", pack(parameter), pack(type_name));
                        parameter_count += 1;
                    }
                    (first, list.len() as u32)
                }
                None => (0, NONE),
            };
            let _ = write!(
                member_rows,
                "[{},{},{},{},{},{},{}],",
                pack(member_name),
                member.kind,
                category,
                type_name,
                enum_name,
                first,
                count
            );
            member_count += 1;
        }
        let _ = write!(class_rows, "[{},{},{},{}],", pack(name), start, member_count, class.service as u32);
    }
    let name_rows: String = names.iter().map(|name| format!("{},", pack(name))).collect();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("api_strings.txt"), &arena).unwrap();
    let source = format!(
        "pub(super) static STRINGS: &str = include_str!(concat!(env!(\"OUT_DIR\"), \"/api_strings.txt\"));\n\
         pub(super) static CLASSES: [[u32; 4]; {}] = [{class_rows}];\n\
         pub(super) static MEMBERS: [[u32; 7]; {member_count}] = [{member_rows}];\n\
         pub(super) static PARAMETERS: [[u32; 2]; {parameter_count}] = [{parameter_rows}];\n\
         pub(super) static NAMES: [u32; {}] = [{name_rows}];\n",
        classes.len(),
        names.len(),
    );
    fs::write(out.join("api_tables.rs"), source).unwrap();
}

fn main() {
    let workspace = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).parent().unwrap().to_path_buf();
    generate_api_tables(&workspace);
    if env::var_os("CARGO_FEATURE_RUST_HOST").is_some() {
        // the rust host links only the pinned vm through rove-runtime-sys
        return;
    }
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .parent()
        .unwrap()
        .to_path_buf();
    let runtime = root.join("runtime");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("native");
    let toolchain = env::var_os("ROVE_CMAKE_TOOLCHAIN_FILE");
    assert!(
        env::var("HOST").unwrap() == env::var("TARGET").unwrap() || toolchain.is_some(),
        "cross-compilation requires ROVE_CMAKE_TOOLCHAIN_FILE and a Cargo target linker"
    );
    let mut configure = Command::new("cmake");
    configure
        .arg("-S")
        .arg(&runtime)
        .arg("-B")
        .arg(&out)
        .arg("-DCMAKE_BUILD_TYPE=Release");
    // cmake under rosetta can pick x86_64 even when cargo is building arm64.
    // make the native libraries match the rust executable or linking breaks.
    if env::var("CARGO_CFG_TARGET_OS").unwrap() == "macos" {
        let architecture = match env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
            "aarch64" => "arm64",
            "x86_64" => "x86_64",
            other => panic!("unsupported macOS native architecture: {other}"),
        };
        configure.arg(format!("-DCMAKE_OSX_ARCHITECTURES={architecture}"));
    }
    if let Some(path) = toolchain {
        let path = PathBuf::from(path)
            .canonicalize()
            .expect("CMake toolchain file is unavailable");
        println!("cargo:rerun-if-changed={}", path.display());
        configure.arg(format!("-DCMAKE_TOOLCHAIN_FILE={}", path.display()));
    }
    checked(&mut configure);
    let jobs = env::var("NUM_JOBS").unwrap_or("2".into());
    checked(Command::new("cmake").arg("--build").arg(&out).args([
        "--config",
        "Release",
        "--target",
        "headless_luau_bridge",
        "--parallel",
        &jobs,
    ]));
    let allocator_probe = env::var_os("CARGO_FEATURE_ALLOCATOR_MIMALLOC").is_some()
        && env::var("CARGO_CFG_TARGET_OS").unwrap() == "macos";
    if allocator_probe {
        checked(Command::new("cmake").arg("--build").arg(&out).args([
            "--config",
            "Release",
            "--target",
            "mimalloc_ownership_probe",
            "--parallel",
            &jobs,
        ]));
        println!(
            "cargo:rerun-if-changed={}",
            runtime.join("tests/mimalloc_ownership_probe.cpp").display()
        );
    }
    // watch the .inc files too, so editing a binding actually triggers a rebuild.
    track_runtime(&runtime);
    println!(
        "cargo:rerun-if-changed={}",
        root.join("vendor/luau").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        root.join("vendor/lz4").display()
    );
    for variable in [
        "CXX",
        "CC",
        "CMAKE_GENERATOR",
        "CMAKE_PREFIX_PATH",
        "ROVE_CMAKE_TOOLCHAIN_FILE",
    ] {
        println!("cargo:rerun-if-env-changed={variable}");
    }
    println!("cargo:rustc-link-search=native={}", out.display());
    if allocator_probe {
        println!("cargo:rustc-link-lib=static=mimalloc_ownership_probe");
    }
    for lib in [
        "headless_luau_bridge",
        "Luau.Compiler",
        "Luau.VM",
        "Luau.Bytecode",
        "Luau.Config",
        "Luau.Ast",
        "Luau.Common",
    ] {
        println!("cargo:rustc-link-lib=static={lib}");
    }
    match env::var("CARGO_CFG_TARGET_OS").unwrap().as_str() {
        "macos" => println!("cargo:rustc-link-lib=c++"),
        "linux" => {
            println!("cargo:rustc-link-lib=stdc++");
            println!("cargo:rustc-link-lib=dl");
            println!("cargo:rustc-link-lib=static=rove_lz4");
        }
        "windows" => {
            println!("cargo:rustc-link-lib=bcrypt");
            println!("cargo:rustc-link-lib=static=rove_lz4");
            if let Some(prefix) = env::var_os("CMAKE_PREFIX_PATH") {
                for path in env::split_paths(&prefix) {
                    println!(
                        "cargo:rustc-link-search=native={}",
                        path.join("lib").display()
                    );
                }
            }
            if env::var("CARGO_CFG_TARGET_ENV").unwrap() == "gnu" {
                println!("cargo:rustc-link-lib=stdc++");
                // Rust's windows-gnu standard library already supplies its
                // pthread archive. A second DLL import duplicates its symbols.
            }
        }
        other => panic!("native runtime platform not yet supported: {other}"),
    }
    if env::var("CARGO_CFG_TARGET_OS").unwrap() != "windows" {
        println!("cargo:rustc-link-lib=pthread");
    }
}
