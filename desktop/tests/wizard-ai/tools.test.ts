// Rove AI's game-playing tools: wait_for's argument checks and its run loop
// (with a stand-in client list and console), the Luau the tools generate
// (parsed by Luau's own parser), and click_gui's choice of button.
// Run with: npm run test:wizard
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { LuauChecker } from "../../src/lib/editor/analyzer.ts";
import { planWait, runWait, stopSource, waitSource, describeWait, MAX_WAIT_SECONDS, type WaitDeps } from "../../src/wizard-ai/wait.ts";
import { moveSource } from "../../src/wizard-ai/move.ts";
import { exploreSource, chunkLines } from "../../src/wizard-ai/explore.ts";
import { pickGui, guiChanges } from "../../src/wizard-ai/gui.ts";
import type { Instance, LogLine, UiGuiObject } from "../../src/lib/types.ts";

const wasm = readFileSync(new URL("../../src/lib/editor/luau-check.wasm", import.meta.url));
const checker = await LuauChecker.load(wasm);
const syntaxErrors = async (source: string) => (await checker.check(source)).diagnostics.filter((d) => d.severity === "error").map((d) => `${d.line}: ${d.message}`);

// ---------- wait_for: arguments ----------

test("wait_for checks its conditions and says what to fix", () => {
  const bad: [Record<string, unknown>, RegExp][] = [
    [{}, /conditions is missing/],
    [{ conditions: [] }, /conditions is missing/],
    [{ conditions: [{ kind: "nope" }] }, /unknown kind "nope"/],
    [{ conditions: [{ kind: "player_joined" }] }, /player/],
    [{ conditions: [{ kind: "property", path: "Workspace", property: "Gravity", op: ">", value: "x" }] }, /must be a number/],
    [{ conditions: [{ kind: "property", path: "Workspace", property: "a.b" }] }, /property name/],
    [{ conditions: [{ kind: "property", path: "Workspace", property: "Gravity", op: "~" }] }, /op is one of/],
    [{ conditions: [{ kind: "chat_message" }] }, /from, contains or matches/],
    [{ conditions: [{ kind: "luau", expression: "true", every_seconds: 0.1 }] }, /at least 1/],
    [{ conditions: [{ kind: "client_state", state: "flying" }] }, /in_game, ended, kicked/],
    [{ conditions: Array(9).fill({ kind: "character" }) }, /At most 8/],
    [{ conditions: [{ kind: "character" }], match: "some" }, /match is any/],
    [{ conditions: [{ kind: "character" }], timeout_seconds: 0 }, /at least 1/],
  ];
  for (const [input, why] of bad) assert.throws(() => planWait(input), why, JSON.stringify(input));
  const plan = planWait({ conditions: [{ kind: "player_joined", player: "Builderman" }, { kind: "teleported" }], timeout_seconds: 10 ** 9 });
  assert.equal(plan.timeout, MAX_WAIT_SECONDS, "timeouts are capped at 6 hours");
  assert.equal(plan.match, "any");
  assert.equal(plan.clients, "all");
  assert.deepEqual(plan.luau.map((c) => c.kind), ["player_joined"]);
  assert.deepEqual(plan.app.map((c) => c.kind), ["teleported"]);
  assert.equal(planWait({ condition: { kind: "character" } }).conditions.length, 1, "a single condition works too");
  assert.equal(describeWait({ conditions: [{ kind: "player_joined", player: "Ana" }], client_id: 2 }), "Wait for Ana to join (client 2)");
});

// ---------- the generated Luau parses ----------

test("every generated script is valid Luau", async () => {
  const plan = planWait({ conditions: [
    { kind: "player_joined", player: "x\"]] y" }, { kind: "property", path: 'Workspace.A["b c"]#2', property: "Text", op: "contains", value: "READY" },
    { kind: "chat_message", contains: "hi" }, { kind: "gui_text", contains: "Start" }, { kind: "luau", expression: "workspace.Gravity > 1" },
    { kind: "instance_gone", path: "Workspace.Door" }, { kind: "character" },
  ] });
  const sources: [string, string][] = [
    ["wait", waitSource(plan, "abc123")],
    ["stop", stopSource("abc123")],
    ...(["walk_to", "touch", "observe", "interact", "sit", "stand", "jump"] as const).map((a): [string, string] => [a, moveSource(a, { path: "Workspace.Gate#2" }, "n1")]),
    ...(["find_instances", "get_tree", "get_properties"] as const).map((t): [string, string] => [t, exploreSource(t, { path: "Workspace" }, "n2")]),
  ];
  for (const [name, source] of sources) assert.deepEqual(await syntaxErrors(source), [], `${name} parses`);
  assert.ok(waitSource(plan, "abc123").includes('"abc123"'));
});

// ---------- wait_for: the run loop ----------

const client = (over: Partial<Instance> = {}): Instance => ({
  id: 1, account_id: "a", label: "a", sandbox: false, user_name: "alt", display_name: "alt", user_id: 1, place_id: 100, job_id: "job-a", private: false,
  game_name: "g", phase: "in_game", status: "", luau_ready: true, rss: 0, peak: 0, cpu: 0, rtt_ms: null, active_jobs: 0, started_at: 0, connected_at: 0,
  ended_at: null, end_reason: null, failed: false, rejoin_at: null, generation: 1, pending: 0, ram: [], ...over,
});

/** A pretend Rove: the client list changes over time and the watcher answers when told to. */
function fakeRove(script: { instances: (t: number) => Instance[]; answer?: (nonce: string, t: number) => object | null }) {
  let t = 0, seq = 10;
  const logs: LogLine[] = [];
  const executed: string[] = [];
  const nonces: string[] = [];
  const deps: WaitDeps = {
    now: () => t * 1000,
    sleep: async (ms, signal) => { if (signal?.aborted) throw new Error("Stopped."); t += ms / 1000; },
    call: async <T,>(cmd: string, args: Record<string, unknown> = {}): Promise<T> => {
      if (cmd === "instances_list") return script.instances(t) as T;
      if (cmd === "execute") {
        const source = String(args.source);
        executed.push(source);
        const m = /local NONCE, ARGS_JSON = "([a-z0-9]+)"/.exec(source);
        if (m) nonces.push(m[1]);
        return [{ id: (args.ids as number[])[0], state: "sent" }] as T;
      }
      if (cmd === "logs_get") {
        const nonce = nonces.at(-1);
        const a = nonce && script.answer?.(nonce, t);
        if (a && nonce && !logs.some((l) => l.text.includes(nonce))) for (const text of chunkLines(nonce, JSON.stringify(a))) logs.push({ seq: ++seq, instance: 1, level: "print", text } as LogLine);
        return logs as T;
      }
      throw new Error(`unexpected ${cmd}`);
    },
  };
  return { deps, executed, nonces, time: () => t };
}

test("wait_for reports the watcher's answer once a player joins", async () => {
  const plan = planWait({ conditions: [{ kind: "player_joined", player: "kyle" }], timeout_seconds: 60 });
  const rove = fakeRove({ instances: () => [client()], answer: (_n, t) => (t >= 5 ? { outcome: "met", waited: 5, conditions: [{ index: 1, kind: "player_joined", met: true, detail: "kyle joined", at: 4.9 }] } : null) });
  const out = await runWait(plan, [client()], rove.deps);
  assert.match(out, /^Met after 5 s/);
  assert.match(out, /kyle joined/);
  assert.equal(rove.executed.length, 1, "met watchers stop themselves: nothing more is sent");
});

test("wait_for sees a teleport, keeps the client id and re-arms in-game conditions there", async () => {
  const plan = planWait({ conditions: [{ kind: "teleported" }], timeout_seconds: 60 });
  const moved = (t: number) => [t < 3 ? client() : t < 6 ? client({ phase: "teleporting", luau_ready: false, place_id: 200, job_id: "job-b" }) : client({ place_id: 200, job_id: "job-b" })];
  const out = await runWait(plan, [client()], fakeRove({ instances: moved }).deps);
  assert.match(out, /^Met after 6 s/);
  assert.match(out, /now in place 200/);

  const both = planWait({ conditions: [{ kind: "gui_text", contains: "Survive" }], timeout_seconds: 60 });
  const rove = fakeRove({ instances: moved, answer: (_n, t) => (t >= 9 ? { outcome: "met", waited: 2, conditions: [{ index: 1, kind: "gui_text", met: true, detail: "on screen: Survive the night" }] } : null) });
  const text = await runWait(both, [client()], rove.deps);
  assert.match(text, /Met after 9 s/);
  assert.match(text, /started again there/);
  assert.equal(new Set(rove.nonces).size, 2, "a fresh watcher in the new place");
});

test("wait_for stops when the client ends, times out with the current state, and Stop cancels the watcher", async () => {
  const plan = planWait({ conditions: [{ kind: "character" }], timeout_seconds: 30 });
  const ended = await runWait(plan, [client()], fakeRove({ instances: (t) => [t < 4 ? client() : client({ ended_at: 1, end_reason: "Kicked: idle" })] }).deps);
  assert.match(ended, /can't meet it any more/);
  assert.match(ended, /Kicked: idle/);

  const slow = fakeRove({ instances: () => [client()], answer: (n, t) => (t >= 30 ? { outcome: "cancelled", waited: 30, conditions: [{ index: 1, kind: "character", met: false, detail: "no character" }] } : null) });
  const timedOut = await runWait(plan, [client()], slow.deps);
  assert.match(timedOut, /^Not met within 30 s \(timeout\)/);
  assert.match(timedOut, /no character/);
  assert.ok(slow.executed.some((s) => s.includes('= "stop"')), "the watcher is told to stop");

  const stopper = new AbortController();
  const stopped = fakeRove({ instances: () => [client()] });
  const run = runWait(plan, [client()], { ...stopped.deps, sleep: async (ms, signal) => { await stopped.deps.sleep(ms, signal); if (stopped.time() > 3) stopper.abort(); } }, stopper.signal);
  await assert.rejects(run, /Stopped/);
  assert.ok(stopped.executed.at(-1)!.includes('= "stop"'), "Stop disconnects the watcher");
});

test("wait_for on several clients: any finishes with the first, all waits for every one", async () => {
  const two = (t: number) => [client(), client({ id: 2, place_id: t >= 4 ? 300 : 100, job_id: t >= 4 ? "job-c" : "job-a" })];
  const any = await runWait(planWait({ conditions: [{ kind: "teleported" }], clients: "any", timeout_seconds: 20 }), two(0), fakeRove({ instances: two }).deps);
  assert.match(any, /^Met after 4 s/);
  const all = await runWait(planWait({ conditions: [{ kind: "teleported" }], timeout_seconds: 10 }), two(0), fakeRove({ instances: two }).deps);
  assert.match(all, /Only some clients met it/);
});

test("wait_for still reads its answer when a game floods the console", async () => {
  const plan = planWait({ conditions: [{ kind: "character" }], timeout_seconds: 30 });
  const rove = fakeRove({ instances: () => [client()], answer: (_n, t) => (t >= 2 ? { outcome: "met", waited: 2, conditions: [{ index: 1, kind: "character", met: true, detail: "the character is there" }] } : null) });
  let spam = 0;
  const shown = new Set<number>();
  const call = rove.deps.call;
  rove.deps.call = async <T,>(cmd: string, args: Record<string, unknown> = {}): Promise<T> => {
    if (cmd !== "logs_get") return call<T>(cmd, args);
    // a script erroring every frame between polls: only the newest lines are in the window
    const lines = (await call<LogLine[]>(cmd, args));
    const fresh = lines.filter((l) => l.text.startsWith("[rove-ai"));
    const window = [...Array.from({ length: 5 }, () => ({ seq: -1 - spam++, instance: 1, level: "error", text: "Humanoid is not a valid member" } as LogLine)), ...fresh.filter((l) => !shown.has(l.seq))];
    for (const l of fresh) shown.add(l.seq);
    return window as T;
  };
  assert.match(await runWait(plan, [client()], rove.deps), /^Met after/);
});

// ---------- click_gui ----------

const gui = (id: string, text: string, over: Partial<UiGuiObject> = {}): UiGuiObject =>
  ({ id, class: "TextButton", name: text || id, box: [0, 0, 10, 10, 0], z: 1, text, image: "", interactive: true, pointerTarget: "", ...over });

test("click_gui picks the button a player would press for some text", () => {
  const screen = [
    gui("1", "PLAY"), gui("2", "Play with friends"), gui("3", "Start", { interactive: false, class: "TextLabel", pointerTarget: "4" }),
    gui("4", "", { class: "ImageButton", name: "StartButton" }), gui("5", "Hidden", { box: [0, 0, 0, 0, 0] }), gui("6", "Title", { interactive: false, class: "TextLabel" }),
  ];
  assert.equal(pickGui(screen, "play").found?.id, "1", "the whole text first");
  assert.equal(pickGui(screen, "friends").found?.id, "2", "then part of it");
  assert.equal(pickGui(screen, "start").found?.id, "4", "a label on a button clicks the button");
  assert.match(pickGui(screen, "Title").why, /nothing clickable/);
  assert.match(pickGui(screen, "hidden").why, /Nothing on screen says/);
  assert.equal(pickGui([gui("a", "OK"), gui("b", "OK")], "ok", 2).found?.id, "b", "index picks among equal ones");
  assert.match(guiChanges([gui("1", "PLAY")], [gui("7", "Room Details"), gui("8", "START")]), /Gone from the screen: “PLAY”.*New on screen: “Room Details”, “START”/);
  assert.match(guiChanges([gui("1", "PLAY")], [gui("1", "PLAY")]), /looks the same/);
});
