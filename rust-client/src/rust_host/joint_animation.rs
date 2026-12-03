//! One Animator evaluation commits all Motor6D, Bone and AnimationConstraint
//! targets together.
use super::*;

pub(crate) fn apply(
    lua: &Lua,
    ctx: &WorldRef,
    targets: &[(String, CFrameValue)],
    guards: &[String],
) -> mlua::Result<()> {
    if targets.is_empty() {
        return Ok(());
    }
    if targets.len() > LIMIT || guards.len() > LIMIT * 2 {
        return Err(err("animation rig target limit exceeded"));
    }
    let state = state(lua, ctx)?;
    let mut writes = Vec::new();
    let mut motors = Vec::new();
    let mut seen = HashSet::new();
    for (id, cf) in targets {
        if !seen.insert(id) {
            return Err(err("duplicate animation target"));
        }
        live(ctx, id)?;
        let motor = ctx
            .borrow()
            .nodes
            .get(id)
            .is_some_and(|n| n.class_name == "Motor6D");
        // AnimationConstraint (the avatar joint upgrade) is posed through its
        // Transform like a Bone.
        if !motor && !world::is_a(ctx, id, "Bone") && !world::is_a(ctx, id, "AnimationConstraint") {
            return Err(err("animation target must be Motor6D, Bone or AnimationConstraint"));
        }
        let target = Frame::from_cf(cf)?;
        let old = world::get_property(ctx, id, "Transform").unwrap_or(Json::Null);
        if Frame::decode(&old).is_ok_and(|v| v == target) {
            continue;
        }
        if motor {
            let applied = motor_field(ctx, id, "applied").unwrap_or(old);
            motors.push((id.clone(), applied));
        }
        writes.push(world::PoseWrite {
            id: id.clone(),
            fields: serde_json::Map::from_iter([("Transform".into(), target.json())]),
        });
    }
    if writes.is_empty() {
        return Ok(());
    }
    if state.borrow().pending.len()
        + motors
            .iter()
            .filter(|(id, _)| !state.borrow().pending.contains(id))
            .count()
        > LIMIT
    {
        return Err(err("animation motor batch exceeds 4096 joints"));
    }
    let command = if world::uses_actor_namespace(ctx) {
        let graph = Graph::build(ctx, Scope::Rigid)?;
        let ids = writes.iter().map(|w| w.id.clone()).collect::<Vec<_>>();
        Some(
            json!({"kind":"joint_animation","joints":ids,"guards":guards,"affected":ids,
            "targets":writes.iter().map(|w|json!({"id":w.id,"frame":w.fields["Transform"]})).collect::<Vec<_>>(),
            "fingerprint":solver::fingerprint(ctx,&graph,&ids,guards,false)?}),
        )
    } else {
        None
    };
    let changes = world::apply_pose_command(ctx, &writes, false, command)?;
    for (id, applied) in motors {
        // A private property, never a header field: keep the record's header
        // (and every rig cached against it) as it was.
        ctx.borrow_mut()
            .nodes
            .data_mut(&id)
            .unwrap()
            .properties
            .insert(
                MOTOR.into(),
                serde_json::Map::from_iter([
                    ("applied".to_owned(), applied),
                    ("pending".to_owned(), Json::Bool(true)),
                    ("source".to_owned(), Json::from(0)),
                ])
                .into(),
            );
        state.borrow_mut().pending.insert(id);
    }
    world::pose_events(lua, ctx, changes)
}
