//! World-owner simulation for a bounded set of authored, received-owned boxes.
//! Teleports preserve momentum. Only successful physical steps produce touches.
use super::*;
use crate::{
    owned_part_dynamics as dynamics,
    owned_part_scene::{self as scene, Scene},
};
use crate::character_contacts::CharacterPart;
use rove_client_core::replication_out::contact_step_batch;
use scene::PosedPrimitive;

/// How near a character part may come to a Seat and still touch it: a
/// character standing or landing on a seat (a CanCollide one holds it on top,
/// face to face) sits down in Roblox; Rove's controller can rest a hair above
/// the face.
const SEAT_CONTACT_MARGIN: f64 = 0.1;

struct Body {
    intent: Value,
    frame: PartFrame,
    at: f64,
}
#[derive(Default)]
pub(crate) struct Step {
    pub parts: Vec<PartFrame>,
    pub contacts: Vec<Vec<u8>>,
}
pub(crate) struct Simulation {
    bodies: BTreeMap<String, Body>,
    scene: Scene,
    dirty: bool,
    pose_changes: HashSet<String>,
    scene_builds: u64,
    scene_pose_refreshes: u64,
    active: BTreeMap<(String, String), (u64, u64)>,
    steps: u64,
    seconds: f64,
    discarded_seconds: f64,
    begins: u64,
    ends: u64,
    skipped: BTreeMap<&'static str, u64>,
    last_contact_check: Value,
    contact_samples: Vec<Value>,
    character: CharacterContacts,
    listeners: scene::ListenerIndex,
}
/// Own-character touches: (character part, listener) pairs in contact, with
/// both parts' creation sequences.
#[derive(Default)]
struct CharacterContacts {
    active: BTreeMap<(String, String), (u64, u64)>,
    checks: u64,
    begins: u64,
    ends: u64,
    packets: u64,
    parts: usize,
    skipped: BTreeMap<&'static str, u64>,
    samples: Vec<Value>,
    listeners: usize,
}
impl Default for Simulation {
    fn default() -> Self {
        Self {
            bodies: BTreeMap::new(),
            scene: Scene::default(),
            dirty: true,
            pose_changes: HashSet::new(),
            scene_builds: 0,
            scene_pose_refreshes: 0,
            active: BTreeMap::new(),
            steps: 0,
            seconds: 0.,
            discarded_seconds: 0.,
            begins: 0,
            ends: 0,
            skipped: BTreeMap::new(),
            last_contact_check: Value::Null,
            contact_samples: Vec::new(),
            character: CharacterContacts::default(),
            listeners: scene::ListenerIndex::default(),
        }
    }
}
impl Simulation {
    /// Compatibility path ported from the exact Python CP10 source snapshot:
    /// owned_part_contacts.py a5c92806..., isr_sender.py 162f05dc.... Contacts
    /// follow the authored pose that the transport sends, with no isolated-body
    /// force integration. This is an explicit model, not native solver parity.
    pub fn advance_submitted(
        &mut self, owner: &mut OwnedPartPoses, view: &WorldView,
        parents: &HashMap<String,String>, scope: u64, legacy: bool,
    ) -> Step {
        let mut output = Step {parts:owner.prepare(view,parents,scope,legacy), contacts:vec![]};
        if !legacy { self.active.clear(); return output; }
        self.active.retain(|(a,b),(ga,gb)| {
            view.read_only_node(a).and_then(|n|n.created_sequence())==Some(*ga)
                && view.read_only_node(b).and_then(|n|n.created_sequence())==Some(*gb)
                && scene::field(view,a,"NetworkOwnerV3").as_ref().and_then(super::owner)==Some(scope)
                && scene::field(view,a,"Anchored")==Some(json!(false))
                && scene::field(view,b,"Anchored")==Some(json!(true))
        });
        if output.parts.is_empty() { return output; }
        self.refresh_scene(view, parents);
        if self.scene.overflow { self.skip("listener_budget"); return output; }
        let mut updated=self.active.clone();
        let mut transitions=vec![];
        for frame in &output.parts {
            let id=format!("{}:{}",frame.id>>32,frame.id as u32);
            updated.retain(|(a,_),_|a!=&id);
            let Some(root)=scene::workspace(view,&id) else {continue;};
            let Some(shape)=scene::touch_shape(view,&id) else {continue;};
            if scene::field(view,&id,"CanTouch")!=Some(json!(true))
                || scene::field(view,&root,"TouchesUseCollisionGroups")!=Some(json!(false)) {continue;}
            let Some(size)=scene::size(view,&id) else {continue;};
            let query=PosedPrimitive{position:frame.position,rotation:frame.rotation,size,shape};
            let Some(generation)=view.read_only_node(&id).and_then(|n|n.created_sequence()) else {continue;};
            for target in &self.scene.listeners {
                if target.workspace!=root || target.id==id || !target.supported {continue;}
                let Some(bounds)=target.bounds else {continue;};
                let Some(other)=parse_guid(&target.id) else {continue;};
                let Some(target_generation)=view.read_only_node(&target.id).and_then(|n|n.created_sequence()) else {continue;};
                let pair=(id.clone(),target.id.clone());
                let overlap=target.overlaps(&query);
                if overlap {updated.insert(pair.clone(),(generation,target_generation));}
                if overlap!=self.active.contains_key(&pair) {
                    transitions.push((((frame.id>>32)as u32,frame.id as u32),other,overlap));
                    if self.contact_samples.len()<8 {
                        self.contact_samples.push(json!({"source":id,"target":target.id,
                            "submitted_position":frame.position,"target_center":bounds.center,
                            "began":overlap,"source_owner":scope,"model":"python_submitted_pose"}));
                    }
                }
            }
        }
        if transitions.len()>64 {self.skip("contact_transition_budget");return output;}
        if !transitions.is_empty() {
            match rove_client_core::replication_out::contact_batch(&transitions) {
                Ok(packet)=>{
                    self.begins+=transitions.iter().filter(|v|v.2).count()as u64;
                    self.ends+=transitions.iter().filter(|v|!v.2).count()as u64;
                    output.contacts.push(packet);
                },
                Err(_)=>{self.skip("contact_reference_invalid");return output;}
            }
        }
        self.active=updated;
        output
    }
    fn refresh_scene(&mut self, view: &WorldView, parents: &HashMap<String, String>) {
        if self.dirty {
            self.scene = Scene::build(view, parents);
            self.scene_builds += 1;
            self.dirty = false;
        } else if !self.pose_changes.is_empty() {
            self.scene.refresh_poses(view, &self.pose_changes);
            self.scene_pose_refreshes += 1;
        }
        self.scene.refresh_listener_bounds(view);
        self.pose_changes.clear();
    }
    pub fn observe_replication(&mut self, record: &SessionRecord) {
        if let Some(rows) = record.world_delta.lifecycle_actions() {
            self.observe_scene_actions(rows);
        }
    }
    fn observe_scene_actions(&mut self, rows: &[Value]) {
        self.listeners.observe(rows);
        self.note_scene_actions(rows);
        if self.dirty {
            // The next refresh rebuilds the scene from the world: pose
            // updates are moot, and the old colliders (every collidable part)
            // need not stay in memory while no owned body asks for them.
            if self.pose_changes.capacity() != 0 {
                self.pose_changes = HashSet::new();
            }
            if self.scene.colliders.capacity() != 0 {
                self.scene.colliders = Vec::new();
            }
        }
    }
    fn note_scene_actions(&mut self, rows: &[Value]) {
        for action in rows {
            if matches!(action["kind"].as_str(), Some("create" | "remove")) {
                self.dirty = true;
            }
            if let Some(fields) = action["fields"].as_object() {
                for key in fields.keys() {
                    match key.as_str() {
                        "CFrame" | "ReplicationPV" => {
                            if let Some(id) = action["id"].as_str() {
                                if self.pose_changes.len() < 4096 {
                                    self.pose_changes.insert(id.to_owned());
                                } else {
                                    self.dirty = true;
                                }
                            }
                        }
                        "Parent" | "Anchored" | "CanCollide" | "CanTouch" | "Size" | "size"
                        | "Shape" | "shape" | "CollisionGroup" | "CollisionGroupId"
                        | "CollisionGroupReplicate" => self.dirty = true,
                        _ => {}
                    }
                }
            }
        }
    }
    pub fn discard(&mut self, id: &str) {
        self.bodies.remove(id);
        self.active.retain(|(a, _), _| a != id);
    }
    fn skip(&mut self, reason: &'static str) {
        *self.skipped.entry(reason).or_default() += 1;
    }
    /// Touch transitions between the own character's parts (posed from the
    /// predicted root) and anchored parts with touch listeners, as the
    /// reliable channel 7 contact packet a real client sends for the parts it
    /// simulates. `parts` empty (no character, not owned) forgets every
    /// contact without inventing ends, like a stream-out.
    pub fn character_contacts(
        &mut self,
        view: &WorldView,
        parents: &HashMap<String, String>,
        root_workspace: &str,
        parts: &[CharacterPart],
        now: f64,
    ) -> Option<Vec<u8>> {
        let c = &mut self.character;
        c.parts = parts.len();
        if parts.is_empty() {
            c.active.clear();
            return None;
        }
        c.checks += 1;
        let skip = |c: &mut CharacterContacts, reason| *c.skipped.entry(reason).or_default() += 1;
        // Roblox's default is false; with true, touches follow the collision
        // matrix, which only the Default group against itself is known for.
        let group_filtered =
            scene::field(view, root_workspace, "TouchesUseCollisionGroups") == Some(json!(true));
        let listeners = self.listeners.listeners(view, parents, now);
        let c = &mut self.character;
        c.listeners = listeners.len();
        let generation = |id: &str| view.read_only_node(id).and_then(|n| n.created_sequence());
        // A part that was removed or recreated, or a listener that stopped
        // listening, ends the pair silently (the server forgot it too).
        let current: HashMap<&str, u64> =
            parts.iter().map(|p| (p.id.as_str(), p.generation)).collect();
        c.active.retain(|(a, b), (ga, gb)| {
            current.get(a.as_str()) == Some(ga)
                && generation(b) == Some(*gb)
                && (scene::field(view, b, "Anchored") == Some(json!(true))
                    || view.class_name(b).is_some_and(scene::is_seat))
                && scene::field(view, b, "CanTouch") == Some(json!(true))
        });
        let root = parts[0].pose.position;
        let reach = parts
            .iter()
            .map(|p| {
                let d: f64 = (0..3).map(|i| (p.pose.position[i] - root[i]).powi(2)).sum();
                d.sqrt() + p.pose.size.iter().map(|v| v * v).sum::<f64>().sqrt() / 2.
            })
            .fold(0., f64::max);
        let defaults_collide =
            !group_filtered || scene::default_collides(view, root_workspace) == Some(true);
        let mut updated = BTreeMap::new();
        let mut transitions = Vec::new();
        for target in listeners {
            if target.workspace.as_ref() != root_workspace || current.contains_key(target.id.as_str())
            {
                continue;
            }
            let Some(bounds) = target.bounds else { continue };
            let d: f64 = (0..3).map(|i| (bounds.center[i] - root[i]).powi(2)).sum();
            let half: f64 = bounds.half_size.iter().map(|v| v * v).sum();
            if d.sqrt() > reach + half.sqrt() {
                // Out of reach: a pair that was touching has separated
                // (TouchEnded), however far the character moved in one step.
                if let Some(other) = parse_guid(&target.id) {
                    for part in parts {
                        if c.active.contains_key(&(part.id.clone(), target.id.clone())) {
                            if let Some(first) = parse_guid(&part.id) {
                                transitions.push((first, other, false));
                            }
                        }
                    }
                }
                continue;
            }
            let (Some(other), Some(target_generation)) =
                (parse_guid(&target.id), generation(&target.id))
            else {
                continue;
            };
            if !target.supported {
                skip(c, "listener_shape_unknown");
                continue;
            }
            let seat = view.class_name(&target.id).is_some_and(scene::is_seat);
            for part in parts {
                if group_filtered
                    && !(defaults_collide
                        && scene::default_group(view, &part.id)
                        && scene::default_group(view, &target.id))
                {
                    skip(c, "touch_collision_group_unsupported");
                    continue;
                }
                let pair = (part.id.clone(), target.id.clone());
                let overlap = if seat {
                    let mut near = part.pose;
                    near.size = near.size.map(|v| v + 2. * SEAT_CONTACT_MARGIN);
                    target.overlaps(&near)
                } else {
                    target.overlaps(&part.pose)
                };
                if overlap {
                    updated.insert(pair.clone(), (part.generation, target_generation));
                }
                if overlap != c.active.contains_key(&pair) {
                    let Some(first) = parse_guid(&part.id) else { continue };
                    transitions.push((first, other, overlap));
                    if c.samples.len() < 8 {
                        c.samples.push(json!({"source":part.id,"target":target.id,
                            "source_position":part.pose.position,"source_shape":part.pose.shape,
                            "target_center":bounds.center,"target_size":bounds.half_size.map(|v|v*2.),
                            "target_shape":target.shape,"began":overlap}));
                    }
                }
            }
        }
        if transitions.is_empty() {
            c.active = updated;
            return None;
        }
        if transitions.len() > 64 {
            skip(c, "contact_transition_budget");
            return None;
        }
        match rove_client_core::replication_out::contact_batch(&transitions) {
            Ok(packet) => {
                c.begins += transitions.iter().filter(|v| v.2).count() as u64;
                c.ends += transitions.iter().filter(|v| !v.2).count() as u64;
                c.packets += 1;
                c.active = updated;
                Some(packet)
            }
            Err(_) => {
                skip(c, "contact_reference_invalid");
                None
            }
        }
    }
    pub fn advance(
        &mut self,
        owner: &mut OwnedPartPoses,
        view: &WorldView,
        parents: &HashMap<String, String>,
        scope: u64,
        legacy: bool,
        now: f64,
    ) -> Step {
        let mut output = Step::default();
        if !now.is_finite() {
            self.skip("invalid_simulation_clock");
            return output;
        }
        if !legacy {
            owner.pending.clear();
            self.bodies.clear();
            self.active.clear();
            self.skip("negotiated_physics_format_unsupported");
            return output;
        }
        let mut authored = HashSet::new();
        for (id, intent) in std::mem::take(&mut owner.pending) {
            match owner.frame(view, parents, scope, &id, &intent) {
                Ok((mut frame, source)) => {
                    if !self.bodies.contains_key(&id) && self.bodies.len() >= LIMIT {
                        owner.reject("active_body_budget");
                        continue;
                    }
                    let at = if let Some(body) = self.bodies.get(&id).filter(|b| {
                        b.intent["created_sequence"] == intent["created_sequence"]
                            && owner.frame(view, parents, scope, &id, &b.intent).is_ok()
                    }) {
                        frame.linear = body.frame.linear;
                        frame.angular = body.frame.angular;
                        body.at
                    } else {
                        self.active.retain(|(a, _), _| a != &id);
                        now
                    };
                    *owner.velocity_sources.entry(source).or_default() += 1;
                    authored.insert(id.clone());
                    self.bodies.insert(id, Body { intent, frame, at });
                }
                Err(reason) => {
                    self.discard(&id);
                    owner.reject(reason);
                }
            }
        }
        if self.bodies.is_empty() {
            return output;
        }
        self.refresh_scene(view, parents);
        // Stream-out/recreation or changed listener authority does not invent
        // TouchEnded. A later supported step may establish a new contact.
        self.active.retain(|(a, b), (ga, gb)| {
            view.read_only_node(a).and_then(|n| n.created_sequence()) == Some(*ga)
                && view.read_only_node(b).and_then(|n| n.created_sequence()) == Some(*gb)
                && scene::field(view, b, "Anchored") == Some(json!(true))
                && scene::field(view, b, "CanTouch") == Some(json!(true))
        });
        let mut bodies = std::mem::take(&mut self.bodies);
        let mut transitioned = self.active.clone();
        let mut transitions = Vec::new();
        for (id, mut body) in std::mem::take(&mut bodies) {
            if let Err(reason) = owner.frame(view, parents, scope, &id, &body.intent) {
                self.active.retain(|(a, _), _| a != &id);
                transitioned.retain(|(a, _), _| a != &id);
                owner.reject(reason);
                continue;
            }
            let elapsed = now - body.at;
            body.at = now;
            let dt = elapsed.clamp(0., 0.25);
            self.discarded_seconds += (elapsed - dt).max(0.);
            let physical = (|| {
                if elapsed < 0. {
                    return Err("simulation_clock_moved_backward");
                }
                if dt <= 0. {
                    return Err("awaiting_physical_step");
                }
                if !scene::is_box(view, &id) {
                    return Err("owned_shape_unsupported");
                }
                let root = scene::workspace(view, &id).ok_or("workspace_unavailable")?;
                let gravity = view
                    .get_property(&root, "Gravity")
                    .and_then(|v| v.as_f64())
                    .filter(|v| v.is_finite() && *v >= 0. && *v <= 1000.)
                    .ok_or("received_gravity_unavailable")?;
                let size = scene::size(view, &id).ok_or("body_size_unavailable")?;
                let servo = self.scene.servo(view, &id, size)?;
                let geometry = self.scene.motion_geometry(
                    view,
                    &id,
                    &root,
                    body.frame.position,
                    body.frame.linear,
                    size,
                    dt,
                    gravity,
                )?;
                let frame = dynamics::step(&body.frame, size, dt, gravity, servo, &geometry)?;
                Ok((frame, size, root, servo.is_some()))
            })();
            let step_start = body.frame.clone();
            match physical {
                Ok((frame, size, root, servo)) => {
                    body.frame = frame;
                    self.steps += 1;
                    self.seconds += dt;
                    *owner
                        .velocity_sources
                        .entry(if servo {
                            "local_owned_part_body_velocity_model"
                        } else {
                            "local_owned_part_gravity_model"
                        })
                        .or_default() += 1;
                    self.last_contact_check = json!({"position": body.frame.position, "size":size,
                        "can_touch":scene::field(view,&id,"CanTouch"),
                        "workspace_touch_groups":scene::field(view,&root,"TouchesUseCollisionGroups"),
                        "listeners":self.scene.listeners.len(),
                        "supported_listeners":self.scene.listeners.iter().filter(|v|v.supported && v.bounds.is_some()).count()});
                    if scene::field(view, &id, "CanTouch") == Some(json!(true))
                        && scene::field(view, &root, "TouchesUseCollisionGroups")
                            == Some(json!(false))
                    {
                        let query = PosedPrimitive {
                            position: body.frame.position,
                            rotation: body.frame.rotation,
                            size,
                            shape: 1,
                        };
                        for target in &self.scene.listeners {
                            if target.workspace != root || target.id == id || !target.supported {
                                continue;
                            }
                            let Some(bounds) = target.bounds else {
                                continue;
                            };
                            let Some(generation) = view
                                .read_only_node(&target.id)
                                .and_then(|n| n.created_sequence())
                            else {
                                continue;
                            };
                            let pair = (id.clone(), target.id.clone());
                            let overlaps = target.overlaps(&query);
                            if overlaps {
                                transitioned.insert(
                                    pair.clone(),
                                    (
                                        body.intent["created_sequence"].as_u64().unwrap(),
                                        generation,
                                    ),
                                );
                            } else {
                                transitioned.remove(&pair);
                            }
                            // A supported physical phase can begin and end a contact
                            // within one interval, including depenetration followed
                            // by separation. A teleport alone never reaches here.
                            let started_inside = target.overlaps(&PosedPrimitive {
                                position: step_start.position,
                                rotation: step_start.rotation,
                                ..query
                            });
                            let was_active = self.active.contains_key(&pair);
                            if let Some(other) = parse_guid(&target.id) {
                                let first = ((body.frame.id >> 32) as u32, body.frame.id as u32);
                                if self.contact_samples.len() < 8 &&
                                    ((!was_active && started_inside) || overlaps != (was_active || started_inside)) {
                                    self.contact_samples.push(json!({"source":id,"target":target.id,
                                        "at_seconds":now,"start":step_start.position,"end":body.frame.position,
                                        "target_center":bounds.center,"target_half_size":bounds.half_size,
                                        "source_size":size,"source_owner":scene::field(view,&id,"NetworkOwnerV3"),
                                        "client_scope":scope,"was_active":was_active,
                                        "started_inside":started_inside,"ended_inside":overlaps}));
                                }
                                if !was_active && started_inside { transitions.push((first,other,true)); }
                                if overlaps != (was_active || started_inside) {
                                    transitions.push((first,other,overlaps));
                                }
                            }
                        }
                    }
                    owner.prepared += 1;
                    output.parts.push(body.frame.clone());
                }
                Err(reason) => {
                    if reason != "awaiting_physical_step" {
                        self.skip(reason);
                    }
                    if authored.contains(&id) {
                        owner.prepared += 1;
                        output.parts.push(body.frame.clone());
                    }
                }
            }
            self.bodies.insert(id, body);
        }
        if transitions.len() > 64 {
            self.skip("contact_transition_budget");
        } else if !transitions.is_empty() {
            match contact_step_batch(&transitions) {
                Ok(packet) => {
                    self.begins += transitions.iter().filter(|v| v.2).count() as u64;
                    self.ends += transitions.iter().filter(|v| !v.2).count() as u64;
                    output.contacts.push(packet);
                    self.active = transitioned;
                }
                Err(_) => self.skip("contact_reference_invalid"),
            }
        } else {
            self.active = transitioned;
        }
        output
    }
    /// The Seats and VehicleSeats the own character touches (as of the last
    /// contact check). A Roblox client's seat hears its own character's
    /// touch locally and asks the server to seat it; the VM does that.
    pub fn seat_contacts(&self, view: &WorldView) -> Vec<String> {
        let mut seats: Vec<String> = self
            .character
            .active
            .keys()
            .map(|(_, target)| target)
            .filter(|target| view.class_name(target).is_some_and(scene::is_seat))
            .cloned()
            .collect();
        seats.dedup();
        seats
    }
    pub fn report(&self, submitted: bool) -> Value {
        json!({"model":if submitted {"python_submitted_owned_box_overlap"} else {"isolated_boxes_gravity_single_body_velocity_static_contacts"},
            "scene_builds":self.scene_builds,"scene_pose_refreshes":self.scene_pose_refreshes,"active_bodies":self.bodies.len(),"physical_steps":self.steps,"simulated_body_seconds":self.seconds,
            "discarded_wall_seconds":self.discarded_seconds,"contact_begins_prepared":self.begins,
            "contact_ends_prepared":self.ends,"active_contacts":self.active.len(),"skipped":self.skipped,
            "last_contact_check":self.last_contact_check,
            "character_contacts":{"model":"own_character_rest_pose_primitive_overlap","checks":self.character.checks,
                "parts":self.character.parts,"begins":self.character.begins,"ends":self.character.ends,
                "packets":self.character.packets,"active":self.character.active.len(),
                "listeners":self.character.listeners,"listener_scans":self.listeners.scans,"listener_builds":self.listeners.builds,
                "skipped":self.character.skipped,"samples":self.character.samples,
                "listener_items":self.listeners.items().iter().take(32).map(|v|json!({"id":v.id,"supported":v.supported,
                    "center":v.bounds.map(|b|b.center),"half_size":v.bounds.map(|b|b.half_size)})).collect::<Vec<_>>()},
            "contact_samples":self.contact_samples,
            "listener_samples":self.scene.listeners.iter().take(8).map(|v|json!({"id":v.id,"supported":v.supported,"bounds":v.bounds.map(|b|json!({"position":b.center,"half_size":b.half_size,"rotation":b.rotation}))})).collect::<Vec<_>>(),
            "native_solver_parity":false,"server_acceptance_confirmed":false})
    }
}
fn parse_guid(id: &str) -> Option<(u32, u32)> {
    let (a, b) = id.split_once(':')?;
    let (a, b) = (a.parse::<u32>().ok()?, b.parse::<u32>().ok()?);
    (a > 0 && a < u32::MAX).then_some((a, b))
}

#[cfg(test)]
mod scene_cache_tests {
    use super::*;
    use rove_client_core::world::WorldStore;

    #[test]
    fn pose_refresh_matches_rebuild_and_membership_changes_invalidate() {
        let mut store = WorldStore::from_snapshot(&json!({"version":1,"sequence":1,"nodes":[
            {"id":"workspace","class_name":"Workspace","received_creation_complete":true,"properties":{}},
            {"id":"1:8","class_name":"Part","parent":"workspace","received_creation_complete":true,
             "properties":{"Anchored":true,"CanTouch":true,"CanCollide":true,"Size":{"$vector3":[2,2,2]},
                "CFrame":{"$cframe":{"position":[0,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}}}},
            {"id":"1:9","class_name":"TouchTransmitter","parent":"1:8","properties":{}}
        ]})).unwrap();
        let parents = HashMap::from([("Part".into(), "BasePart".into())]);
        let mut simulation = Simulation::default();
        simulation.refresh_scene(&store.view(), &parents);
        assert_eq!(simulation.scene_builds, 1);
        assert_eq!(simulation.scene.listeners.len(), 1);
        for (sequence, frame) in [(2, json!({"$cframe":{"position":[10,2,3],"rotation":[1,0,0,0,1,0,0,0,1]}})),
                                  (3, json!({"$cframe":{"position":[12,2,3],"rotation":[0,0,1,0,1,0,-1,0,0]}}))] {
            let rows = vec![json!({"kind":"set","sequence":sequence,"id":"1:8","fields":{"CFrame":frame}})];
            store.apply_delta(&json!({"version":1,"delta":true,"sequence":sequence,"actions":rows})).unwrap();
            simulation.observe_scene_actions(&rows);
            simulation.refresh_scene(&store.view(), &parents);
            let rebuilt = Scene::build(&store.view(), &parents);
            assert_eq!(simulation.scene_builds, 1);
            for (cached, fresh) in simulation.scene.colliders.iter().chain(&simulation.scene.listeners)
                .zip(rebuilt.colliders.iter().chain(&rebuilt.listeners)) {
                assert_eq!(cached.id, fresh.id);
                assert_eq!(cached.bounds.unwrap().center, fresh.bounds.unwrap().center);
                assert_eq!(cached.bounds.unwrap().rotation, fresh.bounds.unwrap().rotation);
            }
        }
        assert_eq!(simulation.scene_pose_refreshes, 2);
        let rows = vec![json!({"kind":"set","sequence":4,"id":"1:8","fields":{"CanCollide":false,"CanTouch":false}})];
        store.apply_delta(&json!({"version":1,"delta":true,"sequence":4,"actions":rows})).unwrap();
        simulation.observe_scene_actions(&rows);
        simulation.refresh_scene(&store.view(), &parents);
        assert_eq!(simulation.scene_builds, 2);
        assert!(simulation.scene.listeners.is_empty());
        assert!(simulation.scene.colliders.is_empty());
    }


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

    #[test]
    fn character_contacts_begin_end_and_forget_removed_listeners() {
        // A cylinder coin listener (anchored, CanCollide false) and a mesh limb.
        let mut store = created(json!([
            {"id":"1:1","class_name":"Workspace","received_creation_complete":true,"properties":{}},
            {"id":"1:8","class_name":"Part","parent":"1:1","received_creation_complete":true,
             "properties":{"Anchored":true,"CanTouch":true,"CanCollide":false,"Shape":2,"Size":{"$vector3":[1.2,2,2]},
                "CFrame":{"$cframe":{"position":[0,2,0],"rotation":[0,0,1,0,1,0,-1,0,0]}}}},
            {"id":"1:9","class_name":"TouchTransmitter","parent":"1:8","properties":{}},
            {"id":"2:5","class_name":"MeshPart","parent":"1:1","properties":{"Size":{"$vector3":[1,1,1]}}}
        ]));
        let parents = HashMap::from([("Part".into(), "BasePart".into()), ("MeshPart".into(), "BasePart".into())]);
        let limb = |x: f64, y: f64| crate::character_contacts::CharacterPart {
            id: "2:5".into(), generation: 4,
            pose: PosedPrimitive {position:[x,y,0.],rotation:[1.,0.,0.,0.,1.,0.,0.,0.,1.],size:[1.,1.,1.],shape:1},
        };
        let mut sim = Simulation::default();
        let view = store.view();
        assert_eq!(sim.character_contacts(&view, &parents, "1:1", &[limb(5., 2.)], 1.), None);
        let began = sim.character_contacts(&view, &parents, "1:1", &[limb(0.5, 2.)], 2.).unwrap();
        assert_eq!(began, rove_client_core::replication_out::contact_batch(&[((2,5),(1,8),true)]).unwrap());
        // Staying inside sends nothing; inside the box corner but off the disc ends it.
        assert_eq!(sim.character_contacts(&view, &parents, "1:1", &[limb(0.2, 2.)], 3.), None);
        let ended = sim.character_contacts(&view, &parents, "1:1", &[limb(1.3, 3.3)], 4.).unwrap();
        assert_eq!(ended, rove_client_core::replication_out::contact_batch(&[((2,5),(1,8),false)]).unwrap());
        assert!(sim.character_contacts(&view, &parents, "1:1", &[limb(0., 2.)], 5.).is_some());
        drop(view);
        // The coin is collected (destroyed): no TouchEnded is invented.
        let rows = vec![json!({"kind":"remove","sequence":10,"id":"1:8"})];
        store.apply_delta(&json!({"version":1,"delta":true,"sequence":10,"actions":rows})).unwrap();
        sim.observe_scene_actions(&rows);
        assert_eq!(sim.character_contacts(&store.view(), &parents, "1:1", &[limb(5., 2.)], 6.), None);
        assert_eq!(sim.report(false)["character_contacts"]["begins"], 2);
        assert_eq!(sim.report(false)["character_contacts"]["ends"], 1);
        assert_eq!(sim.report(false)["character_contacts"]["active"], 0);
    }

    #[test]
    fn a_seat_is_touched_without_a_script_listening_and_a_disabled_one_is_not() {
        // A car's VehicleSeat (welded, unanchored, no TouchTransmitter, and
        // CanTouch and Disabled left at their defaults): the server seats a
        // character whose touch with it the client reports.
        let store = created(json!([
            {"id":"1:1","class_name":"Workspace","received_creation_complete":true,"properties":{}},
            {"id":"1:8","class_name":"VehicleSeat","parent":"1:1","received_creation_complete":true,
             "properties":{"Anchored":false,"Size":{"$vector3":[2,1,2]},
                "CFrame":{"$cframe":{"position":[0,1,0],"rotation":[1,0,0,0,1,0,0,0,1]}}}},
            {"id":"1:9","class_name":"Seat","parent":"1:1","received_creation_complete":true,
             "properties":{"Anchored":true,"CanTouch":true,"Disabled":true,"Size":{"$vector3":[2,1,2]},
                "CFrame":{"$cframe":{"position":[10,1,0],"rotation":[1,0,0,0,1,0,0,0,1]}}}},
            {"id":"2:5","class_name":"Part","parent":"1:1","properties":{"Size":{"$vector3":[2,2,1]}}}
        ]));
        let parents = HashMap::from([("Part".into(), "BasePart".into()), ("Seat".into(), "Part".into()),
            ("VehicleSeat".into(), "BasePart".into())]);
        let root = |x: f64| crate::character_contacts::CharacterPart {
            id: "2:5".into(), generation: 4,
            pose: PosedPrimitive {position:[x,2.2,0.],rotation:[1.,0.,0.,0.,1.,0.,0.,0.,1.],size:[2.,2.,1.],shape:1},
        };
        let mut sim = Simulation::default();
        let view = store.view();
        let began = sim.character_contacts(&view, &parents, "1:1", &[root(0.)], 1.).unwrap();
        assert_eq!(began, rove_client_core::replication_out::contact_batch(&[((2,5),(1,8),true)]).unwrap());
        // Staying on it keeps the touch (the seat is unanchored, still a listener).
        assert_eq!(sim.character_contacts(&view, &parents, "1:1", &[root(0.)], 2.), None);
        // The disabled seat seats no one, so its touch isn't reported.
        assert_eq!(sim.character_contacts(&view, &parents, "1:1", &[root(10.)], 3.).unwrap(),
            rove_client_core::replication_out::contact_batch(&[((2,5),(1,8),false)]).unwrap());
        // Standing on the seat's top face, a hair above it (a CanCollide seat
        // holds the body on top), still touches it: the seat's top is y 1.5.
        let standing = |y: f64| crate::character_contacts::CharacterPart {
            id: "2:5".into(), generation: 4,
            pose: PosedPrimitive {position:[0.,y,0.],rotation:[1.,0.,0.,0.,1.,0.,0.,0.,1.],size:[2.,2.,1.],shape:1},
        };
        assert_eq!(sim.character_contacts(&view, &parents, "1:1", &[standing(2.55)], 4.).unwrap(),
            rove_client_core::replication_out::contact_batch(&[((2,5),(1,8),true)]).unwrap());
        assert_eq!(sim.seat_contacts(&view), vec!["1:8".to_owned()]);
        // Half a stud above it is off the seat.
        assert_eq!(sim.character_contacts(&view, &parents, "1:1", &[standing(3.0)], 5.).unwrap(),
            rove_client_core::replication_out::contact_batch(&[((2,5),(1,8),false)]).unwrap());
        assert!(sim.seat_contacts(&view).is_empty());
    }

    #[test]
    fn pose_refresh_pending_ids_are_bounded() {
        let mut simulation = Simulation {dirty:false, ..Default::default()};
        for id in 0..5000 {
            simulation.observe_scene_actions(&[json!({"kind":"set","id":id.to_string(),"fields":{"CFrame":null}})]);
        }
        // Past the bound the scene is rebuilt instead, so the ids are dropped.
        assert!(simulation.pose_changes.is_empty());
        assert!(simulation.dirty);
    }
}
