//! Touch sources for the own character: every BasePart joined to the
//! predicted root, posed through its joints.
//!
//! A real client reports touches between the parts it simulates (its own
//! character's limbs) and parts with touch listeners; the server then fires
//! `Touched`. Limbs follow the root through their joints:
//! `Part1 = Part0 * C0 * C1:Inverse()` for JointInstances (Motor6D, Weld, ...)
//! and the received relative pose for WeldConstraints. Motor6D.Transform
//! (animation) is not replicated and is left out: limbs are in their rest pose.
use crate::owned_part_scene::{self as scene, PosedPrimitive};
use rove_client_core::{physics::received_rotation, world::WorldView};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// Characters larger than this are not posed (bounded work per tick).
const MAX_DESCENDANTS: usize = 1024;
const MAX_PARTS: usize = 128;

#[derive(Clone, Debug)]
pub(crate) struct CharacterPart {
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
    let pos = frame.get("position")?.as_array()?;
    if pos.len() != 3 {
        return None;
    }
    let mut position = [0.; 3];
    for (out, v) in position.iter_mut().zip(pos) {
        *out = v.as_f64().filter(|v| v.is_finite())?;
    }
    Some((position, received_rotation(frame)?))
}

pub(crate) fn received_frame(view: &WorldView, id: &str) -> Option<Frame> {
    ["CFrame", "ReplicationPV"]
        .into_iter()
        .find_map(|key| parse_frame(&view.get_property(id, key)?))
}

/// The newest receipt that set the part's pose.
fn pose_revision(view: &WorldView, id: &str) -> Option<u64> {
    let node = view.read_only_node(id)?;
    let revision = |key| {
        node.metadata_field("property_revisions", key)
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
    };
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

/// What `character_parts` reads from the world: everything but the root's pose.
struct Structure {
    root: String,
    /// (part a, part b, pose of b relative to a)
    edges: Vec<(String, String, Frame)>,
    parts: HashSet<String>,
    /// Parts no joint reaches, with their received offset from the root, in order.
    rest: Vec<(String, Frame)>,
    /// Each part's generation, size and shape; None when it cannot touch.
    touch: HashMap<String, Option<(u64, [f64; 3], i64)>>,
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
            let p0 = reference(node.property("Part0"));
            let p1 = reference(node.property("Part1"));
            if let (Some(p0), Some(p1)) = (p0, p1) {
                if node.property("Enabled") == Some(json!(false)) || p0 == p1 {
                    // A disabled joint does not hold its parts together.
                } else if isa(class, "JointInstance", parents) {
                    let c0 = node.property("C0").and_then(|v| parse_frame(&v));
                    let c1 = node.property("C1").and_then(|v| parse_frame(&v));
                    if let (Some(c0), Some(c1)) = (c0, c1) {
                        edges.push((p0, p1, mul(&c0, &inverse(&c1))));
                    }
                } else if class == "WeldConstraint" {
                    if let (Some(f0), Some(f1)) =
                        (received_frame(view, &p0), received_frame(view, &p1))
                    {
                        edges.push((p0, p1, mul(&inverse(&f0), &f1)));
                    }
                }
            }
            stack.push(node.id().to_owned());
        }
    }
    if !parts.contains(root) {
        return None;
    }
    let mut structure = Structure {
        root: root.to_owned(),
        edges,
        parts,
        rest: Vec::new(),
        touch: HashMap::new(),
    };
    // Which parts the joints reach does not depend on the root's pose.
    let known = structure.joined(([0.; 3], [1., 0., 0., 0., 1., 0., 0., 0., 1.]));
    let joined: HashSet<&str> = known.iter().map(|(id, _)| id.as_str()).collect();
    let mut count = known.len();
    // Parts no received joint reaches (some places' characters arrive without
    // their Motor6Ds) keep the offset from the root that the server last sent
    // for both, when the limb's pose is at least as new as the root's: a
    // later root-only move (a server teleport) would make it stale.
    if let (Some(root_frame), Some(root_revision)) =
        (received_frame(view, root), pose_revision(view, root))
    {
        let to_root = inverse(&root_frame);
        let mut rest: Vec<_> = structure.parts.iter().filter(|id| !joined.contains(id.as_str())).collect();
        rest.sort();
        for id in rest {
            if count >= MAX_PARTS {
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
            structure.rest.push((id.clone(), rel));
            count += 1;
        }
    }
    let posed: Vec<String> = known
        .into_iter()
        .map(|(id, _)| id)
        .chain(structure.rest.iter().map(|(id, _)| id.clone()))
        .collect();
    for id in posed {
        let touch = (|| {
            if scene::field(view, &id, "CanTouch") == Some(json!(false)) {
                return None;
            }
            // Characters are blocks and meshes; a Part whose Shape
            // was never received is the Block default.
            Some((
                view.read_only_node(&id)?.created_sequence()?,
                scene::size(view, &id)?,
                scene::touch_shape(view, &id).unwrap_or(1),
            ))
        })();
        structure.touch.insert(id, touch);
    }
    Some(structure)
}

impl Structure {
    /// The parts the joints reach from the root, posed from `root_pose`, in order.
    fn joined(&self, root_pose: Frame) -> Vec<(String, Frame)> {
        let mut posed: Vec<(String, Frame)> = vec![(self.root.clone(), root_pose)];
        let mut known: HashMap<String, Frame> = HashMap::from([(self.root.clone(), root_pose)]);
        let mut at = 0;
        while at < posed.len() && posed.len() < MAX_PARTS {
            let (id, frame) = posed[at].clone();
            at += 1;
            for (a, b, rel) in &self.edges {
                let next = if a == &id && !known.contains_key(b) {
                    (b, mul(&frame, rel))
                } else if b == &id && !known.contains_key(a) {
                    (a, mul(&frame, &inverse(rel)))
                } else {
                    continue;
                };
                if !self.parts.contains(next.0) {
                    continue;
                }
                known.insert(next.0.clone(), next.1);
                posed.push((next.0.clone(), next.1));
            }
        }
        posed
    }

    fn pose(&self, root_pose: Frame) -> Vec<CharacterPart> {
        let mut posed = self.joined(root_pose);
        posed.extend(self.rest.iter().map(|(id, rel)| (id.clone(), mul(&root_pose, rel))));
        posed
            .into_iter()
            .filter_map(|(id, (position, rotation))| {
                let (generation, size, shape) = (*self.touch.get(&id)?)?;
                Some(CharacterPart {
                    generation,
                    pose: PosedPrimitive { position, rotation, size, shape },
                    id,
                })
            })
            .collect()
    }
}

/// `character_parts` for one session's character, re-reading the world only
/// when a node record under the character changed (records are copied on
/// write, so an unchanged record is the same allocation). The physics tick
/// asks every frame; the character rarely changes.
#[derive(Default)]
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
        let key = (character.to_owned(), root.to_owned(), parents as *const _ as usize);
        if self.key.as_ref() != Some(&key) || !self.unchanged(view, character) {
            let mut records = Vec::new();
            self.structure = structure(view, parents, character, root, |node| records.push(node.clone()));
            self.records = records;
            self.key = Some(key);
            self.rebuilds += 1;
        }
        self.structure.as_ref().map_or_else(Vec::new, |s| s.pose(root_pose))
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
        // Another root binding is another key.
        let before = cache.rebuilds;
        let view = store.view();
        assert_eq!(show(&cache.character_parts(&view, &parents, "1:2", "1:4", pose)),
            show(&character_parts(&view, &parents, "1:2", "1:4", pose)));
        assert_eq!(cache.rebuilds, before + 1);
    }
}
