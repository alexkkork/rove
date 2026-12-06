use super::{DATA, EnumItem, EnumType, Item, catalog, enum_item, enum_item_matches, install};
use crate::rust_host::values;
use mlua::{Lua, Value};
use serde_json::json;

fn runtime() -> Lua {
    let lua = Lua::new();
    install(&lua).expect("Enum install");
    lua
}

#[test]
fn enum_install_is_lazy_and_keeps_vm_heap_tiny() {
    assert_eq!(std::mem::size_of::<Item>(), 24);
    assert_eq!(std::mem::size_of::<EnumType>(), 16);
    assert_eq!(std::mem::size_of::<EnumItem>(), 40);

    // Every `&'static str` in the static catalog must point directly into `DATA`.
    let data_range = DATA.as_ptr() as usize..DATA.as_ptr() as usize + DATA.len();
    for (&enum_name, items) in catalog() {
        assert!(data_range.contains(&(enum_name.as_ptr() as usize)));
        assert_eq!(items.len(), items.capacity());
        for item in items {
            assert!(data_range.contains(&(item.name.as_ptr() as usize)));
        }
    }

    let lua = Lua::new();
    // The shared userdata __index/__newindex wrappers are compiled once per VM
    // by whichever userdata comes first; warm them so only Enum is measured.
    struct Warm;
    impl mlua::UserData for Warm {
        fn add_methods<M: mlua::UserDataMethods<Self>>(m: &mut M) {
            m.add_meta_method(mlua::MetaMethod::Index, |_, _, ()| Ok(()));
        }
    }
    let _warm = lua.create_userdata(Warm).expect("warm userdata");
    lua.gc_collect().expect("initial gc");
    let before = lua.used_memory();
    install(&lua).expect("Enum install");
    lua.gc_collect().expect("post-install gc");
    let after = lua.used_memory();
    let delta = after.saturating_sub(before);

    // Force full catalog materialization afterwards to measure what eager install used to cost.
    lua.load("for _, e in ipairs(Enum:GetEnums()) do e:GetEnumItems() end")
        .exec()
        .expect("materialize all enums");
    lua.gc_collect().expect("post-materialize gc");
    let full_materialized = lua.used_memory();
    println!(
        "enum_install lua.used_memory(): bare_vm={before} B, after_install={after} B (delta={delta} B), full_materialized={full_materialized} B (saved={} B)",
        full_materialized.saturating_sub(after)
    );

    assert!(
        // The total includes the warmed shared userdata wrappers (paid once
        // per VM by any userdata), so only Enum's own delta is bounded.
        delta < 16 * 1024,
        "expected Enum install heap delta < 16 KiB (total < 512 KiB over bare Lua::new()={before} B), got after={after} B (delta={delta} B)"
    );
    assert!(
        full_materialized.saturating_sub(after) > 512 * 1024,
        "expected lazy install ({after} B) to be drastically smaller than full materialization ({full_materialized} B)"
    );
}

#[test]
fn enum_lookup_accepts_colon_and_bound_dot_calls() {
    runtime()
        .load(
            r#"
        local e=Enum.BulkMoveMode
        assert(e:FromName("FireAllEvents")==e.FireAllEvents)
        assert(e:FromValue(1)==e.FireCFrameChanged)
        -- Roblox: the Enum is self, so a bound dot call is an error and any
        -- Enum passed as self is the one searched.
        assert(not pcall(e.FromName,"FireAllEvents"))
        assert(not pcall(e.FromValue,1))
        assert(e:FromName("missing")==nil and e:FromValue(-1)==nil)
        assert(e.FromName(Enum.Material,"FireAllEvents")==nil)
        assert(e.FromName(Enum.Material,"Plastic")==Enum.Material.Plastic)
        assert(e.FromValue(e,1,2)==e.FireCFrameChanged)
    "#,
        )
        .exec()
        .unwrap();
}

#[test]
fn enum_items_are_canonical_read_only_and_have_aliases() {
    let lua = runtime();
    let (same, val, name, type_name, alias, count): (bool, i32, String, String, bool, usize) = lua
        .load(
            r#"
            local key = Enum.KeyCode.Unknown
            local items = Enum.KeyCode:GetEnumItems()
            return rawequal(key, Enum.KeyCode.None), key.Value, key.Name,
                tostring(key.EnumType),
                rawequal(Enum.RaycastFilterType.Blacklist, Enum.RaycastFilterType.Exclude)
                    and rawequal(Enum.RaycastFilterType.Whitelist, Enum.RaycastFilterType.Include)
                    and Enum.RaycastFilterType.Blacklist == Enum.RaycastFilterType.Exclude,
                #Enum:GetEnums()
        "#,
        )
        .eval()
        .expect("enum behavior");
    assert!(same);
    assert_eq!((val, name, type_name), (0, "None".into(), "KeyCode".into()));
    assert!(alias);
    assert!(count >= 80);
    let write_ok: bool = lua
        .load(
            r#"
            return typeof(Enum) == "Enums"
                and not pcall(function() Enum.KeyCode.None.Value = 7 end)
                and not pcall(function() Enum.KeyCode.None = 7 end)
                and not pcall(function() Enum.Other = 1 end)
                and not pcall(function() rawset(Enum, "Other", 1) end)
                and not pcall(function() setmetatable(Enum, {}) end)
        "#,
        )
        .eval()
        .expect("enum write probe");
    assert!(write_ok);
}

#[test]
fn enum_rawequal_identity_holds_across_all_materialization_paths() {
    let lua = runtime();

    // Materialize items first via Rust `enum_item` and JSON `$enum` decode BEFORE Luau touches those types.
    let rust_normal = enum_item(&lua, "NormalId", "Top").expect("NormalId.Top");
    let json_named = values::from_json(
        &lua,
        &json!({"$enum":{"type":"EasingStyle","name":"Bounce","value":6}}),
    )
    .expect("decode named $enum");
    let json_compact = values::from_json(
        &lua,
        &json!({"$enum":{"type":"PathWaypointAction","value":1}}),
    )
    .expect("decode compact $enum");

    let globals = lua.globals();
    globals.set("__rust_normal", rust_normal).unwrap();
    globals.set("__json_named", json_named).unwrap();
    globals.set("__json_compact", json_compact).unwrap();

    lua.load(
        r#"
        -- First touch via FromName, FromValue, and GetEnumItems on cold EnumTypes:
        local from_name_first = Enum.PathStatus:FromName("ClosestNoPath")
        local from_value_first = Enum.CameraType:FromValue(6)
        local axis_items = Enum.Axis:GetEnumItems()

        assert(rawequal(from_name_first, Enum.PathStatus.ClosestNoPath))
        assert(rawequal(from_name_first, Enum.PathStatus:FromValue(1)))
        assert(rawequal(from_value_first, Enum.CameraType.Scriptable))
        assert(rawequal(from_value_first, Enum.CameraType:FromName("Scriptable")))
        assert(rawequal(axis_items[2], Enum.Axis.Y))
        assert(rawequal(axis_items[2], Enum.Axis:FromName("Y")))
        assert(rawequal(axis_items[2], Enum.Axis:FromValue(1)))

        -- First touch via Rust helper & $enum codec matches subsequent Luau lookups:
        assert(rawequal(__rust_normal.EnumType, Enum.NormalId))
        assert(rawequal(__rust_normal, Enum.NormalId.Top))
        assert(rawequal(__rust_normal, Enum.NormalId:FromName("Top")))
        assert(rawequal(__rust_normal, Enum.NormalId:FromValue(1)))

        assert(rawequal(__json_named.EnumType, Enum.EasingStyle))
        assert(rawequal(__json_named, Enum.EasingStyle.Bounce))
        assert(rawequal(__json_compact.EnumType, Enum.PathWaypointAction))
        assert(rawequal(__json_compact, Enum.PathWaypointAction.Jump))

        -- KeyCode self-field & repeated EnumType / EnumItem accesses:
        assert(rawequal(Enum.KeyCode, Enum.KeyCode))
        assert(rawequal(Enum.KeyCode.A, Enum.KeyCode.A))
        assert(rawequal(Enum.KeyCode.A.KeyCode, Enum.KeyCode.A))
        assert(Enum.NormalId.Top.KeyCode == nil)
        assert(rawequal(Enum.KeyCode.A.EnumType, Enum.KeyCode))

        -- GetEnums() (both dot and colon) preserves catalog order and canonical EnumType identity
        -- for types accessed both BEFORE and AFTER GetEnums():
        local pre_accessed = Enum.KeyCode
        local all_dot = Enum.GetEnums()
        local all_colon = Enum:GetEnums()
        assert(#all_dot == #all_colon and #all_dot >= 600)
        local saw_keycode = false
        -- An Enum has no Name member on Roblox (checked: Enum.KeyCode.Name errors); its
        -- name is tostring(enum).
        for i = 1, #all_dot do
            local entry = all_dot[i]
            assert(rawequal(entry, all_colon[i]))
            assert(rawequal(entry, Enum[tostring(entry)]))
            if i > 1 then
                assert(tostring(all_dot[i - 1]) < tostring(entry))
            end
            if tostring(entry) == "KeyCode" then
                assert(rawequal(entry, pre_accessed))
                saw_keycode = true
            end
        end
        assert(saw_keycode)
        assert(rawequal(Enum.ZIndexBehavior, all_dot[#all_dot]))
    "#,
    )
    .exec()
    .expect("rawequal identity across all enum paths");
}

#[test]
fn enum_unknown_member_rejected_and_tag_round_trip_preserves_identity() {
    let lua = runtime();
    let unknown: bool = lua
        .load(
            r#"
            -- Like Roblox: Enum is userdata ("Enums") and unknown names error.
            return not pcall(function() return Enum.NoSuchEnum end)
                and not pcall(function() return Enum[123] end)
                and type(Enum) == "userdata"
                and typeof(Enum) == "Enums"
                and tostring(Enum) == "Enums"
                and getmetatable(Enum) == "The metatable is locked"
                and typeof(Enum.KeyCode) == "Enum"
                and typeof(Enum.KeyCode.A) == "EnumItem"
                and not pcall(function() return Enum.KeyCode.NotARealKey end)
        "#,
        )
        .eval()
        .expect("unknown enum probe");
    assert!(unknown);
    let tag = json!({"$enum":{"type":"EasingStyle","name":"Bounce","value":6}});
    let decoded = values::from_json(&lua, &tag).expect("decode enum");
    let encoded = values::to_json(&lua, &decoded).expect("encode enum");
    assert_eq!(encoded, tag);
    let value_only = values::from_json(
        &lua,
        &json!({"$enum":{"type":"PathWaypointAction","value":1}}),
    )
    .expect("decode compact enum");
    let Value::UserData(item) = value_only else {
        panic!("expected EnumItem")
    };
    assert!(enum_item_matches(&item, "PathWaypointAction").expect("item type"));
}

#[test]
fn enum_catalog_matches_the_live_roblox_listing() {
    // Roblox (checked with Enum:GetEnums() on a server, Dec 2026).
    let easing: Vec<_> = catalog()["EasingStyle"].iter().map(|item| (item.name, item.value)).collect();
    assert_eq!(easing.last(), Some(&("Spring", 12)));
    assert!(easing.contains(&("Bezier", 11)));
    assert!(catalog()["AudioCaptureMode"].is_empty());
    assert_eq!(catalog()["DomainType"].iter().map(|item| item.name).collect::<Vec<_>>(), ["Experience", "Group", "OAuth", "Global"]);
    assert!(!catalog().contains_key("PrimalPhysicsSolver"));
    let lua = runtime();
    lua.load("assert(#Enum.AudioCaptureMode:GetEnumItems() == 0 and Enum.EasingStyle.Bezier.Value == 11)")
        .exec()
        .unwrap();
}

/// The static API tables `build.rs` generates answer every lookup exactly as
/// the tables the engine used to build at startup from the parsed API dump
/// (the old loaders, kept here verbatim in spirit as the reference).
#[test]
fn static_api_tables_match_the_parsed_api_dump() {
    use super::{
        api, api_class_exists, api_class_is_service, api_event_parameters, api_member_kind,
        api_name_known, api_property_type, property_enum_ref,
    };
    use serde_json::Value as Json;
    use std::collections::{HashMap, HashSet};
    let text = std::fs::read_to_string(
        crate::runtime_sources::data_root().join("vendor/roblox-player-scripts-745/API-Dump.json"),
    )
    .unwrap();
    let dump: Json = serde_json::from_str(&text).unwrap();

    let mut kinds: HashMap<(String, String), &str> = HashMap::new();
    let mut types: HashMap<(String, String), (String, String)> = HashMap::new();
    let mut events: HashMap<(String, String), Vec<(String, String)>> = HashMap::new();
    let mut enum_refs: HashMap<(String, String), String> = HashMap::new();
    let mut classes: HashSet<String> = HashSet::new();
    let mut services: HashSet<String> = HashSet::new();
    let mut names: HashSet<String> = HashSet::new();
    let mut add = |value: &Json| {
        if let Some(text) = value.as_str() {
            names.insert(text.to_owned());
        }
    };
    for class in dump["Classes"].as_array().unwrap() {
        add(&class["Name"]);
        for member in class["Members"].as_array().into_iter().flatten() {
            add(&member["Name"]);
            add(&member["ValueType"]["Name"]);
            add(&member["ReturnType"]["Name"]);
            for parameter in member["Parameters"].as_array().into_iter().flatten() {
                add(&parameter["Type"]["Name"]);
            }
        }
    }
    for item in dump["Enums"].as_array().unwrap() {
        add(&item["Name"]);
        for entry in item["Items"].as_array().into_iter().flatten() {
            add(&entry["Name"]);
        }
    }
    for class in dump["Classes"].as_array().unwrap() {
        let Some(class_name) = class["Name"].as_str() else { continue };
        classes.insert(class_name.to_owned());
        if class["Tags"].as_array().is_some_and(|tags| tags.iter().any(|t| t.as_str() == Some("Service"))) {
            services.insert(class_name.to_owned());
        }
        for member in class["Members"].as_array().into_iter().flatten() {
            let Some(name) = member["Name"].as_str() else { continue };
            let key = (class_name.to_owned(), name.to_owned());
            let read_only = member["Tags"].as_array().is_some_and(|tags| tags.iter().any(|tag| tag == "ReadOnly"));
            kinds.insert(
                key.clone(),
                match member["MemberType"].as_str() {
                    Some("Function") => "Function",
                    Some("Event") => "Event",
                    Some("Callback") => "Callback",
                    _ if read_only => "ReadOnly",
                    _ => "Property",
                },
            );
            let category = member.get("ValueType").and_then(|v| v.get("Category")).and_then(Json::as_str);
            let type_name = member.get("ValueType").and_then(|v| v.get("Name")).and_then(Json::as_str);
            if member["MemberType"] == "Property" {
                if let (Some(c), Some(t)) = (category, type_name) {
                    types.insert(key.clone(), (c.to_owned(), t.to_owned()));
                }
            }
            if let (Some("Enum"), Some(t)) = (category, type_name) {
                enum_refs.insert(key.clone(), t.to_owned());
            }
            if member["MemberType"] == "Event" {
                let parameters = member["Parameters"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|p| {
                        (
                            p["Name"].as_str().unwrap_or_default().to_owned(),
                            p.get("Type").and_then(|v| v.get("Name")).and_then(Json::as_str).unwrap_or_default().to_owned(),
                        )
                    })
                    .collect();
                events.insert(key, parameters);
            }
        }
    }
    assert!(kinds.len() > 7000 && names.len() > 5000, "the dump loaded");

    // Every entry the reference tables hold, the static tables give back...
    for ((class, key), kind) in &kinds {
        assert_eq!(api_member_kind(class, key), Some(*kind), "{class}.{key}");
        assert_eq!(
            api_property_type(class, key).map(|(c, t)| (c.to_owned(), t.to_owned())),
            types.get(&(class.clone(), key.clone())).cloned(),
            "{class}.{key} type"
        );
        assert_eq!(
            property_enum_ref(class, key).map(str::to_owned),
            enum_refs.get(&(class.clone(), key.clone())).cloned(),
            "{class}.{key} enum"
        );
        assert_eq!(
            api_event_parameters(class, key).map(|p| p.map(|(a, b)| (a.to_owned(), b.to_owned())).collect::<Vec<_>>()),
            events.get(&(class.clone(), key.clone())).cloned(),
            "{class}.{key} parameters"
        );
    }
    for class in &classes {
        assert!(api_class_exists(class), "{class}");
        assert_eq!(api_class_is_service(class), services.contains(class), "{class} service");
    }
    for name in &names {
        assert!(api_name_known(name), "{name}");
    }
    // ...and they hold nothing more.
    assert_eq!(api::MEMBERS.len(), kinds.len());
    assert_eq!(api::CLASSES.len(), classes.len());
    assert_eq!(api::NAMES.len(), names.len());
    for (class, key, absent) in [("Part", "Nope", "Size"), ("Workspace", "size", "Gravity"), ("Nope", "Name", "Name")] {
        assert_eq!(api_member_kind(class, key), None);
        assert_eq!(api_member_kind("Nope", absent), None);
    }
    for name in ["Nope", "PLAYERS", "", "workspace "] {
        assert!(!api_name_known(name), "{name}");
        assert!(!api_class_exists(name), "{name}");
    }
    assert_eq!(api_member_kind("Instance", "Name"), Some("Property"));
    assert_eq!(api_member_kind("Object", "ClassName"), Some("ReadOnly"));
    assert_eq!(api_property_type("BasePart", "Size"), Some(("DataType", "Vector3")));
    assert_eq!(property_enum_ref("BasePart", "Material"), Some("Material"));
    assert!(api_class_is_service("Workspace") && !api_class_is_service("Part"));
    assert!(api_name_known("Plastic") && api_name_known("int"));
}
