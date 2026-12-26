//! The explorer on a world the size of the biggest games (200 000
//! instances, a folder of 100 000, a hundred thousand instances outside the
//! game, an instance with thousands of attributes and tags): every verb's
//! answer stays bounded (pages, the search's 20 000-instance scan, the
//! node's values) and its owner-thread time stays far from a stall. Debug
//! builds run several times slower than the worker; the times printed are
//! for comparing, the limits only catch work that grows with the world.
use super::*;
use serde_json::json;
use std::time::Instant;

fn world(nodes: Vec<Json>) -> WorldRef {
    let snapshot = json!({"version":1,"sequence":1,"local_player":null,
        "services":{"Workspace":"ws","ReplicatedStorage":"rs"},
        "nodes":nodes});
    Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()))
}

fn base() -> Vec<Json> {
    vec![
        json!({"id":"game","class_name":"DataModel","name":"game","parent":null,"server_owned":true}),
        json!({"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","server_owned":true}),
        json!({"id":"rs","class_name":"ReplicatedStorage","name":"ReplicatedStorage","parent":"game","server_owned":true}),
    ]
}

fn timed(world: &WorldRef, verb: &str, args: Json) -> (Json, f64) {
    let started = Instant::now();
    let answer = read(world, verb, &args).unwrap_or_else(|e| panic!("explore.{verb} {args}: {e}"));
    (answer, started.elapsed().as_secs_f64() * 1000.0)
}

fn bytes(value: &Json) -> usize {
    serde_json::to_vec(value).unwrap().len()
}

#[test]
fn a_huge_world_pages_searches_and_scans_in_bounded_steps() {
    let mut nodes = base();
    nodes.push(json!({"id":"big","class_name":"Folder","name":"Big","parent":"ws","server_owned":true}));
    // 100 000 children in one folder, names in reverse order, three classes.
    for i in 0..100_000u32 {
        let class = ["Part", "Folder", "Model"][(i % 3) as usize];
        nodes.push(json!({"id": format!("c{i}"), "class_name": class, "name": format!("item {:06}", 99_999 - i), "parent": "big", "server_owned": true}));
    }
    // 50 000 models of two parts each elsewhere, and 20 000 instances outside the game.
    for i in 0..25_000u32 {
        nodes.push(json!({"id": format!("m{i}"), "class_name": "Model", "name": format!("Model{i}"), "parent": "ws", "server_owned": true}));
        nodes.push(json!({"id": format!("m{i}a"), "class_name": "Part", "name": "Handle", "parent": format!("m{i}"), "server_owned": true}));
    }
    for i in 0..20_000u32 {
        nodes.push(json!({"id": format!("n{i}"), "class_name": "Part", "name": format!("Loose{i}"), "parent": null, "server_owned": false}));
    }
    let world = world(nodes);
    // The nil instances are found a slice per call: roots answers at once,
    // saying `counting` until the look is done.
    let (mut first_roots, mut roots_calls) = (0.0f64, 0);
    let roots = loop {
        let (roots, ms) = timed(&world, "roots", json!({}));
        first_roots = first_roots.max(ms);
        roots_calls += 1;
        if roots["nodes"].as_array().unwrap().last().unwrap().get("counting").is_none() {
            break roots;
        }
        assert!(roots_calls < 10_000);
    };
    let nil = roots["nodes"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(nil["children"], 20_000);
    let (_, again_roots) = timed(&world, "roots", json!({}));
    let (page, tree_ms) = timed(&world, "children", json!({"id":"big","offset":99_500,"limit":500}));
    assert_eq!((page["total"].as_u64(), page["nodes"].as_array().unwrap().len()), (Some(100_000), 500));
    let (by_name, name_ms) = timed(&world, "children", json!({"id":"big","sort":"name","offset":50_000,"limit":500}));
    assert_eq!(by_name["nodes"][0]["name"], "item 050000");
    // The next page reuses the sorted listing (nothing in the folder changed).
    let (next_page, next_ms) = timed(&world, "children", json!({"id":"big","sort":"name","offset":50_500,"limit":500}));
    assert_eq!(next_page["nodes"][0]["name"], "item 050500");
    // A child renamed: the listing is made again, and shows it.
    world.borrow_mut().nodes.get_mut("c0").unwrap().name = "aaa first".into();
    let (renamed, _) = timed(&world, "children", json!({"id":"big","sort":"name","offset":0,"limit":1}));
    assert_eq!(renamed["nodes"][0]["name"], "aaa first");
    let (_, class_ms) = timed(&world, "children", json!({"id":"big","sort":"class","offset":0,"limit":500}));
    let (nil_page, nil_ms) = timed(&world, "children", json!({"id":"nil","sort":"name","offset":19_500,"limit":500}));
    assert_eq!(nil_page["nodes"].as_array().unwrap().len(), 500);
    assert!(bytes(&page) < 200 * 1024 && bytes(&nil_page) < 200 * 1024, "a 500-row page is {} bytes", bytes(&page));
    // A search that matches nothing walks the whole world 20 000 instances a call.
    let mut cursor: Option<String> = None;
    let (mut calls, mut slowest_search, mut scanned) = (0, 0.0f64, 0u64);
    loop {
        let mut args = json!({"query":"no such name"});
        if let Some(c) = &cursor {
            args["cursor"] = json!(c);
        }
        let (found, ms) = timed(&world, "search", args);
        calls += 1;
        slowest_search = slowest_search.max(ms);
        scanned += found["scanned"].as_u64().unwrap();
        assert!(found["scanned"].as_u64().unwrap() <= SEARCH_SCAN as u64);
        match found["cursor"].as_str() {
            Some(c) => cursor = Some(c.to_owned()),
            None => break,
        }
        assert!(calls < 50, "the cursor never ends");
    }
    assert!(scanned >= 170_000, "the search walked {scanned} instances");
    // Everything by class (IsA): the search stops at its limit, not at the world's end.
    let (parts, parts_ms) = timed(&world, "search", json!({"class":"BasePart","limit":200}));
    assert_eq!(parts["nodes"].as_array().unwrap().len(), 200);
    eprintln!(
        "explore on 170 003 instances (debug build): roots {first_roots:.1} ms at most over {roots_calls} calls while counting, {again_roots:.1} ms after; children of 100 000 \
         by tree {tree_ms:.1} ms, by name {name_ms:.1} ms then {next_ms:.1} ms for the next page, by class {class_ms:.1} ms; nil by name {nil_ms:.1} ms; \
         search {calls} calls, slowest {slowest_search:.1} ms; class search {parts_ms:.1} ms"
    );
    for (what, ms) in [("roots", first_roots), ("tree page", tree_ms), ("sorted page", name_ms), ("class page", class_ms), ("search", slowest_search)] {
        assert!(ms < 3000.0, "{what} took {ms:.0} ms");
    }
    // A page of a listing already made costs its rows, not the folder.
    assert!(next_ms * 3.0 < name_ms.max(30.0), "the next page took {next_ms:.1} ms after {name_ms:.1} ms");
}

#[test]
fn a_node_with_thousands_of_attributes_and_tags_answers_within_the_reply_cap() {
    let mut nodes = base();
    let mut attributes = serde_json::Map::new();
    for i in 0..5_000 {
        // Long values: each is shown clipped and its raw value is left out.
        attributes.insert(format!("Attribute{i:04}"), json!("v".repeat(5_000)));
    }
    let tags: Vec<String> = (0..2_000).map(|i| format!("Tag{i}")).collect();
    nodes.push(json!({"id":"heavy","class_name":"Part","name":"Heavy","parent":"ws","server_owned":true,
        "properties":{"Size":{"$vector3":[1,2,3]}},"attributes":attributes,"collection_tags":tags}));
    nodes.push(json!({"id":"value","class_name":"StringValue","name":"Huge","parent":"rs","server_owned":true,
        "properties":{"Value":"x".repeat(8 * 1024 * 1024)}}));
    let world = world(nodes);
    let (node, ms) = timed(&world, "node", json!({"id":"heavy"}));
    let size = bytes(&node);
    eprintln!("explore.node with 5 000 long attributes and 2 000 tags: {size} bytes in {ms:.1} ms");
    // The worker refuses answers over 4 MiB; a node must fit, and it lists the
    // first thousand attributes (by name) and tags, saying how many there are.
    assert!(size < 1024 * 1024, "the node answer is {size} bytes");
    let n = &node["node"];
    assert_eq!((n["attributes"].as_array().unwrap().len(), n["attributes_total"].as_u64()), (1000, Some(5000)));
    assert_eq!(n["attributes"][0]["name"], "Attribute0000");
    assert_eq!((n["tags"].as_array().unwrap().len(), n["tags_total"].as_u64()), (1000, Some(2000)));
    let (huge, ms) = timed(&world, "node", json!({"id":"value"}));
    let size = bytes(&huge);
    eprintln!("explore.node of an 8 MiB StringValue: {size} bytes in {ms:.1} ms");
    assert!(size < 64 * 1024, "an 8 MiB value is shown clipped, not sent: {size} bytes");
}

#[test]
fn the_spy_costs_a_bounded_amount_per_call_whatever_the_game_sends() {
    // The spy writes a replay and keeps typed arguments for every call while
    // it is on, before the call goes out (outgoing) or reaches scripts
    // (incoming): what it does must not grow with what the game sends.
    use crate::net_inspector::RemoteCall;
    crate::net_inspector::forget_ranks();
    let mut nodes = vec![
        json!({"id":"rs","class_name":"ReplicatedStorage","name":"ReplicatedStorage","parent":"dm"}),
        json!({"id":"ws","class_name":"Workspace","name":"Workspace","parent":"dm"}),
        json!({"id":"remote","class_name":"RemoteEvent","name":"Hit","parent":"rs"}),
        json!({"id":"pile","class_name":"Folder","name":"Pile","parent":"ws"}),
    ];
    for i in 0..100_000u32 {
        // Mostly twins (as games name their parts), so a replay must tell them apart.
        let name = if i % 1000 == 0 { format!("Unique{i}") } else { "Part".to_owned() };
        nodes.push(json!({"id": format!("p{i}"), "class_name": "Part", "name": name, "parent": "pile"}));
    }
    let store = rove_client_core::world::WorldStore::from_snapshot(&json!({"version":1,"sequence":1,"nodes":nodes})).unwrap();
    let view = store.view();
    let call = || RemoteCall { kind: "FireServer", ..Default::default() };
    let huge = json!("x".repeat(4 * 1024 * 1024));
    let started = Instant::now();
    let big = call().replay(&view, "remote", std::slice::from_ref(&huge));
    let big_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(big.why.as_deref(), Some("This call is too large to replay (over 64 KiB as Luau)"));
    assert!(big.args_json.is_none());
    let started = Instant::now();
    let incoming = RemoteCall { kind: "OnClientEvent", ..Default::default() }.incoming(std::slice::from_ref(&huge));
    let incoming_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert!(incoming.args_json.is_none());
    let table = json!({"$remote_map": (0..200_000).map(|i| json!([format!("k{i}"), i])).collect::<Vec<_>>()});
    let started = Instant::now();
    let wide = call().replay(&view, "remote", std::slice::from_ref(&table));
    let table_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert!(wide.luau.is_none());
    // Sixteen different twins out of 100 000 children: each is told apart by its place.
    let args: Vec<Json> = (0..16).map(|k| json!({"$ref": format!("p{}", 50_001 + k * 997)})).collect();
    let started = Instant::now();
    let twins = call().replay(&view, "remote", &args);
    let twins_ms = started.elapsed().as_secs_f64() * 1000.0;
    let source = twins.luau.expect("twins replay");
    assert!(source.contains("GetChildren()"), "{source}");
    let started = Instant::now();
    let again = call().replay(&view, "remote", &args);
    let again_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(again.luau.as_deref(), Some(source.as_str()));
    eprintln!(
        "spy per call (debug build): 4 MiB string out {big_ms:.1} ms, in {incoming_ms:.1} ms; 200 000-entry table {table_ms:.1} ms; \
         16 twins among 100 000 {twins_ms:.1} ms first, {again_ms:.1} ms again"
    );
    for (what, ms) in [("big string out", big_ms), ("big string in", incoming_ms), ("big table", table_ms)] {
        assert!(ms < 50.0, "{what} took {ms:.1} ms");
    }
}

#[test]
fn a_busy_big_folder_is_patched_and_matches_a_fresh_listing() {
    // Effects and projectiles come and go in a big folder: the kept listing is
    // patched (new children in, gone ones out) and always equals what a fresh
    // listing gives; a rename in a sorted listing, or an older instance moving
    // in, lists the folder again.
    let mut nodes = base();
    nodes.push(json!({"id":"big","class_name":"Folder","name":"Big","parent":"ws","server_owned":true}));
    nodes.push(json!({"id":"elsewhere","class_name":"Folder","name":"Elsewhere","parent":"ws","server_owned":true}));
    for i in 0..5_000u32 {
        let class = ["Part", "Folder", "Model"][(i % 3) as usize];
        nodes.push(json!({"id": format!("c{i}"), "class_name": class, "name": format!("item {:05}", (i * 7919) % 5_000), "parent": "big", "server_owned": true}));
    }
    nodes.push(json!({"id":"old","class_name":"Part","name":"item 00100","parent":"elsewhere","server_owned":true}));
    let world = world(nodes);
    let lua = Lua::new();
    let sched = Rc::new(RefCell::new(crate::rust_host::scheduler::Scheduler::new()));
    lua.set_app_data(sched.clone());
    crate::rust_host::scheduler::install(&lua, &sched).unwrap();
    crate::rust_host::install_bindings(&lua, &world).unwrap();
    let fresh = |sort: &str| -> Vec<String> {
        forget_pages();
        let w = world.borrow();
        sorted_children(&w, "big", sort).unwrap().as_ref().clone()
    };
    let kept = |sort: &str| -> Vec<String> {
        let w = world.borrow();
        sorted_children(&w, "big", sort).unwrap().as_ref().clone()
    };
    for (round, sort) in ["tree", "name", "class"].into_iter().enumerate() {
        let listed = fresh(sort);
        assert_eq!(listed.len(), 5_000 + round * 10);
        // 40 new children (twins of existing names among them), 30 gone.
        lua.load(format!(
            "local big = workspace.Big
             for i = 1, 40 do local p = Instance.new(i % 2 == 0 and 'Part' or 'Folder') p.Name = 'item 0' .. (i * 37 + {round}) p.Parent = big end
             local n = 0
             for _, c in big:GetChildren() do n += 1 if n % 160 == 0 and n <= 30 * 160 then c:Destroy() end end"
        ))
        .exec()
        .unwrap();
        let before = page_patches();
        let patched = kept(sort);
        assert_eq!(page_patches(), before + 1, "{sort}: the listing was made again instead of patched");
        assert_eq!(patched, fresh(sort), "{sort}: the patched listing differs from a fresh one");
        // Still kept after the patch: the next page costs no listing.
        let _ = kept(sort);
    }
    // A rename in a sorted listing, and an older instance moving in: listed again, still exact.
    let _ = kept("name");
    lua.load("workspace.Big:GetChildren()[5].Name = 'aaa renamed'").exec().unwrap();
    assert_eq!(kept("name"), fresh("name"));
    let _ = kept("tree");
    lua.load("workspace.Elsewhere.item 00100.Parent = workspace.Big".replace("workspace.Elsewhere.item 00100", "workspace.Elsewhere:FindFirstChild('item 00100')").as_str()).exec().unwrap();
    let after = kept("tree");
    assert_eq!(after, fresh("tree"));
    assert!(after.contains(&"old".to_owned()));
}
