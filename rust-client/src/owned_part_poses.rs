//! Authored transforms for received, client-owned, isolated parts.
//! This does not simulate assemblies or manufacture a server acknowledgment.
use crate::physics_properties as received;
use rove_client_core::{session::SessionRecord, world::WorldView};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, OnceLock};

pub(crate) const LIMIT: usize = 64;
const TOPOLOGY_IDLE_RESET_TICKS: u16 = 64;

#[derive(Clone, Debug)]
pub(crate) struct PartFrame {
    pub id: u64,
    pub position: [f64; 3],
    pub rotation: [f64; 9],
    pub linear: [f64; 3],
    pub angular: [f64; 3],
}

impl PartFrame {
    pub(crate) fn changed_by_joint(&self,after:&Self) -> bool {
        let values = |p:&Self| [p.position,p.linear,p.angular];
        values(self).into_iter().flatten().zip(values(after).into_iter().flatten())
            .any(|(a,b)|(a-b).abs()>1e-9)
            || self.rotation.iter().zip(after.rotation).any(|(a,b)|(a-b).abs()>1e-10)
    }
}

#[derive(Default)]
struct TopologyCache {
    ready: bool,
    used_this_tick: bool,
    idle_ticks: u16,
    characters: HashSet<Arc<str>>,
    connected: HashSet<Arc<str>>,
    hinge_frames: HashMap<Arc<str>,bool>,
    pending_frames: HashSet<Arc<str>>,
    pending_enabled: Vec<String>,
}

#[derive(Default)]
pub(crate) struct OwnedPartPoses {
    pub python_submitted_model: bool,
    /// The server's own records show legacy PV: parts it hands over are sent
    /// only then (an AdaptivePV server such as Crossroads ends the session on
    /// a legacy record, and a part handed over at spawn would go out before
    /// any record arrived).
    pub legacy_pv_confirmed: bool,
    pending: BTreeMap<String, Value>,
    topology: RefCell<TopologyCache>,
    accepted: u64,
    prepared: u64,
    coalesced: u64,
    rejected: BTreeMap<&'static str, u64>,
    velocity_sources: BTreeMap<&'static str, u64>,
    simulation: simulation::Simulation,
}

fn shared_node_id(view: &WorldView, id: &str) -> Arc<str> {
    view.read_only_node(id)
        .map(|n| n.shared_id())
        .unwrap_or_else(|| Arc::from(id))
}
fn vector<const N: usize>(value: &Value) -> Option<[f64; N]> {
    let values = value.get("$vector3").unwrap_or(value).as_array()?;
    if values.len() != N {
        return None;
    }
    let mut out = [0.; N];
    for (dst, src) in out.iter_mut().zip(values) {
        *dst = src.as_f64().filter(|v| v.is_finite() && v.abs() < 1e9)?;
    }
    Some(out)
}
fn owner(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|n| n.is_finite() && *n > 0. && n.fract() == 0. && *n < u32::MAX as f64)
                .map(|n| n as u64)
        })
        .filter(|n| *n > 0 && *n < u32::MAX as u64)
}
fn is_a(class: &str, target: &str, parents: &HashMap<String, String>) -> bool {
    let mut current = class;
    for _ in 0..128 {
        if current == target {
            return true;
        }
        let Some(parent) = parents.get(current) else {
            return false;
        };
        current = parent;
    }
    false
}

// Unresolved ancestry is not evidence that a joint is inactive. Keep the
// existing guard until replication identifies the containing physics world.
fn joint_root<'a>(view:&'a WorldView,mut id:&'a str) -> Option<(&'a str,&'a str)> {
    for _ in 0..256 {
        let class = view.class_name(id)?;
        if matches!(class,"Workspace"|"WorldModel"|"JointsService") {
            return Some((id,class));
        }
        id = view.parent(id)?;
    }
    None
}

fn inactive_link(view:&WorldView,joint:&str,parts:&[Option<Arc<str>>;2],legacy:bool) -> bool {
    if parts[0].is_some() && parts[0]==parts[1] { return true; }
    let root = joint_root(view,joint);
    let mut world = match root {
        Some((_,"JointsService")) if !legacy => return true,
        Some((_,"JointsService")) | None => None,
        Some((id,_)) => Some(id),
    };
    for part in parts.iter().flatten() {
        let Some((id,class)) = joint_root(view,part) else { continue };
        if class=="JointsService" || world.is_some_and(|w|w!=id) ||
            (matches!(root,Some((_,"JointsService"))) && class!="Workspace") {
            return true;
        }
        world = Some(id);
    }
    false
}

fn assembly_link(class:&str, parents:&HashMap<String,String>) -> bool {
    matches!(class,"WeldConstraint"|"AnimationConstraint") || (is_a(class,"JointInstance",parents)
        && !crate::rust_host::frame_phases::local_physics::legacy_axis(class))
        || (is_a(class,"Constraint",parents) && (class=="HingeConstraint" || !crate::owned_part_scene::two_end_drive(class)) && !matches!(class,
            "VectorForce" | "Torque" | "AngularVelocity" | "LinearVelocity" |
            "AlignOrientation" | "AlignPosition" | "NoCollisionConstraint"))
}

impl OwnedPartPoses {
    pub(crate) fn water_grid(&self) -> Option<&Arc<crate::save_game::terrain::Liquid>> {
        self.simulation.water_grid()
    }
    pub(crate) fn receive_water(&mut self,packet:&[u8]) {
        self.simulation.receive_water(packet);
    }
    pub fn observe_replication(&mut self, record: &SessionRecord) {
        self.simulation.observe_replication(record);
        let t = self.topology.get_mut();
        if record
            .world_delta
            .lifecycle_actions()
            .is_some_and(|actions| {
                actions.iter().any(|a| {
                    if t.ready && !t.hinge_frames.is_empty() &&
                        (a["fields"].get("CFrame").is_some() || a["fields"].get("Transform").is_some()) {
                        if let Some((id,_)) = a["id"].as_str().and_then(|id|t.hinge_frames.get_key_value(id)) {
                            t.pending_frames.insert(id.clone());
                        }
                    }
                    if t.ready && a["fields"].get("Enabled").is_some() {
                        // Resolve class against the committed view. UI and
                        // effect toggles must not trigger a world scan.
                        if t.pending_enabled.len() >= 128 { return true; }
                        if let Some(id) = a["id"].as_str() {
                            t.pending_enabled.push(id.to_owned());
                        }
                    }
                    matches!(a["kind"].as_str(), Some("create" | "remove"))
                        || [
                            "Character",
                            "IsKinematic",
                            "Part0",
                            "Part1",
                            "Part0Internal",
                            "Part1Internal",
                            "Attachment0",
                            "Attachment1",
                            "Parent",
                        ]
                        .iter()
                        .any(|name| a["fields"].get(name).is_some())
                })
            })
        {
            t.ready = false;
            t.pending_frames.clear();
            t.pending_enabled.clear();
            if t.idle_ticks > 0 && (t.characters.capacity() > 0 || t.connected.capacity() > 0 || t.hinge_frames.capacity()>0) {
                *t = TopologyCache::default();
            }
        }
    }

    fn ensure_topology(&self, view: &WorldView, parents: &HashMap<String, String>) {
        let mut topology = self.topology.borrow_mut();
        topology.used_this_tick = true;
        topology.idle_ticks = 0;
        // A bone may animate every frame. Only a transition between usable
        // and missing/malformed frames affects the connectivity guard.
        let t = &mut *topology;
        let pose_changed = t.pending_frames.drain().any(|id|
            t.hinge_frames.get(&id).copied()!=Some(crate::owned_part_scene::attachment_frame_ready(view,&id)));
        if topology.ready && !pose_changed && !topology.pending_enabled.drain(..).any(|id|
            view.class_name(&id).is_some_and(|class| assembly_link(class,parents))) {
            return;
        }
        let TopologyCache {
            characters,
            connected,
            hinge_frames,
            pending_enabled,
            ..
        } = &mut *topology;
        pending_enabled.clear();
        hinge_frames.clear();
        characters.clear();
        connected.clear();
        view.for_each_node(|node| {
            if node.class_name() == "Player" {
                if let Some(v) = node.property("Character") {
                    if let Some(id) = v.get("$ref").and_then(Value::as_str) {
                        characters.insert(shared_node_id(view, id));
                    }
                }
            }
            if !assembly_link(node.class_name(),parents) || node.property_bool("Enabled")==Some(false) {
                return;
            }
            if node.class_name()=="AnimationConstraint" && !crate::owned_part_scene::kinematic(view,node.id()) {
                return;
            }
            let legacy = is_a(node.class_name(),"JointInstance",parents);
            let parts = if node.class_name() != "WeldConstraint" && !legacy {
                use crate::owned_part_scene::{attachment_owner,attachment_frame_ready,workspace};
                let refs = [node.property("Attachment0"),node.property("Attachment1")];
                let sockets = refs.each_ref().map(|v|v.as_ref()?.get("$ref")?.as_str());
                let owners = sockets.map(|s|s.and_then(|id|attachment_owner(view,id, |_| {})));
                // A known non-part boundary disables the whole link. Missing
                // ancestry still guards the known end while the other streams in.
                if owners.contains(&Some(None)) { return; }
                let parts = owners.map(Option::flatten);
                if node.class_name()=="HingeConstraint" {
                    let Some(root) = workspace(view,node.id()) else { return };
                    if parts[0].is_some() && parts[0]==parts[1] { return; }
                    if parts.iter().flatten().any(|p|workspace(view,p).as_ref()!=Some(&root)) { return; }
                    // Complete hinges are solved as independent bodies.
                    let mut ready = parts.iter().all(Option::is_some);
                    for socket in sockets.into_iter().flatten() {
                        attachment_owner(view, socket, |id| {
                            ready &= *hinge_frames.entry(shared_node_id(view,id))
                                .or_insert_with(||attachment_frame_ready(view,id));
                        });
                    }
                    if ready { return; }
                }
                parts.map(|part|part.map(|id|shared_node_id(view,id)))
            } else {
                received::joint_keys(&node).map(|key| {
                    let v = node.property(key)?;
                    Some(shared_node_id(view, v.get("$ref")?.as_str()?))
                })
            };
            if !inactive_link(view,node.id(),&parts,legacy) {
                connected.extend(parts.into_iter().flatten());
            }
        });
        if characters.capacity() > characters.len().saturating_mul(4).max(16) {
            characters.shrink_to(characters.len().max(8));
        }
        if connected.capacity() > connected.len().saturating_mul(4).max(64) {
            connected.shrink_to(connected.len().max(16));
        }
        if hinge_frames.capacity()>hinge_frames.len().saturating_mul(4).max(32) {
            hinge_frames.shrink_to_fit();
        }
        topology.ready = true;
    }

    pub fn observe(&mut self, intents: &[Value]) {
        for intent in intents.iter().filter(|v| v["kind"] == "OwnedPartStop") {
            if let Some(id) = intent["instance_id"].as_str() {
                self.pending.remove(id);
                self.simulation.discard(id);
            }
        }
        for intent in intents.iter().filter(|v| v["kind"] == "OwnedPartCFrame") {
            let Some(id) = intent["instance_id"].as_str() else {
                self.reject("invalid_part_intent");
                continue;
            };
            if !self.pending.contains_key(id) && self.pending.len() >= LIMIT {
                self.reject("part_pose_queue_full");
                continue;
            }
            self.coalesced +=
                u64::from(self.pending.insert(id.to_owned(), intent.clone()).is_some());
            self.accepted += 1;
        }
    }

    pub fn prepare(
        &mut self,
        view: &WorldView,
        parents: &HashMap<String, String>,
        scope: u64,
        pv_sendable: bool,
    ) -> Vec<PartFrame> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let pending = std::mem::take(&mut self.pending);
        let mut frames = Vec::with_capacity(pending.len());
        for (id, intent) in pending {
            // Frames are format-agnostic geometry; the legacy-vs-AdaptivePV
            // encoding is picked per record at send time. We only decline to
            // build when neither PV format is sendable yet.
            let result = if pv_sendable {
                self.frame(view, parents, scope, &id, &intent)
            } else {
                Err("physics_format_not_sendable")
            };
            match result {
                Ok((frame, source)) => {
                    self.prepared += 1;
                    *self.velocity_sources.entry(source).or_default() += 1;
                    frames.push(frame);
                }
                Err(reason) => self.reject(reason),
            }
        }
        frames
    }

    fn frame(
        &self,
        view: &WorldView,
        parents: &HashMap<String, String>,
        scope: u64,
        id: &str,
        intent: &Value,
    ) -> Result<(PartFrame, &'static str), &'static str> {
        let node = view.read_only_node(id).ok_or("part_removed")?;
        if !is_a(node.class_name(), "BasePart", parents) || node.class_name() == "Terrain" {
            return Err("not_movable_basepart");
        }
        let revision = intent["received_sequence"]
            .as_u64()
            .ok_or("missing_receipt_sequence")?;
        if revision > view.sequence()
            || node.created_sequence() != intent["created_sequence"].as_u64()
            || node.created_sequence().is_none()
        {
            return Err("part_generation_changed");
        }
        if owner(&intent["received_owner"]) != Some(scope)
            || node.property("NetworkOwnerV3").as_ref().and_then(owner) != Some(scope)
        {
            return Err("ownership_not_current");
        }
        if received::property(view, id, "Anchored") != Some(json!(false)) {
            return Err("part_not_known_unanchored");
        }
        self.ensure_topology(view, parents);
        if self.topology.borrow().connected.contains(id)
            || [
                "PhysicsRepRootPart",
                "PhysicsRepRootRef",
                "AssemblyRootPart",
            ]
            .iter()
            .any(|name| {
                node.property(name)
                    .is_some_and(|v| !v.is_null() && v["$ref"].as_str() != Some(id))
            })
        {
            return Err("connected_assembly_unsupported");
        }
        if [
            "CFrame",
            "ReplicationPV",
            "Position",
            "Orientation",
            "Rotation",
            "Parent",
            "NetworkOwnerV3",
            "Anchored",
            "PhysicsRepRootPart",
            "PhysicsRepRootRef",
            "AssemblyRootPart",
        ]
        .iter()
        .any(|name| {
            node.metadata_field("property_revisions", name)
                .and_then(|v| v.as_u64())
                .is_some_and(|n| n > revision)
        }) {
            return Err("newer_received_state");
        }
        {
            let topology = self.topology.borrow();
            let mut cursor = id;
            let mut in_workspace = false;
            for _ in 0..256 {
                if topology.characters.contains(cursor) {
                    return Err("character_pose_excluded");
                }
                if view.class_name(cursor) == Some("Workspace") {
                    in_workspace = true;
                    break;
                }
                cursor = view.parent(cursor).ok_or("outside_received_workspace")?;
            }
            if !in_workspace {
                return Err("outside_received_workspace");
            }
        }
        let raw = &intent["cframe"]["$cframe"];
        let position = vector(&raw["position"]).ok_or("invalid_part_pose")?;
        let rotation = vector(&raw["rotation"])
            .filter(|v| crate::physics_sender::validate_rotation(*v))
            .ok_or("invalid_part_pose")?;
        let (scope_word, index) = id.split_once(':').ok_or("invalid_part_reference")?;
        let scope_word = scope_word
            .parse::<u32>()
            .map_err(|_| "invalid_part_reference")?;
        let index = index.parse::<u32>().map_err(|_| "invalid_part_reference")?;
        if scope_word == 0 || scope_word == u32::MAX {
            return Err("invalid_part_reference");
        }
        let (linear, angular, source) = velocities(view, &node)?;
        Ok((
            PartFrame {
                id: (scope_word as u64) << 32 | index as u64,
                position,
                rotation,
                linear,
                angular,
            },
            source,
        ))
    }

    pub(crate) fn reject(&mut self, reason: &'static str) {
        *self.rejected.entry(reason).or_default() += 1;
    }
    pub fn advance(
        &mut self,
        view: &WorldView,
        parents: &HashMap<String, String>,
        scope: u64,
        legacy: bool,
        now: f64,
    ) -> simulation::Step {
        self.topology.get_mut().used_this_tick = false;
        let mut simulation = std::mem::take(&mut self.simulation);
        let result = if self.python_submitted_model {
            simulation.advance_submitted(self, view, parents, scope, legacy)
        } else {
            simulation.advance(self, view, parents, scope, legacy, now)
        };
        self.simulation = simulation;
        let t = self.topology.get_mut();
        if t.used_this_tick {
            t.idle_ticks = 0;
        } else {
            t.idle_ticks = t.idle_ticks.saturating_add(1);
            if (!t.ready || t.idle_ticks >= TOPOLOGY_IDLE_RESET_TICKS)
                && (t.characters.capacity() > 0 || t.connected.capacity() > 0 || t.pending_enabled.capacity()>0
                    || t.hinge_frames.capacity()>0 || t.pending_frames.capacity()>0)
            {
                *t = TopologyCache::default();
            }
        }
        result
    }
    /// Touch report packets for the own character due this tick (about ten a second).
    pub fn character_contacts(
        &mut self,
        view: &WorldView,
        parents: &HashMap<String, String>,
        root_workspace: &str,
        parts: &[crate::character_contacts::CharacterPart],
        path: &[crate::live_physics::ContactPoint],
        now: f64,
    ) -> Vec<Vec<u8>> {
        self.simulation
            .character_contacts_along(view, parents, root_workspace, parts, path, now)
    }
    /// The seats the own character touches now.
    pub fn seat_contacts(&self, view: &WorldView) -> Vec<String> {
        self.simulation.seat_contacts(view)
    }
    pub fn report(&self) -> Value {
        json!({"authored_pose_writes":self.accepted,"records_prepared":self.prepared,
            "pending_parts":self.pending.len(),"coalesced":self.coalesced,"rejected":self.rejected,
            "velocity_sources":self.velocity_sources,"local_dynamics":self.simulation.report(self.python_submitted_model)})
    }
}

use rove_client_core::physics::compact_velocity;

pub(crate) fn velocities(
    view: &WorldView,
    node: &rove_client_core::world::ReadOnlyNode,
) -> Result<([f64; 3], [f64; 3], &'static str), &'static str> {
    // This path handles isolated parts. Select spin and translation separately:
    // a later angular edit must not resurrect stale linear motion.
    let component = |modern, legacy| {
        let key = node.latest_key(modern, legacy);
        if !node.has_property(key) || node.latest_key(key, "ReplicationPV") != key {
            return Ok(None);
        }
        node.property_vec3(key)
            .filter(|v| v.iter().all(|n| n.is_finite() && n.abs() < 1e9))
            .or_else(|| vector(&node.property(key)?))
            .map(Some).ok_or("received_velocity_invalid")
    };
    let linear = component("AssemblyLinearVelocity", "Velocity")?;
    let angular = component("AssemblyAngularVelocity", "RotVelocity")?;
    if let (Some(linear), Some(angular)) = (linear, angular) {
        return Ok((linear, angular, "received_velocity_properties"));
    }
    let pv = node.property("ReplicationPV");
    if pv.is_none() && !received::constructor_known(view, node.id()) {
        return Err("received_velocity_unavailable");
    }
    let missing = |index: usize| {
        if let Some(packet) = &pv {
            return packet_component(packet, index);
        }
        static INITIAL: OnceLock<Value> = OnceLock::new();
        let catalog = INITIAL.get_or_init(|| {
            serde_json::from_str(include_str!("../../runtime/physics-initial-velocities-745.json"))
                .expect("pinned initial velocities")
        });
        vector(&catalog[node.class_name()][index]).ok_or("constructor_velocity_unavailable")
    };
    let source = if linear.is_some() || angular.is_some() {
        "mixed_velocity_sources"
    } else if pv.is_some() {
        "received_replication_pv"
    } else {
        "local_constructor_initial_state"
    };
    Ok((linear.map_or_else(|| missing(0), Ok)?, angular.map_or_else(|| missing(1), Ok)?, source))
}

pub(crate) fn packet_component(packet: &Value, index: usize) -> Result<[f64; 3], &'static str> {
    let pv = packet.get("$cframe").unwrap_or(packet);
    if let Some(decoded) = pv.get("decoded_velocities").filter(|v| !v.is_null()) {
        return decoded.as_array().filter(|v| v.len() <= 2)
            .and_then(|v| v.get(index)).and_then(vector)
            .ok_or("received_velocity_invalid");
    }
    if pv.get("velocity_mode").is_some_and(|v| v != "compact") {
        return Err("received_velocity_format_unsupported");
    }
    let packed = pv["packed_velocities"].as_array().filter(|v| v.len() == 2)
        .and_then(|pair| pair.get(index)).ok_or("received_velocity_unavailable")?;
    compact_velocity(packed).ok_or("received_velocity_invalid")
}

#[cfg(test)]
#[path = "owned_part_poses_tests.rs"]
mod tests;

#[path = "owned_part_simulation.rs"]
mod simulation;
