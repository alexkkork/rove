// API probe: checks every scriptable member Roblox documents for client
// scripts against Rove. Opt-in (it's a report, not a pass/fail test):
//
//   cargo test --manifest-path rust-client/Cargo.toml --lib api_probe -- --ignored --nocapture
//
// Writes ~/artifacts/api-probe.json (or $ROVE_PROBE_OUT) and prints a summary.
// A member counts as working when reading it succeeds (properties), it is a
// callable function (methods), Connect works (events) or it accepts a
// function (callbacks). Server-only methods that fail with Roblox's client
// error still count as present.
use serde_json::{json, Value as Json};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

fn dump() -> Json {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../vendor/roblox-player-scripts-745/API-Dump.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("API dump")).expect("API dump json")
}

fn scriptable(member: &Json) -> bool {
    let tags: Vec<&str> = member["Tags"].as_array().map(|t| t.iter().filter_map(Json::as_str).collect()).unwrap_or_default();
    if tags.iter().any(|t| matches!(*t, "Deprecated" | "Hidden" | "NotScriptable" | "NotBrowsable")) {
        return false;
    }
    let security = match &member["Security"] {
        Json::String(s) => s.clone(),
        Json::Object(o) => o.get("Read").and_then(Json::as_str).unwrap_or("None").to_owned(),
        _ => "None".into(),
    };
    security == "None"
}

/// Classes and their scriptable members, inherited ones included.
fn plan(dump: &Json) -> Vec<(String, bool, Vec<(String, String)>)> {
    let classes: BTreeMap<String, &Json> =
        dump["Classes"].as_array().unwrap().iter().map(|c| (c["Name"].as_str().unwrap().to_owned(), c)).collect();
    let mut out = Vec::new();
    for (name, class) in &classes {
        let tags: Vec<&str> = class["Tags"].as_array().map(|t| t.iter().filter_map(Json::as_str).collect()).unwrap_or_default();
        let service = tags.contains(&"Service");
        if tags.contains(&"Deprecated") || (tags.contains(&"NotCreatable") && !service) {
            continue;
        }
        // Internal services with nothing of their own to script are noise.
        if service && !class["Members"].as_array().unwrap().iter().any(scriptable) {
            continue;
        }
        let mut members = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut cursor = Some(name.clone());
        while let Some(c) = cursor {
            let Some(class) = classes.get(&c) else { break };
            for m in class["Members"].as_array().unwrap() {
                let member = m["Name"].as_str().unwrap().to_owned();
                if scriptable(m) && seen.insert(member.clone()) {
                    members.push((member, m["MemberType"].as_str().unwrap().to_owned()));
                }
            }
            cursor = class["Superclass"].as_str().filter(|s| *s != "<<<ROOT>>>").map(str::to_owned);
        }
        out.push((name.clone(), service, members));
    }
    out
}

const PROBE: &str = r#"
local className, isService, members = ...
local ok, obj = pcall(function()
    if isService then return game:GetService(className) end
    return Instance.new(className)
end)
if not ok or obj == nil then return { __create = tostring(obj) } end
local result = {}
for _, m in members do
    local name, kind = m[1], m[2]
    local good, why = pcall(function()
        if kind == "Property" then
            local _ = obj[name]
        elseif kind == "Function" then
            local f = obj[name]
            if type(f) ~= "function" then error("not a function: " .. typeof(f)) end
        elseif kind == "Event" then
            local c = obj[name]:Connect(function() end)
            c:Disconnect()
        elseif kind == "Callback" then
            obj[name] = function() end
            obj[name] = nil
        end
    end)
    if not good then result[name] = kind .. ": " .. tostring(why) end
end
return result
"#;

#[test]
#[ignore]
fn api_probe() {
    let snapshot = json!({"version":1,"sequence":1,"services":{"Workspace":"ws","Players":"players"},"nodes":[
        {"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{},"server_owned":true},
        {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{},"server_owned":true},
        {"id":"players","class_name":"Players","name":"Players","parent":"game","properties":{},"server_owned":true},
        {"id":"player","class_name":"Player","name":"Tester","parent":"players","received_creation_complete":true,"properties":{"UserId":1},"server_owned":true}
    ]});
    let world = Rc::new(RefCell::new(super::world::World::from_snapshot(&snapshot, None).unwrap()));
    let lua = mlua::Lua::new();
    let sched = Rc::new(RefCell::new(super::scheduler::Scheduler::new()));
    super::scheduler::install(&lua, &sched).unwrap();
    super::install_bindings(&lua, &world).unwrap();
    let probe: mlua::Function = lua.load(PROBE).into_function().unwrap();

    let dump = dump();
    let mut report = serde_json::Map::new();
    let (mut classes, mut uncreatable, mut members, mut broken) = (0, 0, 0, 0);
    let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
    for (class, service, list) in plan(&dump) {
        classes += 1;
        members += list.len();
        let table = lua.create_table().unwrap();
        for (i, (name, kind)) in list.iter().enumerate() {
            let pair = lua.create_table().unwrap();
            pair.set(1, name.as_str()).unwrap();
            pair.set(2, kind.as_str()).unwrap();
            table.set(i + 1, pair).unwrap();
        }
        let result: mlua::Table = match probe.call((class.as_str(), service, table)) {
            Ok(t) => t,
            Err(e) => {
                report.insert(class.clone(), json!({"__probe": e.to_string()}));
                continue;
            }
        };
        let mut failures = serde_json::Map::new();
        for pair in result.pairs::<String, String>() {
            let (k, v) = pair.unwrap();
            if k == "__create" {
                uncreatable += 1;
                broken += list.len();
            } else {
                broken += 1;
                *by_kind.entry(v.split(':').next().unwrap_or("").to_owned()).or_default() += 1;
            }
            failures.insert(k, Json::String(v.chars().take(200).collect()));
        }
        if !failures.is_empty() {
            report.insert(class, Json::Object(failures));
        }
        // Keep each class's leftovers from piling up.
        let _ = lua.gc_collect();
    }
    let summary = json!({"classes":classes,"uncreatable":uncreatable,"members":members,"broken":broken,"broken_by_kind":by_kind});
    let out = std::env::var("ROVE_PROBE_OUT").unwrap_or_else(|_| format!("{}/artifacts/api-probe.json", std::env::var("HOME").unwrap()));
    std::fs::write(&out, serde_json::to_string_pretty(&json!({"summary":summary,"failures":report})).unwrap()).unwrap();
    println!("API PROBE {summary}\nreport: {out}");
}
