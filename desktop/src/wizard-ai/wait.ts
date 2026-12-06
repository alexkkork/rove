// Rove AI's wait_for: wait until something happens in one or more clients,
// then report what happened, so the agent can keep working ("wait until my
// friend is in my server, then …"). In-game conditions run in a small Luau
// watcher in each client (wait.lua: signals where Roblox has them, light
// polling where it doesn't); the client-level ones (teleported, client_state)
// are watched here from the client list. One wait is one tool step however
// long it lasts (up to 6 hours), and Stop cancels it: the watchers are told to
// stop and disconnect everything.
import WAIT_LUA from "./wait.lua?raw";
import { explorePrelude, luaString, newNonce, readChunks } from "./explore";
import type { Instance, LogLine } from "../lib/types";

export const WAIT_HEADER = "-- Rove AI wait_for:";
export const MAX_WAIT_SECONDS = 6 * 60 * 60;

const LUAU_KINDS = ["player_joined", "player_left", "instance_exists", "instance_gone", "property", "chat_message", "gui_text", "character", "luau"] as const;
const APP_KINDS = ["teleported", "client_state"] as const;
export type WaitKind = (typeof LUAU_KINDS)[number] | (typeof APP_KINDS)[number];
export const WAIT_KINDS: readonly WaitKind[] = [...LUAU_KINDS, ...APP_KINDS];
const OPS = ["==", "!=", ">", "<", ">=", "<=", "contains"];
const CLIENT_STATES = ["in_game", "ended", "kicked"];

export type Condition = { kind: WaitKind; [k: string]: unknown };
export type WaitPlan = {
  conditions: Condition[];
  match: "any" | "all";
  clients: "any" | "all";
  timeout: number;
  luau: Condition[];
  app: Condition[];
};

const isLuau = (c: Condition) => (LUAU_KINDS as readonly string[]).includes(c.kind);
const str = (v: unknown, what: string, max = 200) => {
  if (typeof v !== "string" && typeof v !== "number") throw new Error(`${what} is missing`);
  const s = String(v).trim();
  if (!s) throw new Error(`${what} is missing`);
  if (s.length > max) throw new Error(`${what} is too long (max ${max} characters)`);
  return s;
};

/** Checks the model's input and turns it into a plan, or throws a message that says what to fix. */
export function planWait(input: Record<string, unknown>): WaitPlan {
  let list: unknown = input.conditions;
  if (list == null && input.condition != null) list = [input.condition];
  if (!Array.isArray(list) || !list.length) throw new Error(`conditions is missing: give a list like [{"kind":"player_joined","player":"Builderman"}]. Kinds: ${WAIT_KINDS.join(", ")}.`);
  if (list.length > 8) throw new Error("At most 8 conditions in one wait.");
  const conditions = list.map((raw, i): Condition => {
    if (!raw || typeof raw !== "object" || Array.isArray(raw)) throw new Error(`Condition ${i + 1} must be an object with a kind.`);
    const c = { ...(raw as Record<string, unknown>) } as Condition;
    const n = `condition ${i + 1} (${String(c.kind)})`;
    if (!WAIT_KINDS.includes(c.kind)) throw new Error(`Condition ${i + 1} has an unknown kind ${JSON.stringify(c.kind)}. Kinds: ${WAIT_KINDS.join(", ")}.`);
    switch (c.kind) {
      case "player_joined":
      case "player_left":
        c.player = str(c.player, `${n}: player (a name, display name or user id)`, 40);
        break;
      case "instance_exists":
      case "instance_gone":
        c.path = str(c.path, `${n}: path`, 500);
        break;
      case "property":
        c.path = str(c.path, `${n}: path`, 500);
        c.property = str(c.property, `${n}: property`, 60);
        if (!/^[A-Za-z][A-Za-z0-9_]*$/.test(String(c.property))) throw new Error(`${n}: property must be a property name like Health or Text.`);
        c.op = c.op == null ? "==" : String(c.op);
        if (!OPS.includes(String(c.op))) throw new Error(`${n}: op is one of ${OPS.join(" ")}.`);
        if (c.value !== undefined && c.value !== null && !["string", "number", "boolean"].includes(typeof c.value)) throw new Error(`${n}: value must be a string, number or boolean.`);
        if ([">", "<", ">=", "<="].includes(String(c.op)) && (c.value == null || !Number.isFinite(Number(c.value)) || String(c.value).trim() === "")) throw new Error(`${n}: ${c.op} compares numbers, so value must be a number.`);
        if (c.value === undefined || c.value === null) {
          if (c.op !== "==") throw new Error(`${n}: give value to compare with.`);
          delete c.value;
        }
        break;
      case "chat_message":
        if (c.from == null && c.contains == null && c.matches == null) throw new Error(`${n}: give from, contains or matches (or more than one).`);
        for (const k of ["from", "contains", "matches"] as const) if (c[k] != null) c[k] = str(c[k], `${n}: ${k}`, 200);
        break;
      case "gui_text":
        c.contains = str(c.contains, `${n}: contains`, 200);
        break;
      case "character":
        break;
      case "luau": {
        c.expression = str(c.expression, `${n}: expression (Luau returning true when done)`, 4000);
        const every = c.every_seconds == null ? 2 : Number(c.every_seconds);
        if (!Number.isFinite(every) || every < 1) throw new Error(`${n}: every_seconds is at least 1.`);
        c.every_seconds = Math.min(3600, every);
        break;
      }
      case "teleported":
        break;
      case "client_state":
        c.state = str(c.state, `${n}: state (${CLIENT_STATES.join(", ")})`, 20);
        if (!CLIENT_STATES.includes(String(c.state))) throw new Error(`${n}: state is one of ${CLIENT_STATES.join(", ")}.`);
        break;
    }
    return c;
  });
  const match = input.match == null ? "any" : String(input.match);
  if (match !== "any" && match !== "all") throw new Error("match is any (one condition is enough, the default) or all.");
  const clients = input.clients == null ? "all" : String(input.clients);
  if (clients !== "any" && clients !== "all") throw new Error("clients is all (every client must meet it, the default) or any.");
  const timeout = input.timeout_seconds == null ? 300 : Number(input.timeout_seconds);
  if (!Number.isFinite(timeout) || timeout < 1) throw new Error("timeout_seconds is at least 1.");
  return {
    conditions, match, clients, timeout: Math.min(MAX_WAIT_SECONDS, Math.floor(timeout)),
    luau: conditions.filter(isLuau), app: conditions.filter((c) => !isLuau(c)),
  };
}

/** The Luau watcher for the in-game conditions (the client-level ones stay in the app). */
export function waitSource(plan: WaitPlan, nonce: string): string {
  const spec = { conditions: plan.luau, match: plan.match, timeout: plan.timeout + 5 };
  return `${WAIT_HEADER} ${plan.luau.map((c) => c.kind).join(", ")} (watches the game, changes nothing)\n`
    + `local NONCE, ARGS_JSON = ${luaString(nonce)}, ${luaString(JSON.stringify(spec))}\n`
    + explorePrelude()
    + "local __rove_ok, __rove_err = xpcall(function()\n"
    + WAIT_LUA
    + "\nend, debug.traceback)\nif not __rove_ok then emit(encode({ outcome = \"bad_condition\", waited = 0, conditions = {{ index = 1, kind = \"watcher\", met = false, error = \"the watcher failed: \" .. tostring(__rove_err) }} })) end\n";
}

/** Luau that tells a running watcher to stop (it disconnects and answers "cancelled"). */
export function stopSource(nonce: string): string {
  return `${WAIT_HEADER} stop\nlocal e = (typeof(getgenv) == "function" and getgenv()) or _G\nif e.__rove_ai_waits and e.__rove_ai_waits[${luaString(nonce)}] then e.__rove_ai_waits[${luaString(nonce)}] = "stop" end`;
}

/** One line for the tool card. */
export function describeWait(input: Record<string, any>): string {
  let list: any[] = Array.isArray(input.conditions) ? input.conditions : input.condition ? [input.condition] : [];
  const one = (c: any): string => {
    switch (c?.kind) {
      case "player_joined": return `${c.player} to join`;
      case "player_left": return `${c.player} to leave`;
      case "instance_exists": return `${c.path} to appear`;
      case "instance_gone": return `${c.path} to go`;
      case "property": return `${c.path}.${c.property} ${c.op ?? "=="} ${c.value ?? "(any)"}`;
      case "chat_message": return `a chat message${c.from ? ` from ${c.from}` : ""}${c.contains ? ` with “${c.contains}”` : ""}`;
      case "gui_text": return `“${c.contains}” on screen`;
      case "character": return "the character";
      case "luau": return "a Luau condition";
      case "teleported": return "a teleport";
      case "client_state": return `the client to be ${String(c.state).replace("_", " ")}`;
      default: return "something";
    }
  };
  list = list.slice(0, 3);
  const what = list.map(one).join(input.match === "all" ? " and " : " or ") || "something";
  const who = Array.isArray(input.client_ids) && input.client_ids.length ? ` (client${input.client_ids.length > 1 ? "s" : ""} ${input.client_ids.join(", ")})` : input.client_id ? ` (client ${input.client_id})` : "";
  return `Wait for ${what}${who}`;
}

// ---------- running a wait ----------

export type WaitDeps = {
  call: <T>(cmd: string, args?: Record<string, unknown>) => Promise<T>;
  sleep: (ms: number, signal?: AbortSignal) => Promise<void>;
  now: () => number;
};

type Row = { index: number; kind: string; met: boolean; detail?: string; at?: number; error?: string };
type Answer = { outcome: "met" | "timeout" | "cancelled" | "bad_condition"; waited: number; place_id?: number; job_id?: string; conditions: Row[] };
type Track = {
  id: number; start: Instance; last: Instance; nonce: string | null; since: number; where: string;
  answer: Answer | null; chunks: Map<number, string>; rearmed: number; done: boolean; failed: string | null; app: Record<number, string>; metAt?: number;
};

const whereOf = (i: Instance) => `${i.place_id ?? "?"}/${i.job_id ?? "?"}`;
const ready = (i: Instance) => i.luau_ready && !i.ended_at && i.phase !== "teleporting";

function appCondition(c: Condition, t: Track, i: Instance): string | null {
  if (c.kind === "teleported") {
    return whereOf(i) !== whereOf(t.start) && ready(i) ? `now in place ${i.place_id} (server ${i.job_id})` : null;
  }
  if (c.kind === "client_state") {
    if (c.state === "in_game") return ready(i) ? `in game in place ${i.place_id}` : null;
    if (c.state === "ended") return i.ended_at && !i.rejoin_at ? `ended: ${i.end_reason || "left"}` : null;
    if (c.state === "kicked") return i.ended_at && /kick|disconnect|removed|banned|267|273/i.test(i.end_reason ?? "") ? `kicked: ${i.end_reason}` : null;
  }
  return null;
}

/** Waits as the plan says on the given clients; returns the text the model reads. */
export async function runWait(plan: WaitPlan, clients: Instance[], deps: WaitDeps, signal?: AbortSignal): Promise<string> {
  const t0 = deps.now();
  const deadline = t0 + plan.timeout * 1000;
  const seqNow = async () => Math.max(0, ...(await deps.call<LogLine[]>("logs_get", { instance: null, limit: 50 })).map((l) => l.seq));
  const tracks: Track[] = clients.map((i) => ({ id: i.id, start: i, last: i, nonce: null, since: 0, where: whereOf(i), answer: null, chunks: new Map(), rearmed: 0, done: false, failed: null, app: {} }));
  const arm = async (t: Track) => {
    t.nonce = newNonce();
    t.since = await seqNow();
    t.answer = null;
    t.chunks = new Map();
    const states = await deps.call<{ id: number; state: string }[]>("execute", { ids: [t.id], source: waitSource(plan, t.nonce) });
    const s = states.find((x) => x.id === t.id)?.state;
    if (s !== "sent" && s !== "queued") throw new Error(`Client ${t.id} didn't take the watcher (${s ?? "not running"}).`);
  };
  const stop = async (t: Track) => {
    if (!t.nonce || t.answer || t.failed) return;
    await deps.call("execute", { ids: [t.id], source: stopSource(t.nonce) }).catch(() => undefined);
  };
  const readAnswer = async (t: Track) => {
    if (!t.nonce || t.answer) return;
    const lines = (await deps.call<LogLine[]>("logs_get", { instance: t.id, limit: 300 })).filter((l) => l.seq > t.since && l.instance === t.id && l.level === "print");
    // keep this watcher's chunks across polls: game scripts can flood the console
    for (const l of lines) if (l.text.startsWith(`[rove-ai ${t.nonce} `)) t.chunks.set(l.seq, l.text);
    const text = readChunks(t.nonce, [...t.chunks.values()]);
    if (text != null) {
      try { t.answer = JSON.parse(text); } catch { t.failed = `client ${t.id} sent back a watcher answer that isn't JSON`; }
    }
  };
  const clientDone = (t: Track) => {
    const luauMet = plan.luau.length > 0 && t.answer?.outcome === "met";
    const appMet = plan.app.map((c) => !!t.app[plan.conditions.indexOf(c)]);
    if (plan.match === "any") return luauMet || appMet.some(Boolean);
    return (plan.luau.length === 0 || luauMet) && appMet.every(Boolean);
  };
  const finished = () => (plan.clients === "any" ? tracks.some((t) => t.done) : tracks.every((t) => t.done || t.failed));

  try {
    if (plan.luau.length) for (const t of tracks) if (ready(t.start)) await arm(t);
    for (;;) {
      const list = await deps.call<Instance[]>("instances_list");
      for (const t of tracks) {
        if (t.done || t.failed) continue;
        const i = list.find((x) => x.id === t.id);
        if (!i) { t.failed = `client ${t.id} is gone from the client list`; continue; }
        t.last = i;
        for (const c of plan.app) {
          const hit = appCondition(c, t, i);
          if (hit) t.app[plan.conditions.indexOf(c)] = hit;
          else if (plan.match === "all") delete t.app[plan.conditions.indexOf(c)];
        }
        if (plan.luau.length) {
          await readAnswer(t);
          // The game moved the client to another server: the old watcher went
          // with it. Watch again in the new place once Luau is ready there.
          if (whereOf(i) !== t.where && ready(i)) {
            t.where = whereOf(i);
            if (!t.answer || t.answer.outcome !== "met") { t.rearmed += 1; await arm(t); }
          } else if (!t.nonce && ready(i)) {
            await arm(t);
          }
        }
        if (clientDone(t)) { t.done = true; t.metAt = deps.now(); continue; }
        if (i.ended_at && !i.rejoin_at) t.failed = `client ${t.id} ended (${i.end_reason || (i.failed ? "failed" : "left")})`;
        else if (t.answer?.outcome === "bad_condition") t.failed = `client ${t.id}: ${t.answer.conditions.find((r) => r.error)?.error ?? "a condition is invalid"}`;
      }
      if (finished()) break;
      if (plan.clients === "all" && tracks.some((t) => t.failed) && !tracks.some((t) => !t.done && !t.failed)) break;
      if (plan.clients === "any" && tracks.every((t) => t.failed)) break;
      if (deps.now() >= deadline) break;
      await deps.sleep(1000, signal);
    }
  } finally {
    // Met, timed out, failed or stopped: no watcher keeps running.
    for (const t of tracks) if (!t.done || plan.clients === "any") await stop(t);
  }
  // On a timeout, let the watchers say where each condition stands now.
  const timedOut = !finished();
  if (timedOut) {
    for (let k = 0; k < 6 && tracks.some((t) => t.nonce && !t.answer && !t.failed); k++) {
      await deps.sleep(500);
      for (const t of tracks) await readAnswer(t).catch(() => undefined);
    }
  }
  return report(plan, tracks, timedOut, (deps.now() - t0) / 1000);
}

function report(plan: WaitPlan, tracks: Track[], timedOut: boolean, waited: number): string {
  const secs = (s: number) => (s >= 120 ? `${Math.round(s / 60)} min` : `${Math.round(s)} s`);
  const lines = tracks.map((t) => {
    const rows: string[] = [];
    plan.conditions.forEach((c, k) => {
      if (isLuau(c)) {
        const r = t.answer?.conditions?.[plan.luau.indexOf(c)];
        rows.push(`${c.kind}: ${r ? `${r.met ? "met" : "not met"}${r.at != null && r.met ? ` at ${r.at} s` : ""} (${r.error ?? r.detail ?? ""})` : "no answer from the watcher"}`);
      } else {
        rows.push(`${c.kind}${c.state ? ` ${c.state}` : ""}: ${t.app[k] ? `met (${t.app[k]})` : "not met"}`);
      }
    });
    const head = t.failed ? `Client ${t.id}: stopped waiting, ${t.failed}.`
      : t.done ? `Client ${t.id}: met${t.metAt ? "" : ""}.`
      : `Client ${t.id}: not met.`;
    const moved = whereOf(t.last) !== whereOf(t.start) ? ` It moved from place ${t.start.place_id} to place ${t.last.place_id} (same client id${t.rearmed ? "; the watcher was started again there" : ""}).` : "";
    return `${head}${moved} ${rows.join("; ")}.`;
  });
  const anyMet = tracks.some((t) => t.done);
  const verdict = timedOut
    ? anyMet && plan.clients === "all" ? `Only some clients met it within ${secs(waited)}.` : `Not met within ${secs(waited)} (timeout). Where things stand now:`
    : tracks.every((t) => t.failed) || (plan.clients === "all" && tracks.some((t) => t.failed))
      ? `The wait ended after ${secs(waited)} because a client can't meet it any more:`
      : `Met after ${secs(waited)}.`;
  return [verdict, ...lines].join("\n");
}
