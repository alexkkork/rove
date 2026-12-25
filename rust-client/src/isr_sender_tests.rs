use super::*;
use rove_client_core::{schema::{ClassDesc,PropertyDesc},world::WorldStore};
use serde_json::{json,Value};

fn schema(bits: usize, pv_bit: usize) -> Schema {
    Schema {version:3,flags:0,enums:vec![],classes:vec![ClassDesc {id:0,name:"Part".into(),properties:vec![],events:vec![],
        isr_properties:(0..bits as u32).collect(),unknown_u16:0}],
        properties:(0..bits).map(|i| PropertyDesc {id:i,class:0,name:if i==pv_bit {"ReplicationPV".into()} else {format!("unused{i}")},
            type_id:if i==pv_bit {57} else {1},enum_id:None,lr_type:None}).collect(),
        events:vec![],strings:vec![],names:vec![],lr_types:vec![],parent_property_id:0,decoded_bytes:0}
}
fn view() -> WorldView {
    WorldStore::from_snapshot(&json!({"version":1,"nodes":[{"id":"1234:42","class_name":"Part","properties":{}}]})).unwrap().view()
}
fn frame(case: &Value) -> PartFrame {
    PartFrame {id:case["id"].as_u64().unwrap(),
        position:std::array::from_fn(|i|case["position"][i].as_f64().unwrap()),
        rotation:std::array::from_fn(|i|case["rotation"][i].as_f64().unwrap()),
        linear:std::array::from_fn(|i|case["linear"][i].as_f64().unwrap()),
        angular:std::array::from_fn(|i|case["angular"][i].as_f64().unwrap())}
}
fn fixtures() -> Value {serde_json::from_str(include_str!("../tests/fixtures/isr-owned-parts.json")).unwrap()}
fn hex(data: &[u8]) -> String {data.iter().map(|b|format!("{b:02x}")).collect()}

#[test]
fn isr_sender_matches_python_wide_masks_and_received_decoder() {
    for case in fixtures().as_array().unwrap() {
        let schema=schema(case["bits"].as_u64().unwrap() as usize,case["pv_bit"].as_u64().unwrap() as usize);
        let frame=frame(case);
        let record=record(&schema,&view(),&frame,false).unwrap();
        assert_eq!(hex(&record),case["record_hex"]);
        let payload=packet(case["local_step"].as_u64().unwrap() as u32,&[record]).unwrap();
        assert_eq!(hex(&payload),case["packet_hex"]);
        let decoded=rove_client_core::instance_state::decode_packet(&payload,&schema,true).unwrap();
        assert_eq!(decoded.header_value,i32::MAX); // unknown offset, not a made-up observation
        assert_eq!(decoded.timestamp,case["local_step"].as_u64().unwrap() as u32);
        assert_eq!(decoded.records.len(),1);
        assert_eq!(decoded.records[0].id.as_deref(),Some("1234:42"));
        assert_eq!(decoded.records[0].fields.len(),1);
        let pv=&decoded.records[0].fields["ReplicationPV"];
        for i in 0..3 {assert!((pv["position"][i].as_f64().unwrap()-frame.position[i]).abs()<0.02);}
        assert!(rove_client_core::instance_state::decode_packet(&payload,&schema,false).is_err());
    }
}

#[test]
fn owned_root_encodes_as_0xa1_isr_record_for_physics_a1_mode() {
    // ROVE_PHYSICS_A1 routes the owned character root through isr_sender exactly
    // like any other owned part: a PartFrame with linear=velocity and angular=0
    // (the root carries no angular velocity on the wire). The real client's ch5
    // root record (capture hooks-1797837454401, instance 1:0xcbc70) has 12 ISR
    // properties with ReplicationPV at bit 11, so mirror that class shape here.
    let schema = schema(12, 11);
    let root = PartFrame {
        id: (1234u64 << 32) | 42, // formats to the view's node guid "1234:42"
        position: [12.0, 5.5, -30.0],
        rotation: crate::physics_sender::IDENTITY,
        linear: [1.5, 0.0, -2.0], // = PredictionFrame.velocity
        angular: [0.0; 3],
    };
    let record = record(&schema, &view(), &root, false).unwrap();
    let payload = packet(260, &[record]).unwrap();
    // Emitted as a 0xa1 ISR packet (ch5), never a 0x1b/ch6 physics frame.
    assert_eq!(payload[0], 0xa1);
    let decoded =
        rove_client_core::instance_state::decode_packet(&payload, &schema, true).unwrap();
    assert_eq!(decoded.timestamp, 260);
    assert_eq!(decoded.records.len(), 1);
    assert_eq!(decoded.records[0].id.as_deref(), Some("1234:42")); // guid of (1234<<32)|42
    let pv = &decoded.records[0].fields["ReplicationPV"];
    for i in 0..3 {
        assert!((pv["position"][i].as_f64().unwrap() - root.position[i]).abs() < 0.02);
    }
}

#[test]
fn player_region_record_is_byte_exact_against_real_client() {
    // Real-client ch5/0xa1 record (capture hooks-1797837454401): the LocalPlayer
    // instance 1:834672 replicates ChararacterRegionId (Vec3, type 22) at ISR
    // bit 11, value floor(pos/64) = (-3,0,2). The body is three raw LE f32 with
    // NO per-item LOD byte and NO adaptive header. bitCount is minimal (bit+1).
    let schema = Schema {
        version: 3, flags: 0, enums: vec![],
        classes: vec![ClassDesc { id: 0, name: "Player".into(), properties: vec![], events: vec![],
            isr_properties: (0..12u32).collect(), unknown_u16: 0 }],
        properties: (0..12).map(|i| PropertyDesc { id: i, class: 0,
            name: match i { 11 => "ChararacterRegionId".into(), 8 => "CameraViewportSize".into(), _ => format!("p{i}") },
            type_id: match i { 11 => 22, 8 => 21, _ => 1 }, enum_id: None, lr_type: None }).collect(),
        events: vec![], strings: vec![], names: vec![], lr_types: vec![], parent_property_id: 0, decoded_bytes: 0,
    };
    let store = WorldStore::from_snapshot(&json!({"version":1,"nodes":[
        {"id":"1:834672","class_name":"Player","properties":{}}]})).unwrap();
    let view = store.view();
    let record = player_region_record(&schema, &view, "1:834672", [-3.0, 0.0, 2.0]).unwrap();
    // ref(01 70bc0c00) class(0000) bitCount(0c00) mask-bit-11(0008000000000000)
    // bodyLen(0c00) region(-3,0,2 as LE f32) — matches the real record body exactly.
    assert_eq!(hex(&record), "0170bc0c0000000c0000080000000000000c00000040c00000000000000040");
    // CameraViewportSize (Vec2, bit 8): real-client record body (1000,600).
    let viewport = player_viewport_record(&schema, &view, "1:834672", [1000.0, 600.0]).unwrap();
    assert_eq!(hex(&viewport), "0170bc0c00000009000001000000000000080000007a4400001644");
    // The streaming-off sentinel is FLT_MAX x3.
    let sentinel = player_region_record(&schema, &view, "1:834672", REGION_UNSET).unwrap();
    assert!(sentinel.ends_with(&[0xff, 0xff, 0x7f, 0x7f, 0xff, 0xff, 0x7f, 0x7f, 0xff, 0xff, 0x7f, 0x7f]));
    // A non-Player instance or a missing property is rejected, never encoded.
    assert!(player_region_record(&schema, &view, "9:9", [0.0; 3]).is_err());
}

#[test]
fn humanoid_network_state_record_is_byte_exact_against_real_client() {
    // Real-client ch5/0xa1 record (capture hooks-1797837454401): the LocalPlayer's
    // own Humanoid (instance 1:834904) self-reports NetworkHumanoidState (enum,
    // type 7) at ISR bit 29. Unlike the Player self-reports, the Humanoid record
    // carries the FULL class bitCount (50), not bit+1, with a single enum byte.
    // 13/13 captured records had value 0x0f; the value is a caller input here
    // (the NetworkHumanoidState enum is distinct from HumanoidStateType).
    let schema = Schema {
        version: 3, flags: 0, enums: vec![],
        classes: vec![ClassDesc { id: 0, name: "Humanoid".into(), properties: vec![], events: vec![],
            isr_properties: (0..50u32).collect(), unknown_u16: 0 }],
        properties: (0..50).map(|i| PropertyDesc { id: i, class: 0,
            name: if i == 29 { "NetworkHumanoidState".into() } else { format!("p{i}") },
            type_id: if i == 29 { 7 } else { 1 }, enum_id: None, lr_type: None }).collect(),
        events: vec![], strings: vec![], names: vec![], lr_types: vec![], parent_property_id: 0, decoded_bytes: 0,
    };
    let store = WorldStore::from_snapshot(&json!({"version":1,"nodes":[
        {"id":"1:834904","class_name":"Humanoid","properties":{}}]})).unwrap();
    let view = store.view();
    let record = humanoid_network_state_record(&schema, &view, "1:834904", 0x0f).unwrap();
    // ref(01 58bd0c00) class(0000) bitCount(3200=50) mask-bit-29(0000002000000000)
    // bodyLen(0100=1) state(0f) — byte-exact against the real record's item.
    assert_eq!(hex(&record), "0158bd0c0000003200000000200000000001000f");
    // A non-Humanoid instance is rejected, never encoded.
    assert!(humanoid_network_state_record(&schema, &view, "9:9", 0).is_err());
}

#[test]
fn isr_sender_rejects_missing_ambiguous_or_wrong_property_schemas() {
    let frame=frame(&fixtures()[0]);
    for mut schema in [schema(0,0),schema(257,0),schema(2,0),schema(2,0),schema(2,0)] {
        match schema.classes[0].isr_properties.len() {
            2 => {schema.properties[0].type_id=28;},
            _=>{}
        }
        assert!(record(&schema,&view(),&frame,false).is_err());
    }
    let mut schema=schema(2,0);schema.properties[1].name="ReplicationPV".into();schema.properties[1].type_id=57;
    assert_eq!(record(&schema,&view(),&frame,false).unwrap_err(),"isr-pv-schema-ambiguous");
    schema.properties[1].name="unused1".into();schema.classes[0].isr_properties[1]=42;
    assert_eq!(record(&schema,&view(),&frame,false).unwrap_err(),"isr-property-index-invalid");
    schema.classes[0].isr_properties=vec![1];
    assert_eq!(record(&schema,&view(),&frame,false).unwrap_err(),"isr-pv-schema-unavailable");
}

#[test]
fn isr_sender_batches_are_bounded_and_preserve_all_records() {
    let schema=schema(2,0);let record=record(&schema,&view(),&frame(&fixtures()[0]),false).unwrap();
    for n in 1..=8 {
        let payload=packet(0,&vec![record.clone();n]).unwrap();
        assert!(payload.len()<=1100);
        assert_eq!(rove_client_core::instance_state::decode_packet(&payload,&schema,true).unwrap().records.len(),n);
    }
    assert!(packet(0,&[]).is_err());assert!(packet(0,&[vec![]]).is_err());
    assert!(packet(0,&vec![record;9]).is_err());assert!(packet(0,&[vec![1;1100]]).is_err());
}

#[test]
fn observed_clock_offset_is_negated_and_reserved_values_are_rejected() {
    let records=vec![vec![1]];
    for offset in [Some(568),Some(-413),Some(0),None] {
        let wire=packet_with_offset(77,&records,offset).unwrap();
        assert_eq!(i32::from_le_bytes(wire[9..13].try_into().unwrap()),offset.map_or(i32::MAX,|v|-v));
    }
    for reserved in [i32::MIN,i32::MIN+1,i32::MAX] {
        assert!(packet_with_offset(77,&records,Some(reserved)).is_err());
    }
}

#[test]
fn isr_sender_reuses_caller_buffers_and_clears_on_error() {
    let schema = schema(65, 64);
    let max_id = ((u32::MAX - 1) as u64) << 32 | u32::MAX as u64;
    let store = WorldStore::from_snapshot(&json!({"version":1,"nodes":[
        {"id":"1234:42","class_name":"Part","properties":{}},
        {"id":format!("{}:{}", u32::MAX - 1, u32::MAX),"class_name":"Part","properties":{}}
    ]}))
    .unwrap();
    let view = store.view();
    let mut f = frame(&fixtures()[0]);
    let mut rec_buf = Vec::with_capacity(128);
    let mut pkt_buf = Vec::with_capacity(256);
    let rec_cap = rec_buf.capacity();
    let pkt_cap = pkt_buf.capacity();

    for step in 0..16u32 {
        f.id = if step % 2 == 0 { 1234u64 << 32 | 42 } else { max_id };
        f.position[0] = step as f64;
        record_into(&mut rec_buf, &schema, &view, &f, false).unwrap();
        assert_eq!(rec_buf, record(&schema, &view, &f, false).unwrap());
        assert_eq!(rec_buf.capacity(), rec_cap);

        packet_with_offset_into(&mut pkt_buf, step, &[rec_buf.as_slice()], Some(12)).unwrap();
        assert_eq!(
            pkt_buf,
            packet_with_offset(step, &[rec_buf.clone()], Some(12)).unwrap()
        );
        assert_eq!(pkt_buf.capacity(), pkt_cap);
    }

    let mut invalid = f.clone();
    invalid.position = [f64::NAN; 3];
    assert_eq!(
        record_into(&mut rec_buf, &schema, &view, &invalid, false),
        Err("isr-position-invalid")
    );
    assert!(rec_buf.is_empty());
    assert_eq!(
        packet_with_offset_into(&mut pkt_buf, 1, &[&[][..]], None),
        Err("isr-packet-batch-invalid")
    );
    assert!(pkt_buf.is_empty());
}
