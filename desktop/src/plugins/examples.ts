// Example plugins that come with Rove (installed like any other: the same
// review screen, the same sandbox, the same permissions), and the starter
// template people copy to write their own. Each one is a plain plugin file.

const serverHop = {
  rove_plugin: 1,
  id: "server-hop",
  name: "Server hop",
  version: "1.0.0",
  author: "Rove",
  description: "A button on every client card that moves that client to another public server of the same game.",
  permissions: ["control"],
  card: { kind: "button", label: "hop server" },
  background: {
    js: `// Card button clicks arrive here with the client's id.
rove.card.onClick(async function (event) {
  try {
    var text = await rove.clients.hop(event.client);
    await rove.ui.toast("Hopping client " + event.client, text, "ok");
  } catch (e) {
    await rove.ui.toast("Couldn't hop client " + event.client, e.message).catch(function () {});
  }
});
`,
  },
};

const fpsPing = {
  rove_plugin: 1,
  id: "fps-ping",
  name: "FPS and ping",
  version: "1.0.0",
  author: "Rove",
  description: "A small panel on each client card: live ping with a graph, packets a second, and the client's frame rate on demand.",
  permissions: ["clients", "network", "execute"],
  card: {
    kind: "panel",
    label: "fps and ping",
    height: 84,
    html: `<!doctype html>
<html><head><style>
  body { padding: 2px 2px 0; }
  .row { display: grid; grid-template-columns: 1fr 1.25fr .9fr; gap: 10px; align-items: end; }
  .v { font: 600 20px/1.1 var(--mono); color: var(--text); font-variant-numeric: tabular-nums; }
  .v small { font: 400 11px var(--mono); color: var(--faint); margin-left: 3px; }
  .io { font: 500 12.5px/1.6 var(--mono); color: var(--muted); }
  .io b { color: var(--accent); font-weight: 500; }
  svg { display: block; width: 100%; height: 26px; margin-top: 8px; }
  button { padding: 3px 10px; font-size: 12px; }
</style></head>
<body>
  <div class="row">
    <div><div class="label">ping</div><div class="v" id="ping">-</div></div>
    <div><div class="label">packets/s</div><div class="io" id="io">-</div></div>
    <div><div class="label">fps</div><div class="v" id="fps"><button id="measure" title="Measures the client's frame rate for one second (runs a tiny script in it)">measure</button></div></div>
  </div>
  <svg viewBox="0 0 120 26" preserveAspectRatio="none"><polyline id="line" fill="none" stroke="var(--accent)" stroke-width="1.5" points=""/></svg>
<script>
  var id = rove.context.client;
  var pings = [];
  var $ = function (x) { return document.getElementById(x); };
  function draw() {
    if (pings.length < 2) return;
    var max = Math.max.apply(null, pings.concat([60])), min = Math.min.apply(null, pings);
    var span = Math.max(10, max - min);
    $("line").setAttribute("points", pings.map(function (p, i) {
      return (i * 120 / 29).toFixed(1) + "," + (24 - (p - min) / span * 22).toFixed(1);
    }).join(" "));
  }
  rove.on("clients", function (list) {
    var c = list.filter(function (x) { return x.id === id; })[0];
    if (!c) return;
    $("ping").innerHTML = c.ping_ms == null ? "-" : c.ping_ms + "<small>ms</small>";
    if (c.ping_ms != null) { pings.push(c.ping_ms); if (pings.length > 30) pings.shift(); draw(); }
    if (!c.running) $("measure").disabled = true;
  });
  async function traffic() {
    try {
      var s = await rove.network.stats(id);
      $("io").innerHTML = "in <b>" + Math.round(s.rates.in_pps) + "</b> out <b>" + Math.round(s.rates.out_pps) + "</b>";
    } catch (e) { $("io").textContent = /sandbox/.test(e.message) ? "sandbox" : "-"; }
  }
  traffic(); setInterval(traffic, 2000);
  if (!rove.has("execute")) $("measure").hidden = true;
  $("measure").onclick = async function () {
    var b = $("measure"); b.disabled = true; b.textContent = "...";
    try {
      var r = await rove.clients.run(id, [
        'local RunService = game:GetService("RunService")',
        "local frames, t0 = 0, os.clock()",
        "local c = RunService.Heartbeat:Connect(function() frames += 1 end)",
        "task.wait(1)",
        "c:Disconnect()",
        'print(("rove-fps %d"):format(math.floor(frames / (os.clock() - t0) + 0.5)))'
      ].join("\\n"), { wait: 2 });
      var hit = (r.output || []).map(function (l) { return /rove-fps (\\d+)/.exec(l.text); }).filter(Boolean)[0];
      $("fps").innerHTML = hit ? hit[1] + "<small>fps</small>" : '<span class="faint" style="font-size:12px">no reading</span>';
    } catch (e) {
      b.disabled = false; b.textContent = "measure";
      rove.ui.toast("Couldn't measure", e.message).catch(function () {});
    }
  };
</script>
</body></html>`,
  },
};

const autoRejoin = {
  rove_plugin: 1,
  id: "auto-rejoin",
  name: "Auto-rejoin on kick",
  version: "1.0.0",
  author: "Rove",
  description: "When a game kicks one of your clients, it goes back in: the on-join script teleports back to the game, and if the client closes anyway, Rove rejoins it (three tries per client every ten minutes).",
  permissions: ["onjoin", "clients", "control"],
  onJoin: {
    luau: `-- Auto-rejoin on kick: runs once in each client after it joins.
local GuiService = game:GetService("GuiService")
local TeleportService = game:GetService("TeleportService")
local placeId = game.PlaceId
local tries = 0

GuiService.ErrorMessageChanged:Connect(function(message)
	if message == "" or tries >= 3 then return end
	tries += 1
	print(("[auto-rejoin] kicked (%s); rejoining, try %d"):format(message, tries))
	task.wait(2 + tries * 3)
	local ok, err = pcall(TeleportService.Teleport, TeleportService, placeId)
	if not ok then warn("[auto-rejoin] teleport failed: " .. tostring(err)) end
end)
print("[auto-rejoin] watching for kicks in place " .. placeId)
`,
  },
  background: {
    js: `// If a kicked client closes instead, rejoin it with Rove.
var KICK = /kick|disconnect|lost connection|267|273|277/i;
var handled = {};
var recent = {};
rove.on("clients", function (list) {
  var now = Date.now();
  list.forEach(function (c) {
    if (c.running || c.sandbox || c.rejoining || !c.ended_at || !KICK.test(c.ended_reason || "")) return;
    var key = c.id + ":" + c.ended_at;
    if (handled[key]) return;
    handled[key] = true;
    var times = (recent[c.account || c.id] || []).filter(function (t) { return now - t < 600000; });
    if (times.length >= 3) return;
    times.push(now);
    recent[c.account || c.id] = times;
    rove.clients.rejoin(c.id).then(function (text) {
      rove.ui.toast("Rejoining after a kick", text).catch(function () {});
    }, function (e) { console.warn("auto-rejoin:", e.message); });
  });
});
`,
  },
};

const chatLogger = {
  rove_plugin: 1,
  id: "chat-logger",
  name: "Chat logger",
  version: "1.0.0",
  author: "Rove",
  description: "Keeps the in-game chat of every client in one searchable log (the last 2,000 messages), and lets Rove AI search it.",
  permissions: ["clients", "chat", "ai"],
  page: {
    title: "chat log",
    html: `<!doctype html>
<html><head><style>
  body { padding: 26px 30px; height: 100vh; display: flex; flex-direction: column; gap: 14px; }
  h1 { margin: 0; font-size: 30px; letter-spacing: -.04em; font-weight: 600; }
  h1 i { color: var(--accent); font-style: normal; }
  .sub { color: var(--faint); font-size: 12.5px; margin-top: 4px; }
  .bar { display: flex; gap: 8px; align-items: center; flex-wrap: wrap; }
  .bar input { flex: 1 1 220px; }
  .chip { padding: 4px 11px; font-size: 12px; border-radius: 999px; }
  .chip[aria-pressed="true"] { border-color: var(--accent); color: var(--accent); }
  #list { flex: 1; overflow: auto; background: var(--bg-2); border: 1px solid var(--line); border-radius: 16px; padding: 6px 0; }
  .m { display: grid; grid-template-columns: 56px 150px minmax(0, 1fr); gap: 12px; padding: 6px 16px; font-size: 13px; }
  .m:hover { background: #ffffff06; }
  .t { font: 11.5px var(--mono); color: var(--faint); padding-top: 2px; }
  .who { color: var(--accent); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .who small { display: block; color: var(--faint); font: 10.5px var(--mono); }
  .txt { color: var(--text); overflow-wrap: anywhere; }
  .empty { padding: 40px; text-align: center; color: var(--faint); }
  @media (max-width: 560px) { body { padding: 18px 14px; } .m { grid-template-columns: 44px minmax(0, 1fr); } .who { grid-column: 2; } .txt { grid-column: 2; } .t { grid-row: span 2; } }
</style></head>
<body>
  <div>
    <h1>chat log<i>.</i></h1>
    <div class="sub" id="sub">Every message your clients' accounts see, from all games, newest last.</div>
  </div>
  <div class="bar">
    <input id="q" placeholder="search messages, players or games" />
    <span id="chips"></span>
    <button id="clear">clear log</button>
  </div>
  <div id="list"><div class="empty">Waiting for chat. Clients in a game show up here.</div></div>
<script>
  var log = [], filter = null;
  var esc = function (s) { return String(s).replace(/[&<>"]/g, function (c) { return { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]; }); };
  function clock(t) { var d = new Date(t * 1000); return d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }); }
  function render() {
    var q = document.getElementById("q").value.toLowerCase();
    var rows = log.filter(function (m) {
      return (!filter || m.game === filter) && (!q || (m.from + " " + m.text + " " + m.game).toLowerCase().indexOf(q) >= 0);
    }).slice(-400);
    var games = {};
    log.forEach(function (m) { games[m.game] = (games[m.game] || 0) + 1; });
    document.getElementById("chips").innerHTML = Object.keys(games).map(function (g) {
      return '<button class="chip" aria-pressed="' + (filter === g) + '" data-g="' + esc(g) + '">' + esc(g) + " " + games[g] + "</button>";
    }).join(" ");
    var n = Object.keys(games).length;
    document.getElementById("sub").textContent = log.length + (log.length === 1 ? " message" : " messages") + " kept from " + n + (n === 1 ? " game." : " games.");
    var list = document.getElementById("list");
    var pinned = list.scrollHeight - list.scrollTop - list.clientHeight < 40;
    list.innerHTML = rows.length ? rows.map(function (m) {
      return '<div class="m"><span class="t">' + clock(m.time) + '</span><span class="who">' + esc(m.from) + "<small>" + esc(m.game) + '</small></span><span class="txt">' + esc(m.text) + "</span></div>";
    }).join("") : '<div class="empty">' + (log.length ? "No messages match." : "Waiting for chat. Clients in a game show up here.") + "</div>";
    if (pinned) list.scrollTop = list.scrollHeight;
  }
  document.getElementById("chips").onclick = function (e) {
    var g = e.target.getAttribute && e.target.getAttribute("data-g");
    if (g == null) return;
    filter = filter === g ? null : g; render();
  };
  document.getElementById("q").oninput = render;
  document.getElementById("clear").onclick = async function () { await rove.storage.set("log", []); log = []; render(); };
  async function load() { log = (await rove.storage.get("log")) || []; render(); }
  load(); setInterval(load, 3000);
</script>
</body></html>`,
  },
  background: {
    js: `// Collects chat from every client in a game into rove.storage ("log").
var MAX = 2000;
var clients = [];
rove.on("clients", function (list) { clients = list; });
async function collect() {
  var log = (await rove.storage.get("log")) || [];
  var seen = {};
  log.forEach(function (m) { seen[m.key] = true; });
  var added = 0;
  for (var i = 0; i < clients.length; i++) {
    var c = clients[i];
    if (!c.running || c.sandbox || !c.place_id) continue;
    var messages;
    try { messages = await rove.chat.read(c.id, { limit: 200 }); } catch (e) { continue; }
    messages.forEach(function (m) {
      var key = m.id || [m.time, m.from, m.text].join("|");
      if (seen[key]) return;
      seen[key] = true;
      log.push({ key: key, time: m.time, from: m.display_name || m.from || "?", text: m.text, game: c.game || "place " + c.place_id, client: c.id });
      added++;
    });
  }
  if (!added) return;
  log.sort(function (a, b) { return a.time - b.time; });
  await rove.storage.set("log", log.slice(-MAX));
}
setInterval(function () { collect().catch(function (e) { console.warn(e); }); }, 4000);
collect().catch(function () {});

// A Rove AI skill: search the kept chat.
rove.skills.handle("search_chat", async function (input) {
  var q = String(input.query || "").toLowerCase();
  var log = (await rove.storage.get("log")) || [];
  var hits = log.filter(function (m) { return !q || (m.from + " " + m.text).toLowerCase().indexOf(q) >= 0; }).slice(-(input.limit || 30));
  return { matches: hits.length, messages: hits.map(function (m) { return { at: new Date(m.time * 1000).toISOString(), game: m.game, from: m.from, text: m.text }; }) };
});
`,
  },
  skills: [
    {
      name: "search_chat",
      description: "Search the chat log the Chat logger plugin keeps (messages every client saw, in all games, the last 2,000). Returns matching messages oldest first with time, game and sender. An empty query returns the latest messages.",
      input_schema: {
        type: "object",
        properties: {
          query: { type: "string", maxLength: 100, description: "Text to find in the sender's name or the message" },
          limit: { type: "integer", minimum: 1, maximum: 100, description: "Most messages to return (default 30)" },
        },
      },
    },
  ],
};

/** The template from the docs: a page that lists clients, plus a Rove AI skill. */
export const STARTER = {
  rove_plugin: 1,
  id: "my-first-plugin",
  name: "My first plugin",
  version: "0.1.0",
  author: "you",
  description: "A page that lists your clients, and a Rove AI skill that counts them.",
  permissions: ["clients", "ai"],
  page: {
    title: "my plugin",
    html: `<!doctype html>
<html><head><style>
  body { padding: 28px; }
  li { font-family: var(--mono); color: var(--muted); }
</style></head>
<body>
  <h1>hello from a plugin<span class="accent">.</span></h1>
  <p class="muted">Your running clients:</p>
  <ul id="clients"></ul>
  <button class="primary" id="hello">say hello</button>
<script>
  rove.on("clients", function (list) {
    document.getElementById("clients").innerHTML = list.filter(function (c) { return c.running; }).map(function (c) {
      var li = document.createElement("li");
      li.textContent = "#" + c.id + " " + (c.account || "sandbox") + " in " + (c.game || "nothing yet");
      return li.outerHTML;
    }).join("") || "<li>none</li>";
  });
  document.getElementById("hello").onclick = function () { rove.ui.toast("Hello", "This toast came from your plugin."); };
</script>
</body></html>`,
  },
  background: {
    js: `rove.skills.handle("count_clients", async function () {
  var list = await rove.clients.list();
  return { running: list.filter(function (c) { return c.running; }).length, total: list.length };
});
`,
  },
  skills: [
    { name: "count_clients", description: "Counts the user's running Rove clients.", input_schema: { type: "object", properties: {} } },
  ],
};

export const EXAMPLES: { id: string; blurb: string; kind: string; manifest: Record<string, unknown> }[] = [
  { id: "server-hop", kind: "card button", blurb: "Move a client to another server from its card.", manifest: serverHop },
  { id: "fps-ping", kind: "card panel", blurb: "Ping, traffic and frame rate on each client card.", manifest: fpsPing },
  { id: "auto-rejoin", kind: "on-join script", blurb: "Go back in when a game kicks a client.", manifest: autoRejoin },
  { id: "chat-logger", kind: "page + AI skill", blurb: "One searchable log of every client's chat.", manifest: chatLogger },
];
