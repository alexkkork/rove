use super::{host_io_bindings as host, scheduler, world};
use mlua::{Lua, MultiValue};
use serde_json::json;
use std::{
    cell::RefCell,
    io::{Read, Write},
    net::TcpListener,
    rc::Rc,
    time::{Duration, Instant},
};

fn fixture() -> (Lua, world::WorldRef, scheduler::SchedulerRef) {
    let lua = Lua::new();
    let world = Rc::new(RefCell::new(
        world::World::from_snapshot(
            &json!({
                "version":1,"sequence":0,"nodes":[{"id":"game","class_name":"DataModel",
                "name":"game","parent":null,"properties":{}}]
            }),
            None,
        )
        .unwrap(),
    ));
    let scheduler = Rc::new(RefCell::new(scheduler::Scheduler::new()));
    scheduler::install(&lua, &scheduler).unwrap();
    super::install_bindings(&lua, &world).unwrap();
    (lua, world, scheduler)
}

fn drive(lua: &Lua, scheduler: &scheduler::SchedulerRef, thread: &mlua::Thread) -> MultiValue {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        host::pump(lua).unwrap();
        scheduler::step(lua, scheduler, Instant::now(), Duration::from_millis(10));
        match scheduler::take_outcome(scheduler, thread) {
            Some(scheduler::TaskOutcome::Completed(values)) => return values,
            Some(scheduler::TaskOutcome::Error(error)) => panic!("host call failed: {error}"),
            _ => {}
        }
        assert!(
            Instant::now() < deadline,
            "local host operation did not finish"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn http_await_uses_local_worker_and_preserves_binary_body() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/test", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut input = Vec::new();
        while !input.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            input.push(byte[0]);
            assert!(input.len() < 16_384);
        }
        let request = String::from_utf8_lossy(&input).to_lowercase();
        assert!(!request.contains("\r\ncookie:"));
        assert!(!request.contains("\r\nauthorization:"));
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\na\0b")
            .unwrap();
    });
    let (lua, _world, scheduler) = fixture();
    let function = lua
        .load("local url=...; local r=request({Url=url}); return r.StatusCode, r.Body")
        .into_function()
        .unwrap();
    let task = scheduler::enqueue_with_policy(
        &lua,
        function,
        MultiValue::from_vec(vec![mlua::Value::String(lua.create_string(url).unwrap())]),
        scheduler::TaskPolicy::default(),
    )
    .unwrap();
    let result = drive(&lua, &scheduler, &task);
    assert_eq!(result[0].as_i64(), Some(200));
    assert_eq!(result[1].as_string().unwrap().as_bytes().as_ref(), b"a\0b");
    host::close(&lua);
    server.join().unwrap();
}

/// A request made inside a coroutine the script resumed itself: the resumer
/// gets control back with no values, and the coroutine continues with the
/// response. Roblox (checked with MarketplaceService:GetProductInfo): wrap
/// returns nothing, resume returns only true, the status is "suspended"
/// while waiting and "dead" afterwards.
#[test]
fn http_await_inside_a_script_resumed_coroutine_suspends_it_and_continues() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/test", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        for body in ["one", "two"] {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut input = Vec::new();
            while !input.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                input.push(byte[0]);
                assert!(input.len() < 16_384);
            }
            stream
                .write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\n{body}").as_bytes())
                .unwrap();
        }
    });
    let (lua, _world, scheduler) = fixture();
    let function = lua
        .load(
            r#"local url = ...
            local seen = {}
            local wrapped = table.pack(coroutine.wrap(function()
                local ok, response = pcall(request, {Url = url})
                seen.wrap = ok and response.Body or response
            end)())
            while seen.wrap == nil do task.wait() end
            local thread = coroutine.create(function()
                seen.resume = request({Url = url}).Body
            end)
            local resumed = table.pack(coroutine.resume(thread))
            local status = coroutine.status(thread)
            while seen.resume == nil do task.wait() end
            return wrapped.n, seen.wrap, resumed.n, resumed[1], status, seen.resume, coroutine.status(thread)"#,
        )
        .into_function()
        .unwrap();
    let task = scheduler::enqueue_with_policy(
        &lua,
        function,
        MultiValue::from_vec(vec![mlua::Value::String(lua.create_string(url).unwrap())]),
        scheduler::TaskPolicy::default(),
    )
    .unwrap();
    let result = drive(&lua, &scheduler, &task);
    let text = |index: usize| result[index].as_string().map(|s| s.to_string_lossy()).unwrap_or_default();
    assert_eq!(result[0].as_i64(), Some(0), "wrap returned values");
    assert_eq!(text(1), "one");
    assert_eq!((result[2].as_i64(), result[3].as_boolean()), (Some(1), Some(true)), "resume returned values");
    assert_eq!(text(4), "suspended");
    assert_eq!(text(5), "two");
    assert_eq!(text(6), "dead");
    host::close(&lua);
    server.join().unwrap();
}

/// Answers one request per body, in order, then stops.
fn serve(listener: TcpListener, bodies: &'static [&'static str]) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        for body in bodies {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut input = Vec::new();
            while !input.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                input.push(byte[0]);
                assert!(input.len() < 16_384);
            }
            stream
                .write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                        .as_bytes(),
                )
                .unwrap();
        }
    })
}

/// The scheduler has run this coroutine before (it took over its task.wait),
/// but the request is made while the script resumes it: that resume returns
/// only `true`, not the host's wait marker, and the response still arrives.
#[test]
fn http_await_in_a_coroutine_the_scheduler_ran_before_yields_nothing_to_its_resumer() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/test", listener.local_addr().unwrap());
    let server = serve(listener, &["one"]);
    let (lua, _world, scheduler) = fixture();
    let function = lua
        .load(
            r#"local url = ...
            local seen = {}
            local thread = coroutine.create(function()
                task.wait()
                seen.ready = true
                coroutine.yield()
                seen.body = request({Url = url}).Body
            end)
            coroutine.resume(thread)
            while not seen.ready do task.wait() end
            task.wait()
            local resumed = table.pack(coroutine.resume(thread))
            while seen.body == nil do task.wait() end
            return resumed.n, resumed[1], seen.body"#,
        )
        .into_function()
        .unwrap();
    let task = scheduler::enqueue_with_policy(
        &lua,
        function,
        MultiValue::from_vec(vec![mlua::Value::String(lua.create_string(url).unwrap())]),
        scheduler::TaskPolicy::default(),
    )
    .unwrap();
    let result = drive(&lua, &scheduler, &task);
    assert_eq!((result[0].as_i64(), result[1].as_boolean()), (Some(1), Some(true)), "resume returned values");
    assert_eq!(result[2].as_string().map(|s| s.to_string_lossy()).as_deref(), Some("one"));
    host::close(&lua);
    server.join().unwrap();
}

/// A new coroutine can get the address of a finished task, whose diagnostics
/// row the scheduler still keeps. A request inside it (the script resumed it)
/// must not be taken for that task: its yield would go to its resumer instead
/// of the scheduler, and its result would be thrown away as belonging to a
/// completed task, so the call would never return.
#[test]
fn http_await_in_a_coroutine_at_a_finished_tasks_address_still_gets_its_result() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/test", listener.local_addr().unwrap());
    let server = serve(listener, &["one"]);
    let (lua, _world, scheduler) = fixture();
    let run = |source: &str, args: Vec<mlua::Value>| {
        let function = lua.load(source).into_function().unwrap();
        let task = scheduler::enqueue_with_policy(
            &lua,
            function,
            MultiValue::from_vec(args),
            scheduler::TaskPolicy::default(),
        )
        .unwrap();
        drive(&lua, &scheduler, &task)
    };
    run("for _ = 1, 64 do task.spawn(function() end) end", Vec::new());
    lua.gc_collect().unwrap();
    lua.gc_collect().unwrap();
    let rows = scheduler.clone();
    let known = lua
        .create_function(move |_, thread: mlua::Thread| Ok(scheduler::diagnostics(&rows, &thread).is_some()))
        .unwrap();
    let result = run(
        r#"local url, known = ...
        local keep, body, chosen = {}, nil, nil
        for index = 1, 512 do
            local thread = coroutine.create(function() body = request({Url = url}).Body end)
            if known(thread) then chosen = thread break end
            keep[index] = thread
        end
        if not chosen then return "no coroutine got a finished task's address" end
        local resumed = table.pack(coroutine.resume(chosen))
        while body == nil do task.wait() end
        return body, resumed.n"#,
        vec![mlua::Value::String(lua.create_string(url).unwrap()), mlua::Value::Function(known)],
    );
    assert_eq!(result[0].as_string().map(|s| s.to_string_lossy()).as_deref(), Some("one"));
    assert_eq!(result[1].as_i64(), Some(1), "resume returned values");
    host::close(&lua);
    server.join().unwrap();
}

#[test]
fn websocket_delivers_buffered_frames_and_binary_echo_then_closes() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}/echo", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut socket = tungstenite::accept(stream).unwrap();
        socket
            .send(tungstenite::Message::Text("ready".into()))
            .unwrap();
        let message = socket.read().unwrap();
        assert!(message.is_binary());
        socket.send(message).unwrap();
        assert!(socket.read().unwrap().is_close());
    });
    let (lua, _world, scheduler) = fixture();
    let function = lua
        .load(
            r#"
        local socket = WebSocket.connect(...)
        local messages, closes = {}, 0
        socket.OnMessage:Connect(function(data) table.insert(messages,data) end)
        socket.OnClose:Connect(function() closes += 1 end)
        socket:Send("a\0b", true)
        while #messages < 2 do task.wait(0.002) end
        socket:Close()
        task.wait(0)
        return messages[1], messages[2], closes
    "#,
        )
        .into_function()
        .unwrap();
    let task = scheduler::enqueue_with_policy(
        &lua,
        function,
        MultiValue::from_vec(vec![mlua::Value::String(lua.create_string(url).unwrap())]),
        scheduler::TaskPolicy::default(),
    )
    .unwrap();
    let result = drive(&lua, &scheduler, &task);
    assert_eq!(result[0].as_string().unwrap().to_str().unwrap(), "ready");
    assert_eq!(result[1].as_string().unwrap().as_bytes().as_ref(), b"a\0b");
    assert_eq!(result[2].as_i64(), Some(1));
    host::close(&lua);
    server.join().unwrap();
}

#[test]
fn console_input_resumes_only_the_pending_request_and_destroy_wakes_waiters() {
    let (lua, _world, scheduler) = fixture();
    let function = lua.load("return rconsoleinput()").into_function().unwrap();
    let task = scheduler::enqueue_with_policy(
        &lua,
        function,
        MultiValue::new(),
        scheduler::TaskPolicy::default(),
    )
    .unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(20));
    let events = host::drain(&lua);
    let id = events
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "input")
        .unwrap()["id"]
        .as_u64()
        .unwrap();
    assert!(host::command(&lua, &json!({"action":"input","id":id+1,"text":"wrong"})).is_err());
    host::command(&lua, &json!({"action":"input","id":id,"text":"answer"})).unwrap();
    let result = drive(&lua, &scheduler, &task);
    assert_eq!(result[0].as_string().unwrap().to_str().unwrap(), "answer");
    let function = lua
        .load("return pcall(rconsoleinput)")
        .into_function()
        .unwrap();
    let task = scheduler::enqueue_with_policy(
        &lua,
        function,
        MultiValue::new(),
        scheduler::TaskPolicy::default(),
    )
    .unwrap();
    scheduler::step(&lua, &scheduler, Instant::now(), Duration::from_millis(20));
    lua.load("rconsoledestroy()").exec().unwrap();
    let result = drive(&lua, &scheduler, &task);
    assert_eq!(result[0].as_boolean(), Some(false));
    assert!(result[1]
        .as_string()
        .unwrap()
        .to_string_lossy()
        .contains("destroyed"));
    host::close(&lua);
}

#[test]
fn teleport_queue_and_clear_aliases_validate_and_reclaim_capacity() {
    let (lua, _world, _scheduler) = fixture();
    lua.load(
        r#"
        assert(rawequal(queue_on_teleport, queueonteleport))
        assert(rawequal(queue_on_teleport, queueontp))
        assert(rawequal(clearteleportqueue, clear_teleport_queue))
        assert(rawequal(clearteleportqueue, cleartpqueue))
        assert(rawequal(clearteleportqueue, clear_queue_on_teleport))
        assert(rawequal(clearteleportqueue, clearqueueonteleport))

        queue_on_teleport("return 'first'")
        queueonteleport("return 'second'")
        assert(not pcall(queue_on_teleport, "if then syntax error"))

        local queued = getteleportqueue()
        assert(#queued == 2 and queued[1] == "return 'first'" and queued[2] == "return 'second'")
    "#,
    )
    .exec()
    .unwrap();

    let peek = host::command(&lua, &json!({ "action": "teleport_peek" })).unwrap();
    let peek_items = peek.as_array().unwrap();
    assert_eq!(peek_items.len(), 2);
    assert_eq!(peek_items[0]["source"], "return 'first'");
    assert_eq!(peek_items[1]["source"], "return 'second'");
    assert_eq!(
        host::command(&lua, &json!({ "action": "state" })).unwrap()["queued_scripts"],
        2
    );

    lua.load("clearteleportqueue(); assert(#getteleportqueue() == 0)")
        .exec()
        .unwrap();
    assert_eq!(
        host::command(&lua, &json!({ "action": "teleport_peek" }))
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        host::command(&lua, &json!({ "action": "state" })).unwrap()["queued_scripts"],
        0
    );

    // Fill the 16-entry teleport queue, clear via clear_teleport_queue, and verify capacity resets.
    lua.load(
        r#"
        for idx = 1, 16 do
            queue_on_teleport("return " .. tostring(idx))
        end
        assert(#getteleportqueue() == 16)
        assert(not pcall(queue_on_teleport, "return 17"))
        clear_teleport_queue()
        assert(#getteleportqueue() == 0)
        queueonteleport("return 'after_clear'")
        local after = getteleportqueue()
        assert(#after == 1 and after[1] == "return 'after_clear'")
    "#,
    )
    .exec()
    .unwrap();
    host::close(&lua);
}

#[test]
fn host_io_closures_are_marked_executor_and_excluded_from_getrenv_and_filtergc() {
    let (lua, _world, _scheduler) = fixture();
    let ok: bool = lua
        .load(
            r#"
            local host_closures = {
                request, http_request, http.request,
                HttpGet, httpget, http.HttpGet,
                game.HttpGet, game.HttpGetAsync,
                decompile,
                WebSocket.connect, WebSocket.Connect,
                queue_on_teleport, queueonteleport, queueontp,
                clearteleportqueue, clear_teleport_queue, cleartpqueue,
                clear_queue_on_teleport, clearqueueonteleport, getteleportqueue,
                setclipboard, toclipboard, setrbxclipboard,
                rconsoleprint, consoleprint, rprintconsole, printconsole,
                rconsolewarn, consolewarn, rconsoleinfo, consoleinfo,
                rconsoleerror, rconsoleerr, consoleerror,
                rconsolecreate, consolecreate, rconsoleshow,
                rconsolehide, consolehide,
                rconsoleclear, consoleclear,
                rconsolesettitle, rconsolename, consolesettitle,
                rconsolereset, rconsoledestroy, consoledestroy,
                rconsoleinput, consoleinput, rconsoleinputsubmit,
            }
            for idx, fn_val in ipairs(host_closures) do
                assert(type(fn_val) == "function", "missing host I/O closure at index " .. tostring(idx))
                assert(isexecutorclosure(fn_val), "unmarked host I/O closure at index " .. tostring(idx))
                assert(checkclosure(fn_val), "checkclosure false on host I/O closure at index " .. tostring(idx))
                assert(isourclosure(fn_val), "isourclosure false on host I/O closure at index " .. tostring(idx))
                assert(iscclosure(fn_val), "host I/O closure must be C closure at index " .. tostring(idx))
                assert(not islclosure(fn_val), "host I/O closure must not be L closure at index " .. tostring(idx))
                assert(not pcall(debug.getupvalues, fn_val), "host I/O closure must reject debug.getupvalues at index " .. tostring(idx))
            end
            local ok_req, err_req = pcall(request, 123)
            assert(not ok_req and type(err_req) == "string")
            local ok_ws, err_ws = pcall(WebSocket.connect, 123)
            assert(not ok_ws and type(err_ws) == "string")
            local ok_dec, err_dec = pcall(decompile, {})
            assert(not ok_dec and type(err_dec) == "string")

            local renv = getrenv()
            for _, forbidden in ipairs({
                "request", "http_request", "http", "HttpGet", "httpget",
                "decompile", "WebSocket", "Websocket", "websocket", "ws",
                "queue_on_teleport", "queueonteleport", "queueontp",
                "clearteleportqueue", "clear_teleport_queue", "cleartpqueue",
                "clear_queue_on_teleport", "clearqueueonteleport", "getteleportqueue",
                "setclipboard", "toclipboard", "setrbxclipboard",
                "rconsoleprint", "consoleprint", "rprintconsole", "printconsole",
                "rconsolewarn", "consolewarn", "rconsoleinfo", "consoleinfo",
                "rconsoleerror", "rconsoleerr", "consoleerror",
                "rconsolecreate", "consolecreate", "rconsoleshow",
                "rconsolehide", "consolehide",
                "rconsoleclear", "consoleclear",
                "rconsolesettitle", "rconsolename", "consolesettitle",
                "rconsolereset", "rconsoledestroy", "consoledestroy",
                "rconsoleinput", "consoleinput", "rconsoleinputsubmit",
            }) do
                assert(renv[forbidden] == nil, "host I/O symbol leaked into getrenv: " .. forbidden)
            end

            assert(debug.info(request, "n") == "request")
            assert(debug.info(decompile, "n") == "decompile")
            assert(debug.info(WebSocket.connect, "n") == "connect")
            assert(rawequal(request, http_request) and rawequal(request, http.request))
            assert(rawequal(rconsoleinput, consoleinput))
            assert(rawequal(WebSocket.connect, WebSocket.Connect))
            assert(rawequal(HttpGet, httpget) and rawequal(HttpGet, http.HttpGet))

            local non_executor_functions = filtergc("function")
            for _, candidate in ipairs(non_executor_functions) do
                assert(not isexecutorclosure(candidate), "filtergc returned an executor closure")
                assert(debug.info(candidate, "s") ~= "=local-host-io", "inner host-io Lua wrapper leaked")
                assert(candidate ~= request and candidate ~= decompile and candidate ~= WebSocket.connect)
                assert(candidate ~= rconsoleinput and candidate ~= queue_on_teleport)
                assert(candidate ~= clearteleportqueue)
            end
            return true
        "#,
        )
        .eval()
        .unwrap();
    assert!(ok);
    host::close(&lua);
}
