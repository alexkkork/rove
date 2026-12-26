//! The remote spy's replay sources against random values and hostile names.
//! A replay runs with the executor's rights, from text built out of game
//! data (remote and instance names, string arguments, table keys), so it
//! must say exactly what the game sent and nothing else: a name or string
//! that broke out of its literal would run the game's code as the executor.
//!
//! Each case fires a random call through the engine (`FireServer` with
//! values a game script could pass: every byte in strings and keys, nested
//! tables, datatypes, instances with hostile names), builds the spy's
//! replay from what was sent, runs it in an environment that records every
//! global it reads, and checks that it sent the very same call and read
//! only the globals a replay needs. `ROVE_FUZZ_ROUNDS=<n>` runs n times as
//! many cases.
use super::*;
use crate::rust_host::scheduler::{self, Scheduler};
use mlua::{Lua, Value as LuaValue};
use serde_json::json;

/// Names a game could give its remotes and instances: quotes, brackets,
/// comment and long-string markers, newlines, reserved words, member names,
/// control characters, an empty name, and twins of them.
const HOSTILE: [&str; 22] = [
    "Ping\"); game:GetService(\"Players\").LocalPlayer:Kick() --",
    "]]..(function() error('x') end)()..[[",
    "a\\\"b",
    "\\",
    "\n",
    "end",
    "Name",
    "Parent",
    "GetChildren",
    "FireServer",
    "",
    "--[[",
    "[=[",
    // (Not a NUL: a name ends at one, in the engine as in a real client, so
    // no instance can be named with it.)
    "\u{1}ctrl\u{7f}",
    "é漢✓😀",
    "1st",
    "with space",
    "tab\there",
    "Remote",
    "Remote",
    "\"",
    "'",
];

fn snapshot() -> Json {
    let mut nodes = vec![
        json!({"id":"game","class_name":"DataModel","name":"game","parent":null,"server_owned":true}),
        json!({"id":"rs","class_name":"ReplicatedStorage","name":"ReplicatedStorage","parent":"game","server_owned":true}),
        json!({"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","server_owned":true}),
        json!({"id":"players","class_name":"Players","name":"Players","parent":"game","server_owned":true}),
        json!({"id":"weird","class_name":"Folder","name":"Weird Folder","parent":"rs","server_owned":true}),
        json!({"id":"part","class_name":"Part","name":"Part","parent":"ws","server_owned":true}),
    ];
    // Remotes and instances with hostile names, nested two deep, each name twice
    // in some folder (so some are found by their place among twins).
    for (i, name) in HOSTILE.iter().enumerate() {
        let folder = format!("f{i}");
        nodes.push(json!({"id": folder, "class_name": "Folder", "name": name, "parent": "weird", "server_owned": true}));
        for (k, class) in ["RemoteEvent", "UnreliableRemoteEvent", "Part"].iter().enumerate() {
            nodes.push(json!({"id": format!("{folder}-{k}"), "class_name": class, "name": HOSTILE[(i + k) % HOSTILE.len()], "parent": folder, "server_owned": true}));
        }
    }
    json!({"version":1,"sequence":1,"local_player":null,
        "services":{"Workspace":"ws","ReplicatedStorage":"rs","Players":"players"},
        "nodes":nodes})
}

fn vm(snapshot: &Json) -> (Lua, WorldRef) {
    let world = Rc::new(RefCell::new(World::from_snapshot(snapshot, None).unwrap()));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(Scheduler::new()));
    lua.set_app_data(sched.clone());
    scheduler::install(&lua, &sched).unwrap();
    crate::rust_host::install_bindings(&lua, &world).unwrap();
    (lua, world)
}

fn received_view(snapshot: &Json) -> rove_client_core::world::WorldStore {
    let nodes: Vec<Json> = snapshot["nodes"].as_array().unwrap().iter().filter(|n| n["class_name"] != "DataModel").cloned().collect();
    rove_client_core::world::WorldStore::from_snapshot(&json!({"version":1,"sequence":1,"nodes":nodes})).unwrap()
}

fn fired(world: &WorldRef) -> Vec<Json> {
    crate::rust_host::remotes::drain_outbound(world)["remote_server_events"].as_array().cloned().unwrap_or_default()
}

/// Dictionaries in a fixed order (a table's order isn't part of what it holds).
fn canonical(value: &Json) -> Json {
    match value {
        Json::Object(map) if map.len() == 1 && map.contains_key("$remote_map") => {
            let mut entries: Vec<Json> =
                map["$remote_map"].as_array().unwrap().iter().map(|e| json!([e[0].clone(), canonical(&e[1])])).collect();
            entries.sort_by_key(|e| e[0].to_string());
            json!({"$remote_map": entries})
        }
        Json::Object(map) => Json::Object(map.iter().map(|(k, v)| (k.clone(), canonical(v))).collect()),
        Json::Array(items) => Json::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }
    fn chance(&mut self, one_in: u64) -> bool {
        self.below(one_in) == 0
    }
}

/// Bytes a game could put in a string: any of the 256, often the ones that
/// matter to a Luau literal, and whole UTF-8 characters.
fn bytes(rng: &mut Rng) -> Vec<u8> {
    let n = match rng.below(20) {
        0 => 0,
        1 => 200 + rng.below(400),
        _ => rng.below(24),
    };
    let mut out = Vec::new();
    while (out.len() as u64) < n {
        match rng.below(6) {
            0 => out.push(rng.next() as u8),
            1 => out.extend_from_slice([&b"\""[..], b"\\", b"]]", b"[[", b"--", b"\n", b"\r", b"\0", b"'", b"[=[", b"]=]", b"\\ddd"][rng.below(12) as usize]),
            2 => out.extend_from_slice("é漢✓😀".as_bytes()),
            3 => out.push(b'0' + rng.below(10) as u8),
            _ => out.push(32 + rng.below(95) as u8),
        }
    }
    out
}

/// A Luau literal for bytes, written independently of the spy's writer: every byte as `\ddd`.
fn literal(bytes: &[u8]) -> String {
    let mut s = String::from("\"");
    for b in bytes {
        s.push_str(&format!("\\{b:03}"));
    }
    s.push('"');
    s
}

/// A number a game can send, NaN (with any sign and payload) and the
/// infinities included.
fn number(rng: &mut Rng) -> String {
    match rng.below(14) {
        10 => ["0/0", "-(0/0)", "math.huge", "-math.huge"][rng.below(4) as usize].into(),
        11 | 12 => {
            // A NaN with random sign and payload, from its bytes.
            let bits = 0x7ff0_0000_0000_0000u64 | (rng.next() & 0x800f_ffff_ffff_ffff) | 1;
            format!("buffer.readf64(buffer.fromstring({}), 0)", literal(&bits.to_le_bytes()))
        }
        13 => "math.huge - math.huge".into(),
        0 => "1/3".into(),
        1 => "2^53 + 1".into(),
        2 => "-2^-1074".into(),
        3 => "-0".into(),
        4 => format!("{}", rng.below(1000) as i64 - 500),
        5 => format!("{}", (rng.next() as i64) >> rng.below(64)),
        _ => {
            // Any finite double, by its bits, written in a form Luau reads exactly.
            let v = loop {
                let v = f64::from_bits(rng.next());
                if v.is_finite() {
                    break v;
                }
            };
            format!("{v:e}")
        }
    }
}

/// A finite float32 (datatype components are float32 in the engine).
fn float(rng: &mut Rng) -> String {
    let v = loop {
        let v = f32::from_bits(rng.next() as u32);
        if v.is_finite() && v.abs() < 1e30 {
            break v;
        }
    };
    if rng.chance(3) { format!("{}", rng.below(200) as i64 - 100) } else { format!("{:e}", v as f64) }
}

/// A float32 component that isn't finite: NaN with any bits or an infinity.
fn odd_float(rng: &mut Rng) -> String {
    match rng.below(4) {
        0 => "0/0".into(),
        1 => ["math.huge", "-math.huge"][rng.below(2) as usize].into(),
        _ => {
            let bits = 0x7f80_0000u32 | (rng.next() as u32 & 0x803f_ffff) | 0x0040_0000;
            format!("buffer.readf32(buffer.fromstring({}), 0)", literal(&bits.to_le_bytes()))
        }
    }
}

/// A datatype value a game can send.
fn datatype(rng: &mut Rng) -> String {
    let f = |rng: &mut Rng| float(rng);
    let unit = |rng: &mut Rng| format!("{}", rng.below(1001) as f64 / 1000.0);
    let i16v = |rng: &mut Rng| format!("{}", rng.below(65536) as i64 - 32768);
    // A keypoint time strictly between the first and the last.
    let inner = |rng: &mut Rng| format!("{}", (1 + rng.below(998)) as f64 / 1000.0);
    if rng.chance(2) {
        return match rng.below(20) {
            0 => format!("Vector3.new({}, {}, {})", odd_float(rng), f(rng), odd_float(rng)),
            1 => format!("Ray.new(Vector3.new({}, {}, {}), Vector3.new({}, {}, {}))", f(rng), f(rng), f(rng), f(rng), f(rng), f(rng)),
            2 => format!("Region3.new(Vector3.new({}, {}, {}), Vector3.new({}, {}, {}))", f(rng), f(rng), f(rng), f(rng), f(rng), f(rng)),
            3 => format!("Vector3int16.new({}, {}, {})", i16v(rng), i16v(rng), i16v(rng)),
            4 => format!("Vector2int16.new({}, {})", i16v(rng), i16v(rng)),
            5 => format!(
                "Region3int16.new(Vector3int16.new({}, {}, {}), Vector3int16.new({}, {}, {}))",
                i16v(rng), i16v(rng), i16v(rng), i16v(rng), i16v(rng), i16v(rng)
            ),
            6 => format!(
                "NumberSequence.new({{NumberSequenceKeypoint.new(0, {}, {}), NumberSequenceKeypoint.new({}, {}), NumberSequenceKeypoint.new(1, {})}})",
                f(rng), unit(rng), inner(rng), f(rng), f(rng)
            ),
            7 => format!("NumberSequence.new({})", f(rng)),
            8 => format!(
                "ColorSequence.new({{ColorSequenceKeypoint.new(0, Color3.new({}, {}, {})), ColorSequenceKeypoint.new({}, Color3.fromRGB({}, 9, 9)), ColorSequenceKeypoint.new(1, Color3.new({}, 0, 1))}})",
                unit(rng), unit(rng), unit(rng), inner(rng), rng.below(256), unit(rng)
            ),
            9 => format!("NumberSequenceKeypoint.new({}, {}, {})", unit(rng), f(rng), unit(rng)),
            10 => format!("ColorSequenceKeypoint.new({}, Color3.new({}, {}, {}))", unit(rng), unit(rng), unit(rng), unit(rng)),
            11 => format!("Font.fromEnum(Enum.Font:FromValue({}))", rng.below(52)),
            12 => [
                "Font.new(\"rbxasset://fonts/families/GothamSSm.json\", Enum.FontWeight.Bold, Enum.FontStyle.Italic)",
                "Font.fromName(\"Michroma\")",
                "Font.fromId(12187365364)",
                "Font.new(\"rbxassetid://12187365364\")",
            ][rng.below(4) as usize]
                .into(),
            13 => format!(
                "Faces.new({})",
                ["Enum.NormalId.Top", "Enum.NormalId.Left", "Enum.NormalId.Front, Enum.NormalId.Back", ""][rng.below(4) as usize]
            ),
            14 => format!("Axes.new({})", ["Enum.Axis.X", "Enum.Axis.Y, Enum.Axis.Z", "Enum.NormalId.Front", ""][rng.below(4) as usize]),
            15 => format!(
                "TweenInfo.new({}, Enum.EasingStyle:FromValue({}), Enum.EasingDirection:FromValue({}), {}, {}, {})",
                unit(rng), rng.below(11), rng.below(3), rng.below(10) as i64 - 1, ["true", "false"][rng.below(2) as usize], unit(rng)
            ),
            16 => match rng.below(4) {
                0 => format!("PhysicalProperties.new({}, {}, {})", unit(rng), unit(rng), unit(rng)),
                1 => format!("PhysicalProperties.new({}, {}, {}, {}, {}, {})", f(rng), unit(rng), unit(rng), unit(rng), unit(rng), unit(rng)),
                2 => "PhysicalProperties.new(Enum.Material.Plastic)".into(),
                _ => "PhysicalProperties.new(nil)".into(),
            },
            17 => format!(
                "PathWaypoint.new(Vector3.new({}, {}, {}), Enum.PathWaypointAction:FromValue({}), {})",
                f(rng), f(rng), f(rng), rng.below(3), literal(&bytes(rng))
            ),
            18 => "PathWaypoint.new()".into(),
            _ => "TweenInfo.new()".into(),
        };
    }
    match rng.below(16) {
        0 => format!("Vector3.new({}, {}, {})", f(rng), f(rng), f(rng)),
        1 => format!("Vector2.new({}, {})", f(rng), f(rng)),
        2 => format!("Color3.fromRGB({}, {}, {})", rng.below(256), rng.below(256), rng.below(256)),
        3 => format!("Color3.new({}, {}, {})", unit(rng), unit(rng), unit(rng)),
        4 => format!("UDim2.new({}, {}, {}, {})", f(rng), rng.below(2000) as i64 - 1000, f(rng), rng.below(50)),
        5 => format!(
            "CFrame.new({}, {}, {}) * CFrame.Angles({}, {}, {})",
            rng.below(2000) as i64 - 1000, f(rng), rng.below(9), unit(rng), unit(rng), unit(rng)
        ),
        6 => format!("CFrame.new({}, {}, {})", f(rng), f(rng), f(rng)),
        7 => ["Enum.KeyCode.E", "Enum.Material.Neon", "Enum.HumanoidStateType.Jumping", "Enum.UserInputType.MouseButton1"][rng.below(4) as usize].into(),
        8 => format!("NumberRange.new({}, {})", rng.below(10), 10 + rng.below(10)),
        9 => format!("Rect.new({}, {}, {}, {})", f(rng), f(rng), f(rng), f(rng)),
        10 => format!("BrickColor.new({})", [1, 21, 194, 1001, 1004][rng.below(5) as usize]),
        11 => format!("DateTime.fromUnixTimestampMillis({})", rng.below(4_000_000_000_000)),
        12 => format!("buffer.fromstring({})", literal(&bytes(rng))),
        13 => format!("UDim.new({}, {})", unit(rng), rng.below(100)),
        14 => format!("CFrame.lookAt(Vector3.new({}, {}, {}), Vector3.new({}, 1, {}))", rng.below(100), rng.below(100), rng.below(100), rng.below(100) + 200, rng.below(50)),
        _ => format!("Vector3.new({}, {}, {})", rng.below(65536) as i64 - 32768, rng.below(100), rng.below(7)),
    }
}

/// A random argument as Luau source (`__objs` holds the instances it may name).
fn value(rng: &mut Rng, depth: u32, objects: usize) -> String {
    let leaf = depth >= 3 || rng.chance(2);
    if rng.chance(12) {
        // Sent as nil.
        return ["function() end", "print", "coroutine.create(print)", "newproxy()", "nil"][rng.below(5) as usize].into();
    }
    match rng.below(if leaf { 6 } else { 8 }) {
        0 => ["true", "false"][rng.below(2) as usize].into(),
        1 => number(rng),
        2 | 3 => literal(&bytes(rng)),
        4 => datatype(rng),
        5 => format!("__objs[{}]", 1 + rng.below(objects as u64)),
        6 => {
            let n = rng.below(6);
            let items: Vec<String> = (0..n).map(|_| value(rng, depth + 1, objects)).collect();
            format!("{{{}}}", items.join(", "))
        }
        _ => {
            let n = 1 + rng.below(5);
            let mut keys: Vec<Vec<u8>> = Vec::new();
            let mut fields = Vec::new();
            for _ in 0..n {
                let key = if rng.chance(3) {
                    ["end", "Name", "_x", "and", "nil", "x1", "continue", "type"][rng.below(8) as usize].as_bytes().to_vec()
                } else {
                    bytes(rng)
                };
                if keys.contains(&key) {
                    continue;
                }
                fields.push(format!("[{}] = {}", literal(&key), value(rng, depth + 1, objects)));
                keys.push(key);
            }
            format!("{{{}}}", fields.join(", "))
        }
    }
}

/// The globals a replay may read; anything else would mean its text ran code of its own.
const ALLOWED: [&str; 31] = [
    "game", "workspace", "print", "math", "Vector3", "Vector2", "Vector3int16", "Vector2int16", "Region3int16", "Color3",
    "UDim", "UDim2", "CFrame", "Enum", "NumberRange", "Rect", "Region3", "BrickColor", "DateTime", "buffer", "Ray",
    "NumberSequence", "NumberSequenceKeypoint", "ColorSequence", "ColorSequenceKeypoint", "Font", "Faces", "TweenInfo",
    "Axes", "PhysicalProperties", "PathWaypoint",
];

#[test]
fn replays_of_random_calls_send_the_same_call_and_read_only_what_they_need() {
    crate::net_inspector::forget_ranks();
    let snapshot = snapshot();
    let (lua, world) = vm(&snapshot);
    let store = received_view(&snapshot);
    let view = store.view();
    // The instances arguments may name: the hostile ones and two ordinary ones.
    lua.load(
        "__objs = game:GetService('ReplicatedStorage'):FindFirstChild('Weird Folder'):GetDescendants()
         table.insert(__objs, workspace.Part)
         table.insert(__objs, game:GetService('ReplicatedStorage'))",
    )
    .exec()
    .unwrap();
    let objects: usize = lua.load("return #__objs").eval().unwrap();
    assert!(objects > 60, "{objects} instances to name");
    // Every remote under the hostile folders, by id.
    let remotes: Vec<String> = (0..HOSTILE.len()).flat_map(|i| [format!("f{i}-0"), format!("f{i}-1")]).collect();
    // Records each global the replay reads.
    let read: std::rc::Rc<RefCell<Vec<String>>> = Default::default();
    let log = read.clone();
    let globals = lua.globals();
    let env = lua.create_table().unwrap();
    let meta = lua.create_table().unwrap();
    meta.set(
        "__index",
        lua.create_function(move |_, (_, key): (LuaValue, LuaValue)| {
            if let LuaValue::String(name) = &key {
                log.borrow_mut().push(name.to_string_lossy());
            }
            globals.raw_get::<LuaValue>(key)
        })
        .unwrap(),
    )
    .unwrap();
    env.set_metatable(Some(meta)).unwrap();
    let rounds = std::env::var("ROVE_FUZZ_ROUNDS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(1).max(1);
    let mut rng = Rng(0x7265_706c_6179);
    let mut checked = 0;
    for case in 0..600 * rounds {
        let remote = &remotes[rng.below(remotes.len() as u64) as usize];
        let n = rng.below(5);
        let args: Vec<String> = (0..n).map(|_| value(&mut rng, 0, objects)).collect();
        let index = remote[1..].split('-').next().unwrap().parse::<usize>().unwrap();
        let kind = remote.rsplit('-').next().unwrap().parse::<usize>().unwrap();
        // Find the remote the way a game script would: by walking from the folder's index.
        let call = format!(
            "local folder = game:GetService('ReplicatedStorage'):FindFirstChild('Weird Folder'):GetChildren()[{}]
             folder:GetChildren()[{}]:FireServer({})",
            index + 1,
            kind + 1,
            args.join(", ")
        );
        lua.load(call.as_str()).exec().unwrap_or_else(|e| panic!("case {case}: the original call failed: {e}\n{call}"));
        let first = fired(&world);
        assert_eq!(first.len(), 1, "case {case}: {call}");
        let arguments = first[0]["arguments"].as_array().unwrap().clone();
        let node = first[0]["node"].as_str().unwrap_or_else(|| panic!("case {case}: no node in {}", first[0])).to_owned();
        assert_eq!(&node, remote, "case {case}: the call went to another remote");
        let replay = crate::net_inspector::RemoteCall { kind: "FireServer", ..Default::default() }.replay(&view, &node, &arguments);
        let Some(source) = replay.luau else {
            // Only size may stop a replay of these values.
            assert_eq!(replay.why.as_deref(), Some("This call is too large to replay (over 64 KiB as Luau)"), "case {case}: {call}");
            continue;
        };
        read.borrow_mut().clear();
        lua.load(source.as_str())
            .set_environment(env.clone())
            .exec()
            .unwrap_or_else(|e| panic!("case {case}: the replay failed: {e}\n{source}\nfrom {call}"));
        let again = fired(&world);
        assert_eq!(again.len(), 1, "case {case}: the replay fired {} calls\n{source}", again.len());
        assert_eq!(canonical(&again[0]), canonical(&first[0]), "case {case}: the replay sent something else\n{source}\nfrom {call}");
        for name in read.borrow().iter() {
            assert!(ALLOWED.contains(&name.as_str()), "case {case}: the replay read the global {name:?}\n{source}");
        }
        checked += 1;
    }
    assert!(checked > 500 * rounds, "{checked} replays checked");
}
