//! What a FireServer puts on the wire for NaN, the infinities and the engine
//! datatypes a 0.751 client serializes (its writer: sub_104FF6C60 type byte,
//! sub_104FF7100 value, sub_104F86138 type map): from the Luau call through the
//! VM's encoder and the transport's, then back through Rove's own decoder.
use super::super::{
    scheduler::{self, Scheduler},
    world::{World, WorldRef},
};
use mlua::Lua;
use rove_client_core::{
    replication::ReplicationDecoder,
    rpc::{encode_server_event, ServerEvent},
    schema::{ClassDesc, EventArgument, EventDesc, Schema},
    world::WorldStore,
};
use serde_json::{json, Value as Json};
use std::{cell::RefCell, rc::Rc};

fn setup() -> (Lua, WorldRef) {
    let snapshot = json!({"version":1,"sequence":1,"services":{"Workspace":"ws"},"nodes":[
        {"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{},"server_owned":true},
        {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{},"server_owned":true},
        {"id":"1:3","class_name":"RemoteEvent","name":"Event","parent":"ws","properties":{},"server_owned":true}
    ]});
    let ctx = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(Scheduler::new()));
    scheduler::install(&lua, &sched).unwrap();
    super::super::install_bindings(&lua, &ctx).unwrap();
    (lua, ctx)
}

fn schema() -> Schema {
    Schema {
        version: 3,
        flags: 0,
        enums: vec![],
        classes: vec![ClassDesc {
            id: 0,
            name: "RemoteEvent".into(),
            properties: vec![],
            events: vec![0],
            isr_properties: vec![],
            unknown_u16: 0,
        }],
        properties: vec![],
        events: vec![EventDesc {
            id: 0,
            class: 0,
            name: "OnRemoteServerEvent".into(),
            arguments: vec![EventArgument { type_id: 29, enum_id: 0 }],
        }],
        strings: vec![],
        names: vec![],
        lr_types: vec![],
        parent_property_id: 0,
        decoded_bytes: 0,
    }
}

/// Runs `source` (which fires `workspace.Event`) and returns the arguments the
/// VM queued for the transport.
fn fire(lua: &Lua, ctx: &WorldRef, source: &str) -> Vec<Json> {
    lua.load(source).exec().unwrap();
    let events = super::drain_outbound(ctx);
    let rows = events["remote_server_events"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{events}");
    rows[0]["arguments"].as_array().unwrap().clone()
}

/// The transport's packet for these arguments: 0x83 0x07, the receiver, the
/// event id, the tuple (count, then type byte and value each), end byte 0.
fn packet(arguments: Vec<Json>) -> Vec<u8> {
    let view = WorldStore::from_snapshot(&json!({"version":1,"sequence":1,"nodes":[
        {"id":"1:3","class_name":"RemoteEvent","name":"Event","parent":null,"properties":{}}
    ]}))
    .unwrap()
    .view();
    let (channel, bytes) = encode_server_event(
        &schema(),
        &view,
        &ServerEvent { node: "1:3".into(), arguments, unreliable: false },
    )
    .unwrap();
    assert_eq!(channel, 1);
    bytes
}

/// The tuple's element bytes: the packet without its header (0x83 0x07, the
/// two-byte receiver GUID 1:3, the event id) and count, and without the end byte.
fn elements(packet: &[u8], count: u8) -> Vec<u8> {
    // 0x83 0x07, the GUID of "1:3" (scope 1, id 3 as four bytes), event id 0.
    assert!(packet.starts_with(&[0x83, 0x07, 1, 3, 0, 0, 0, 0, 0]), "{packet:02x?}");
    assert_eq!(packet.last(), Some(&0));
    let body = &packet[9..packet.len() - 1];
    assert_eq!(body[0], count, "{packet:02x?}");
    body[1..].to_vec()
}

fn decoded(packet: &[u8]) -> Vec<Json> {
    let tx = ReplicationDecoder::new(schema()).packet(packet).unwrap();
    tx.events[0]["arguments"][0].as_array().unwrap().clone()
}

fn f32le(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

#[test]
fn nan_and_infinities_go_out_as_the_doubles_the_script_holds() {
    let (lua, ctx) = setup();
    // The bytes string.pack gives for each value are the bytes on the wire.
    let args = fire(
        &lua,
        &ctx,
        r#"
        local zero = 0
        local nan = zero / zero
        local crafted = string.unpack("<d", "\1\0\0\0\0\0\248\127")
        shared.bytes = string.pack("<dddd", nan, math.huge, -math.huge, crafted)
        workspace.Event:FireServer(nan, math.huge, -math.huge, crafted)
    "#,
    );
    let expected_bytes: mlua::String = lua.load("return shared.bytes").eval().unwrap();
    let expected_bytes = expected_bytes.as_bytes().to_vec();
    assert_eq!(args[1], json!({"$number": "inf"}));
    assert_eq!(args[2], json!({"$number": "-inf"}));
    assert_eq!(args[3], json!({"$nan": "7ff8000000000001"}));
    let pkt = packet(args);
    let body = elements(&pkt, 4);
    let mut expected = Vec::new();
    for chunk in expected_bytes.chunks(8) {
        expected.push(12u8);
        expected.extend_from_slice(chunk);
    }
    assert_eq!(body, expected);
    let back = decoded(&pkt);
    assert_eq!(back[0], json!({"$number": "nan"}));
    assert_eq!(back[1], json!({"$number": "inf"}));
    assert_eq!(back[2], json!({"$number": "-inf"}));
}

#[test]
fn vector3_components_keep_nan_bits_and_infinities() {
    let (lua, ctx) = setup();
    let args = fire(
        &lua,
        &ctx,
        r#"
        local zero = 0
        local v = Vector3.new(zero / zero, 1.5, -math.huge)
        shared.x = string.pack("<f", v.X)
        workspace.Event:FireServer(v)
    "#,
    );
    let x: mlua::String = lua.load("return shared.x").eval().unwrap();
    let pkt = packet(args);
    let mut expected = vec![22u8];
    expected.extend_from_slice(&x.as_bytes());
    expected.extend(f32le(&[1.5, f32::NEG_INFINITY]));
    assert_eq!(elements(&pkt, 1), expected);
}

#[test]
fn engine_datatypes_go_out_in_the_0751_formats() {
    let (lua, ctx) = setup();
    let args = fire(
        &lua,
        &ctx,
        r#"
        workspace.Event:FireServer(
            Ray.new(Vector3.new(1, 2, 3), Vector3.new(0, -1, 0.5)),
            Region3.new(Vector3.new(0.1, -3.7, 2), Vector3.new(0.3, 5.1, 2.5)),
            Vector3int16.new(1, -1, 32767),
            Vector2int16.new(-2, 300),
            Region3int16.new(Vector3int16.new(-1, 2, -3), Vector3int16.new(4, -5, 6)),
            NumberSequence.new({NumberSequenceKeypoint.new(0, 1), NumberSequenceKeypoint.new(1, 0.5, 0.25)}),
            ColorSequence.new(Color3.new(1, 0, 0.5), Color3.new(0, 1, 0.25)),
            Font.fromEnum(Enum.Font.SourceSans),
            Faces.new(Enum.NormalId.Right, Enum.NormalId.Left, Enum.NormalId.Front),
            Axes.new(Enum.Axis.Y, Enum.Axis.Z),
            PhysicalProperties.new(2, 0.4, 0.25, 1, 3, 0.5),
            TweenInfo.new(1.5, Enum.EasingStyle.Quad, Enum.EasingDirection.Out, -1, true, 0.25),
            NumberSequenceKeypoint.new(0.5, 2, 0.25),
            ColorSequenceKeypoint.new(0.5, Color3.new(1, 0.5, 0.25))
        )
    "#,
    );
    assert_eq!(args.len(), 14);
    let pkt = packet(args);
    let body = elements(&pkt, 14);
    let face = b"rbxasset://fonts/SourceSansPro-Regular.ttf";
    let family = b"rbxasset://fonts/families/SourceSansPro.json";
    let mut expected = Vec::new();
    // Ray (15): origin, direction.
    expected.push(15);
    expected.extend(f32le(&[1.0, 2.0, 3.0, 0.0, -1.0, 0.5]));
    // Region3 (42): the corners derived from 0.751's centre and size.
    expected.push(42);
    expected.extend([0xcc, 0xcc, 0xcc, 0x3d, 0xce, 0xcc, 0x6c, 0xc0, 0x00, 0x00, 0x00, 0x40]);
    expected.extend([0x9a, 0x99, 0x99, 0x3e, 0x33, 0x33, 0xa3, 0x40, 0x00, 0x00, 0x20, 0x40]);
    // Vector3int16 (25), Vector2int16 (24), Region3int16 (43).
    expected.extend([25, 1, 0, 0xff, 0xff, 0xff, 0x7f]);
    expected.extend([24, 0xfe, 0xff, 0x2c, 0x01]);
    expected.extend([43, 0xff, 0xff, 2, 0, 0xfd, 0xff, 4, 0, 0xfb, 0xff, 6, 0]);
    // NumberSequence (35): count, then time, value, envelope.
    expected.push(35);
    expected.extend(2u32.to_le_bytes());
    expected.extend(f32le(&[0.0, 1.0, 0.0, 1.0, 0.5, 0.25]));
    // ColorSequence (38): count, then time, r, g, b, envelope 0.
    expected.push(38);
    expected.extend(2u32.to_le_bytes());
    expected.extend(f32le(&[0.0, 1.0, 0.0, 0.5, 0.0, 1.0, 0.0, 1.0, 0.25, 0.0]));
    // Font (54): weight, style, family, and Font.fromEnum's face file.
    expected.push(54);
    expected.extend(400u16.to_le_bytes());
    expected.push(0);
    expected.extend((family.len() as u32).to_le_bytes());
    expected.extend(family);
    expected.extend((face.len() as u32).to_le_bytes());
    expected.extend(face);
    // Faces (16): Right | Left | Front; Axes (17): Y | Z.
    expected.extend([16, 0b101001, 0, 0, 0]);
    expected.extend([17, 0b110, 0, 0, 0]);
    // PhysicalProperties (41): flag 3 and six floats.
    expected.extend([41, 3]);
    expected.extend(f32le(&[2.0, 0.4, 0.25, 1.0, 3.0, 0.5]));
    // TweenInfo (70): Time, DelayTime, RepeatCount, EasingStyle, EasingDirection, Reverses.
    expected.push(70);
    expected.extend(f32le(&[1.5, 0.25]));
    expected.extend((-1i32).to_le_bytes());
    expected.extend([3, 1, 1]);
    // NumberSequenceKeypoint (36) and ColorSequenceKeypoint (39).
    expected.push(36);
    expected.extend(f32le(&[0.5, 2.0, 0.25]));
    expected.push(39);
    expected.extend(f32le(&[0.5, 1.0, 0.5, 0.25, 0.0]));
    assert_eq!(body, expected);

    // Rove's own decoder reads every one of them back.
    let back = decoded(&pkt);
    assert_eq!(back.len(), 14);
    assert_eq!(back[0], json!({"$ray": [{"$vector3": [1.0, 2.0, 3.0]}, {"$vector3": [0.0, -1.0, 0.5]}]}));
    assert_eq!(back[2], json!({"$vector3int16": [1, -1, 32767]}));
    assert_eq!(back[3], json!({"$vector2int16": [-2, 300]}));
    assert_eq!(back[8], json!({"$faces": 41}));
    assert_eq!(back[9], json!({"$axes": 6}));
    assert_eq!(back[7]["$font"]["cached_face_id"], json!("rbxasset://fonts/SourceSansPro-Regular.ttf"));
    assert_eq!(back[11]["$tween_info"]["repeat_count"], json!(-1));
}

#[test]
fn functions_and_threads_are_nil_on_the_wire_without_an_error() {
    let (lua, ctx) = setup();
    let args = fire(
        &lua,
        &ctx,
        "workspace.Event:FireServer(print, coroutine.create(print), {f = function() end}, 1)",
    );
    assert_eq!(args[0], Json::Null);
    assert_eq!(args[1], Json::Null);
    assert_eq!(args[2], json!({"$remote_map": [["f", null]]}));
    let pkt = packet(args);
    let body = elements(&pkt, 4);
    assert_eq!(&body[..2], &[0, 0]);
}

#[test]
fn received_fonts_keep_their_face_and_send_it_back() {
    let (lua, ctx) = setup();
    let font = super::super::values::from_json(
        &lua,
        &json!({"$font": {"family": "rbxasset://fonts/families/GothamSSm.json", "weight": 500, "style": 0,
            "cached_face_id": "rbxasset://fonts/Montserrat-Medium.ttf"}}),
    )
    .unwrap();
    lua.globals().set("received", font).unwrap();
    let args = fire(&lua, &ctx, "workspace.Event:FireServer(received, Font.new('rbxasset://fonts\\\\families\\\\X.json'))");
    assert_eq!(args[0]["$font"]["cached_face_id"], json!("rbxasset://fonts/Montserrat-Medium.ttf"), "{args:?}");
    // Font.new turns '\' into '/' as 0.751 does, and has no face yet.
    assert_eq!(args[1], json!({"$font": {"family": "rbxasset://fonts/families/X.json", "weight": 400, "style": 0}}));
    // Equality ignores the face, as before.
    let same: bool = lua
        .load("return Font.fromEnum(Enum.Font.SourceSans) == Font.new('rbxasset://fonts/families/SourceSansPro.json')")
        .eval()
        .unwrap();
    assert!(same);
}

/// What a server sends back in an OnClientEvent: the same types, decoded by
/// Rove's own decoder, reach the listener (the validator used to refuse them
/// as unsupported).
#[test]
fn a_client_event_with_these_types_reaches_its_listener() {
    use std::time::{Duration, Instant};
    let (lua, ctx) = setup();
    lua.load("workspace.Event.OnClientEvent:Connect(function(...) shared.got = table.pack(...) end)")
        .exec()
        .unwrap();
    // The decoder's output for what the transport writes for these arguments.
    let pkt = packet(vec![
        json!({"$nan": "fff8000000000000"}),
        json!({"$ray": [[1.0, 2.0, 3.0], [0.0, -1.0, 0.0]]}),
        json!({"$region3int16": [[-1, 2, -3], [4, -5, 6]]}),
        json!({"$tween_info": [1.5, 3, 1, 2, false, 0.25]}),
        json!({"$physical_properties": [2.0, 0.5, 0.25, 1.0, 3.0, 0.5]}),
        json!({"$font": {"family": "rbxasset://fonts/families/Arial.json", "weight": 700, "style": 1,
            "cached_face_id": "rbxasset://fonts/Arimo-Bold.ttf"}}),
    ]);
    let tx = ReplicationDecoder::new(schema()).packet(&pkt).unwrap();
    let mut arguments = tx.events[0]["arguments"][0].as_array().unwrap().clone();
    // The server's PhysicalProperties arrives as the decoder's bare array of type 41.
    arguments[4] = json!({"$physical_properties": arguments[4]});
    let delta = json!({"version":1,"delta":true,"sequence":2,"actions":[
        {"sequence":2,"kind":"event","id":"1:3","name":"OnClientEvent","arguments":arguments}
    ]});
    let report = super::process_delta_events(&lua, &ctx, &delta, 1).unwrap();
    assert_eq!(report.rejected_payloads, 0, "{report:?}");
    let sched: scheduler::SchedulerRef = lua.app_data_ref::<scheduler::SchedulerRef>().unwrap().clone();
    let stepped = scheduler::step(&lua, &sched, Instant::now(), Duration::from_millis(50));
    assert!(stepped.errors.is_empty(), "{:?}", stepped.errors);
    lua.load(
        r#"
        local got = shared.got
        assert(got and got.n == 6)
        assert(got[1] ~= got[1])
        assert(typeof(got[2]) == "Ray" and got[2].Origin == Vector3.new(1, 2, 3))
        assert(typeof(got[3]) == "Region3int16" and got[3].Max == Vector3int16.new(4, -5, 6))
        assert(typeof(got[4]) == "TweenInfo" and got[4].RepeatCount == 2 and got[4].DelayTime == 0.25)
        assert(typeof(got[5]) == "PhysicalProperties" and got[5].ElasticityWeight == 3 and got[5].AcousticAbsorption == 0.5)
        assert(typeof(got[6]) == "Font" and got[6].Weight == Enum.FontWeight.Bold)
        "#,
    )
    .exec()
    .unwrap();
}
