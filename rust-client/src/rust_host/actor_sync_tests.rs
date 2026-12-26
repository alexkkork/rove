//! Actor fork synchronisation: cost in a large world, and the fork's state
//! after many syncs against what a full rebuild gives.

use super::*;
use serde_json::json;

fn big_root(parts: usize, root_overrides: usize) -> World {
    let mut nodes = vec![
        json!({"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{},"server_owned":true}),
        json!({"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{},"server_owned":true}),
    ];
    for i in 0..parts {
        let parent = if i % 10 == 0 { "ws".to_owned() } else { format!("p{}", i - i % 10) };
        nodes.push(json!({"id":format!("p{i}"),"class_name":"Part","name":format!("Part{i}"),
            "parent":parent,"properties":{"Anchored":false,"Transparency":0.0},"server_owned":true}));
    }
    let mut root = World::from_snapshot(
        &json!({"version":1,"sequence":1,"services":{"Workspace":"ws"},"nodes":nodes}),
        None,
    )
    .unwrap();
    // Root scripts' own writes: overlays the root keeps on many instances.
    for i in 0..root_overrides {
        let node = root.nodes.get_mut(&format!("p{}", i * 7 % parts)).unwrap();
        node.local_overrides.insert("Transparency".into(), json!(0.5));
    }
    root
}

/// Replication-like receipt: property sets, a few creations and removals.
fn replicate(root: &mut World, step: usize, parts: usize) {
    let mut sequence = root.sequence;
    let mut actions = Vec::new();
    for k in 0..200 {
        sequence += 1;
        let id = format!("p{}", (step * 211 + k * 13) % parts);
        actions.push(json!({"kind":"set","sequence":sequence,"id":id,"property":"Transparency","value":(k as f64) / 1000.0}));
    }
    if step % 5 == 0 {
        for k in 0..10 {
            sequence += 1;
            actions.push(json!({"kind":"create","sequence":sequence,"node":{"id":format!("n{step}_{k}"),
                "class_name":"Part","parent":"ws"}}));
        }
        if step >= 5 {
            for k in 0..5 {
                sequence += 1;
                actions.push(json!({"kind":"remove","sequence":sequence,"id":format!("n{}_{k}", step - 5)}));
            }
        }
    }
    root.apply_delta(
        &json!({"version":1,"delta":true,"sequence":sequence,"actions":actions}),
        None,
    )
    .unwrap_or_else(|error| panic!("receipt {step}: {error}"));
}

fn actor_writes(actor: &mut World, step: usize, parts: usize) {
    for k in 0..5 {
        let id = format!("p{}", (step * 31 + k * 101) % parts);
        if let Some(node) = actor.nodes.get_mut(&id) {
            node.local_overrides.insert("Anchored".into(), json!(true));
        }
    }
}

/// Run with `--ignored --nocapture` to print the per-step Actor sync cost.
#[test]
#[ignore]
fn bench_actor_sync_large_world() {
    for &(parts, actors) in &[(20_000usize, 4usize), (100_000, 4)] {
        for full in [false, true] {
            let mut root = big_root(parts, parts / 10);
            let mut forks: Vec<World> = (0..actors)
                .map(|i| root.fork_for_actor(&format!("actor{i}")))
                .collect();
            for fork in &mut forks {
                fork.sync_actor_fork(&root);
            }
            let steps = 60;
            let mut sync_time = std::time::Duration::ZERO;
            for step in 0..steps {
                replicate(&mut root, step, parts);
                for fork in &mut forks {
                    actor_writes(fork, step, parts);
                }
                let started = std::time::Instant::now();
                for fork in &mut forks {
                    if full {
                        fork.sync_actor_fork_full(&root);
                    } else {
                        fork.sync_actor_fork(&root);
                    }
                    // What a joint graph build reads each frame.
                    let _ = fork.nodes.class_count(crate::rust_host::joint_graph::LEAF_CLASSES);
                }
                sync_time += started.elapsed();
            }
            eprintln!(
                "actor sync ({}): {parts} instances, {actors} actors: {:.3} ms per step",
                if full { "full rebuild" } else { "incremental" },
                sync_time.as_secs_f64() * 1000.0 / steps as f64
            );
        }
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

/// Everything a script could read from a fork's instances and order.
fn fork_state(world: &World) -> (Vec<String>, Vec<String>) {
    let mut ids = world.nodes.ids().map(str::to_owned).collect::<Vec<_>>();
    ids.sort();
    let nodes = ids
        .iter()
        .map(|id| {
            world.nodes.with_node(id, |node| {
                let sorted = |pairs: Vec<(String, String)>| {
                    let mut pairs = pairs;
                    pairs.sort();
                    pairs
                };
                format!(
                    "{id} {} {:?} {:?} d={} so={} rev={} ov={:?} props={:?} attrs={:?} revs={:?} tags={:?}",
                    node.class_name,
                    node.name,
                    node.parent,
                    node.destroyed,
                    node.server_owned,
                    node.local_revision,
                    sorted(node.local_overrides.iter().map(|(k, v)| (k.to_owned(), v.to_string())).collect()),
                    sorted(node.properties.iter().map(|(k, v)| (k.clone(), v.to_string())).collect()),
                    sorted(node.attributes.iter().map(|(k, v)| (k.clone(), v.to_string())).collect()),
                    sorted(node.revisions.iter().map(|(k, v)| (k.clone(), v.to_string())).collect()),
                    node.collection_tags,
                )
            })
            .unwrap()
        })
        .collect();
    // The fork's own instances keep their creation place in an incremental
    // refresh and go last in a full one: compare root's entries in order and
    // the fork's own instances (still present) as a set.
    let own = |id: &str| id.starts_with("local:actor:");
    let mut order: Vec<String> = world
        .node_order
        .iter()
        .filter(|id| !own(id))
        .map(|id| id.to_string())
        .collect();
    let mut own_ids: Vec<String> = world
        .node_order
        .iter()
        .filter(|id| own(id) && world.nodes.contains_key(id))
        .map(|id| id.to_string())
        .collect();
    own_ids.sort();
    own_ids.dedup();
    order.push(format!("own {own_ids:?}"));
    // Child lists through the node map's caches and child index.
    // An id created again has several order entries; a scan and the child
    // index may place it at either. Compare those children as a set.
    let mut occurrences = std::collections::HashMap::new();
    for id in &world.node_order {
        *occurrences.entry(id.to_string()).or_insert(0usize) += 1;
    }
    for id in &ids {
        let children = world.nodes.children(id, &world.node_order);
        let (mut repeated, single): (Vec<String>, Vec<String>) = children
            .into_iter()
            .partition(|child| own(child) || occurrences.get(child).copied().unwrap_or(0) > 1);
        repeated.sort();
        repeated.dedup();
        order.push(format!("children {id}: {single:?} + {repeated:?}"));
    }
    (nodes, order)
}

fn orphan_count(world: &World) -> usize {
    world
        .nodes
        .ids()
        .filter(|id| {
            world
                .nodes
                .parent_str(id)
                .flatten()
                .is_some_and(|parent| !world.nodes.contains_key(&parent))
        })
        .count()
}

fn random_root_change(root: &mut World, rng: &mut Rng, ids: &mut Vec<String>, locals: &[String], next: &mut usize) {
    let sequence = root.sequence + 1;
    let pick = |rng: &mut Rng, ids: &Vec<String>| ids[rng.below(ids.len())].clone();
    let action = match rng.below(10) {
        0..=2 => {
            let id = pick(rng, ids);
            json!({"kind":"set","sequence":sequence,"id":id,"property":"Transparency","value":rng.below(100)})
        }
        3 => {
            // A root script's own write, sometimes a newer local revision.
            let id = pick(rng, ids);
            let bump = rng.chance(50);
            if let Some(node) = root.nodes.get_mut(&id) {
                node.local_overrides.insert("Anchored".into(), json!(rng.chance(50)));
                if bump {
                    node.local_revision += 1;
                }
            }
            return;
        }
        4 | 5 => {
            *next += 1;
            let id = format!("c{next}");
            let parent = match rng.below(4) {
                0 => format!("ghost{}", rng.below(8)),
                _ => pick(rng, ids),
            };
            ids.push(id.clone());
            json!({"kind":"create","sequence":sequence,"node":{"id":id,"class_name":"Part","parent":parent}})
        }
        6 => {
            if ids.len() < 20 {
                return;
            }
            let index = 2 + rng.below(ids.len() - 2);
            let id = ids.swap_remove(index);
            json!({"kind":"remove","sequence":sequence,"id":id})
        }
        7 => {
            // A missing parent arrives.
            let id = format!("ghost{}", rng.below(8));
            if root.nodes.contains_key(&id) {
                return;
            }
            ids.push(id.clone());
            json!({"kind":"create","sequence":sequence,"node":{"id":id,"class_name":"Folder","parent":"ws"}})
        }
        8 => {
            let id = pick(rng, ids);
            let parent = pick(rng, ids);
            if id == parent || id == "game" || id == "ws" {
                return;
            }
            json!({"kind":"set","sequence":sequence,"id":id,"fields":{"Parent":{"$ref":parent}}})
        }
        _ => {
            // Root accepts (or later drops) one of the Actor's own instances.
            if locals.is_empty() {
                return;
            }
            let id = locals[rng.below(locals.len())].clone();
            if root.nodes.contains_key(&id) {
                let _ = root.nodes.remove(&id);
                return;
            }
            root.nodes.insert(
                id.clone(),
                Node {
                    id: id.clone(),
                    class_name: "Folder".into(),
                    name: "Committed".into(),
                    parent: Some("ws".into()),
                    destroyed: false,
                    parent_locked: false,
                    server_owned: false,
                    received_creation_complete: true,
                    attributes_known: true,
                    collection_tags_known: true,
                    projected: None,
                    data: None,
                },
            );
            root.record_order(&id);
            return;
        }
    };
    let _ = root.apply_delta(
        &json!({"version":1,"delta":true,"sequence":sequence,"actions":[action]}),
        None,
    );
}

fn random_actor_change(forks: &mut [&mut World], rng: &mut Rng, ids: &[String], locals: &mut Vec<String>, next: &mut usize) {
    let namespace = forks[0].local_namespace.clone();
    let choice = rng.below(8);
    let target = if !locals.is_empty() && rng.chance(30) {
        locals[rng.below(locals.len())].clone()
    } else {
        ids[rng.below(ids.len())].clone()
    };
    let parent = match rng.below(5) {
        0 => format!("ghost{}", rng.below(8)),
        1 if !locals.is_empty() => locals[rng.below(locals.len())].clone(),
        _ => ids[rng.below(ids.len())].clone(),
    };
    let revision_step = rng.below(3) as i64 - 1;
    let created = format!("{namespace}:{}", *next + 1);
    if choice == 5 {
        *next += 1;
        locals.push(created.clone());
    }
    for fork in forks.iter_mut() {
        match choice {
            0..=2 => {
                if let Some(node) = fork.nodes.get_mut(&target) {
                    node.local_overrides.insert("Transparency".into(), json!(0.25));
                    node.local_revision = (node.local_revision as i64 + revision_step).max(0) as u64;
                }
            }
            3 => {
                if let Some(node) = fork.nodes.get_mut(&target) {
                    node.local_overrides.insert("Parent".into(), json!({"$ref": parent}));
                    node.parent = Some(parent.clone());
                    node.local_overrides.insert("Name".into(), json!("Moved"));
                    node.name = "Moved".into();
                }
            }
            4 => {
                if let Some(node) = fork.nodes.get_mut(&target) {
                    node.local_overrides.clear();
                }
            }
            5 => {
                fork.nodes.insert(
                    created.clone(),
                    Node {
                        id: created.clone(),
                        class_name: "Folder".into(),
                        name: "Local".into(),
                        parent: Some(parent.clone()),
                        destroyed: false,
                        parent_locked: false,
                        server_owned: false,
                        received_creation_complete: true,
                        attributes_known: true,
                        collection_tags_known: true,
                        projected: None,
                        data: None,
                    },
                );
                fork.record_order(&created);
            }
            6 => {
                if target.starts_with(&namespace) {
                    let _ = fork.nodes.remove(&target);
                }
            }
            _ => {}
        }
    }
}

/// A refresh that merges hundreds of changed records, some of them removed,
/// keeps the fork's child index: child queries after it (every hierarchy event
/// an Actor publishes asks for children) read the index. Each refresh in a busy
/// game used to drop it, and the queries after it scanned the whole world.
#[test]
fn refresh_merging_many_changes_keeps_the_fork_child_index() {
    let parts = 3_000;
    let mut root = big_root(parts, 0);
    let mut fork = root.fork_for_actor("worker");
    fork.sync_actor_fork(&root);
    for _ in 0..6 {
        let _ = fork.children_of("ws");
    }
    let mut sequence = root.sequence;
    let mut actions = Vec::new();
    for k in 0..20 {
        sequence += 1;
        actions.push(json!({"kind":"remove","sequence":sequence,"id":format!("p{}", k * 10 + 1)}));
    }
    for k in 0..600 {
        sequence += 1;
        actions.push(json!({"kind":"set","sequence":sequence,"id":format!("p{}", k * 3 + 2),
            "property":"Transparency","value":0.5}));
    }
    root.apply_delta(&json!({"version":1,"delta":true,"sequence":sequence,"actions":actions}), None)
        .unwrap();
    let full_before = FULL_ACTOR_MERGES.with(|count| count.get());
    fork.sync_actor_fork(&root);
    assert_eq!(FULL_ACTOR_MERGES.with(|count| count.get()), full_before, "the refresh was a full rebuild");
    let before = child_index_events();
    for parent in ["ws", "p0", "p10", "p20", "p190"] {
        let scanned: Vec<String> = fork
            .header_order()
            .filter(|id| fork.nodes.live_parent(id).as_deref() == Some(parent))
            .map(str::to_owned)
            .collect();
        assert_eq!(fork.children_of(parent), scanned, "children of {parent}");
    }
    assert_eq!(child_index_events(), before, "a child query scanned or rebuilt the index");
}

/// An incremental refresh must leave a fork exactly as a full rebuild from root.
#[test]
fn incremental_actor_sync_matches_full_rebuild() {
    for seed in 1..=12u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut root = big_root(200, 30);
        let mut ids: Vec<String> = root.nodes.ids().map(str::to_owned).collect();
        ids.sort();
        let mut full = root.fork_for_actor("worker");
        let mut incremental = root.fork_for_actor("worker");
        full.sync_actor_fork_full(&root);
        incremental.sync_actor_fork(&root);
        let mut locals = Vec::new();
        let (mut next_root, mut next_local) = (0usize, 0usize);
        let mut incremental_merges = 0;
        for step in 0..400 {
            for _ in 0..rng.below(6) {
                random_root_change(&mut root, &mut rng, &mut ids, &locals, &mut next_root);
            }
            for _ in 0..rng.below(4) {
                random_actor_change(&mut [&mut full, &mut incremental], &mut rng, &ids, &mut locals, &mut next_local);
            }
            let topology_before = (full.joint_topology_revision, incremental.joint_topology_revision);
            full.sync_actor_fork_full(&root);
            let full_before = FULL_ACTOR_MERGES.with(|count| count.get());
            incremental.sync_actor_fork(&root);
            if FULL_ACTOR_MERGES.with(|count| count.get()) == full_before {
                incremental_merges += 1;
            }
            let (full_nodes, full_order) = fork_state(&full);
            let (inc_nodes, inc_order) = fork_state(&incremental);
            if full_nodes != inc_nodes {
                for (a, b) in full_nodes.iter().zip(inc_nodes.iter()) {
                    if a != b {
                        panic!("seed {seed} step {step}: node differs\n full: {a}\n incr: {b}");
                    }
                }
                panic!("seed {seed} step {step}: node sets differ ({} vs {})", full_nodes.len(), inc_nodes.len());
            }
            if full_order != inc_order {
                let at = full_order.iter().zip(&inc_order).position(|(a, b)| a != b);
                panic!(
                    "seed {seed} step {step}: order differs at {at:?} (lengths {} / {})\n full: {:?}\n incr: {:?}",
                    full_order.len(),
                    inc_order.len(),
                    at.map(|i| &full_order[i]),
                    at.map(|i| &inc_order[i])
                );
            }
            assert_eq!(
                full.joint_topology_revision - topology_before.0,
                incremental.joint_topology_revision - topology_before.1,
                "seed {seed} step {step}: topology change reported differently"
            );
            assert_eq!(orphan_count(&incremental), 0, "seed {seed} step {step}");
            assert!(incremental.nodes.orphan_ids().is_empty(), "seed {seed} step {step}");
        }
        assert!(incremental_merges > 350, "seed {seed}: only {incremental_merges} of 400 refreshes were incremental");
    }
}


/// Instances root's scripts made or changed stay shared with Actor forks: a fork
/// copies a record only for its own writes. Each fork used to copy every root
/// record with script writes on its first refresh (and again after root changed
/// one), which cost about 100 MB per Actor in a world of 15k script-made parts.
#[test]
fn forks_share_root_script_records_instead_of_copying_them() {
    let root = std::rc::Rc::new(std::cell::RefCell::new(big_root(100, 0)));
    let lua = mlua::Lua::new();
    let scheduler = std::rc::Rc::new(std::cell::RefCell::new(crate::rust_host::scheduler::Scheduler::new()));
    crate::rust_host::scheduler::install(&lua, &scheduler).unwrap();
    crate::rust_host::install_bindings(&lua, &root).unwrap();
    lua.load(
        "for i = 1, 40 do local p = Instance.new('Part'); p.Name = 'L' .. i; p.Transparency = 0.5; p.Parent = workspace end
         workspace.Part0.Transparency = 0.25",
    )
    .exec()
    .unwrap();
    let written = |world: &World| -> Vec<String> {
        let mut ids: Vec<String> = world
            .nodes
            .materialized_values()
            .filter(|node| !node.local_overrides.is_empty())
            .map(|node| node.id.clone())
            .collect();
        ids.sort();
        ids
    };
    let ids = written(&root.borrow());
    assert!(ids.len() >= 41, "{ids:?}");
    let mut fork = root.borrow().fork_for_actor("worker");
    fork.sync_actor_fork(&root.borrow());
    for id in &ids {
        assert!(fork.nodes.same_entry(id, &root.borrow().nodes), "first refresh copied {id}");
    }
    // Root replaces records the fork still shares: a received set on a script-written
    // part, and another script write. The refresh adopts root's new records.
    let sequence = root.borrow().sequence + 1;
    root.borrow_mut()
        .apply_delta(
            &json!({"version":1,"delta":true,"sequence":sequence,"actions":[
                {"kind":"set","sequence":sequence,"id":"p0","property":"Anchored","value":true}]}),
            None,
        )
        .unwrap();
    lua.load("workspace.L1.Transparency = 0.75").exec().unwrap();
    fork.sync_actor_fork(&root.borrow());
    for id in &ids {
        assert!(fork.nodes.same_entry(id, &root.borrow().nodes), "refresh copied {id}");
    }
    assert_eq!(fork.nodes.peek("p0").unwrap().local_overrides.get("Transparency"), Some(&json!(0.25)));
    // The fork's own write is its own record, kept over root's, in both merges.
    {
        let node = fork.nodes.get_mut("p5").unwrap();
        node.local_overrides.insert("Transparency".into(), json!(0.125));
        node.local_revision += 1;
    }
    let sequence = root.borrow().sequence + 1;
    root.borrow_mut()
        .apply_delta(
            &json!({"version":1,"delta":true,"sequence":sequence,"actions":[
                {"kind":"set","sequence":sequence,"id":"p5","property":"Anchored","value":true}]}),
            None,
        )
        .unwrap();
    fork.sync_actor_fork(&root.borrow());
    assert!(!fork.nodes.same_entry("p5", &root.borrow().nodes));
    assert_eq!(fork.nodes.peek("p5").unwrap().local_overrides.get("Transparency"), Some(&json!(0.125)));
    fork.sync_actor_fork_full(&root.borrow());
    assert_eq!(fork.nodes.peek("p5").unwrap().local_overrides.get("Transparency"), Some(&json!(0.125)));
    for id in ids.iter().filter(|id| id.as_str() != "p5") {
        assert!(fork.nodes.same_entry(id, &root.borrow().nodes), "full refresh copied {id}");
    }
}

/// Received-data apply under part churn, with and without many Actors in the world
/// (the sUNC place: ~1,461 Actors, parts added and removed constantly). Run with
/// `--ignored --nocapture bench_churn_apply`; ROVE_BENCH_ACTORS / ROVE_BENCH_STEPS override.
#[test]
#[ignore]
fn bench_churn_apply() {
    let env = |k: &str, d: usize| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
    let steps = env("ROVE_BENCH_STEPS", 400);
    let actor_counts: Vec<usize> = match std::env::var("ROVE_BENCH_ACTORS") {
        Ok(v) => v.split(',').filter_map(|s| s.parse().ok()).collect(),
        Err(_) => vec![0, 1461],
    };
    for actors in actor_counts {
        let mut nodes = vec![
            json!({"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{}}),
            json!({"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{}}),
            json!({"id":"run","class_name":"RunService","name":"RunService","parent":"game","properties":{}}),
            json!({"id":"rs","class_name":"ReplicatedStorage","name":"ReplicatedStorage","parent":"game","properties":{}}),
        ];
        for a in 0..actors {
            nodes.push(json!({"id":format!("a{a}"),"class_name":"Actor","name":format!("Actor{a}"),"parent":"ws","properties":{}}));
            nodes.push(json!({"id":format!("a{a}p"),"class_name":"Part","name":"Handle","parent":format!("a{a}"),
                "properties":{"Anchored":true,"CFrame":{"$cframe":{"position":[a as f64,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}},"Size":{"$vector3":[1,1,1]}}}));
        }
        for i in 0..5000 {
            nodes.push(json!({"id":format!("s{i}"),"class_name":"Part","name":"Static","parent":"ws",
                "properties":{"Anchored":true,"CFrame":{"$cframe":{"position":[0,i as f64,0],"rotation":[1,0,0,0,1,0,0,0,1]}},"Size":{"$vector3":[2,1,2]}}}));
        }
        let world = Rc::new(RefCell::new(
            World::from_snapshot(
                &json!({"version":1,"sequence":1,"services":{"Workspace":"ws","RunService":"run","ReplicatedStorage":"rs"},"nodes":nodes}),
                None,
            )
            .unwrap(),
        ));
        let lua = Lua::new();
        let scheduler = Rc::new(RefCell::new(crate::rust_host::scheduler::Scheduler::new()));
        crate::rust_host::scheduler::install(&lua, &scheduler).unwrap();
        crate::rust_host::install_bindings(&lua, &world).unwrap();
        // A game script watching the Workspace, as most do.
        lua.load("n=0;workspace.DescendantAdded:Connect(function() n+=1 end);workspace.ChildRemoved:Connect(function() n+=1 end)")
            .exec()
            .unwrap();
        // Scripts holding connections on many instances (one per Actor's part and per
        // static part here): ROVE_BENCH_CONNECT=0 leaves them out.
        if env("ROVE_BENCH_CONNECT", 1) == 1 {
            lua.load("for _,d in workspace:GetDescendants() do if d:IsA('BasePart') then d.AncestryChanged:Connect(function() n+=1 end);d.Touched:Connect(function() end) end end")
                .exec()
                .unwrap();
        }
        let mut sequence = 1u64;
        let mut total = std::time::Duration::ZERO;
        let mut worst = std::time::Duration::ZERO;
        for step in 0..steps {
            let mut actions = Vec::new();
            for k in 0..8 {
                sequence += 1;
                actions.push(json!({"kind":"create","sequence":sequence,"id":format!("c{step}_{k}"),"node":{"id":format!("c{step}_{k}"),
                    "class_name":"Part","name":"Debris","parent":"ws","properties":{"Anchored":false,
                    "CFrame":{"$cframe":{"position":[k as f64,50,0],"rotation":[1,0,0,0,1,0,0,0,1]}},"Size":{"$vector3":[1,1,1]}}}}));
            }
            if step >= 4 {
                for k in 0..8 {
                    sequence += 1;
                    actions.push(json!({"kind":"remove","sequence":sequence,"id":format!("c{}_{k}", step - 4)}));
                }
            }
            for k in 0..30 {
                sequence += 1;
                let live = step - k % (step.min(3) + 1);
                actions.push(json!({"kind":"set","sequence":sequence,"id":format!("c{live}_{}", k % 8),"property":"CFrame",
                    "value":{"$cframe":{"position":[k as f64,(step % 50) as f64,0],"rotation":[1,0,0,0,1,0,0,0,1]}}}));
            }
            let delta = json!({"version":1,"delta":true,"sequence":sequence,"actions":actions});
            let started = std::time::Instant::now();
            apply_delta_with_lua(&lua, &world, &delta, None).unwrap_or_else(|e| panic!("step {step}: {e}"));
            let took = started.elapsed();
            total += took;
            worst = worst.max(took);
            if (step + 1) % 500 == 0 {
                let w = world.borrow();
                eprintln!("  step {}: {:.3} ms this receipt, {} records, order {}", step + 1, took.as_secs_f64() * 1000.0,
                    w.nodes.len(), w.order_len());
            }
            crate::rust_host::scheduler::step(&lua, &scheduler, std::time::Instant::now(), std::time::Duration::from_millis(50));
        }
        eprintln!(
            "churn apply: {actors} actors: {:.3} ms per receipt (worst {:.1} ms) over {steps}",
            total.as_secs_f64() * 1000.0 / steps as f64,
            worst.as_secs_f64() * 1000.0
        );
    }
}
