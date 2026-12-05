// Browser preview only: fake traffic for the Network page (net_* commands).
// Each client gets a small simulation that advances whenever it is asked.
import type { NetBlockCategory, NetCategory, NetControls, NetDir, NetIgnoreCategory, NetPacket, NetRemoteCall, NetStats } from "./types";

const MAX_LOG = 5000;
const MAX_SPY = 2000;

interface Sim {
  t0: number;
  last: number;
  seq: number;
  spySeq: number;
  log: boolean;
  spy: boolean;
  packets: NetPacket[];
  calls: NetRemoteCall[];
  types: Map<string, { dir: NetDir; id: number; name: string; category: NetCategory; packets: number; bytes: number }>;
  recent: { at: number; dir: NetDir; bytes: number }[];
  controls: NetControls;
  holdUntil: number;
  nextRequest: number;
}

const sims = new Map<number, Sim>();

const offControls = (): NetControls => ({
  freeze: false,
  block: { movement: false, physics: false, animation: false, chat: false, remotes: false, touches: false },
  block_remotes: [],
  hold: { active: false, remaining_ms: 0, delay_ms: 0, queued: 0, queued_bytes: 0 },
  ignore: { other_physics: false, other_animation: false },
  counters: { blocked: 0, held: 0, released: 0, ignored: 0, dropped: 0 },
});

function sim(id: number, since: number): Sim {
  let s = sims.get(id);
  if (!s) {
    const now = Date.now();
    s = { t0: since, last: now - 2000, seq: 0, spySeq: 0, log: false, spy: false, packets: [], calls: [], types: new Map(), recent: [], controls: offControls(), holdUntil: 0, nextRequest: 1 };
    // A believable history for the counters.
    const age = Math.max(10, (now - since) / 1000);
    const base: [NetDir, number, string, NetCategory, number, number][] = [
      ["in", 131, "ID_DATA", "replication", 18, 420], ["in", 133, "ID_PHYSICS", "physics", 22, 160], ["in", 161, "ID_INSTANCE_STATE", "physics", 10, 300],
      ["in", 131, "ID_DATA", "replication", 0, 0], ["in", 27, "ID_TIMESTAMP", "connection", 2, 26], ["out", 133, "ID_PHYSICS", "movement", 30, 64],
      ["out", 131, "ID_DATA", "replication", 3, 48], ["out", 132, "ID_MARKER", "connection", 1, 5], ["in", 6, "time sync", "connection", 1, 24],
    ];
    for (const [dir, tid, name, category, pps, size] of base) {
      if (!pps) continue;
      count(s, dir, tid, name, category, Math.round(pps * age), Math.round(pps * age * size));
    }
    sims.set(id, s);
  }
  return s;
}

function count(s: Sim, dir: NetDir, id: number, name: string, category: NetCategory, packets = 1, bytes = 0) {
  const key = `${dir}:${id}:${category}`;
  const t = s.types.get(key) ?? { dir, id, name, category, packets: 0, bytes: 0 };
  t.packets += packets;
  t.bytes += bytes;
  s.types.set(key, t);
}

const pick = <T,>(list: T[]) => list[Math.floor(Math.random() * list.length)];
const r1 = (n: number) => Math.round(n * 10) / 10;
const PLAYERS = ["Builderman", "kite_runner07", "Lantern", "orbitfox", "quillstack"];
const PARTS = ["Workspace.Map.Lava", "Workspace.Map.Island.Rock", "Workspace.Structure.Plank", "Workspace.SpawnLocation", "Workspace.Map[\"Disaster Zone\"].Cloud"];

const DATA_ITEMS = () => [
  () => `Property ${pick(PARTS)}.Position ← (${r1(Math.random() * 80 - 40)}, ${r1(Math.random() * 30)}, ${r1(Math.random() * 80 - 40)})`,
  () => `Property ${pick(PARTS)}.Transparency ← ${r1(Math.random())}`,
  () => `Property Workspace.${pick(PLAYERS)}.Humanoid.Health ← ${Math.round(Math.random() * 100)}`,
  () => `Instance added Players.${pick(PLAYERS)}`,
  () => `Instance added Workspace.Map.Debris.Part (Part)`,
  () => `Instance removed Workspace.Map.Debris.Part`,
  () => `Property ReplicatedStorage.Status.Value ← "Intermission ${Math.ceil(Math.random() * 20)}"`,
  () => `RemoteEvent ReplicatedStorage.Remotes.Notify fired: {"Survived", ${Math.ceil(Math.random() * 9)}}`,
];

function record(s: Sim, now: number, p: Omit<NetPacket, "seq" | "t">) {
  count(s, p.dir, p.id, p.name, p.category, 1, p.size);
  s.recent.push({ at: now, dir: p.dir, bytes: p.size });
  if (!s.log) return;
  s.packets.push({ ...p, seq: ++s.seq, t: now - s.t0 });
  if (s.packets.length > MAX_LOG) s.packets.splice(0, s.packets.length - MAX_LOG);
}

function spyCall(s: Sim, now: number, c: Omit<NetRemoteCall, "seq" | "t">) {
  if (!s.spy) return;
  s.calls.push({ ...c, seq: ++s.spySeq, t: now - s.t0 });
  if (s.calls.length > MAX_SPY) s.calls.splice(0, s.calls.length - MAX_SPY);
}

function blocked(s: Sim, cat: NetBlockCategory | null, path?: string) {
  const c = s.controls;
  if (cat === "movement" && c.freeze) return true;
  if (cat && c.block[cat]) return true;
  return !!path && c.block_remotes.includes(path);
}

function out(s: Sim, now: number, cat: NetBlockCategory | null, p: Omit<NetPacket, "seq" | "t" | "dir" | "action">) {
  const c = s.controls;
  if (blocked(s, cat)) {
    c.counters.blocked++;
    record(s, now, { ...p, dir: "out", action: "blocked" });
    return;
  }
  if (cat && (c.hold.active || c.hold.delay_ms > 0)) {
    c.counters.held++;
    c.hold.queued++;
    c.hold.queued_bytes += p.size;
    record(s, now, { ...p, dir: "out", action: "held" });
    return;
  }
  record(s, now, { ...p, dir: "out" });
}

function inbound(s: Sim, now: number, ignore: NetIgnoreCategory | null, p: Omit<NetPacket, "seq" | "t" | "dir" | "action">) {
  if (ignore && s.controls.ignore[ignore]) {
    s.controls.counters.ignored++;
    record(s, now, { ...p, dir: "in", action: "ignored" });
    return;
  }
  record(s, now, { ...p, dir: "in" });
}

function step(s: Sim, now: number) {
  const c = s.controls;
  // Hold ends: everything queued goes out in order.
  if (c.hold.active && now >= s.holdUntil) release(s);
  if (c.hold.active) c.hold.remaining_ms = Math.max(0, s.holdUntil - now);
  // Lag: what was delayed trickles out.
  if (!c.hold.active && c.hold.delay_ms > 0 && c.hold.queued > 0) {
    const n = Math.min(c.hold.queued, Math.ceil(c.hold.queued / 3));
    c.counters.released += n;
    c.hold.queued_bytes = Math.round(c.hold.queued_bytes * (1 - n / c.hold.queued));
    c.hold.queued -= n;
  }
  const from = Math.max(s.last, now - 3000);
  const ticks = Math.floor((now - from) / 50);
  if (ticks <= 0) return;
  s.last = from + ticks * 50;
  const items = DATA_ITEMS();
  for (let k = 0; k < ticks; k++) {
    const at = from + k * 50;
    // movement: ~20/s out
    out(s, at, "movement", { id: 133, name: "ID_PHYSICS", category: "movement", size: 58 + Math.floor(Math.random() * 12), summary: `Character movement update (root at ${r1(12 + Math.sin(at / 900) * 8)}, 3.0, ${r1(-4 + Math.cos(at / 900) * 8)})` });
    // other players' physics: ~20/s in
    inbound(s, at, "other_physics", { id: 133, name: "ID_PHYSICS", category: "physics", size: 90 + Math.floor(Math.random() * 120), summary: `Physics/movement update (${2 + Math.floor(Math.random() * 5)} parts)` });
    if (Math.random() < 0.35) {
      const n = 1 + Math.floor(Math.random() * 4);
      const list = Array.from({ length: n }, () => pick(items)());
      inbound(s, at, null, { id: 131, name: "ID_DATA", category: "replication", size: 30 + n * 28, summary: list[0] + (n > 1 ? ` (+${n - 1} more)` : ""), items: n > 1 ? list : undefined });
    }
    if (Math.random() < 0.1) inbound(s, at, "other_animation", { id: 131, name: "ID_DATA", category: "animation", size: 74, summary: `Animation Workspace.${pick(PLAYERS)}.Humanoid.Animator track ${pick(["Run", "Idle", "Jump", "Fall"])} playing` });
    if (Math.random() < 0.08) inbound(s, at, null, { id: 161, name: "ID_INSTANCE_STATE", category: "physics", size: 240 + Math.floor(Math.random() * 200), summary: `Instance state (${4 + Math.floor(Math.random() * 30)} parts, step ${Math.floor(at / 16)})` });
    if (k % 40 === 0) {
      inbound(s, at, null, { id: 27, name: "ID_TIMESTAMP", category: "connection", size: 26, summary: "Ping from the server" });
      record(s, at, { dir: "out", id: 27, name: "ID_TIMESTAMP", category: "connection", size: 26, summary: "Ping reply" });
      record(s, at, { dir: "in", id: 6, name: "time sync", category: "connection", size: 24, summary: "Clock sync" });
    }
    if (k % 25 === 7) record(s, at, { dir: "out", id: 132, name: "ID_MARKER", category: "connection", size: 5, summary: "Acknowledged replication marker" });
    if (Math.random() < 0.03) out(s, at, "animation", { id: 131, name: "ID_DATA", category: "animation", size: 64, summary: "Animator.OnCombinedUpdate: Run playing (weight 1, speed 1)" });
    if (Math.random() < 0.012) out(s, at, "chat", { id: 131, name: "ID_DATA", category: "chat", size: 52, summary: 'Chat TextChannels.RBXGeneral: "anyone up for a round?"' });
    // remote calls
    if (Math.random() < 0.04) {
      const path = pick(["ReplicatedStorage.Events.Buy", "ReplicatedStorage.Remotes.Vote", "ReplicatedStorage.Events.Equip"]);
      const args = path.endsWith("Buy") ? ["1", '"Sword"'] : path.endsWith("Vote") ? [`"${pick(["Tornado", "Flood", "Meteor"])}"`] : ['"Sword"', "true"];
      const isBlocked = blocked(s, "remotes", path);
      if (isBlocked) c.counters.blocked++;
      record(s, at, { dir: "out", id: 131, name: "ID_DATA", category: "remotes", size: 40 + args.join("").length, summary: `RemoteEvent ${path} fired: {${args.join(", ")}}`, action: isBlocked ? "blocked" : undefined });
      spyCall(s, at, { dir: "out", kind: "FireServer", class: "RemoteEvent", path, args, script: pick(["Players.LocalPlayer.PlayerGui.Shop.LocalScript", "Players.LocalPlayer.PlayerScripts.Client", "executor"]), blocked: isBlocked || undefined });
    }
    if (Math.random() < 0.03) {
      const path = "ReplicatedStorage.Remotes.Notify";
      const args = ['"Survived"', String(1 + Math.floor(Math.random() * 9))];
      spyCall(s, at, { dir: "in", kind: "OnClientEvent", class: "RemoteEvent", path, args });
    }
    if (Math.random() < 0.015) {
      const path = "ReplicatedStorage.Functions.GetInventory";
      const request_id = s.nextRequest++;
      const isBlocked = blocked(s, "remotes", path);
      spyCall(s, at, { dir: "out", kind: "InvokeServer", class: "RemoteFunction", path, args: ['"weapons"'], script: "Players.LocalPlayer.PlayerGui.Inventory.Controller", request_id, blocked: isBlocked || undefined });
      if (!isBlocked) spyCall(s, at + 80, { dir: "in", kind: "Return", class: "RemoteFunction", path, args: ['{"Sword", "Bow", "Slingshot"}'], request_id });
      else spyCall(s, at, { dir: "in", kind: "Error", class: "RemoteFunction", path, args: ['"InvokeServer was blocked by Rove\'s network controls"'], request_id });
    }
    if (Math.random() < 0.006) spyCall(s, at, { dir: "out", kind: "FireServer", class: "UnreliableRemoteEvent", path: "ReplicatedStorage.Events.Look", args: ["Vector3.new(0.2, -0.1, 0.97)"], script: "Players.LocalPlayer.Character.Head.LookScript" });
  }
  const cutoff = now - 2000;
  while (s.recent.length && s.recent[0].at < cutoff) s.recent.shift();
}

function release(s: Sim) {
  const c = s.controls;
  c.counters.released += c.hold.queued;
  c.hold.queued = 0;
  c.hold.queued_bytes = 0;
  c.hold.active = false;
  c.hold.remaining_ms = 0;
  s.holdUntil = 0;
}

function stats(s: Sim, now: number): NetStats {
  const totals = { in: { packets: 0, bytes: 0 }, out: { packets: 0, bytes: 0 } };
  const cats = new Map<string, { dir: NetDir; category: NetCategory; packets: number; bytes: number }>();
  const types = new Map<string, { dir: NetDir; id: number; name: string; packets: number; bytes: number }>();
  for (const t of s.types.values()) {
    totals[t.dir].packets += t.packets;
    totals[t.dir].bytes += t.bytes;
    const ck = `${t.dir}:${t.category}`;
    const cv = cats.get(ck) ?? { dir: t.dir, category: t.category, packets: 0, bytes: 0 };
    cv.packets += t.packets; cv.bytes += t.bytes; cats.set(ck, cv);
    const tk = `${t.dir}:${t.id}`;
    const tv = types.get(tk) ?? { dir: t.dir, id: t.id, name: t.name, packets: 0, bytes: 0 };
    tv.packets += t.packets; tv.bytes += t.bytes; types.set(tk, tv);
  }
  const span = Math.max(0.5, Math.min(2, (now - (s.recent[0]?.at ?? now)) / 1000));
  const rate = (dir: NetDir, f: (r: { bytes: number }) => number) => Math.round(s.recent.filter((r) => r.dir === dir).reduce((n, r) => n + f(r), 0) / span);
  return {
    connected: true, uptime_ms: now - s.t0, log: s.log, spy: s.spy, totals,
    rates: { in_pps: rate("in", () => 1), out_pps: rate("out", () => 1), in_bps: rate("in", (r) => r.bytes), out_bps: rate("out", (r) => r.bytes) },
    types: [...types.values()], categories: [...cats.values()], controls: structuredClone(s.controls),
    log_size: s.packets.length, spy_size: s.calls.length, memory_bytes: s.packets.length * 180 + s.calls.length * 220,
  };
}

const text = (v: unknown) => (typeof v === "string" ? v.trim().toLowerCase() : "");

export function mockNet(cmd: string, a: Record<string, any>, since: number): unknown {
  const now = Date.now();
  const s = sim(Number(a.instance), since);
  step(s, now);
  const c = s.controls;
  switch (cmd) {
    case "net_stats":
      return stats(s, now);
    case "net_set":
      if (typeof a.log === "boolean") { s.log = a.log; if (!a.log) s.packets = []; }
      if (typeof a.spy === "boolean") { s.spy = a.spy; if (!a.spy) s.calls = []; }
      return stats(s, now);
    case "net_clear":
      s.packets = []; s.calls = [];
      return stats(s, now);
    case "net_log": {
      const after = Number(a.after) || 0, limit = Math.min(2000, Number(a.limit) || 500), q = text(a.text);
      const rows = s.packets.filter((p) => p.seq > after && (!a.dir || p.dir === a.dir) && (!a.category || p.category === a.category)
        && (!q || p.summary.toLowerCase().includes(q)));
      return { enabled: s.log, seq: s.seq, packets: rows.slice(0, limit) };
    }
    case "net_spy": {
      const after = Number(a.after) || 0, limit = Math.min(2000, Number(a.limit) || 500), q = text(a.text);
      const rows = s.calls.filter((x) => x.seq > after && (!q || x.path.toLowerCase().includes(q) || x.args.some((y) => y.toLowerCase().includes(q))));
      return { enabled: s.spy, seq: s.spySeq, calls: rows.slice(0, limit) };
    }
    case "net_control": {
      if (a.reset) {
        const counters = c.counters;
        release(s);
        s.controls = { ...offControls(), counters };
        return structuredClone(s.controls);
      }
      if (typeof a.freeze === "boolean") c.freeze = a.freeze;
      for (const [k, v] of Object.entries(a.block ?? {})) if (k in c.block && typeof v === "boolean") c.block[k as NetBlockCategory] = v;
      for (const [k, v] of Object.entries(a.ignore ?? {})) if (k in c.ignore && typeof v === "boolean") c.ignore[k as NetIgnoreCategory] = v;
      if (typeof a.block_remote === "string" && a.block_remote.trim()) {
        const p = a.block_remote.trim();
        if (c.block_remotes.length >= 64) throw "At most 64 remotes can be blocked";
        if (!c.block_remotes.includes(p)) c.block_remotes.push(p);
      }
      if (typeof a.unblock_remote === "string") c.block_remotes = c.block_remotes.filter((p) => p !== a.unblock_remote);
      if (typeof a.delay_ms === "number") c.hold.delay_ms = Math.max(0, Math.min(3000, Math.round(a.delay_ms)));
      if (typeof a.hold_seconds === "number") {
        if (a.hold_seconds <= 0) release(s);
        else {
          s.holdUntil = now + Math.min(60, a.hold_seconds) * 1000;
          c.hold.active = true;
          c.hold.remaining_ms = s.holdUntil - now;
        }
      }
      return structuredClone(c);
    }
    default:
      throw `Unknown network command ${cmd}`;
  }
}
