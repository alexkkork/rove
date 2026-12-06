// Rove plugin SDK v1. Runs first in every plugin frame, inline and pinned by
// its hash in the frame's CSP (and in the desktop app's CSP), so keep it a
// plain script with no build step. After editing it run
// `node scripts/plugin-boot-hash.mjs --write` to update both hashes.
//
// It waits for the one init message from the Rove window (and only from
// that window), keeps the MessagePort that comes with it, exposes `rove`,
// then runs the plugin's own scripts, which the host passed in the same
// message, as blob: scripts in document order. The frame has an opaque
// origin: no cookies, no storage, no access to Rove's page. Everything the
// plugin can do goes through the port, and the Rove window checks every
// request against the permissions the user approved.
(function () {
  "use strict";
  var host = window.parent;
  var port = null;
  var nextId = 1;
  var waiting = new Map();
  var listeners = new Map();
  var skills = new Map();
  var onCard = null;
  var info = null;
  var started = false;

  function request(method, params) {
    if (!port) return Promise.reject(new Error("Rove hasn't connected this plugin yet"));
    var id = nextId++;
    return new Promise(function (resolve, reject) {
      waiting.set(id, { resolve: resolve, reject: reject });
      port.postMessage({ id: id, method: method, params: params === undefined ? null : params });
    });
  }

  function emit(name, data) {
    var set = listeners.get(name);
    if (!set) return;
    set.forEach(function (fn) {
      try { fn(data); } catch (e) { console.error(e); }
    });
  }

  function onPortMessage(e) {
    var m = e.data;
    if (!m || typeof m !== "object") return;
    if (typeof m.id === "number" && waiting.has(m.id)) {
      var w = waiting.get(m.id);
      waiting.delete(m.id);
      if (m.ok) w.resolve(m.result);
      else w.reject(new Error(String(m.error || "failed")));
      return;
    }
    if (typeof m.event !== "string") return;
    if (m.event === "skill") return runSkill(m.data);
    if (m.event === "card") {
      if (onCard) Promise.resolve().then(function () { return onCard(m.data); }).catch(function (err) { console.error(err); });
      return;
    }
    emit(m.event, m.data);
  }

  function runSkill(call) {
    var fn = call && skills.get(call.name);
    var reply = function (ok, value) {
      request("skills.reply", { call: call && call.call, ok: ok, result: ok ? value : undefined, error: ok ? undefined : value }).catch(function () {});
    };
    if (!fn) return reply(false, "This plugin has no handler for " + (call && call.name));
    Promise.resolve()
      .then(function () { return fn(call.input || {}); })
      .then(function (out) { reply(true, out === undefined ? null : out); }, function (err) { reply(false, err && err.message ? err.message : String(err)); });
  }

  function subscribe(name, fn) {
    if (!listeners.has(name)) listeners.set(name, new Set());
    var set = listeners.get(name);
    var first = set.size === 0;
    set.add(fn);
    var ready = first && (name === "clients" || name === "logs") ? request("events.subscribe", { name: name }) : Promise.resolve();
    ready.catch(function (err) { console.warn("rove: " + name + ": " + err.message); });
    return function () {
      set.delete(fn);
      if (!set.size && (name === "clients" || name === "logs")) request("events.unsubscribe", { name: name }).catch(function () {});
    };
  }

  var rove = {
    api: 1,
    get plugin() { return info && info.plugin; },
    get context() { return info && info.context; },
    get permissions() { return info ? info.permissions.slice() : []; },
    has: function (permission) { return !!info && info.permissions.indexOf(permission) >= 0; },
    on: subscribe,
    clients: {
      list: function () { return request("clients.list"); },
      run: function (clients, source, options) { return request("clients.run", { clients: clients, source: source, wait: options && options.wait }); },
      rejoin: function (client, options) { return request("clients.rejoin", { client: client, newServer: !!(options && options.newServer) }); },
      hop: function (client) { return request("clients.hop", { client: client }); },
      leave: function (client) { return request("clients.leave", { client: client }); },
    },
    logs: {
      recent: function (options) { return request("logs.recent", options || {}); },
      subscribe: function (fn) { return subscribe("logs", fn); },
    },
    chat: { read: function (client, options) { return request("chat.read", { client: client, limit: options && options.limit }); } },
    network: { stats: function (client) { return request("network.stats", { client: client }); } },
    ui: {
      toast: function (title, body, kind) { return request("ui.toast", { title: title, body: body, kind: kind }); },
      resize: function (height) { return request("ui.resize", { height: height }); },
    },
    storage: {
      get: function (key) { return request("storage.get", { key: key }); },
      set: function (key, value) { return request("storage.set", { key: key, value: value }); },
      remove: function (key) { return request("storage.remove", { key: key }); },
      keys: function () { return request("storage.keys"); },
    },
    skills: {
      handle: function (name, fn) { skills.set(String(name), fn); },
    },
    card: { onClick: function (fn) { onCard = fn; } },
  };
  Object.freeze(rove.clients); Object.freeze(rove.logs); Object.freeze(rove.chat); Object.freeze(rove.network);
  Object.freeze(rove.ui); Object.freeze(rove.storage); Object.freeze(rove.skills); Object.freeze(rove.card);
  Object.defineProperty(window, "rove", { value: Object.freeze(rove), enumerable: true });

  function runScripts(list, i) {
    if (i >= list.length) {
      emit("ready", info);
      return;
    }
    var s = document.createElement("script");
    if (list[i].module) s.type = "module";
    var url = URL.createObjectURL(new Blob([list[i].code], { type: "text/javascript" }));
    s.src = url;
    var next = function () { URL.revokeObjectURL(url); runScripts(list, i + 1); };
    s.onload = next;
    s.onerror = next;
    document.body ? document.body.appendChild(s) : document.documentElement.appendChild(s);
  }

  window.addEventListener("message", function (e) {
    // Only the Rove window may connect this frame, and only once: other
    // plugins can post to this window too, and are ignored.
    if (started || e.source !== host) return;
    var m = e.data;
    if (!m || m.type !== "rove:init" || !e.ports || !e.ports[0]) return;
    started = true;
    port = e.ports[0];
    port.onmessage = onPortMessage;
    info = { plugin: m.plugin, context: m.context, permissions: m.permissions || [] };
    listeners.set("permissions", listeners.get("permissions") || new Set());
    listeners.get("permissions").add(function (list) { if (info) info.permissions = list || []; });
    runScripts(m.scripts || [], 0);
  });
})();
