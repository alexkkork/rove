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
fn encode_pv_path_round_trips_through_received_decoder() {
    // The ROVE_ENCODE_PV owned-part path (the 260 fix) must survive a full pass
    // through the REAL received decoder (decode_packet -> read_pv): matrix ->
    // matrix_quat -> encode_pv -> wire -> read_pv -> matrix. 90 deg about Y,
    // non-zero position and both velocities, so every field is exercised.
    let schema = schema(1, 0);
    let frame = PartFrame {
        id: (1234u64 << 32) | 42,
        position: [10.0, 20.0, 30.0],
        rotation: [0.0, 0.0, 1.0, 0.0, 1.0, 0.0, -1.0, 0.0, 0.0],
        linear: [1.0, 2.0, 3.0],
        angular: [0.5, 0.0, -0.5],
    };
    let mut rec = Vec::new();
    record_into_with(&mut rec, &schema, &view(), &frame, true, true).unwrap();
    let payload = packet(7, &[rec.clone()]).unwrap();
    let decoded =
        rove_client_core::instance_state::decode_packet(&payload, &schema, true).unwrap();
    assert_eq!(decoded.records.len(), 1);
    let pv = &decoded.records[0].fields["ReplicationPV"];
    // Real LOD-0 quaternion format (selector 0), not the AdaptivePV layout.
    assert_eq!(pv["rotation_selector"].as_u64().unwrap(), 0);
    for i in 0..3 {
        assert!(
            (pv["position"][i].as_f64().unwrap() - frame.position[i]).abs() < 0.05,
            "position[{i}]"
        );
    }
    for i in 0..9 {
        assert!(
            (pv["rotation"][i].as_f64().unwrap() - frame.rotation[i]).abs() < 0.01,
            "rotation[{i}]"
        );
    }
    let lin = &pv["decoded_velocities"][0];
    let ang = &pv["decoded_velocities"][1];
    for i in 0..3 {
        assert!((lin[i].as_f64().unwrap() - frame.linear[i]).abs() < 0.05, "linear[{i}]");
        assert!((ang[i].as_f64().unwrap() - frame.angular[i]).abs() < 0.05, "angular[{i}]");
    }
    // The default path still emits the (wrong-for-260) AdaptivePV bytes, so the
    // gate genuinely changes the wire output.
    let mut adaptive_rec = Vec::new();
    record_into_with(&mut adaptive_rec, &schema, &view(), &frame, true, false).unwrap();
    assert_ne!(adaptive_rec, rec, "encode_pv path must differ from write_adaptive_pv");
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
