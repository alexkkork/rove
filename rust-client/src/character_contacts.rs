//! Touch sources for the own character: every BasePart joined to the
//! predicted root, posed through its joints.
//!
//! A real client reports touches between the parts it simulates (its own
//! character's limbs) and parts with touch listeners; the server then fires
//! `Touched`. Limbs follow the root through their joints:
//! `Part1 = Part0 * C0 * C1:Inverse()` for JointInstances (Motor6D, Weld, ...)
//! and attachment frames for rigid or kinematic constraints. Use received
//! motor transforms when present; otherwise keep the rest pose.
use crate::owned_part_scene::{self as scene, PosedPrimitive};
use rove_client_core::world::WorldView;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// Characters larger than this are not posed (bounded work per tick).
const MAX_DESCENDANTS: usize = 1024;
const MAX_PARTS: usize = 128;

#[derive(Clone, Debug)]
pub(crate) struct CharacterPart {
    pub mesh: Option<std::sync::Arc<crate::rust_host::geometry::FixedGeometry>>,
    pub id: String,
    pub generation: u64,
    pub pose: PosedPrimitive,
}

pub(crate) type Frame = ([f64; 3], [f64; 9]);

pub(crate) fn mul(a: &Frame, b: &Frame) -> Frame {
    let (p, r) = a;
    let rot = std::array::from_fn(|i| {
        let (row, col) = (i / 3, i % 3);
        (0..3).map(|k| r[row * 3 + k] * b.1[k * 3 + col]).sum()
    });
    let pos = std::array::from_fn(|i| p[i] + (0..3).map(|k| r[i * 3 + k] * b.0[k]).sum::<f64>());
    (pos, rot)
}

pub(crate) fn inverse(a: &Frame) -> Frame {
    let r = &a.1;
    let rt = [r[0], r[3], r[6], r[1], r[4], r[7], r[2], r[5], r[8]];
    let pos = std::array::from_fn(|i| -(0..3).map(|k| rt[i * 3 + k] * a.0[k]).sum::<f64>());
    (pos, rt)
}

pub(crate) fn parse_frame(value: &Value) -> Option<Frame> {
    let frame = value.get("$cframe").unwrap_or(value);
    let pos = frame.get("position")?;
    let pos = pos.get("$vector3").unwrap_or(pos).as_array()?;
    if pos.len() != 3 {
        return None;
    }
    let mut position = [0.; 3];
    for (out, v) in position.iter_mut().zip(pos) {
        *out = v.as_f64().filter(|v| v.is_finite())?;
    }
    Some((position, crate::live_physics::parse_frame_rotation(frame)?))
}

pub(crate) fn received_frame(view: &WorldView, id: &str) -> Option<Frame> {
    parse_frame(&crate::physics_properties::frame(view, id)?)
}

/// The newest receipt that set the part's pose.
fn pose_revision(view: &WorldView, id: &str) -> Option<u64> {
    let node = view.read_only_node(id)?;
    let revision = |key| node.metadata_u64("property_revisions", key).unwrap_or(0);
    Some(revision("CFrame").max(revision("ReplicationPV")))
}

/// Farthest a limb posed from received poses may sit from the root.
const MAX_RECEIVED_OFFSET: f64 = 8.;

fn reference(value: Option<Value>) -> Option<String> {
    value?.get("$ref")?.as_str().map(str::to_owned)
}

fn isa<'a>(mut class: &'a str, target: &str, parents: &'a HashMap<String, String>) -> bool {
    for _ in 0..128 {
        if class == target {
            return true;
        }
        let Some(p) = parents.get(class) else {
            return false;
        };
        class = p;
    }
    false
}

/// The character's touchable parts posed from `root_pose`, root first. Parts
/// not joined to the root (directly or through other parts) are left out, as
/// are parts with CanTouch false and parts whose size or shape is unknown.
#[allow(dead_code)]
pub(crate) fn character_parts(
    view: &WorldView,
    parents: &HashMap<String, String>,
    character: &str,
    root: &str,
    root_pose: Frame,
) -> Vec<CharacterPart> {
    structure(view, parents, character, root, |_| {})
        .map_or_else(Vec::new, |s| s.pose(root_pose))
}

/// Root-relative poses are fixed until a received rig record changes.
#[derive(Debug)]
struct Structure {
    offsets: Vec<(String, Frame)>,
    touch: Vec<CharacterPart>,
}

/// Reads the character's joints and parts. `visit` sees every node walked, in order.
fn structure(
    view: &WorldView,
    parents: &HashMap<String, String>,
    character: &str,
    root: &str,
    mut visit: impl FnMut(&rove_client_core::world::ReadOnlyNode),
) -> Option<Structure> {
    let mut edges: Vec<(String, String, Frame)> = Vec::new();
    let mut disabled = HashSet::new();
    let mut parts = HashSet::new();
    let mut stack = vec![character.to_owned()];
    let mut seen = 0usize;
    while let Some(id) = stack.pop() {
        for node in view.child_nodes(&id) {
            seen += 1;
            if seen > MAX_DESCENDANTS {
                return None;
            }
            visit(&node);
            let class = node.class_name();
            if isa(class, "BasePart", parents) {
                parts.insert(node.id().to_owned());
            }
            use crate::live_physics::{rig_offset, socket_endpoint, socket_link};
            let socket = socket_link(class);
            if socket || class == "WeldConstraint" || isa(class,"JointInstance",parents) {
                if let Some(edge) = rig_offset(view,parents,&node) {
                    edges.push(edge);
                } else {
                    let endpoint = |key:&str| {
                        if socket {
                            let id = reference(node.property(&format!("Attachment{key}")))?;
                            return Some(socket_endpoint(view,parents,&id)?.0);
                        }
                        let name = format!("Part{key}");
                        reference(node.property(&format!("{name}Internal")))
                            .or_else(|| reference(node.property(&name)))
                    };
                    if let (Some(a),Some(b)) = (endpoint("0"),endpoint("1")) {
                        if a != b && (node.property_bool("Enabled") == Some(false)
                            || (class == "AnimationConstraint" && node.property_bool("IsKinematic") != Some(true))) {
                            disabled.extend([a,b]);
                        } else if class == "WeldConstraint" && a != b && node.property("CFrame0").is_none() {
                            // Older snapshots may carry only the two world poses.
                            if let (Some(f0),Some(f1)) = (received_frame(view,&a),received_frame(view,&b)) {
                                edges.push((a,b,mul(&inverse(&f0),&f1)));
                            }
                        }
                    }
                }
            }
            stack.push(node.id().to_owned());
        }
    }
    if !parts.contains(root) {
        return None;
    }
    // Which parts the joints reach does not depend on the root's pose.
    let identity = ([0.; 3], [1., 0., 0., 0., 1., 0., 0., 0., 1.]);
    let mut offsets = vec![(root.to_owned(), identity)];
    parts.remove(root);
    let mut at = 0;
    while at < offsets.len() && offsets.len() < MAX_PARTS {
        let (id, frame) = offsets[at].clone();
        at += 1;
        for (a,b,rel) in &edges {
            if a == &id && parts.remove(b) {
                offsets.push((b.clone(),mul(&frame,rel)));
            } else if b == &id && parts.remove(a) {
                offsets.push((a.clone(),mul(&frame,&inverse(rel))));
            }
            if offsets.len() == MAX_PARTS { break; }
        }
    }
    // Only still-unreachable endpoints are detached. Propagate through
    // their active welds without crossing an alternate path to the root.
    let mut stack: Vec<_> = disabled.into_iter().filter(|id| parts.remove(id)).collect();
    while let Some(id) = stack.pop() {
        for (a,b,_) in &edges {
            if a == &id && parts.remove(b) { stack.push(b.clone()); }
            if b == &id && parts.remove(a) { stack.push(a.clone()); }
        }
    }
    // Parts no received joint reaches (some places' characters arrive without
    // their Motor6Ds) keep the offset from the root that the server last sent
    // for both, when the limb's pose is at least as new as the root's: a
    // later root-only move (a server teleport) would make it stale.
    if let (Some(root_frame), Some(root_revision)) =
        (received_frame(view, root), pose_revision(view, root))
    {
        let to_root = inverse(&root_frame);
        let mut rest: Vec<_> = parts.iter().collect();
        rest.sort();
        for id in rest {
            if offsets.len() >= MAX_PARTS {
                break;
            }
            let (Some(frame), Some(revision)) = (received_frame(view, id), pose_revision(view, id))
            else {
                continue;
            };
            let rel = mul(&to_root, &frame);
            if revision < root_revision
                || rel.0.iter().map(|v| v * v).sum::<f64>().sqrt() > MAX_RECEIVED_OFFSET
            {
                continue;
            }
            offsets.push((id.clone(), rel));
        }
    }
    let touch = offsets.iter().filter_map(|(id, frame)| {
        let (position,rotation) = *frame;
        if scene::field(view, id, "CanTouch") == Some(json!(false)) { return None; }
        let node = view.read_only_node(id)?;
        let size = scene::size(view, id)?;
        let mesh = scene::touch_hulls(&node, parents).map(|hulls| std::sync::Arc::new(
            crate::rust_host::geometry::FixedGeometry::from_hulls(hulls.scaled_to(size))));
        Some(CharacterPart {
            mesh,
            id: id.clone(),
            generation: node.created_sequence()?,
            pose: PosedPrimitive {
                position, rotation, size,
                shape: scene::touch_shape(view, id).unwrap_or(1),
            },
        })
    }).collect();
    Some(Structure { offsets, touch })
}

impl Structure {
    fn pose(&self, root_pose: Frame) -> Vec<CharacterPart> {
        let mut parts = self.touch.clone();
        for part in &mut parts {
            let pose = &mut part.pose;
            (pose.position, pose.rotation) = mul(&root_pose, &(pose.position, pose.rotation));
        }
        parts
    }
}

/// `character_parts` for one session's character, re-reading the world only
/// when a node record under the character changed (records are copied on
/// write, so an unchanged record is the same allocation). The physics tick
/// asks every frame; the character rarely changes.
#[derive(Default, Debug)]
pub(crate) struct CharacterPartsCache {
    key: Option<(String, String, usize)>,
    records: Vec<rove_client_core::world::ReadOnlyNode>,
    structure: Option<Structure>,
    pub(crate) rebuilds: u64,
}

impl CharacterPartsCache {
    pub(crate) fn character_parts(
        &mut self,
        view: &WorldView,
        parents: &HashMap<String, String>,
        character: &str,
        root: &str,
        root_pose: Frame,
    ) -> Vec<CharacterPart> {
        self.refresh(view, parents, character, root);
        self.structure.as_ref().map_or_else(Vec::new, |s| s.pose(root_pose))
    }

    /// Seat welds can bind a limb even when it has no touch primitive.
    pub(crate) fn limb_offset(&mut self, view: &WorldView, parents: &HashMap<String, String>,
        character: &str, root: &str, limb: &str) -> Option<Frame> {
        self.refresh(view, parents, character, root);
        self.structure.as_ref()?.offsets.iter().find(|(id, _)| id == limb).map(|(_,frame)| *frame)
    }

    fn refresh(&mut self, view: &WorldView, parents: &HashMap<String, String>, character: &str, root: &str) {
        let schema = parents as *const _ as usize;
        let same = self.key.as_ref().is_some_and(|(c, r, p)| c == character && r == root && *p == schema);
        if !same || !self.unchanged(view, character) {
            let mut records = Vec::new();
            self.structure = structure(view, parents, character, root, |node| records.push(node.clone()));
            self.records = records;
            self.key = Some((character.to_owned(), root.to_owned(), schema));
            self.rebuilds += 1;
        }
    }

    /// The same walk as `structure`, comparing each node's record.
    fn unchanged(&self, view: &WorldView, character: &str) -> bool {
        let mut stack = vec![character.to_owned()];
        let mut at = 0usize;
        while let Some(id) = stack.pop() {
            for node in view.child_nodes(&id) {
                if !self.records.get(at).is_some_and(|old| old.same_record(&node)) {
                    return false;
                }
                at += 1;
                stack.push(node.id().to_owned());
            }
        }
        at == self.records.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rove_client_core::world::WorldStore;


    /// The first node is the snapshot; the rest arrive as creations (which
    /// carry a creation sequence, as received parts do).
    fn created(nodes: Value) -> WorldStore {
        let nodes = nodes.as_array().unwrap();
        let mut store = WorldStore::from_snapshot(&json!({"version":1,"sequence":1,"nodes":[nodes[0].clone()]})).unwrap();
        let actions: Vec<_> = nodes[1..].iter().enumerate()
            .map(|(i, n)| json!({"kind":"create","sequence":2 + i,"node":n})).collect();
        store.apply_delta(&json!({"version":1,"delta":true,"sequence":1 + actions.len(),"actions":actions})).unwrap();
        store
    }

    fn cf(p: [i32; 3]) -> Value {
        json!({"$cframe":{"position":p,"rotation":[1,0,0,0,1,0,0,0,1]}})
    }

    /// workspace:GetPartsInPart on a real server (3 Dec 2026,
    /// ~/luraph-agents/touch/overlap.lua): a 0.2 cube probe against a
    /// 1.2 x 2 x 2 target of each PartType. Faces that only meet (gap_touch)
    /// count as touching here; GetPartsInPart needs penetration, which no
    /// moving part can tell apart.
    #[test]
    fn primitive_overlap_matches_roblox_shapes() {
        let probes = [
            ("center", [0., 0., 0.]),
            ("yz_corner", [0., 0.95, 0.95]),
            ("y075", [0., 0.75, 0.]),
            ("y085", [0., 0.85, 0.]),
            ("x07", [0.71, 0., 0.]),
            ("x055", [0.55, 0., 0.]),
            ("top_front", [0., 0.9, -0.9]),
            ("bottom_back", [0., -0.9, 0.9]),
            ("apex_side", [0.5, 0.9, -0.9]),
            ("pen_001", [0.699, 0., 0.]),
        ];
        let roblox = [
            (1, "1111011111"),
            (2, "1011010001"),
            (0, "1000010001"),
            (3, "1100010101"),
            (4, "1000010111"),
        ];
        let identity = [1., 0., 0., 0., 1., 0., 0., 0., 1.];
        for (shape, expected) in roblox {
            let target = PosedPrimitive {
                position: [0., 50., 0.],
                rotation: identity,
                size: [1.2, 2., 2.],
                shape,
            };
            for ((name, offset), want) in probes.iter().zip(expected.chars()) {
                let probe = PosedPrimitive {
                    position: [offset[0], 50. + offset[1], offset[2]],
                    rotation: identity,
                    size: [0.2; 3],
                    shape: 1,
                };
                let got = scene::primitives_overlap(&probe, &target);
                assert_eq!(got, Some(want == '1'), "shape {shape} probe {name}");
                // Symmetric.
                assert_eq!(scene::primitives_overlap(&target, &probe), got);
            }
        }
    }

    #[test]
    fn rotated_mesh_box_and_cylinder_coin() {
        // An R15 foot (MeshPart: its Size box) walking into a coin cylinder
        // turned to stand on its rim (axis along world Z after a yaw of 90).
        let yaw = [0., 0., 1., 0., 1., 0., -1., 0., 0.];
        let coin = PosedPrimitive { position: [0., 2., 0.], rotation: yaw, size: [1.2, 2., 2.], shape: 2 };
        let foot = |x: f64, y: f64| PosedPrimitive {
            position: [x, y, 0.],
            rotation: [1., 0., 0., 0., 1., 0., 0., 0., 1.],
            size: [0.7, 0.3, 1.1],
            shape: 1,
        };
        assert_eq!(scene::primitives_overlap(&foot(0., 1.2), &coin), Some(true));
        // Off the disc's round edge but inside its bounding box.
        assert_eq!(scene::primitives_overlap(&foot(0.95, 1.0), &coin), Some(false));
        assert_eq!(scene::primitives_overlap(&foot(3., 1.2), &coin), Some(false));
        // A ball limb (radius 0.5) against the coin's flat face.
        let ball = |z: f64| PosedPrimitive { position: [0., 2., z], rotation: yaw, size: [1., 1., 1.], shape: 0 };
        assert_eq!(scene::primitives_overlap(&ball(1.05), &coin), Some(true));
        assert_eq!(scene::primitives_overlap(&ball(1.15), &coin), Some(false));
    }

    #[test]
    fn weld_fallback_uses_latest_pose_and_rejects_stale_free_limbs() {
        let parents = HashMap::from([("Part".into(),"BasePart".into())]);
        let mut store = created(json!([
            {"id":"w","class_name":"Workspace","properties":{}},
            {"id":"rig","class_name":"Model","parent":"w","properties":{}},
            {"id":"root","class_name":"Part","parent":"rig","properties":{
                "CFrame":cf([1,0,0]),"ReplicationPV":{"position":[99,0,0],"rotation":1}}},
            {"id":"hand","class_name":"Part","parent":"rig","properties":{
                "CFrame":cf([3,0,0]),"Size":{"$vector3":[1,1,1]}}},
            {"id":"hat","class_name":"Part","parent":"rig","properties":{
                "CFrame":cf([2,0,0]),"Size":{"$vector3":[1,1,1]}}},
            {"id":"link","class_name":"WeldConstraint","parent":"rig","properties":{
                "Part0":{"$ref":"root"},"Part1":{"$ref":"hand"}}}
        ]));
        let mut cache = CharacterPartsCache::default();
        for (sequence,id,fields,offset,hat) in [
            (7,"root",json!({"Name":"Root"}),2.,Some(1.)),
            (8,"hand",json!({"ReplicationPV":{"position":[6,0,0],"rotation":1}}),5.,Some(1.)),
            (9,"root",json!({"ReplicationPV":{"position":[4,0,0],"rotation":1}}),2.,None),
            (10,"hand",json!({"CFrame":cf([8,0,0])}),4.,None),
            (11,"hat",json!({"ReplicationPV":{"position":[7,0,0],"rotation":1}}),4.,Some(3.)),
        ] {
            store.apply_delta(&json!({"version":1,"delta":true,"sequence":sequence,"actions":[
                {"kind":"set","sequence":sequence,"id":id,"fields":fields}]})).unwrap();
            let view = store.view();
            let mut x = |id| cache.limb_offset(&view,&parents,"rig","root",id).map(|f|f.0[0]);
            assert_eq!(x("hand"),Some(offset),"step {sequence}");
            assert_eq!(x("hat"),hat,"step {sequence}");
            let root = crate::physics_properties::frame(&view,"root").unwrap();
            assert_eq!(root["position"][0],if sequence<9 {1} else {4});
        }
    }

    #[test]
    fn attachment_rig_reposes_contacts_and_seat_offsets() {
        let parents = HashMap::from([("Part".into(),"BasePart".into())]);
        let root = ([10.,0.,0.],[1.,0.,0.,0.,1.,0.,0.,0.,1.]);
        for class in ["RigidConstraint","AnimationConstraint"] {
            let mut store = created(json!([
                {"id":"w","class_name":"Workspace","properties":{}},
                {"id":"rig","class_name":"Model","parent":"w","properties":{}},
                {"id":"root","class_name":"Part","parent":"rig","properties":{
                    "CFrame":cf([0,0,0]),"Size":{"$vector3":[1,1,1]}}},
                {"id":"hand","class_name":"Part","parent":"rig","properties":{
                    "CFrame":cf([0,0,0]),"Size":{"$vector3":[1,1,1]}}},
                {"id":"bone","class_name":"Bone","parent":"root","properties":{
                    "CFrame":cf([2,0,0]),"Transform":cf([1,0,0])}},
                {"id":"a","class_name":"Attachment","parent":"bone","properties":{"CFrame":cf([2,0,0])}},
                {"id":"b","class_name":"Attachment","parent":"hand","properties":{"CFrame":cf([1,0,0])}},
                {"id":"link","class_name":class,"parent":"rig","properties":{
                    "Attachment0":{"$ref":"a"},"Attachment1":{"$ref":"b"},
                    "IsKinematic":true,"Transform":cf([3,0,0])}}
            ]));
            let mut cache = CharacterPartsCache::default();
            let x = if class == "RigidConstraint" {4.} else {7.};
            for (sequence,id,fields,expected) in [
                (10,"link",json!({"Enabled":true}),Some(x)),
                (11,"bone",json!({"Transform":cf([2,0,0])}),Some(x+1.)),
                (12,"link",json!({"Enabled":false}),None),
                (13,"link",json!({"Enabled":true,"IsKinematic":false}),
                    (class=="RigidConstraint").then_some(x+1.)),
            ] {
                store.apply_delta(&json!({"version":1,"delta":true,"sequence":sequence,"actions":[
                    {"kind":"set","sequence":sequence,"id":id,"fields":fields}]})).unwrap();
                let view = store.view();
                let parts = cache.character_parts(&view,&parents,"rig","root",root);
                assert_eq!(parts.iter().find(|p| p.id=="hand").map(|p|p.pose.position[0]),
                    expected.map(|v|10.+v),"{class} {sequence}");
                assert_eq!(cache.limb_offset(&view,&parents,"rig","root","hand").map(|f|f.0[0]),expected);
            }
        }
    }

    #[test]
    fn limbs_follow_the_root_through_joints() {
        let store = created(json!([
            {"id":"1:1","class_name":"Workspace","properties":{}},
            {"id":"1:2","class_name":"Model","parent":"1:1","properties":{}},
            {"id":"1:3","class_name":"Part","parent":"1:2","received_creation_complete":true,
             "properties":{"Size":{"$vector3":[2,2,1]},"CFrame":cf([0,3,0])}},
            {"id":"1:4","class_name":"MeshPart","parent":"1:2",
             "properties":{"Size":{"$vector3":[1,1,1]},"CFrame":cf([0,3,0])}},
            {"id":"1:5","class_name":"Motor6D","parent":"1:4",
             "properties":{"Part0":{"$ref":"1:3"},"Part1":{"$ref":"1:4"},"C0":cf([0,-1,0]),"C1":cf([0,1,0])}},
            {"id":"1:6","class_name":"MeshPart","parent":"1:2",
             "properties":{"Size":{"$vector3":[1,1,1]},"CFrame":cf([9,9,9])}},
            {"id":"1:11","class_name":"MeshPart","parent":"1:2",
             "properties":{"Size":{"$vector3":[1,1,1]},"CFrame":cf([1,2,0])}},
            {"id":"1:7","class_name":"MeshPart","parent":"1:2",
             "properties":{"Size":{"$vector3":[1,1,1]},"CFrame":cf([0,0,0])}},
            {"id":"1:8","class_name":"WeldConstraint","parent":"1:7",
             "properties":{"Part0":{"$ref":"1:4"},"Part1":{"$ref":"1:7"}}},
            {"id":"1:9","class_name":"MeshPart","parent":"1:2",
             "properties":{"Size":{"$vector3":[1,1,1]},"CanTouch":false,"CFrame":cf([0,0,0])}},
            {"id":"1:10","class_name":"Weld","parent":"1:9",
             "properties":{"Part0":{"$ref":"1:3"},"Part1":{"$ref":"1:9"},"C0":cf([0,0,0]),"C1":cf([0,0,0])}}
        ]));
        let parents = HashMap::from([
            ("Part".into(), "BasePart".into()),
            ("MeshPart".into(), "BasePart".into()),
            ("Motor6D".into(), "JointInstance".into()),
            ("Weld".into(), "JointInstance".into()),
        ]);
        let rot90 = [0., 0., 1., 0., 1., 0., -1., 0., 0.];
        let parts = character_parts(&store.view(), &parents, "1:2", "1:3", ([10., 5., 0.], rot90));
        let ids: Vec<_> = parts.iter().map(|p| p.id.as_str()).collect();
        // 1:6 has no joint and sits too far from the root; 1:11 has no joint
        // and keeps its received offset; 1:9 has CanTouch false.
        assert_eq!(ids, ["1:3", "1:4", "1:7", "1:11"]);
        // Received offset (1, -1, 0) turned by the root's yaw.
        let free = parts[3].pose.position;
        assert!((free[0] - 10.).abs() < 1e-9 && (free[1] - 4.).abs() < 1e-9 && (free[2] + 1.).abs() < 1e-9, "{free:?}");
        assert_eq!(parts[0].pose.shape, 1);
        // C0 * C1^-1 = 2 studs down, independent of the root's yaw.
        let limb = parts[1].pose.position;
        assert!((limb[0] - 10.).abs() < 1e-9 && (limb[1] - 3.).abs() < 1e-9 && limb[2].abs() < 1e-9);
        // The WeldConstraint keeps its received offset (3 down from 1:4).
        let welded = parts[2].pose.position;
        assert!((welded[1] - 0.).abs() < 1e-9 && (welded[0] - 10.).abs() < 1e-9);

        // The physics tick's cache gives the same parts, re-reading the world only
        // when a record under the character changed.
        let show = |parts: &[CharacterPart]| format!("{parts:?}");
        let mut store = store;
        let mut cache = CharacterPartsCache::default();
        for pose in [([10., 5., 0.], rot90), ([3., 1., 2.], [1., 0., 0., 0., 1., 0., 0., 0., 1.])] {
            let view = store.view();
            assert_eq!(show(&cache.character_parts(&view, &parents, "1:2", "1:3", pose)),
                show(&character_parts(&view, &parents, "1:2", "1:3", pose)));
        }
        assert_eq!(cache.rebuilds, 1);
        // A received change elsewhere in the world keeps the cache.
        store.apply_delta(&json!({"version":1,"delta":true,"sequence":20,"actions":[
            {"kind":"create","sequence":20,"node":{"id":"1:20","class_name":"Part","parent":"1:1",
             "properties":{"Size":{"$vector3":[1,1,1]},"CFrame":cf([50,0,0])}}}]})).unwrap();
        let pose = ([10., 5., 0.], rot90);
        let view = store.view();
        assert_eq!(show(&cache.character_parts(&view, &parents, "1:2", "1:3", pose)),
            show(&character_parts(&view, &parents, "1:2", "1:3", pose)));
        assert_eq!(cache.rebuilds, 1);
        // A changed joint, a changed size and a new limb under the character rebuild it.
        for (sequence, action) in [
            (21, json!({"kind":"set","sequence":21,"id":"1:5","fields":{"C0":cf([0,-4,0])}})),
            (22, json!({"kind":"set","sequence":22,"id":"1:7","fields":{"Size":{"$vector3":[3,1,1]}}})),
            (23, json!({"kind":"create","sequence":23,"node":{"id":"1:21","class_name":"MeshPart","parent":"1:2",
                "properties":{"Size":{"$vector3":[1,1,1]},"CFrame":cf([0,3,0])}}})),
            (24, json!({"kind":"create","sequence":24,"node":{"id":"1:22","class_name":"Weld","parent":"1:21",
                "properties":{"Part0":{"$ref":"1:3"},"Part1":{"$ref":"1:21"},"C0":cf([2,0,0]),"C1":cf([0,0,0])}}})),
        ] {
            let before = cache.rebuilds;
            store.apply_delta(&json!({"version":1,"delta":true,"sequence":sequence,"actions":[action]})).unwrap();
            let view = store.view();
            let cached = cache.character_parts(&view, &parents, "1:2", "1:3", pose);
            assert_eq!(show(&cached), show(&character_parts(&view, &parents, "1:2", "1:3", pose)));
            assert_eq!(cache.rebuilds, before + 1, "sequence {sequence}");
        }
        let ids: Vec<_> = cache.character_parts(&store.view(), &parents, "1:2", "1:3", pose)
            .into_iter().map(|p| p.id).collect();
        assert!(ids.contains(&"1:21".to_owned()), "{ids:?}");
        // A disabled motor detaches the whole welded branch, even when
        // every limb is close enough for the missing-joint fallback.
        for (sequence,enabled) in [(25,false),(26,true)] {
            store.apply_delta(&json!({"version":1,"delta":true,"sequence":sequence,"actions":[
                {"kind":"set","sequence":sequence,"id":"1:5","fields":{"Enabled":enabled}}]})).unwrap();
            let view = store.view();
            let parts = cache.character_parts(&view,&parents,"1:2","1:3",pose);
            for id in ["1:4","1:7"] {
                assert_eq!(parts.iter().any(|p| p.id == id),enabled,"{id}");
                assert_eq!(cache.limb_offset(&view,&parents,"1:2","1:3",id).is_some(),enabled);
            }
            for id in ["1:3","1:11","1:21"] {
                assert!(parts.iter().any(|p| p.id == id),"{id}");
            }
        }
        // Another root binding is another key.
        let before = cache.rebuilds;
        let view = store.view();
        assert_eq!(show(&cache.character_parts(&view, &parents, "1:2", "1:4", pose)),
            show(&character_parts(&view, &parents, "1:2", "1:4", pose)));
        assert_eq!(cache.rebuilds, before + 1);
    }

    #[test]
    fn received_frame_uses_newer_property_revision_and_joints_default_identity_cframes() {
        let mut store = created(json!([
            {"id":"1:1","class_name":"Workspace","properties":{}},
            {"id":"1:2","class_name":"Model","parent":"1:1","properties":{}},
            {"id":"1:3","class_name":"Part","parent":"1:2","received_creation_complete":true,
             "properties":{"Size":{"$vector3":[2,2,1]},"CFrame":cf([0,3,0])}},
            {"id":"1:4","class_name":"MeshPart","parent":"1:2",
             "properties":{"Size":{"$vector3":[1,1,1]},"CFrame":cf([0,5,0])}},
            // Omitted C0 and C1 -> both default to identity, so 1:4 sits at root_pose.
            {"id":"1:5","class_name":"Motor6D","parent":"1:4",
             "properties":{"Part0":{"$ref":"1:3"},"Part1":{"$ref":"1:4"}}},
            // Omitted C1 only, valid C0 = (0, 2, 0).
            {"id":"1:6","class_name":"MeshPart","parent":"1:2",
             "properties":{"Size":{"$vector3":[1,1,1]},"CFrame":cf([0,0,0])}},
            {"id":"1:7","class_name":"Weld","parent":"1:6",
             "properties":{"Part0":{"$ref":"1:3"},"Part1":{"$ref":"1:6"},"C0":cf([0,2,0])}},
            // Malformed C0 must still reject the joint edge.
            {"id":"1:8","class_name":"MeshPart","parent":"1:2",
             "properties":{"Size":{"$vector3":[1,1,1]},"CFrame":cf([0,99,0])}},
            {"id":"1:9","class_name":"Weld","parent":"1:8",
             "properties":{"Part0":{"$ref":"1:3"},"Part1":{"$ref":"1:8"},"C0":"not_a_cframe"}},
            // WeldConstraint limb: initially CFrame=[0,4,0], later ReplicationPV=[0,6,0] at higher rev.
            {"id":"1:10","class_name":"MeshPart","parent":"1:2",
             "properties":{"Size":{"$vector3":[1,1,1]},"CFrame":cf([0,4,0])}},
            {"id":"1:11","class_name":"WeldConstraint","parent":"1:10",
             "properties":{"Part0":{"$ref":"1:3"},"Part1":{"$ref":"1:10"}}}
        ]));
        store
            .apply_delta(&json!({"version":1,"delta":true,"sequence":50,"actions":[
                {"kind":"set","sequence":50,"id":"1:10","fields":{"ReplicationPV":cf([0,6,0])}}
            ]}))
            .unwrap();
        let parents = HashMap::from([
            ("Part".into(), "BasePart".into()),
            ("MeshPart".into(), "BasePart".into()),
            ("Motor6D".into(), "JointInstance".into()),
            ("Weld".into(), "JointInstance".into()),
        ]);
        let id_rot = [1., 0., 0., 0., 1., 0., 0., 0., 1.];
        let parts = character_parts(&store.view(), &parents, "1:2", "1:3", ([10., 20., 0.], id_rot));
        let by_id: HashMap<_, _> = parts.iter().map(|p| (p.id.as_str(), p.pose.position)).collect();
        assert!(!by_id.contains_key("1:8"), "malformed C0 joint must not attach 1:8");
        assert_eq!(by_id.get("1:4").copied(), Some([10., 20., 0.]));
        assert_eq!(by_id.get("1:6").copied(), Some([10., 22., 0.]));
        // 1:10's ReplicationPV (y=6) is newer than CFrame (y=4), so offset from root (y=3) is +3.
        assert_eq!(by_id.get("1:10").copied(), Some([10., 23., 0.]));

        // Now set CFrame at an even newer sequence (60) -> CFrame supersedes ReplicationPV.
        store
            .apply_delta(&json!({"version":1,"delta":true,"sequence":60,"actions":[
                {"kind":"set","sequence":60,"id":"1:10","fields":{"CFrame":cf([0,1,0])}}
            ]}))
            .unwrap();
        let parts = character_parts(&store.view(), &parents, "1:2", "1:3", ([10., 20., 0.], id_rot));
        let by_id: HashMap<_, _> = parts.iter().map(|p| (p.id.as_str(), p.pose.position)).collect();
        // 1:10's CFrame (y=1) is newer than ReplicationPV (y=6), so offset from root (y=3) is -2.
        assert_eq!(by_id.get("1:10").copied(), Some([10., 18., 0.]));
    }
}
