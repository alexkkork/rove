// Rove 3D view demo: plays a recorded scene stream (.jsonl: a synthetic
// fixture, a generated city, or a local file) or pulls a live client's stream
// from a rove-web you run. Real recordings are only opened from a local file:
// they hold other players' names and never ship with the page.
//
// Query parameters (for links and tests): fixture=<path|synthetic:NAME>,
// quality=auto|low|medium|high, backend=auto|webgpu|webgl2, camera=follow|orbit|fly|game,
// t=<seconds to start at>, paused=1, speed=<x>, clean=1 (no toolbars),
// live=<rove-web URL>&session=<id>&instance=<client id> (starts the live panel).

import init, { Viewer, synthetic } from "./pkg/rove_render.js";

const $ = (id) => document.getElementById(id);
const params = new URLSearchParams(location.search);
const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const state = {
  viewer: null,
  canvas: null,
  rec: null,
  source: "",
  clock: 0,
  next: 0,
  playing: params.get("paused") !== "1",
  speed: Number(params.get("speed")) || 1,
  last: null,
  live: null,
  picked: null,
  perf: { cpu: [], interval: [], frames: 0 },
};

function b64(text) {
  const bin = atob(text);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

function message(text) {
  const el = $("message");
  el.textContent = text || "";
  el.hidden = !text;
}

// ---------------------------------------------------------------- recordings

function parseRecording(text) {
  const events = [];
  let meta = {};
  for (const line of text.split("\n")) {
    const s = line.trim();
    if (!s) continue;
    let o;
    try {
      o = JSON.parse(s);
    } catch {
      continue;
    }
    const t = Number(o.t) || 0;
    if (o.kind === "meta") meta = o;
    else if (o.kind === "frame" && typeof o.frame === "string") events.push({ t, kind: "frame", bytes: b64(o.frame) });
    else if (o.kind === "mesh" && typeof o.mesh === "string") events.push({ t, kind: "mesh", id: Number(o.id), bytes: b64(o.mesh) });
    else if (o.kind === "mesh_failed") events.push({ t, kind: "failed", id: Number(o.id) });
    else if (o.kind === "end") events.push({ t, kind: "end" });
  }
  events.sort((a, b) => a.t - b.t);
  const duration = events.length ? events[events.length - 1].t : 0;
  if (!events.some((e) => e.kind === "frame")) throw new Error("That file has no scene frames");
  return { meta, events, duration };
}

function applyUntil(t) {
  const rec = state.rec;
  const v = state.viewer;
  while (state.next < rec.events.length && rec.events[state.next].t <= t) {
    const e = rec.events[state.next++];
    try {
      if (e.kind === "frame") v.apply_frame(e.bytes);
      else if (e.kind === "mesh") v.add_mesh(e.id, e.bytes);
      else if (e.kind === "failed") v.mesh_failed(e.id);
    } catch (err) {
      console.warn("rove demo:", err);
    }
  }
}

function seek(seconds) {
  if (!state.rec) return;
  const t = clamp(seconds * 1000, 0, state.rec.duration);
  // Going back starts over: the first frame resets the view.
  if (t < state.clock || state.next === 0) state.next = 0;
  state.clock = t;
  applyUntil(t);
  showTime();
}

function showTime() {
  const d = state.rec ? state.rec.duration : 0;
  $("time").textContent = `${(state.clock / 1000).toFixed(1)} / ${(d / 1000).toFixed(1)} s`;
  if (document.activeElement !== $("seek")) $("seek").value = d ? Math.round((state.clock / d) * 1000) : 0;
}

function loadText(text, label) {
  stopLive();
  state.rec = parseRecording(text);
  state.source = label;
  state.next = 0;
  state.clock = 0;
  applyUntil(0);
  showTime();
  const m = state.rec.meta;
  $("picked").textContent = m.place_id ? `Place ${m.place_id}${m.lightweight ? " (lightweight client: meshes are boxes)" : ""}` : "";
  return state.rec;
}

async function loadSource(value) {
  let text;
  if (value.startsWith("synthetic:")) {
    const name = value.slice("synthetic:".length);
    const city = /^city(\d+)?$/.exec(name);
    text = city ? synthetic("city", city[1] ? Number(city[1]) : 6000) : synthetic(name);
  } else {
    const r = await fetch(value);
    if (!r.ok) throw new Error(`${value}: HTTP ${r.status}`);
    text = await r.text();
  }
  return loadText(text, value);
}

// ---------------------------------------------------------------- live

async function rpc(live, cmd, args) {
  const r = await fetch(`${live.base}/api/rpc/${cmd}`, {
    method: "POST",
    headers: { "content-type": "application/json", "x-rove-session": live.session },
    body: JSON.stringify(args),
  });
  let reply;
  try {
    reply = await r.json();
  } catch {
    throw new Error(`${cmd}: HTTP ${r.status}`);
  }
  if (!reply.ok) throw new Error(typeof reply.error === "string" ? reply.error : `${cmd} failed`);
  return reply.data;
}

function liveStatus(text) {
  $("live-status").textContent = text;
}

function fetchMeshes(live) {
  for (const id of state.viewer.missing_meshes()) {
    if (live.inflight.size >= 4) break;
    if (live.inflight.has(id) || (live.retryAt.get(id) || 0) > performance.now()) continue;
    live.inflight.add(id);
    rpc(live, "scene_asset", { instance: live.instance, kind: "mesh", id })
      .then((a) => {
        if (a.state === "ready") state.viewer.add_mesh(id, b64(a.mesh));
        else if (a.state === "pending") live.retryAt.set(id, performance.now() + (a.retry_ms || 1000));
        else state.viewer.mesh_failed(id);
      })
      .catch(() => live.retryAt.set(id, performance.now() + 5000))
      .finally(() => live.inflight.delete(id));
  }
}

function followFocus(live) {
  const mode = state.viewer.camera();
  const now = performance.now();
  if (mode === "fly" && now - live.lastFocus > 250) {
    live.lastFocus = now;
    live.flying = true;
    rpc(live, "scene_focus", { instance: live.instance, sub: live.sub, focus: { position: Array.from(state.viewer.focus_point()) } }).catch(() => {});
  } else if (mode !== "fly" && live.flying) {
    live.flying = false;
    rpc(live, "scene_focus", { instance: live.instance, sub: live.sub, focus: "character" }).catch(() => {});
  }
}

async function runLive(live) {
  while (!live.stop) {
    try {
      if (!live.sub) {
        const s = await rpc(live, "scene_subscribe", { instance: live.instance, radius: Number($("live-radius").value) || 384 });
        if (s.format !== 1) throw new Error("Update Rove: this page's renderer is older than the server");
        live.sub = s.sub;
        live.ack = 0;
      }
      const d = await rpc(live, "scene_pull", { instance: live.instance, sub: live.sub, ack: live.ack });
      if (d.throttled) {
        await sleep(d.retry_ms || 500);
        continue;
      }
      const bytes = b64(d.frame);
      state.viewer.apply_frame(bytes);
      live.ack = d.cursor;
      live.pulls += 1;
      live.bytes += bytes.length;
      const s = d.stats || {};
      liveStatus(
        `pulls ${live.pulls}, ${(live.bytes / 1024).toFixed(0)} KB\n` +
          `showing ${s.in_view ?? "?"} of ${s.total_parts ?? "?"} parts within ${Number($("live-radius").value) || 384} studs` +
          (s.lightweight ? "\nMeshes need a normal (not lightweight) client" : ""),
      );
      fetchMeshes(live);
      followFocus(live);
      if (!d.more) await sleep(document.hidden ? 1000 : 100);
    } catch (err) {
      const text = String(err && err.message ? err.message : err);
      liveStatus(text);
      if (/expired|another server|reload/i.test(text)) {
        live.sub = null;
        continue;
      }
      // A failed pull is retried with the same ack: the worker resends what was lost.
      await sleep(1000);
    }
  }
  if (live.sub) rpc(live, "scene_unsubscribe", { instance: live.instance, sub: live.sub }).catch(() => {});
}

function startLive() {
  stopLive();
  // rove-web's client ids are numbers ("Pick a client to view" for a string).
  const instance = $("live-instance").value.trim();
  const live = {
    base: $("live-url").value.trim().replace(/\/+$/, ""),
    session: $("live-session").value.trim(),
    instance: /^\d+$/.test(instance) ? Number(instance) : instance,
    sub: null,
    ack: 0,
    stop: false,
    inflight: new Set(),
    retryAt: new Map(),
    lastFocus: 0,
    flying: false,
    pulls: 0,
    bytes: 0,
  };
  if (!live.base || !live.session || !live.instance) {
    liveStatus("Fill in the URL, the session id and the client id");
    return;
  }
  state.rec = null;
  state.live = live;
  const opt = $("file-option");
  opt.textContent = `Live: client ${live.instance}`;
  opt.hidden = false;
  $("fixture").value = "";
  $("time").textContent = "live";
  $("live-start").disabled = true;
  $("live-stop").disabled = false;
  liveStatus("Subscribing...");
  runLive(live);
}

function stopLive() {
  if (!state.live) return;
  state.live.stop = true;
  state.live = null;
  $("live-start").disabled = false;
  $("live-stop").disabled = true;
}

// ---------------------------------------------------------------- input and drawing

const tags = new Map();

function updateLabels() {
  const layer = $("labels");
  const seen = new Set();
  for (const l of state.viewer.labels()) {
    if (!l.visible) continue;
    seen.add(l.id);
    let el = tags.get(l.id);
    if (!el) {
      el = document.createElement("div");
      el.className = "tag";
      el.append(document.createElement("span"), document.createElement("span"));
      el.lastChild.className = "hp";
      layer.append(el);
      tags.set(l.id, el);
    }
    el.classList.toggle("local", l.local);
    el.firstChild.textContent = l.display_name || l.name;
    el.lastChild.style.width = `${clamp(l.health / (l.max_health || 100), 0, 1) * 100}%`;
    el.style.left = `${l.x}px`;
    el.style.top = `${l.y}px`;
    el.style.opacity = l.distance > 120 ? "0.6" : "1";
  }
  for (const [id, el] of tags) {
    if (!seen.has(id)) {
      el.remove();
      tags.delete(id);
    }
  }
}

function showStats() {
  const s = state.viewer.stats();
  if (!s) return;
  const p = perf();
  $("stats").textContent =
    `${s.backend} · ${s.quality}${s.msaa > 1 ? " · msaa " + s.msaa + "x" : ""}${s.shadow_map ? " · shadows " + s.shadow_map : ""} · ` +
    `${p.fps.toFixed(0)} fps · ${p.cpu_ms_avg.toFixed(2)} ms cpu · ${s.width}x${s.height} · ` +
    `parts ${s.drawn}/${s.parts} · ${s.draw_calls} draws · ${(s.triangles / 1000).toFixed(0)}k tris · meshes ${s.meshes}` +
    (s.meshes_missing ? ` (${s.meshes_missing} waiting)` : "");
  for (const b of document.querySelectorAll("#cameras .button")) b.classList.toggle("active", b.dataset.camera === s.camera);
  $("play").textContent = state.playing ? "Pause" : "Play";
}

function perf() {
  const avg = (a) => (a.length ? a.reduce((x, y) => x + y, 0) / a.length : 0);
  const p95 = (a) => (a.length ? [...a].sort((x, y) => x - y)[Math.min(a.length - 1, Math.floor(a.length * 0.95))] : 0);
  const interval = avg(state.perf.interval);
  return {
    frames: state.perf.frames,
    fps: interval ? 1000 / interval : 0,
    interval_ms_avg: interval,
    interval_ms_p95: p95(state.perf.interval),
    cpu_ms_avg: avg(state.perf.cpu),
    cpu_ms_p95: p95(state.perf.cpu),
  };
}

function record(list, v) {
  list.push(v);
  if (list.length > 600) list.shift();
}

function tick(now) {
  if (state.rec && state.playing && !state.live) {
    const dt = state.last == null ? 0 : Math.min(now - state.last, 250);
    state.clock += dt * state.speed;
    if (state.clock > state.rec.duration) {
      state.clock = 0;
      state.next = 0;
    }
    applyUntil(state.clock);
    showTime();
  }
  if (state.last != null) record(state.perf.interval, now - state.last);
  state.last = now;
  const started = performance.now();
  state.viewer.frame(now);
  record(state.perf.cpu, performance.now() - started);
  state.perf.frames += 1;
  updateLabels();
  requestAnimationFrame(tick);
}

function wireInput(canvas) {
  let drag = null;
  const send = (kind, e, extra = {}) => {
    const r = canvas.getBoundingClientRect();
    state.viewer.pointer({ kind, x: e.clientX - r.left, y: e.clientY - r.top, dx: e.movementX || 0, dy: e.movementY || 0, buttons: e.buttons, wheel: 0, ...extra });
  };
  canvas.addEventListener("pointerdown", (e) => {
    canvas.focus();
    canvas.setPointerCapture(e.pointerId);
    drag = { moved: 0, button: e.button };
    send("down", e);
  });
  canvas.addEventListener("pointermove", (e) => {
    if (drag) drag.moved += Math.abs(e.movementX || 0) + Math.abs(e.movementY || 0);
    send("move", e);
  });
  canvas.addEventListener("pointerup", (e) => {
    send("up", e);
    if (drag && drag.moved < 5 && drag.button === 0) {
      const r = canvas.getBoundingClientRect();
      const id = state.viewer.pick(e.clientX - r.left, e.clientY - r.top);
      state.viewer.select(id);
      state.picked = id;
      $("picked").textContent = id ? `Picked instance ${id}` : "";
    }
    drag = null;
  });
  canvas.addEventListener("wheel", (e) => {
    e.preventDefault();
    send("wheel", e, { wheel: e.deltaY * (e.deltaMode === 1 ? 33 : e.deltaMode === 2 ? 400 : 1) });
  }, { passive: false });
  canvas.addEventListener("contextmenu", (e) => e.preventDefault());
  const flyKeys = new Set(["KeyW", "KeyA", "KeyS", "KeyD", "KeyQ", "KeyE", "Space", "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight"]);
  const held = new Set();
  canvas.addEventListener("keydown", (e) => {
    if (flyKeys.has(e.code)) e.preventDefault();
    if (e.repeat) return;
    held.add(e.code);
    state.viewer.key(e.code, true);
  });
  canvas.addEventListener("keyup", (e) => {
    held.delete(e.code);
    state.viewer.key(e.code, false);
  });
  canvas.addEventListener("blur", () => {
    for (const code of held) state.viewer.key(code, false);
    held.clear();
  });
  const resize = () => {
    const r = canvas.getBoundingClientRect();
    state.viewer.resize(r.width, r.height, window.devicePixelRatio || 1);
  };
  new ResizeObserver(resize).observe($("stage"));
  resize();
}

async function createViewer(quality, backend) {
  const canvas = $("view");
  try {
    return { viewer: await Viewer.create(canvas, { quality, backend }), canvas };
  } catch (err) {
    if (backend === "webgl2") throw err;
    // A canvas that tried WebGPU can't give WebGL2: try again on a fresh one.
    console.warn("rove demo: WebGPU didn't start, trying WebGL2:", err);
    const fresh = canvas.cloneNode(false);
    canvas.replaceWith(fresh);
    return { viewer: await Viewer.create(fresh, { quality, backend: "webgl2" }), canvas: fresh };
  }
}

function wireControls() {
  $("fixture").addEventListener("change", (e) => {
    if (e.target.value) loadSource(e.target.value).catch((err) => message(String(err.message || err)));
  });
  $("file").addEventListener("change", async (e) => {
    const file = e.target.files && e.target.files[0];
    if (!file) return;
    try {
      loadText(await file.text(), file.name);
      const opt = $("file-option");
      opt.textContent = `Local file: ${file.name}`;
      opt.hidden = false;
      $("fixture").value = "";
      message("");
    } catch (err) {
      message(String(err.message || err));
    }
  });
  $("stage").addEventListener("dragover", (e) => e.preventDefault());
  $("stage").addEventListener("drop", async (e) => {
    e.preventDefault();
    const file = e.dataTransfer.files && e.dataTransfer.files[0];
    if (file) loadText(await file.text(), file.name);
  });
  $("play").addEventListener("click", () => {
    state.playing = !state.playing;
    showStats();
  });
  $("seek").addEventListener("input", (e) => {
    if (state.rec) seek(((Number(e.target.value) / 1000) * state.rec.duration) / 1000);
  });
  $("speed").value = String(state.speed);
  $("speed").addEventListener("change", (e) => (state.speed = Number(e.target.value) || 1));
  for (const b of document.querySelectorAll("#cameras .button")) b.addEventListener("click", () => state.viewer.set_camera(b.dataset.camera));
  $("quality").addEventListener("change", (e) => state.viewer.set_quality(e.target.value));
  $("live-toggle").addEventListener("click", () => {
    $("live").hidden = !$("live").hidden;
    $("live-toggle").classList.toggle("active", !$("live").hidden);
  });
  $("live-start").addEventListener("click", startLive);
  $("live-stop").addEventListener("click", stopLive);
}

async function main() {
  if (params.get("clean") === "1") document.body.classList.add("clean");
  await init();
  const quality = params.get("quality") || "auto";
  const backend = params.get("backend") || "auto";
  $("quality").value = quality;
  try {
    const made = await createViewer(quality, backend);
    state.viewer = made.viewer;
    state.canvas = made.canvas;
  } catch (err) {
    message(String(err && err.message ? err.message : err));
    throw err;
  }
  wireInput(state.canvas);
  wireControls();
  if (params.get("camera")) state.viewer.set_camera(params.get("camera"));
  const source = params.get("fixture") || $("fixture").value;
  if (!params.get("live")) {
    try {
      await loadSource(source);
      if ([...$("fixture").options].some((o) => o.value === source)) $("fixture").value = source;
      if (params.get("t")) seek(Number(params.get("t")));
    } catch (err) {
      message(String(err.message || err));
    }
  } else {
    $("live").hidden = false;
    $("live-url").value = params.get("live");
    $("live-session").value = params.get("session") || "";
    $("live-instance").value = params.get("instance") || "";
    startLive();
  }
  setInterval(showStats, 500);
  requestAnimationFrame(tick);
}

const ready = main();

// For scripts and tests (Playwright reads these).
window.roveDemo = {
  ready,
  get viewer() {
    return state.viewer;
  },
  state,
  seek,
  loadText,
  loadSource,
  play() {
    state.playing = true;
  },
  pause() {
    state.playing = false;
  },
  perf,
  resetPerf() {
    state.perf = { cpu: [], interval: [], frames: 0 };
  },
};
