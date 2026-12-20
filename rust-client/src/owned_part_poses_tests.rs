use super::*;
use rove_client_core::world::WorldStore;

fn world() -> WorldStore {
    let mut store = WorldStore::from_snapshot(&json!({"version":1,"nodes":[
        {"id":"workspace","class_name":"Workspace","received_creation_complete":true,"properties":{}},
        {"id":"player","class_name":"Player","properties":{"Character":{"$ref":"character"}}},
        {"id":"character","class_name":"Model","parent":"workspace","properties":{}}
    ]})).unwrap();
    store.apply_delta(&json!({"version":1,"delta":true,"sequence":10,"actions":[
        {"kind":"create","sequence":10,"node":{"id":"1:7","class_name":"Part","parent":"workspace",
            "received_creation_complete":true,"properties":{"NetworkOwnerV3":9,"Anchored":false}}}
    ]})).unwrap();
    store
}
fn parents() -> HashMap<String, String> {
    [
        ("Part", "BasePart"),
        ("Weld", "JointInstance"),
        ("HingeConstraint", "Constraint"),
    ]
    .into_iter()
    .map(|(a, b)| (a.into(), b.into()))
    .collect()
}
fn intent() -> Value {
    json!({"kind":"OwnedPartCFrame","instance_id":"1:7","received_sequence":10,
        "created_sequence":10,"received_owner":9,"cframe":{"$cframe":{
            "position":[20,420,67],"rotation":[1,0,0,0,1,0,0,0,1]}}})
}
fn reject(world: &WorldStore, command: Value, reason: &str) {
    let mut sender = OwnedPartPoses::default();
    sender.observe(&[command]);
    assert!(sender
        .prepare(&world.view(), &parents(), 9, true)
        .is_empty());
    assert_eq!(
        sender.report()["rejected"][reason],
        1,
        "{}",
        sender.report()
    );
}

#[test]
fn partial_motion_requires_only_the_unsupplied_component() {
    let mut store = world();
    for (seq, fields, expected) in [
        (11, json!({"ReplicationPV":{"packed_velocities":[[32,0x7ff00000u32],[0,12]]}}), None),
        (12, json!({"AssemblyAngularVelocity":[0,4,0]}), Some((2.,4.))),
        (13, json!({"ReplicationPV":{"packed_velocities":[[0,12],[16,0x7ff00]]}}), None),
        (14, json!({"AssemblyLinearVelocity":[5,0,0]}), Some((5.,1.))),
        (15, json!({"ReplicationPV":{"decoded_velocities":[[6,0,0]]}}), None),
        (16, json!({"RotVelocity":[0,7,0]}), Some((6.,7.))),
        (17, json!({"ReplicationPV":{"decoded_velocities":[[6,0,0],[0,7,0],[8,0,0]]}}), None),
    ] {
        store.apply_delta(&json!({"version":1,"delta":true,"sequence":seq,"actions":[
            {"kind":"set","sequence":seq,"id":"1:7","fields":fields}
        ]})).unwrap();
        let view = store.view();
        let node = view.read_only_node("1:7").unwrap();
        let result = velocities(&view, &node).map(|(v,w,_)| (v[0],w[1]));
        assert_eq!(result, expected.ok_or("received_velocity_invalid"), "sequence {seq}");
    }
}

#[test]
fn motion_components_follow_independent_receipts() {
    let mut store = world();
    for (seq, fields, speed, spin) in [
        (11, json!({"AssemblyLinearVelocity":[2,0,0]}), 2., 0.),
        (12, json!({"ReplicationPV":{"decoded_velocities":[[4,0,0],[0,5,0]]}}), 4., 5.),
        (13, json!({"AssemblyAngularVelocity":{"$vector3":[0,6,0]}}), 4., 6.),
        (14, json!({"AssemblyLinearVelocity":[7,0,0]}), 7., 6.),
        (15, json!({"ReplicationPV":{"packed_velocities":[null,[16,0x80100]]},
            "AssemblyLinearVelocity":[8,0,0]}), 8., -1.),
    ] {
        store.apply_delta(&json!({"version":1,"delta":true,"sequence":seq,"actions":[
            {"kind":"set","sequence":seq,"id":"1:7","fields":fields}
        ]})).unwrap();
        let view = store.view();
        let node = view.read_only_node("1:7").unwrap();
        let (linear, angular, _) = velocities(&view, &node).unwrap();
        assert_eq!(linear, [speed,0.,0.], "{seq}");
        assert_eq!(angular, [0.,spin,0.], "{seq}");
    }
}

#[test]
fn owned_part_frames_preserve_local_pose_and_received_world() {
    let store = world();
    let before = store.to_snapshot();
    let mut sender = OwnedPartPoses::default();
    sender.observe(&[intent()]);
    let frames = sender.prepare(&store.view(), &parents(), 9, true);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].id, 1u64 << 32 | 7);
    assert_eq!(frames[0].position, [20., 420., 67.]);
    assert_eq!(frames[0].linear, [0.; 3]);
    assert_eq!(
        sender.report()["velocity_sources"]["local_constructor_initial_state"],
        1
    );
    assert_eq!(before, store.to_snapshot());
    assert!(sender
        .prepare(&store.view(), &parents(), 9, true)
        .is_empty());
}

fn contact_world() -> WorldStore {
    let mut store = world();
    store.apply_delta(&json!({"version":1,"delta":true,"sequence":14,"actions":[
        {"kind":"set","sequence":11,"id":"workspace","fields":{"Gravity":10.,"TouchesUseCollisionGroups":false}},
        {"kind":"set","sequence":12,"id":"1:7","fields":{"Size":{"$vector3":[2.,2.,2.]}}},
        {"kind":"create","sequence":13,"node":{"id":"1:8","class_name":"Part","parent":"workspace","received_creation_complete":true,
            "properties":{"Anchored":true,"Size":{"$vector3":[2.,2.,2.]},"CFrame":{"$cframe":{"position":[0.,0.,0.],"rotation":[1.,0.,0.,0.,1.,0.,0.,0.,1.]}}}}},
        {"kind":"create","sequence":14,"node":{"id":"1:9","class_name":"TouchTransmitter","parent":"1:8","properties":{}}}
    ]})).unwrap();
    store
}
fn contact_intent() -> Value {
    let mut command = intent();
    command["received_sequence"] = json!(14);
    command["cframe"]["$cframe"]["position"] = json!([0., 0.1, 0.]);
    command
}
#[test]
fn python_submitted_model_preserves_authored_pose_and_exact_begin_end_records() {
    let mut store=contact_world();
    let before=store.to_snapshot();
    let mut sender=OwnedPartPoses {python_submitted_model:true,..Default::default()};
    let near=contact_intent();
    sender.observe(&[near.clone()]);
    let first=sender.advance(&store.view(),&parents(),9,true,1.);
    assert_eq!(first.parts[0].position,[0.,0.1,0.]);
    // Exact Python encode_contacts bytes: scoped pairs, state 0/3, null GUID.
    assert_eq!(first.contacts,vec![vec![134,1,7,0,0,0,1,8,0,0,0,0,0]]);
    assert!(sender.advance(&store.view(),&parents(),9,true,2.).parts.is_empty());
    sender.observe(&[near.clone()]);
    assert!(sender.advance(&store.view(),&parents(),9,true,3.).contacts.is_empty());
    let mut far=near.clone();
    far["cframe"]["$cframe"]["position"]=json!([8.,4.,0.]);
    sender.observe(&[far]);
    let last=sender.advance(&store.view(),&parents(),9,true,4.);
    assert_eq!(last.parts[0].position,[8.,4.,0.]);
    assert_eq!(last.contacts,vec![vec![134,1,7,0,0,0,1,8,0,0,0,3,0]]);
    assert_eq!(sender.report()["local_dynamics"]["model"],"python_submitted_owned_box_overlap");
    assert_eq!(sender.report()["local_dynamics"]["physical_steps"],0);
    assert_eq!(store.to_snapshot(),before);
    sender.observe(&[near.clone()]);
    sender.advance(&store.view(),&parents(),9,true,5.);
    store.apply_delta(&json!({"version":1,"delta":true,"sequence":15,"actions":[
        {"kind":"set","sequence":15,"id":"1:7","fields":{"NetworkOwnerV3":8}}
    ]})).unwrap();
    sender.observe(&[near]);
    let revoked=sender.advance(&store.view(),&parents(),9,true,6.);
    assert!(revoked.parts.is_empty() && revoked.contacts.is_empty());
    assert_eq!(sender.report()["local_dynamics"]["active_contacts"],0);
}

#[test]
fn owned_touch_groups_follow_matrix_edits_in_both_motion_models() {
    for submitted in [false, true] {
        let mut store = contact_world();
        store.apply_delta(&json!({"version":1,"delta":true,"sequence":17,"actions":[
            {"kind":"set","sequence":15,"id":"workspace","fields":{"Gravity":0.,
                "TouchesUseCollisionGroups":true,"CollisionGroups":"Default^0^-1\\Crates^1^-1\\Sensor^2^-1"}},
            {"kind":"set","sequence":16,"id":"1:7","fields":{"CollisionGroupId":1}},
            {"kind":"set","sequence":17,"id":"1:8","fields":{"CanCollide":false,"CollisionGroup":"Sensor"}}
        ]})).unwrap();
        let mut model = OwnedPartPoses {python_submitted_model:submitted,..Default::default()};
        model.observe(&[contact_intent()]);
        let first = model.advance(&store.view(), &parents(), 9, true, 1.);
        let began = if submitted { first } else {
            assert!(first.contacts.is_empty());
            model.advance(&store.view(), &parents(), 9, true, 1.02)
        };
        assert_eq!(began.contacts.len(), 1, "submitted={submitted}");
        for (seq, id, fields, active) in [
            (18,"workspace",json!({"CollisionGroups":"Default^0^-1\\Crates^1^-1\\Sensor^2^-3"}),false),
            (19,"workspace",json!({"TouchesUseCollisionGroups":false}),true),
            (20,"workspace",json!({"TouchesUseCollisionGroups":true}),false),
            (21,"1:8",json!({"CollisionGroupId":0}),true),
            (22,"1:8",json!({"CollisionGroupReplicate":"\u{2}Sensor"}),false),
            (23,"1:8",json!({"CollisionGroup":"Default"}),true),
        ] {
            let delta = json!({"version":1,"delta":true,"sequence":seq,"actions":[
                {"kind":"set","sequence":seq,"id":id,"fields":fields}
            ]});
            store.apply_delta(&delta).unwrap();
            model.observe_replication(&SessionRecord {
                packet_kind:131,world_sequence:seq,world_delta:delta.into(),events:vec![],
                pings:vec![],tags:vec![],regions:vec![],metadata:vec![],property_changes:vec![],
            });
            if submitted { model.observe(&[contact_intent()]); }
            let frame = model.advance(&store.view(), &parents(), 9, true, 1. + (seq-17) as f64 * 0.15);
            assert_eq!(frame.contacts.len(),1,"submitted={submitted}, seq={seq}");
            assert_eq!(model.report()["local_dynamics"]["active_contacts"], usize::from(active));
        }
    }
}

#[test]
fn owned_part_contacts_require_a_physical_step_and_preserve_the_received_world() {
    let store = contact_world();
    let before = store.to_snapshot();
    let mut sender = OwnedPartPoses::default();
    sender.observe(&[contact_intent()]);
    let first = sender.advance(&store.view(), &parents(), 9, true, 1.);
    assert_eq!(first.parts.len(), 1);
    assert!(first.contacts.is_empty(), "teleport alone cannot touch");
    let next = sender.advance(&store.view(), &parents(), 9, true, 1.02);
    assert_eq!(next.parts.len(), 1);
    // Pushed up out of the listener over the step: part of the 1.9-stud
    // overlap is left (see owned_part_dynamics::step), so it still touches.
    let y = next.parts[0].position[1];
    assert!(y > 1.8 && y < 2., "{y}");
    assert_eq!(
        next.contacts,
        [rove_client_core::replication_out::contact_batch(&[((1, 7), (1, 8), true)]).unwrap()]
    );
    assert!(sender
        .advance(&store.view(), &parents(), 9, true, 1.04)
        .contacts
        .is_empty());
    let mut away = contact_intent();
    away["cframe"]["$cframe"]["position"] = json!([8., 4., 0.]);
    sender.observe(&[away]);
    let next = sender.advance(&store.view(), &parents(), 9, true, 1.06);
    assert!(next.contacts.is_empty(), "the end waits for the next touch report");
    let next = sender.advance(&store.view(), &parents(), 9, true, 1.13);
    assert_eq!(
        next.contacts,
        [rove_client_core::replication_out::contact_batch(&[((1, 7), (1, 8), false)]).unwrap()]
    );
    assert_eq!(before, store.to_snapshot());
}
#[test]
fn owned_part_simulation_stops_on_local_cancel_and_received_revocation() {
    for local in [true, false] {
        let mut store = contact_world();
        let mut sender = OwnedPartPoses::default();
        sender.observe(&[contact_intent()]);
        sender.advance(&store.view(), &parents(), 9, true, 1.);
        assert!(!sender
            .advance(&store.view(), &parents(), 9, true, 1.02)
            .contacts
            .is_empty());
        if local {
            sender.observe(&[json!({"kind":"OwnedPartStop","instance_id":"1:7"})]);
        } else {
            store
                .apply_delta(&json!({"version":1,"delta":true,"sequence":15,"actions":[
                    {"kind":"set","sequence":15,"id":"1:7","fields":{"NetworkOwnerV3":8}}
                ]}))
                .unwrap();
        }
        let step = sender.advance(&store.view(), &parents(), 9, true, 1.04);
        assert!(step.parts.is_empty());
        assert!(step.contacts.is_empty(), "revocation cannot invent an end");
        assert_eq!(sender.report()["local_dynamics"]["active_bodies"], 0);
    }
}
#[test]
fn owned_part_velocity_is_not_derived_from_teleport_distance() {
    let store = contact_world();
    let mut sender = OwnedPartPoses::default();
    let mut command = contact_intent();
    command["cframe"]["$cframe"]["position"] = json!([100., 100., 0.]);
    sender.observe(&[command.clone()]);
    sender.advance(&store.view(), &parents(), 9, true, 1.);
    let first = sender.advance(&store.view(), &parents(), 9, true, 1.1);
    assert!((first.parts[0].linear[1] + 1.).abs() < 1e-8);
    command["cframe"]["$cframe"]["position"] = json!([500., 100., 0.]);
    sender.observe(&[command]);
    let second = sender.advance(&store.view(), &parents(), 9, true, 1.2);
    assert!((second.parts[0].linear[1] + 2.).abs() < 1e-8);
    assert_eq!(second.parts[0].linear[0], 0.);
}

#[test]
fn owned_part_frames_reject_revoked_authority_new_receipts_and_generations() {
    let mut command = intent();
    command["received_owner"] = json!(8);
    reject(&world(), command, "ownership_not_current");
    let mut command = intent();
    command["created_sequence"] = json!(9);
    reject(&world(), command, "part_generation_changed");
    for (field, value, reason) in [
        ("NetworkOwnerV3", json!(8), "ownership_not_current"),
        ("Anchored", json!(true), "part_not_known_unanchored"),
        (
            "CFrame",
            json!({"$cframe":{"position":[1,2,3]}}),
            "newer_received_state",
        ),
        (
            "ReplicationPV",
            json!({"position":[1,2,3]}),
            "newer_received_state",
        ),
        (
            "Parent",
            json!({"$ref":"character"}),
            "newer_received_state",
        ),
    ] {
        let mut store = world();
        store
            .apply_delta(&json!({"version":1,"delta":true,"sequence":11,"actions":[
                {"sequence":11,"kind":"set","id":"1:7","fields":{field:value}}
            ]}))
            .unwrap();
        reject(&store, intent(), reason);
    }
}

#[test]
fn joint_enable_changes_release_and_reconnect_independent_parts() {
    for (class, endpoints) in [
        ("Weld",json!({"Part0":{"$ref":"1:7"}})),
        ("WeldConstraint",json!({"Part0Internal":{"$ref":"1:7"}})),
        ("HingeConstraint",json!({"Attachment0":{"$ref":"socket"}})),
    ] {
        let mut store = world();
        store.apply_delta(&json!({"version":1,"delta":true,"sequence":12,"actions":[
            {"sequence":11,"kind":"create","node":{"id":"socket","class_name":"Attachment","parent":"1:7","properties":{}}},
            {"sequence":12,"kind":"create","node":{"id":"link","class_name":class,"parent":"1:7","properties":endpoints}}
        ]})).unwrap();
        let mut model = OwnedPartPoses::default();
        let schema = parents();
        let scene = crate::owned_part_scene::Scene::build(&store.view(),&schema);
        for (seq,enabled) in [(13,true),(14,false),(15,true),(16,false)] {
            let delta = json!({"version":1,"delta":true,"sequence":seq,"actions":[
                {"kind":"set","sequence":seq,"id":"link","fields":{"Enabled":enabled}}
            ]});
            store.apply_delta(&delta).unwrap();
            model.observe_replication(&SessionRecord {
                packet_kind:131,world_sequence:seq,world_delta:delta.into(),events:vec![],
                pings:vec![],tags:vec![],regions:vec![],metadata:vec![],property_changes:vec![],
            });
            model.observe(&[intent()]);
            let frames = model.prepare(&store.view(),&schema,9,true);
            assert_eq!(frames.len(),usize::from(!enabled),"{class} {seq}: {}",model.report());
            if !enabled { scene.loads(&store.view(),"1:7",[2.;3]).unwrap(); }
        }
    }
}

#[test]
fn rigid_links_follow_container_membership_and_ignore_self_connections() {
    for (class,k0,k1,a,b) in [
        ("Weld","Part0","Part1","1:7","1:8"),
        ("WeldConstraint","Part0Internal","Part1Internal","1:7","1:8"),
        ("RigidConstraint","Attachment0","Attachment1","a","b"),
        ("AnimationConstraint","Attachment0","Attachment1","a","b"),
    ] {
        let mut store = world();
        store.apply_delta(&json!({"version":1,"delta":true,"sequence":16,"actions":[
            {"sequence":11,"kind":"create","node":{"id":"other","class_name":"WorldModel","parent":"workspace","properties":{}}},
            {"sequence":12,"kind":"create","node":{"id":"1:8","class_name":"Part","parent":"other","properties":{}}},
            {"sequence":13,"kind":"create","node":{"id":"a","class_name":"Attachment","parent":"1:7","properties":{}}},
            {"sequence":14,"kind":"create","node":{"id":"b","class_name":"Attachment","parent":"1:8","properties":{}}},
            {"sequence":15,"kind":"create","node":{"id":"service","class_name":"JointsService","properties":{}}},
            {"sequence":16,"kind":"create","node":{"id":"joint","class_name":class,"parent":"workspace",
                "properties":{k0:{"$ref":a},k1:{"$ref":b}}}}
        ]})).unwrap();
        let mut schema = parents();
        schema.insert("RigidConstraint".into(),"Constraint".into());
        let mut model = OwnedPartPoses::default();
        model.ensure_topology(&store.view(),&schema);
        assert!(model.topology.borrow().connected.is_empty(),"{class}: separate worlds");
        for (seq,id,key,target,active) in [
            (17,"1:8","Parent","workspace",true),
            (18,"joint",k1,a,false),
            (19,"joint",k1,b,true),
            (20,"joint","Parent","other",false),
            (21,"joint","Parent","service",class=="Weld"),
            (22,"joint","Parent","workspace",true),
        ] {
            let delta = json!({"version":1,"delta":true,"sequence":seq,"actions":[
                {"kind":"set","sequence":seq,"id":id,"fields":{key:{"$ref":target}}}
            ]});
            store.apply_delta(&delta).unwrap();
            model.observe_replication(&SessionRecord {
                packet_kind:131,world_sequence:seq,world_delta:delta.into(),events:vec![],
                pings:vec![],tags:vec![],regions:vec![],metadata:vec![],property_changes:vec![],
            });
            model.ensure_topology(&store.view(),&schema);
            for part in ["1:7","1:8"] {
                assert_eq!(model.topology.borrow().connected.contains(part),active,"{class} {part} {seq}");
            }
        }
        if class=="AnimationConstraint" {
            for (seq,rigid) in [(23,false),(24,true),(25,false)] {
                let delta = json!({"version":1,"delta":true,"sequence":seq,"actions":[
                    {"kind":"set","sequence":seq,"id":"joint","fields":{"IsKinematic":rigid}}
                ]});
                store.apply_delta(&delta).unwrap();
                model.observe_replication(&SessionRecord {
                    packet_kind:131,world_sequence:seq,world_delta:delta.into(),events:vec![],
                    pings:vec![],tags:vec![],regions:vec![],metadata:vec![],property_changes:vec![],
                });
                model.ensure_topology(&store.view(),&schema);
                assert_eq!(model.topology.borrow().connected.len(),if rigid {2} else {0});
            }
        }
    }
}

#[test]
fn rigid_attachment_links_distinguish_missing_ancestry_from_inactive_endpoints() {
    let mut schema = parents();
    schema.insert("RigidConstraint".into(),"Constraint".into());
    for class in ["RigidConstraint","AnimationConstraint"] {
        let mut store = world();
        store.apply_delta(&json!({"version":1,"delta":true,"sequence":15,"actions":[
            {"sequence":11,"kind":"create","node":{"id":"1:8","class_name":"Part","parent":"workspace"}},
            {"sequence":12,"kind":"create","node":{"id":"model","class_name":"Model","parent":"1:8"}},
            {"sequence":13,"kind":"create","node":{"id":"a","class_name":"Attachment","parent":"1:7"}},
            {"sequence":14,"kind":"create","node":{"id":"folder","class_name":"Folder","parent":"model"}},
            {"sequence":15,"kind":"create","node":{"id":"joint","class_name":class,"parent":"workspace",
                "properties":{"Attachment0":{"$ref":"a"},"Attachment1":{"$ref":"b"}}}}
        ]})).unwrap();
        let mut model = OwnedPartPoses::default();
        model.ensure_topology(&store.view(),&schema);
        assert!(model.topology.borrow().connected.contains("1:7"),"{class}: missing attachment");
        for (seq,action,count) in [
            (16,json!({"kind":"create","node":{"id":"b","class_name":"Bone","parent":"folder"}}),0),
            (17,json!({"kind":"set","id":"folder","fields":{"Parent":{"$ref":"1:8"}}}),2),
            (18,json!({"kind":"set","id":"folder","fields":{"Parent":{"$ref":"model"}}}),0),
            (19,json!({"kind":"set","id":"joint","fields":{"Attachment1":{"$ref":"folder"}}}),0),
            (20,json!({"kind":"set","id":"joint","fields":{"Attachment1":{"$ref":"late"}}}),1),
        ] {
            let mut action = action;
            action["sequence"] = json!(seq);
            let delta = json!({"version":1,"delta":true,"sequence":seq,"actions":[action]});
            store.apply_delta(&delta).unwrap();
            model.observe_replication(&SessionRecord {
                packet_kind:131,world_sequence:seq,world_delta:delta.into(),events:vec![],
                pings:vec![],tags:vec![],regions:vec![],metadata:vec![],property_changes:vec![],
            });
            model.ensure_topology(&store.view(),&schema);
            assert_eq!(model.topology.borrow().connected.len(),count,"{class} {seq}");
        }
    }
}

#[test]
fn inactive_hinges_do_not_freeze_independent_parts() {
    for (parent,other) in [("workspace","bone"),("workspace","other_world_part"),("other_world","1:8"),
        ("workspace","model"),("workspace","camera")] {
        let mut store = world();
        store.apply_delta(&json!({"version":1,"delta":true,"sequence":19,"actions":[
            {"sequence":11,"kind":"create","node":{"id":"other_world","class_name":"Workspace","properties":{}}},
            {"sequence":12,"kind":"create","node":{"id":"other_world_part","class_name":"Part","parent":"other_world","properties":{}}},
            {"sequence":13,"kind":"create","node":{"id":"1:8","class_name":"Part","parent":"workspace","properties":{}}},
            {"sequence":14,"kind":"create","node":{"id":"bone","class_name":"Bone","parent":"1:7","properties":{}}},
            {"sequence":15,"kind":"create","node":{"id":"a","class_name":"Attachment","parent":"1:7","properties":{}}},
            {"sequence":16,"kind":"create","node":{"id":"b","class_name":"Attachment","parent":other,"properties":{}}},
            {"sequence":17,"kind":"create","node":{"id":"joint","class_name":"HingeConstraint","parent":parent,
                "properties":{"Attachment0":{"$ref":"a"},"Attachment1":{"$ref":"b"}}}},
            {"sequence":18,"kind":"create","node":{"id":"model","class_name":"Model","parent":"1:8","properties":{}}},
            {"sequence":19,"kind":"create","node":{"id":"camera","class_name":"Camera","parent":"1:8","properties":{}}}
        ]})).unwrap();
        let mut model = OwnedPartPoses::default();
        model.observe(&[intent()]);
        assert_eq!(model.prepare(&store.view(),&parents(),9,true).len(),1,"{parent} {other} {}",model.report());
        let topology = model.topology.borrow();
        assert!(topology.connected.is_empty() && topology.hinge_frames.is_empty());
    }
}

#[test]
fn hinge_membership_tracks_late_nested_attachment_frames() {
    let mut store = world();
    store.apply_delta(&json!({"version":1,"delta":true,"sequence":16,"actions":[
        {"sequence":11,"kind":"create","node":{"id":"1:8","class_name":"Part","parent":"workspace","properties":{}}},
        {"sequence":12,"kind":"create","node":{"id":"bone","class_name":"Bone","parent":"1:7","properties":{}}},
        {"sequence":13,"kind":"create","node":{"id":"socket","class_name":"Attachment","parent":"folder",
            "properties":{"CFrame":{"position":[0,0,0],"rotation_id":2}}}},
        {"sequence":14,"kind":"create","node":{"id":"other","class_name":"Attachment","parent":"1:8",
            "properties":{"CFrame":{"position":[0,0,0],"rotation_id":2}}}},
        {"sequence":15,"kind":"create","node":{"id":"hinge","class_name":"HingeConstraint","parent":"workspace",
            "properties":{"Attachment0":{"$ref":"socket"},"Attachment1":{"$ref":"other"}}}},
        {"sequence":16,"kind":"create","node":{"id":"folder","class_name":"Folder","parent":"bone","properties":{}}}
    ]})).unwrap();
    let mut model = OwnedPartPoses::default();
    let schema = parents();
    model.ensure_topology(&store.view(),&schema);
    assert!(model.topology.borrow().connected.contains("1:7"));
    let pose = json!({"position":[0,1,0],"rotation_id":2});
    for (seq,id,fields,ready) in [
        (17,"bone",json!({"CFrame":pose}),true),
        (18,"bone",json!({"Transform":{}}),false),
        (19,"bone",json!({"Transform":pose}),true),
        (20,"other",json!({"CFrame":{}}),false),
        (21,"other",json!({"CFrame":pose}),true),
    ] {
        let delta = json!({"version":1,"delta":true,"sequence":seq,"actions":[
            {"kind":"set","sequence":seq,"id":id,"fields":fields}
        ]});
        store.apply_delta(&delta).unwrap();
        model.observe_replication(&SessionRecord {
            packet_kind:131,world_sequence:seq,world_delta:delta.into(),events:vec![],
            pings:vec![],tags:vec![],regions:vec![],metadata:vec![],property_changes:vec![],
        });
        assert!(model.topology.borrow().ready);
        model.ensure_topology(&store.view(),&schema);
        for part in ["1:7","1:8"] {
            assert_eq!(model.topology.borrow().connected.contains(part),!ready,"{seq} {part}");
        }
    }
}

#[test]
fn nested_constraint_and_internal_weld_endpoints_follow_rebinding() {
    let mut store = world();
    store.apply_delta(&json!({"version":1,"delta":true,"sequence":15,"actions":[
        {"sequence":11,"kind":"create","node":{"id":"1:8","class_name":"Part","parent":"workspace","properties":{}}},
        {"sequence":12,"kind":"create","node":{"id":"bone","class_name":"Bone","parent":"1:7","properties":{}}},
        {"sequence":13,"kind":"create","node":{"id":"socket","class_name":"Attachment","parent":"bone","properties":{}}},
        {"sequence":14,"kind":"create","node":{"id":"hinge","class_name":"HingeConstraint","parent":"workspace",
            "properties":{"Attachment0":{"$ref":"socket"}}}},
        {"sequence":15,"kind":"create","node":{"id":"weld","class_name":"WeldConstraint","parent":"workspace",
            "properties":{"Part0Internal":{"$ref":"1:8"}}}}
    ]})).unwrap();
    let mut model = OwnedPartPoses::default();
    let schema = parents();
    let check = |model:&OwnedPartPoses,store:&WorldStore,expected:&[&str]| {
        model.ensure_topology(&store.view(),&schema);
        let topology = model.topology.borrow();
        for &id in expected { assert!(topology.connected.contains(id),"{:?}",topology.connected); }
        assert_eq!(topology.connected.len(),expected.len());
    };
    check(&model,&store,&["1:7","1:8"]);
    for (seq,id,fields,expected) in [
        (16,"bone",json!({"Parent":{"$ref":"1:8"}}),vec!["1:8"]),
        (17,"weld",json!({"Part0Internal":{"$ref":"1:7"}}),vec!["1:7","1:8"]),
        (18,"weld",json!({"Part0Internal":null}),vec!["1:8"]),
        (19,"weld",json!({"Part1Internal":{"$ref":"1:7"}}),vec!["1:7","1:8"]),
        (20,"weld",json!({"Part1":null}),vec!["1:8"]),
        (21,"weld",json!({"Part0":{"$ref":"1:7"}}),vec!["1:7","1:8"]),
        (22,"weld",json!({"Part0Internal":null}),vec!["1:8"]),
        (23,"weld",json!({"Part1Internal":{"$ref":"1:7"}}),vec!["1:7","1:8"]),
    ] {
        let delta = json!({"version":1,"delta":true,"sequence":seq,"actions":[
            {"kind":"set","sequence":seq,"id":id,"fields":fields}
        ]});
        store.apply_delta(&delta).unwrap();
        model.observe_replication(&SessionRecord {
            packet_kind:131,world_sequence:seq,world_delta:delta.into(),events:vec![],
            pings:vec![],tags:vec![],regions:vec![],metadata:vec![],property_changes:vec![],
        });
        check(&model,&store,&expected);
    }
}

#[test]
fn owned_part_frames_exclude_characters_and_connected_bodies() {
    for (class, fields) in [
        (
            "Weld",
            json!({"Part0":{"$ref":"1:7"},"Part1":{"$ref":"1:8"}}),
        ),
        ("WeldConstraint", json!({"Part1":{"$ref":"1:7"}})),
    ] {
        let mut store = world();
        store.apply_delta(&json!({"version":1,"delta":true,"sequence":11,"actions":[
            {"sequence":11,"kind":"create","node":{"id":"joint","class_name":class,"properties":fields}}
        ]})).unwrap();
        reject(&store, intent(), "connected_assembly_unsupported");
    }
    let mut store = world();
    store
        .apply_delta(&json!({"version":1,"delta":true,"sequence":11,"actions":[
            {"sequence":11,"kind":"set","id":"1:7","fields":{"Parent":{"$ref":"character"}}}
        ]}))
        .unwrap();
    let mut command = intent();
    command["received_sequence"] = json!(11);
    reject(&store, command, "character_pose_excluded");
}

#[test]
fn owned_part_same_value_receipts_still_invalidate_older_writes() {
    for (field, value) in [
        ("NetworkOwnerV3", json!(9)),
        ("Parent", json!({"$ref":"workspace"})),
        ("PhysicsRepRootPart", json!({"$ref":"1:7"})),
        ("PhysicsRepRootRef", json!(null)),
        ("AssemblyRootPart", json!({"$ref":"1:7"})),
    ] {
        let mut store = world();
        store
            .apply_delta(&json!({"version":1,"delta":true,"sequence":11,"actions":[
                {"sequence":11,"kind":"set","id":"1:7","fields":{field:value}}
            ]}))
            .unwrap();
        assert_eq!(
            store
                .view()
                .read_only_node("1:7")
                .unwrap()
                .metadata_field("property_revisions", field),
            Some(json!(11))
        );
        reject(&store, intent(), "newer_received_state");
    }
}

#[test]
fn owned_part_frames_keep_received_velocity_and_do_not_guess_malformed_pv() {
    let mut store = world();
    store
        .apply_delta(&json!({"version":1,"delta":true,"sequence":11,"actions":[
            {"sequence":11,"kind":"set","id":"1:7","fields":{"ReplicationPV":{
                "position":[0,0,0],"decoded_velocities":[[1,2,3],[-1,-2,-3]]}}}
        ]}))
        .unwrap();
    let mut command = intent();
    command["received_sequence"] = json!(11);
    let mut sender = OwnedPartPoses::default();
    sender.observe(&[command]);
    let frames = sender.prepare(&store.view(), &parents(), 9, true);
    assert_eq!(frames[0].linear, [1., 2., 3.]);
    assert_eq!(frames[0].angular, [-1., -2., -3.]);
    assert_eq!(compact_velocity(&json!(null)), Some([0.; 3]));
    assert_eq!(compact_velocity(&json!([0, 0])), Some([0.; 3]));
    assert!(compact_velocity(&json!([0, 12])).is_none());
    assert!(compact_velocity(&json!([1, 12])).is_none());
    assert!(compact_velocity(&json!([16, 0x80000000u32])).is_none());
    assert!(compact_velocity(&json!([300, 0])).is_none());
    for velocity in [[1., -2., 3.], [-0.5, 0.25, 0.], [0.; 3]] {
        let raw = crate::physics_codec::encode_velocity(velocity).unwrap();
        let word = if raw.len() == 1 {
            0
        } else {
            u32::from_le_bytes(raw[1..].try_into().unwrap())
        };
        let got = compact_velocity(&json!([raw[0], word])).unwrap();
        for (a, b) in got.into_iter().zip(velocity) {
            assert!((a - b).abs() < 0.005);
        }
    }
}

#[test]
fn owned_part_queue_is_bounded_coalesces_and_respects_negotiation() {
    let mut sender = OwnedPartPoses::default();
    for i in 0..100 {
        let mut cmd = intent();
        cmd["instance_id"] = json!(format!("1:{i}"));
        sender.observe(&[cmd]);
    }
    assert_eq!(sender.pending.len(), LIMIT);
    sender.observe(&[intent()]);
    assert_eq!(sender.coalesced, 1);
    // `false` = neither PV format sendable yet -> every queued intent is
    // declined (frames are format-agnostic; the legacy-vs-adaptive encoding is
    // chosen later per record, so the only decline left is "nothing sendable").
    assert!(sender
        .prepare(&world().view(), &parents(), 9, false)
        .is_empty());
    assert_eq!(
        sender.report()["rejected"]["physics_format_not_sendable"],
        LIMIT
    );
    assert!(sender.pending.is_empty());
}

#[test]
fn owned_part_wire_matches_independent_python_and_constructor_catalog() {
    let cases: Value =
        serde_json::from_str(include_str!("../tests/fixtures/physics-owned-parts.json")).unwrap();
    for c in cases.as_array().unwrap() {
        let frame = PartFrame {
            id: c["id"].as_u64().unwrap(),
            position: vector(&c["position"]).unwrap(),
            rotation: vector(&c["rotation"]).unwrap(),
            linear: vector(&c["linear"]).unwrap(),
            angular: vector(&c["angular"]).unwrap(),
        };
        let bytes = crate::physics_sender::encode_owned_parts(
            c["timestamp_ms"].as_u64().unwrap(),
            c["sequence"].as_u64().unwrap(),
            &[frame],
        )
        .unwrap();
        assert_eq!(
            bytes.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            c["hex"].as_str().unwrap()
        );
    }
    let initial: Value = serde_json::from_str(include_str!(
        "../../runtime/physics-initial-velocities-745.json"
    ))
    .unwrap();
    let source: Value =
        serde_json::from_str(include_str!("../../runtime/class-constructors-745.json")).unwrap();
    for (class, pair) in initial.as_object().unwrap() {
        for (i, name) in ["AssemblyLinearVelocity", "AssemblyAngularVelocity"]
            .iter()
            .enumerate()
        {
            assert_eq!(
                pair[i],
                source["classes"][class]["properties"][*name]["value"]["$vector3"]
            );
        }
    }
}

#[test]
fn owned_sensor_reentry_preserves_order_and_active_state() {
    for (x, spin, expected) in [
        (2., std::f64::consts::PI*240., 2),
        (2., std::f64::consts::TAU*240., 2),
        (0., std::f64::consts::TAU*240., 0),
    ] {
        let mut store = contact_world();
        store.apply_delta(&json!({"version":1,"delta":true,"sequence":17,"actions":[
            {"kind":"set","sequence":15,"id":"workspace","fields":{"Gravity":0.}},
            {"kind":"set","sequence":16,"id":"1:7","fields":{"Size":{"$vector3":[6.,0.1,0.1]},
                "ReplicationPV":{"decoded_velocities":[[0.,0.,0.],[0.,0.,spin]]}}},
            {"kind":"set","sequence":17,"id":"1:8","fields":{"CanCollide":false,"Size":{"$vector3":[0.1,0.1,0.1]}}}
        ]})).unwrap();
        let mut sender = OwnedPartPoses::default();
        let mut command = contact_intent();
        command["received_sequence"] = json!(17);
        command["cframe"]["$cframe"]["position"] = json!([x,0.,0.]);
        sender.observe(&[command]);
        sender.advance(&store.view(), &parents(), 9, true, 1.);
        let packet = |state| rove_client_core::replication_out::contact_state_batch(&[
            ((1,7),(1,8),state)]).unwrap();
        let first = sender.advance(&store.view(), &parents(), 9, true, 1.+1./240.);
        assert_eq!(first.contacts, [packet(expected)], "x={x} spin={spin}");
        let next = sender.advance(&store.view(), &parents(), 9, true, 1.+25./240.);
        if x == 0. {
            assert!(next.contacts.is_empty());
        } else {
            assert_eq!(next.contacts, [packet(1)]);
        }
        assert_eq!(sender.report()["local_dynamics"]["active_contacts"], 1);
    }
}

#[test]
fn owned_motion_reports_transient_sensor_passes_between_clear_poses() {
    for (start, size, linear, spin, crosses) in [
        ([-5.,0.,0.], [0.1;3], [2400.,0.,0.], 0., true),
        ([0.,-2.,0.], [6.,0.1,0.1], [0.;3], std::f64::consts::PI*240., true),
        ([0.,-3.2,0.], [6.,0.1,0.1], [0.;3], std::f64::consts::PI*240., false),
    ] {
        let mut store = contact_world();
        store.apply_delta(&json!({"version":1,"delta":true,"sequence":17,"actions":[
            {"kind":"set","sequence":15,"id":"workspace","fields":{"Gravity":0.}},
            {"kind":"set","sequence":16,"id":"1:7","fields":{"Size":{"$vector3":size},
                "ReplicationPV":{"decoded_velocities":[linear,[0.,0.,spin]]}}},
            {"kind":"set","sequence":17,"id":"1:8","fields":{"CanCollide":false,"Size":{"$vector3":[0.1,0.1,0.1]}}}
        ]})).unwrap();
        let mut sender = OwnedPartPoses::default();
        let mut command = contact_intent();
        command["received_sequence"] = json!(17);
        command["cframe"]["$cframe"]["position"] = json!(start);
        sender.observe(&[command]);
        assert!(sender.advance(&store.view(), &parents(), 9, true, 1.).contacts.is_empty());
        let next = sender.advance(&store.view(), &parents(), 9, true, 1.+1./240.);
        assert_eq!(next.parts.len(), 1, "{}", sender.report());
        assert_eq!(sender.report()["local_dynamics"]["active_contacts"], 0);
        if crosses {
            assert_eq!(next.contacts, [rove_client_core::replication_out::contact_step_batch(&[
                ((1,7),(1,8),true),((1,7),(1,8),false)]).unwrap()], "start={start:?}");
        } else {
            assert!(next.contacts.is_empty());
        }
    }
}

#[test]
fn owned_contact_depenetration_and_separation_in_one_step_emits_both_transitions() {
    let mut store = contact_world();
    // A thin platform resolves the initial overlap vertically, then gravity
    // separates the body during the same physical interval.
    store.apply_delta(&json!({"version":1,"delta":true,"sequence":15,"actions":[
        {"kind":"set","sequence":15,"id":"1:8","fields":{"Size":{"$vector3":[4.,1.,4.]}}}
    ]})).unwrap();
    let mut sender = OwnedPartPoses::default();
    let mut command = contact_intent();
    command["cframe"]["$cframe"]["position"] = json!([0.,0.,0.]);
    sender.observe(&[command]);
    assert!(sender.advance(&store.view(), &parents(), 9, true, 1.).contacts.is_empty());
    let next=sender.advance(&store.view(), &parents(), 9, true, 1.2);
    assert!(next.parts[0].position[1]< -1.5, "{:?}",next.parts[0]);
    assert_eq!(next.contacts, [rove_client_core::replication_out::contact_step_batch(&[
        ((1,7),(1,8),true),((1,7),(1,8),false)]).unwrap()]);
    assert!(sender.advance(&store.view(), &parents(), 9, true, 1.22).contacts.is_empty());
}

#[test]
fn submitted_contact_forgets_unavailable_touch_state_without_inventing_end() {
    let mut store=contact_world();
    let mut sender=OwnedPartPoses {python_submitted_model:true,..Default::default()};
    sender.observe(&[contact_intent()]);
    assert_eq!(sender.advance(&store.view(),&parents(),9,true,1.).contacts.len(),1);
    store.apply_delta(&json!({"version":1,"delta":true,"sequence":15,"actions":[
        {"kind":"set","sequence":15,"id":"1:7","fields":{"CanTouch":false}}
    ]})).unwrap();
    sender.observe(&[contact_intent()]);
    assert!(sender.advance(&store.view(),&parents(),9,true,2.).contacts.is_empty());
    assert_eq!(sender.report()["local_dynamics"]["active_contacts"],0);
}

#[test]
fn idle_ticks_skip_topology_scan_share_world_arcs_and_reclaim_burst_capacity() {
    let mut store = world();
    let mut actions = Vec::new();
    for i in 0..200 {
        actions.push(json!({"kind":"create","sequence":20 + i * 2,"node":{
            "id":format!("2:{i}"),"class_name":"Part","parent":"workspace","received_creation_complete":true,"properties":{}}}));
        actions.push(json!({"kind":"create","sequence":21 + i * 2,"node":{
            "id":format!("3:{i}"),"class_name":"Weld","parent":"workspace",
            "properties":{"Part0":{"$ref":format!("2:{i}")},"Part1":{"$ref":format!("2:{}", (i + 1) % 200)}}}}));
    }
    store
        .apply_delta(&json!({"version":1,"delta":true,"sequence":500,"actions":actions}))
        .unwrap();
    let view = store.view();
    let parents = parents();
    let mut sender = OwnedPartPoses::default();

    // Idle ticks with no authored/active owned parts must not scan or allocate topology sets.
    for tick in 0..5 {
        assert!(sender
            .advance(&view, &parents, 9, true, 1.0 + tick as f64 * 0.02)
            .parts
            .is_empty());
    }
    assert_eq!(sender.topology.borrow().connected.capacity(), 0);
    assert_eq!(sender.topology.borrow().characters.capacity(), 0);

    // Authoring an owned part lazily builds topology and shares WorldView Arc<str> IDs.
    let mut cmd = intent();
    cmd["received_sequence"] = json!(500);
    sender.observe(&[cmd]);
    let frames = sender.prepare(&view, &parents, 9, true);
    assert_eq!(frames.len(), 1);
    {
        let topology = sender.topology.borrow();
        assert!(topology.ready);
        assert_eq!(topology.connected.len(), 200);
        let char_arc = view.read_only_node("character").unwrap().shared_id();
        let saved_char = topology.characters.iter().next().unwrap();
        assert!(Arc::ptr_eq(saved_char, &char_arc));
        let welded_arc = view.read_only_node("2:0").unwrap().shared_id();
        let saved_welded = topology.connected.get("2:0").unwrap();
        assert!(Arc::ptr_eq(saved_welded, &welded_arc));
    }
    let peak_capacity = sender.topology.borrow().connected.capacity();
    assert!(peak_capacity >= 200);

    // Stream-out of 199 welded assemblies shrinks connected capacity on the next active check.
    let removals: Vec<Value> = (1..200)
        .flat_map(|i| {
            [
                json!({"kind":"remove","sequence":600 + i * 2,"id":format!("3:{i}")}),
                json!({"kind":"remove","sequence":601 + i * 2,"id":format!("2:{i}")}),
            ]
        })
        .chain([json!({"kind":"remove","sequence":1000,"id":"3:0"})])
        .collect();
    store
        .apply_delta(&json!({"version":1,"delta":true,"sequence":1001,"actions":removals}))
        .unwrap();
    sender.topology.get_mut().ready = false;
    let mut cmd2 = intent();
    cmd2["received_sequence"] = json!(1001);
    sender.observe(&[cmd2]);
    assert_eq!(sender.prepare(&store.view(), &parents, 9, true).len(), 1);
    assert!(sender.topology.borrow().connected.capacity() < peak_capacity / 2);

    // Sustained idle ticks reclaim topology capacity down to zero.
    for tick in 0..70 {
        sender.advance(&store.view(), &parents, 9, true, 10.0 + tick as f64 * 0.02);
    }
    assert_eq!(sender.topology.borrow().connected.capacity(), 0);
    assert_eq!(sender.topology.borrow().characters.capacity(), 0);
}

/// sUNC's stage 2 moves a 4x1.2x2 owned Hand into fff (a 4x1x2 anchored part with a
/// TouchInterest) and out again every frame. A real client sends the Hand where the
/// script wrote it (the server saw y -221.523 on a real client, Sober in the observer
/// place, 8 Dec 2026); the touch begins in the physics step from there and ends on
/// the next out-frame, and the touch reports carry those flips about ten times a
/// second.
#[test]
fn a_part_written_deep_into_a_listener_keeps_a_real_clients_overlap_and_touches_it() {
    let mut store = world();
    store.apply_delta(&json!({"version":1,"delta":true,"sequence":14,"actions":[
        {"kind":"set","sequence":11,"id":"workspace","fields":{"Gravity":196.2,"TouchesUseCollisionGroups":false}},
        {"kind":"set","sequence":12,"id":"1:7","fields":{"Size":{"$vector3":[4.,1.2,2.]},"CanTouch":true,"CanCollide":true}},
        {"kind":"create","sequence":13,"node":{"id":"1:8","class_name":"Part","parent":"workspace","received_creation_complete":true,
            "properties":{"Anchored":true,"CanCollide":true,"CanTouch":true,"Size":{"$vector3":[4.,1.,2.]},"CFrame":{"$cframe":{"position":[0.,-222.,450.],"rotation":[1.,0.,0.,0.,1.,0.,0.,0.,1.]}}}}},
        {"kind":"create","sequence":14,"node":{"id":"1:9","class_name":"TouchTransmitter","parent":"1:8","properties":{}}}
    ]})).unwrap();
    let mut sender = OwnedPartPoses::default();
    let pose = |p: [f64; 3]| {
        let mut c = intent();
        c["received_sequence"] = json!(14);
        c["cframe"]["$cframe"]["position"] = json!(p);
        c
    };
    let inside = [0., -221.5235137939453, 451.1351013183594];
    let outside = [0., -255.52151489257812, 450.];
    let mut t = 1.0;
    let mut reports = Vec::new();
    for i in 0..20 {
        sender.observe(&[pose(if i % 2 == 0 { inside } else { outside })]);
        let step = sender.advance(&store.view(), &parents(), 9, true, t);
        t += 1. / 60.;
        if i > 0 && i % 2 == 0 {
            assert_eq!(step.parts[0].position, inside);
        }
        for packet in step.contacts {
            // 134, (1,7), (1,8), state, null: one record per report.
            assert_eq!(packet.len(), 13, "{packet:?}");
            reports.push((i, packet[11]));
        }
    }
    // A teleport alone cannot touch; the first touch (frame 2) is reported at
    // once, then every 5-7 frames a report summarises the in/out flips since
    // the last one, like a real client's touch reports.
    assert_eq!(reports[0], (2, 0), "{reports:?}");
    assert!(reports.len() >= 3, "{reports:?}");
    for pair in reports.windows(2) {
        assert!((5..=7).contains(&(pair[1].0 - pair[0].0)), "{reports:?}");
        assert!(matches!(pair[1].1, 1 | 2 | 4 | 5), "{reports:?}");
    }
}

/// The same Hand written in RenderStepped (before the client's physics step) goes
/// out stepped: Sober in the observer place, 9 Dec 2026, the server saw it pushed
/// up to y -220.955 every send. Written in Heartbeat it goes out as written (above).
#[test]
fn a_part_written_before_the_physics_step_goes_out_stepped() {
    let mut store = world();
    store.apply_delta(&json!({"version":1,"delta":true,"sequence":14,"actions":[
        {"kind":"set","sequence":11,"id":"workspace","fields":{"Gravity":196.2,"TouchesUseCollisionGroups":false}},
        {"kind":"set","sequence":12,"id":"1:7","fields":{"Size":{"$vector3":[4.,1.2,2.]},"CanTouch":true,"CanCollide":true}},
        {"kind":"create","sequence":13,"node":{"id":"1:8","class_name":"Part","parent":"workspace","received_creation_complete":true,
            "properties":{"Anchored":true,"CanCollide":true,"CanTouch":true,"Size":{"$vector3":[4.,1.,2.]},"CFrame":{"$cframe":{"position":[0.,-222.,450.],"rotation":[1.,0.,0.,0.,1.,0.,0.,0.,1.]}}}}},
        {"kind":"create","sequence":14,"node":{"id":"1:9","class_name":"TouchTransmitter","parent":"1:8","properties":{}}}
    ]})).unwrap();
    let inside = [0., -221.5235137939453, 451.1351013183594];
    let outside = [0., -255.52151489257812, 450.];
    for pre_physics in [true, false] {
        let mut sender = OwnedPartPoses::default();
        let pose = |p: [f64; 3]| {
            let mut c = intent();
            c["received_sequence"] = json!(14);
            c["cframe"]["$cframe"]["position"] = json!(p);
            if pre_physics {
                c["pre_physics"] = json!(true);
            }
            c
        };
        let mut t = 1.0;
        for i in 0..8 {
            sender.observe(&[pose(if i % 2 == 0 { inside } else { outside })]);
            let step = sender.advance(&store.view(), &parents(), 9, true, t);
            t += 1. / 60.;
            if i > 0 && i % 2 == 0 {
                let y = step.parts[0].position[1];
                if pre_physics {
                    assert!(y > inside[1] + 0.5 && y < -220.9, "stepped out of fff: {y}");
                } else {
                    assert_eq!(y, inside[1]);
                }
            }
        }
    }
}
