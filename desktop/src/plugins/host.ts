// The Rove side of the plugin bridge. Each plugin frame gets one
// MessagePort, created here and handed to that frame only; the port is the
// plugin's identity, so a request can never act as another plugin (nothing
// in a message says who sent it). Every request is checked against the
// permissions the user has granted right now, rate-limited, size-checked,
// and answered with plain data. There is no way to reach call() or any other
// backend command except through the methods below.
import { call, errorText } from "../lib/ipc";
import { logStore } from "../lib/logs";
import { useStore } from "../lib/store";
import type { Instance, LogLine, NetStats } from "../lib/types";
import { runTool } from "../wizard-ai/tools";
import type { EntryName } from "./manifest";
import type { FrameDoc } from "./frame";
import { allowed, getPlugin, pluginData, usePlugins } from "./registry";

export const BRIDGE_VERSION = 1;

interface Conn {
  n: number;
  plugin: string;
  entry: EntryName;
  client: number | null;
  frame: HTMLIFrameElement;
  port: MessagePort | null;
  subs: Set<"clients" | "logs">;
  /** request budget (token bucket) */
  tokens: number;
  at: number;
  /** last log seq sent to this frame */
  seq: number;
  granted: string;
  onResize?: (height: number) => void;
  closed: boolean;
}

type Params = Record<string, unknown>;
type Method = { perm?: string; run: (c: Conn, p: Params) => unknown | Promise<unknown> };

const conns = new Set<Conn>();
let nextConn = 1;
/** When each plugin's frames last reloaded (see attach). */
const reloads = new Map<string, number[]>();

// ---------- limits ----------

const BUCKET = 60;
const REFILL_PER_S = 30;
const RUNS_PER_MIN = 30;
const TOASTS_EVERY_MS = 2000;
const runLog = new Map<string, number[]>();
const toastAt = new Map<string, number>();

function spend(c: Conn): boolean {
  const now = performance.now();
  c.tokens = Math.min(BUCKET, c.tokens + ((now - c.at) / 1000) * REFILL_PER_S);
  c.at = now;
  if (c.tokens < 1) return false;
  c.tokens--;
  return true;
}

function bad(why: string): never {
  throw new Error(why);
}

const int = (v: unknown, what: string): number => {
  const n = typeof v === "string" && v.trim() ? Number(v) : v;
  if (typeof n !== "number" || !Number.isSafeInteger(n) || n <= 0) bad(`${what} must be a client id (a positive whole number)`);
  return n as number;
};

// ---------- what plugins see ----------

function clientView(i: Instance) {
  return {
    id: i.id, account: i.user_name ?? null, display_name: i.display_name ?? null, sandbox: i.sandbox,
    game: i.game_name ?? null, place_id: i.place_id ?? null, server: i.job_id ?? null, private_server: i.private,
    status: i.status, ready: i.luau_ready, running: !i.ended_at, ended_reason: i.end_reason ?? null, failed: i.failed,
    rejoining: !!i.rejoin_at, ping_ms: i.rtt_ms != null ? Math.round(i.rtt_ms) : null, memory_mb: Math.round(i.rss / 1048576),
    cpu: Math.round(i.cpu * 10) / 10, started_at: i.started_at, ended_at: i.ended_at ?? null,
  };
}

function lineView(l: LogLine) {
  return { seq: l.seq, client: l.instance, ts: l.ts, level: l.level, text: l.text, ...(l.repeat && l.repeat > 1 ? { repeat: l.repeat } : {}) };
}

const PLUGIN_LEVELS = new Set(["print", "warn", "error", "result", "input", "notice"]);

/** Client lines newer than `seq`, oldest first (at most `max`). */
function linesAfter(seq: number, max: number, clients?: number[]): LogLine[] {
  const ring = logStore.all;
  const out: LogLine[] = [];
  for (let p = ring.end - 1; p >= ring.start && out.length < max; p--) {
    const l = ring.at(p);
    if (l.seq <= seq) break;
    if (l.instance > 0 && PLUGIN_LEVELS.has(l.level) && (!clients || clients.includes(l.instance))) out.push(l);
  }
  return out.reverse();
}

function client(id: unknown): Instance {
  const n = int(id, "client");
  const i = useStore.getState().instances.find((x) => x.id === n);
  if (!i) bad(`No client ${n}`);
  return i as Instance;
}

function liveClient(id: unknown): Instance {
  const i = client(id);
  if (i.ended_at) bad(`Client ${i.id} isn't running`);
  return i;
}

function note(c: Conn, text: string) {
  usePlugins.getState().note(c.plugin, text);
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

// ---------- the API ----------

const METHODS: Record<string, Method> = {
  "clients.list": { perm: "clients", run: () => useStore.getState().instances.map(clientView) },

  "clients.run": {
    perm: "execute",
    run: async (c, p) => {
      const list = Array.isArray(p.clients) ? p.clients : [p.clients];
      if (!list.length || list.length > 64) bad("clients must be a client id or a list of up to 64");
      const ids = [...new Set(list.map((x) => liveClient(x).id))];
      if (typeof p.source !== "string" || !p.source.trim()) bad("source is missing");
      if (p.source.length > 100_000) bad("source is too long (max 100,000 characters)");
      const now = Date.now();
      const recent = (runLog.get(c.plugin) ?? []).filter((t) => now - t < 60_000);
      if (recent.length >= RUNS_PER_MIN) bad(`Too many runs (at most ${RUNS_PER_MIN} a minute)`);
      recent.push(now);
      runLog.set(c.plugin, recent);
      const wait = Math.min(10, Math.max(0, Number(p.wait) || 0));
      const from = logStore.lastSeq();
      const results = await call<{ id: number; state: string }[]>("execute", { ids, source: p.source });
      note(c, `ran code in ${ids.length === 1 ? `client ${ids[0]}` : `${ids.length} clients`}`);
      if (!wait) return { results };
      await sleep(wait * 1000);
      return { results, output: linesAfter(from, 200, ids).filter((l) => l.level !== "input").map(lineView) };
    },
  },

  "clients.rejoin": {
    perm: "control",
    run: async (c, p) => {
      const i = client(p.client);
      const text = await runTool("rejoin", { client_id: i.id, same_server: p.newServer !== true });
      note(c, `rejoined client ${i.id}`);
      return text;
    },
  },

  "clients.hop": {
    perm: "control",
    run: async (c, p) => {
      const i = liveClient(p.client);
      const text = await runTool("server_hop", { client_id: i.id });
      note(c, `moved client ${i.id} to another server`);
      return text;
    },
  },

  "clients.leave": {
    perm: "control",
    run: async (c, p) => {
      const i = liveClient(p.client);
      await call("instances_stop", { ids: [i.id] });
      note(c, `left client ${i.id}`);
      return true;
    },
  },

  "logs.recent": {
    perm: "logs",
    run: (_c, p) => {
      const limit = Math.min(500, Math.max(1, Math.floor(Number(p.limit) || 100)));
      const only = p.client == null ? undefined : [int(p.client, "client")];
      return linesAfter(-Infinity, limit, only).map(lineView);
    },
  },

  "events.subscribe": {
    run: (c, p) => {
      const name = p.name;
      if (name !== "clients" && name !== "logs") bad("Only clients and logs can be subscribed to");
      if (!allowed(c.plugin, name)) bad(`This plugin doesn't have the "${name}" permission`);
      if (name === "logs" && !c.subs.has("logs")) c.seq = logStore.lastSeq();
      c.subs.add(name);
      if (name === "clients") post(c, "clients", useStore.getState().instances.map(clientView));
      return true;
    },
  },
  "events.unsubscribe": {
    run: (c, p) => {
      if (p.name === "clients" || p.name === "logs") c.subs.delete(p.name);
      return true;
    },
  },

  "chat.read": {
    perm: "chat",
    run: async (_c, p) => {
      const i = client(p.client);
      if (i.sandbox || !i.user_id || !i.place_id) bad(`Client ${i.id} isn't in a game with chat`);
      const limit = Math.min(400, Math.max(1, Math.floor(Number(p.limit) || 100)));
      type Entry = { kind?: string; time?: number; channel?: string; from?: string | null; display_name?: string | null; text?: string; message_id?: string };
      const h = await call<{ messages?: Entry[] }>("chat_history", { userId: i.user_id, placeId: i.place_id, since: null, limit });
      return (h?.messages ?? []).slice(-limit).map((m) => ({
        id: m.message_id ?? null, time: m.time ?? null, kind: m.kind ?? "received", channel: m.channel ?? null,
        from: m.from ?? null, display_name: m.display_name ?? null, text: String(m.text ?? ""),
      }));
    },
  },

  "network.stats": {
    perm: "network",
    run: async (_c, p) => {
      const i = liveClient(p.client);
      if (i.sandbox) bad("A sandbox has no network connection");
      const s = await call<NetStats>("net_stats", { instance: i.id });
      return { client: i.id, connected: s.connected, uptime_ms: s.uptime_ms, totals: s.totals, rates: s.rates };
    },
  },

  "ui.toast": {
    run: (c, p) => {
      const now = Date.now();
      if (now - (toastAt.get(c.plugin) ?? 0) < TOASTS_EVERY_MS) bad("Too many toasts (one every 2 seconds)");
      toastAt.set(c.plugin, now);
      const title = String(p.title ?? "").slice(0, 80).trim();
      if (!title) bad("title is missing");
      const body = p.body == null ? undefined : String(p.body).slice(0, 240);
      const name = getPlugin(c.plugin)?.manifest.name ?? c.plugin;
      // Labelled with the plugin's name, and never an error toast (those offer to file a problem report).
      useStore.getState().toast(p.kind === "ok" ? "ok" : "info", `${name}: ${title}`, body);
      return true;
    },
  },

  "ui.resize": {
    run: (c, p) => {
      const h = Number(p.height);
      if (!Number.isFinite(h)) bad("height must be a number");
      c.onResize?.(Math.round(Math.min(400, Math.max(40, h))));
      return true;
    },
  },

  "storage.get": { run: (c, p) => pluginData.get(c.plugin, key(p.key)) },
  "storage.keys": { run: (c) => pluginData.keys(c.plugin) },
  "storage.remove": { run: (c, p) => { pluginData.set(c.plugin, key(p.key), null); return true; } },
  "storage.set": {
    run: (c, p) => {
      let value: unknown;
      try { value = JSON.parse(JSON.stringify(p.value ?? null)); } catch { bad("value must be plain data (JSON)"); }
      pluginData.set(c.plugin, key(p.key), value);
      return true;
    },
  },

  "skills.reply": {
    run: (c, p) => {
      const id = Number(p.call);
      const pending = skillCalls.get(id);
      // Only the plugin that was asked can answer.
      if (!pending || pending.plugin !== c.plugin) bad("No such skill call");
      skillCalls.delete(id);
      clearTimeout(pending.timer);
      if (p.ok === true) pending.resolve(p.result ?? null);
      else pending.reject(new Error(String(p.error ?? "The plugin's skill failed").slice(0, 2000)));
      return true;
    },
  },
};

function key(v: unknown): string {
  if (typeof v !== "string" || !v || v.length > 200) bad("key must be text (1-200 characters)");
  return v as string;
}

// ---------- connections ----------

function post(c: Conn, event: string, data: unknown) {
  if (c.closed || !c.port) return;
  try { c.port.postMessage({ event, data }); } catch { /* frame gone */ }
}

async function handle(c: Conn, m: unknown) {
  if (c.closed || !m || typeof m !== "object") return;
  const { id, method, params } = m as { id?: unknown; method?: unknown; params?: unknown };
  if (typeof id !== "number" || typeof method !== "string") return;
  const reply = (ok: boolean, value: unknown) => {
    if (c.closed || !c.port) return;
    try {
      // Plain JSON only, so nothing of Rove's (functions, objects) can leak by reference.
      c.port.postMessage(ok ? { id, ok, result: value === undefined ? null : JSON.parse(JSON.stringify(value)) } : { id, ok, error: String(value) });
    } catch {
      c.port.postMessage({ id, ok: false, error: "The result couldn't be sent" });
    }
  };
  if (!spend(c)) return reply(false, "Too many requests; slow down");
  const plugin = getPlugin(c.plugin);
  if (!plugin || !plugin.enabled) return reply(false, "This plugin is turned off");
  if (!Object.hasOwn(METHODS, method)) return reply(false, `Unknown method ${method.slice(0, 60)}`);
  const spec = METHODS[method];
  if (spec.perm && !allowed(c.plugin, spec.perm)) return reply(false, `This plugin doesn't have the "${spec.perm}" permission`);
  const p = params && typeof params === "object" && !Array.isArray(params) ? (params as Params) : {};
  try {
    reply(true, await spec.run(c, p));
  } catch (e) {
    reply(false, errorText(e));
  }
}

export interface AttachOptions {
  client?: number | null;
  onResize?: (height: number) => void;
  /** The frame loaded a second document and was dropped: make a new one. */
  onReload?: () => void;
}

/**
 * Connects a plugin frame (already created with createFrame, not yet in the
 * page) to the bridge. Call before inserting it; returns a detach function.
 */
export function attach(frame: HTMLIFrameElement, pluginId: string, entry: EntryName, doc: FrameDoc, opts: AttachOptions = {}): () => void {
  const plugin = getPlugin(pluginId);
  const c: Conn = {
    n: nextConn++, plugin: pluginId, entry, client: opts.client ?? null, frame, port: null, subs: new Set(),
    tokens: BUCKET, at: performance.now(), seq: 0, granted: (plugin?.granted ?? []).join(","), onResize: opts.onResize, closed: false,
  };
  conns.add(c);
  let loads = 0;
  const onLoad = () => {
    loads++;
    if (loads > 1) {
      // A second document in this frame: the plugin went to another page (a
      // link, location=...), or the frame was moved in the page, which
      // reloads it. Either way this document never gets a port: the frame is
      // blanked and thrown away, and the caller builds a fresh one. A plugin
      // that keeps doing it is turned off.
      detach();
      frame.srcdoc = "<!doctype html>";
      const now = Date.now();
      const times = (reloads.get(pluginId) ?? []).filter((t) => now - t < 60_000);
      times.push(now);
      reloads.set(pluginId, times);
      if (times.length >= 3) {
        const why = "Its frame kept leaving its own page, so Rove turned it off.";
        usePlugins.getState().stop(pluginId, why);
        useStore.getState().toast("info", `${getPlugin(pluginId)?.manifest.name ?? pluginId} was turned off`, why);
      } else {
        opts.onReload?.();
      }
      return;
    }
    const p = getPlugin(pluginId);
    if (!p || !frame.contentWindow) return detach();
    const channel = new MessageChannel();
    c.port = channel.port1;
    channel.port1.onmessage = (e) => void handle(c, e.data);
    // The frame's origin is opaque, so "*" is the only target that reaches
    // it; the port in this message is the only thing it gets, and it's this
    // frame's own.
    frame.contentWindow.postMessage({
      type: "rove:init", api: BRIDGE_VERSION,
      plugin: { id: p.manifest.id, name: p.manifest.name, version: p.manifest.version },
      context: { entry, client: c.client }, permissions: p.granted, scripts: doc.scripts,
    }, "*", [channel.port2]);
  };
  frame.addEventListener("load", onLoad);
  function detach() {
    if (c.closed) return;
    c.closed = true;
    frame.removeEventListener("load", onLoad);
    try { c.port?.close(); } catch { /* ignore */ }
    conns.delete(c);
    for (const [id, s] of skillCalls) {
      if (s.plugin === pluginId && ![...conns].some((x) => x.plugin === pluginId && x.entry === "background")) {
        skillCalls.delete(id);
        clearTimeout(s.timer);
        s.reject(new Error("The plugin stopped"));
      }
    }
  }
  return detach;
}

// ---------- events to plugins ----------

let clientsTimer: number | undefined;
useStore.subscribe((s, prev) => {
  if (s.instances === prev.instances || clientsTimer) return;
  clientsTimer = window.setTimeout(() => {
    clientsTimer = undefined;
    const list = useStore.getState().instances.map(clientView);
    for (const c of conns) if (c.subs.has("clients") && allowed(c.plugin, "clients")) post(c, "clients", list);
  }, 500);
});

let logsTimer: number | undefined;
logStore.subscribe(() => {
  if (logsTimer) return;
  logsTimer = window.setTimeout(() => {
    logsTimer = undefined;
    for (const c of conns) {
      if (!c.subs.has("logs") || !allowed(c.plugin, "logs")) continue;
      const lines = linesAfter(c.seq, 500);
      if (!lines.length) continue;
      c.seq = lines[lines.length - 1].seq;
      post(c, "logs", lines.map(lineView));
    }
  }, 250);
});

usePlugins.subscribe((s) => {
  for (const c of conns) {
    const p = s.plugins.find((x) => x.manifest.id === c.plugin);
    const granted = p?.enabled ? p.granted : [];
    const key = granted.join(",");
    if (key === c.granted) continue;
    c.granted = key;
    for (const sub of [...c.subs]) if (!granted.includes(sub)) c.subs.delete(sub);
    post(c, "permissions", granted);
  }
});

// ---------- Rove AI skills and card buttons ----------

const skillCalls = new Map<number, { plugin: string; resolve: (v: unknown) => void; reject: (e: Error) => void; timer: number }>();
let nextCall = 1;

async function background(pluginId: string): Promise<Conn> {
  for (let t = 0; t < 50; t++) {
    const c = [...conns].find((x) => x.plugin === pluginId && x.entry === "background" && x.port);
    if (c) return c;
    await sleep(100);
  }
  throw new Error("The plugin's background code isn't running");
}

/** Asks a plugin's background code to run one of its skills. */
export async function callSkill(pluginId: string, name: string, input: unknown, timeoutMs = 60_000): Promise<unknown> {
  const c = await background(pluginId);
  const id = nextCall++;
  return new Promise((resolve, reject) => {
    const timer = window.setTimeout(() => {
      skillCalls.delete(id);
      reject(new Error(`The plugin didn't answer within ${Math.round(timeoutMs / 1000)} s`));
    }, timeoutMs);
    skillCalls.set(id, { plugin: pluginId, resolve, reject, timer });
    post(c, "skill", { call: id, name, input: JSON.parse(JSON.stringify(input ?? {})) });
  });
}

/** A click on a plugin's client-card button: goes to its background code. */
export async function cardClick(pluginId: string, clientId: number) {
  const c = await background(pluginId);
  post(c, "card", { client: clientId });
}

/** For tests and the plugins page: how many frames each plugin has connected. */
export function connectionCount(pluginId?: string): number {
  return [...conns].filter((c) => !pluginId || c.plugin === pluginId).length;
}
