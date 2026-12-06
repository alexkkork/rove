// What Rove AI can do inside Rove. Each tool maps onto the same actions the
// app's own buttons use (the same IPC calls, so it works in the desktop app,
// on Rove on the web and in the browser preview); rove.wtf only decides which
// tool to call. No tool reads, takes or returns a Roblox cookie or another
// secret: adding accounts stays on the Accounts page, and private server
// links are used here without ever going back to the model.
import { call, errorText } from "../lib/ipc";
import { exploreSource, fireRemoteSource, formatExplore, newNonce, readChunks, readTest, testSource, type ExploreTool, type TestReport } from "./explore";
import { chatRefusal, chatSource, formatChat, noteSent, type ChatAction } from "./chat";
import { formatMove, moveSource, moveWait, type MoveAction } from "./move";
import { describeWait, planWait, runWait } from "./wait";
import { guiChanges, guiName, pickGui } from "./gui";
import { useMemory } from "./memory";
import { buildReportContext, looksLikeCookie, recentErrors, sendReport, useTickets, type Priority } from "../lib/report";
import { applyAppearance, live, useStore } from "../lib/store";
import type {
  Account, AppInfo, Friend, FriendsPage, GameCard, GameDetails, GameRef, Instance, LaunchRequest, LogLine, NetBlockCategory, NetControlPatch, NetControls,
  NetIgnoreCategory, NetLog, NetPacket, NetRemoteCall, NetSpy, NetStats, Page, PrivateServerInfo, PrivateServerLink, Presence, ScriptMeta, Server, Settings,
  UiGuiObject, UiRenderReply,
} from "../lib/types";

export type Risk = "read" | "act" | "danger";
export type ToolInfo = { name: string; risk: Risk; group: string; example: string; description: string };
type Input = Record<string, any>;

const MAX_RESULT = 12_000;
const clip = (value: unknown) => {
  const text = typeof value === "string" ? value : JSON.stringify(value, null, 1);
  return text.length > MAX_RESULT ? text.slice(0, MAX_RESULT) + `\n… ${text.length - MAX_RESULT} more characters` : text;
};
const num = (v: unknown, what: string) => {
  const n = typeof v === "string" ? Number(v) : v;
  if (typeof n !== "number" || !Number.isFinite(n) || n <= 0) throw new Error(`${what} is missing`);
  return Math.floor(n);
};
const ids = (v: unknown, what: string): number[] => {
  if (!Array.isArray(v) || !v.length) throw new Error(`${what} is missing`);
  return v.map((x) => num(x, what));
};
const text = (v: unknown, what: string, max = 100_000) => {
  if (typeof v !== "string" || !v.trim()) throw new Error(`${what} is missing`);
  if (v.length > max) throw new Error(`${what} is too long (max ${max} characters)`);
  return v;
};
const plural = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;
const JOB = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

function sleep(ms: number, signal?: AbortSignal) {
  return new Promise<void>((resolve, reject) => {
    if (signal?.aborted) return reject(new Error("Stopped."));
    const t = setTimeout(() => { signal?.removeEventListener("abort", stop); resolve(); }, ms);
    const stop = () => { clearTimeout(t); reject(new Error("Stopped.")); };
    signal?.addEventListener("abort", stop, { once: true });
  });
}

// ---------- shaping results for the model ----------

function where(p: Presence | undefined): string | undefined {
  if (!p) return undefined;
  if (p.kind === 2) return p.location ? `in ${p.location}` : "in a game";
  if (p.kind === 3) return "in Roblox Studio";
  if (p.kind === 1) return "online";
  return "offline";
}
function account(a: Account, presence?: Record<string, Presence>) {
  return {
    id: a.id, username: a.name, display_name: a.display_name, alias: a.alias || undefined, group: a.group || undefined,
    favorite: a.favorite || undefined, status: a.status, robux: a.robux ?? undefined, user_id: a.user_id,
    now: where(presence?.[String(a.user_id)]),
  };
}
function stage(i: Instance): string {
  if (i.ended_at && i.rejoin_at) return "rejoining";
  if (i.ended_at) return i.failed ? `failed: ${i.end_reason || "unknown reason"}` : `ended: ${i.end_reason || "left"}`;
  if (i.luau_ready) return i.sandbox ? "sandbox ready" : "in game, Luau ready";
  return i.status || i.phase || "starting";
}
function client(i: Instance) {
  return {
    id: i.id, account: i.user_name || i.label, account_id: i.account_id ?? undefined, game: i.game_name, place_id: i.place_id ?? undefined,
    server: i.job_id ?? undefined, private_server: i.private || undefined, stage: stage(i), luau_ready: i.luau_ready, running: !i.ended_at,
    ended_reason: i.end_reason || undefined, rejoining: !!i.rejoin_at || undefined, sandbox: i.sandbox || undefined,
    ram_mb: Math.round(i.rss / 1048576), peak_mb: Math.round(i.peak / 1048576), cpu: Math.round(i.cpu * 10) / 10,
    ping_ms: i.rtt_ms ? Math.round(i.rtt_ms) : undefined, uptime_s: Math.round(((i.ended_at ?? Date.now()) - i.started_at) / 1000),
    restarts: i.generation > 1 ? i.generation - 1 : undefined, running_scripts: i.active_jobs || undefined,
  };
}
function game(g: GameRef) {
  return { place_id: g.place_id, name: g.name, creator: g.creator, last_played: g.last_played ? new Date(g.last_played).toISOString() : undefined };
}

// ---------- shared steps ----------

const instancesNow = () => call<Instance[]>("instances_list");
const settingsNow = () => useStore.getState().settings;

function firstAccount(): Account {
  const s = useStore.getState();
  const a = s.accounts.find((x) => x.status !== "expired") ?? s.accounts[0];
  if (!a) throw new Error("No accounts yet. The user adds one on the Accounts page (open_page accounts).");
  return a;
}
function knownAccount(id: unknown): Account {
  const a = useStore.getState().accounts.find((x) => x.id === String(id));
  if (!a) throw new Error(`Unknown account id ${id}. Use list_accounts.`);
  return a;
}
function chooseAccounts(list: unknown): string[] {
  const s = useStore.getState();
  if (Array.isArray(list) && list.length) {
    const chosen = list.map(String);
    const unknown = chosen.filter((id) => !s.accounts.some((a) => a.id === id));
    if (unknown.length) throw new Error(`Unknown account id(s): ${unknown.join(", ")}. Use list_accounts.`);
    return chosen;
  }
  const valid = s.accounts.filter((a) => a.status !== "expired");
  if (!valid.length) throw new Error("No usable account. The user adds or signs in one on the Accounts page.");
  return [valid[0].id];
}
function options(sandbox = false): LaunchRequest["options"] {
  const l = settingsNow()?.launch;
  return {
    lightweight: l?.lightweight ?? false, physics: l?.physics ?? true, lua_memory_mib: l?.lua_memory_mib ?? 64, minutes: l?.minutes ?? 60,
    auto_rejoin: sandbox ? false : l?.auto_rejoin ?? true, endless: l?.endless ?? true,
  };
}
function gameRequest(accounts: string[], target: LaunchRequest["target"], mode?: string): LaunchRequest {
  const l = settingsNow()?.launch;
  return {
    accounts, sandbox: 0, target,
    server_mode: target.job_id ? "job" : ((mode as LaunchRequest["server_mode"]) || (l?.server_mode === "job" ? "any" : l?.server_mode) || "any"),
    options: options(), stagger_seconds: l?.stagger_seconds ?? 6,
  };
}

/** The clients the last launch from here started, for wait_for_client. */
let lastLaunch: { before: Set<number>; expected: number; accounts: string[]; sandbox: boolean } | null = null;

/** Launches, then waits a few seconds for the first clients to appear and returns their ids. */
async function launch(request: LaunchRequest, signal?: AbortSignal): Promise<{ ids: number[]; expected: number }> {
  const before = new Set((await instancesNow()).map((i) => i.id));
  const expected = request.sandbox || request.accounts.length;
  await call<string>("launch", { request });
  void useStore.getState().refreshSaved();
  lastLaunch = { before, expected, accounts: request.accounts, sandbox: request.sandbox > 0 };
  let found: number[] = [];
  for (let t = 0; t < 16 && found.length < expected; t++) {
    await sleep(250, signal);
    found = launched(await instancesNow()).map((i) => i.id);
  }
  return { ids: found, expected };
}
function launched(list: Instance[]): Instance[] {
  const l = lastLaunch;
  if (!l) return [];
  return list.filter((i) => !l.before.has(i.id) && (l.sandbox ? i.sandbox : !i.sandbox && (!i.account_id || l.accounts.includes(i.account_id))));
}
function launchText(what: string, r: { ids: number[]; expected: number }) {
  const more = r.expected - r.ids.length;
  return `${what}. ${r.ids.length ? `Client id${r.ids.length > 1 ? "s" : ""} ${r.ids.join(", ")}` : "No client has started yet"}${more > 0 ? `; ${more} more on the way` : ""}. Joining takes 10-60 seconds: call wait_for_client.`;
}
const settled = (i: Instance) => (i.luau_ready && !i.ended_at) || (!!i.ended_at && !i.rejoin_at);

async function waitFor(clientIds: number[] | null, timeoutS: number, signal?: AbortSignal) {
  const started = Date.now();
  const deadline = started + timeoutS * 1000;
  for (;;) {
    const list = await instancesNow();
    let targets: Instance[];
    let complete = true;
    if (clientIds) {
      targets = clientIds.map((id) => list.find((i) => i.id === id)).filter((i): i is Instance => !!i);
      const missing = clientIds.filter((id) => !list.some((i) => i.id === id));
      if (missing.length) throw new Error(`Unknown client id(s): ${missing.join(", ")}. Use list_clients.`);
    } else {
      targets = launched(list);
      complete = targets.length >= (lastLaunch?.expected ?? 0);
    }
    const done = complete && targets.length > 0 && targets.every(settled);
    if (done || Date.now() >= deadline) {
      const waited = Math.round((Date.now() - started) / 1000);
      const rows = targets.map((i) => ({ id: i.id, account: i.user_name || i.label, game: i.game_name, server: i.job_id ?? undefined, stage: stage(i), luau_ready: i.luau_ready && !i.ended_at }));
      const ready = rows.filter((r) => r.luau_ready).length;
      const summary = done
        ? `${ready} of ${rows.length} in and ready after ${waited} s.`
        : `Still waiting after ${waited} s: ${ready} of ${Math.max(rows.length, lastLaunch?.expected ?? 0)} ready.`;
      return clip({ summary, clients: rows });
    }
    await sleep(1000, signal);
  }
}

/**
 * Runs Luau and collects what the clients print, for up to `wait` seconds.
 * Without `done` it stops once every client printed something and then went
 * quiet for a moment; with it, as soon as `done` says the output is complete.
 */
async function collect(targets: number[], source: string, wait: number, signal?: AbortSignal, done?: (lines: LogLine[]) => boolean) {
  const seqNow = async () => Math.max(0, ...(await call<LogLine[]>("logs_get", { instance: null, limit: 50 })).map((l) => l.seq));
  const since = await seqNow();
  const states = await call<{ id: number; state: string }[]>("execute", { ids: targets, source });
  const sent = states.filter((r) => r.state === "sent" || r.state === "queued").map((r) => r.id);
  let out: LogLine[] = [];
  // Lines are kept by seq across polls: a game script that floods the console
  // pushes older lines out of logs_get's window before the next poll.
  const seen = new Map<number, LogLine>();
  const texts = new Set<string>();
  let lastNew = Date.now();
  let finished = false;
  const deadline = Date.now() + wait * 1000;
  while (sent.length && Date.now() < deadline) {
    await sleep(done ? 250 : 400, signal);
    const lines = (await call<LogLine[]>("logs_get", { instance: sent.length === 1 ? sent[0] : null, limit: 300 }))
      .filter((l) => l.seq > since && sent.includes(l.instance) && l.level !== "input" && l.level !== "debug");
    const before = seen.size;
    let fresh = false;
    for (const l of lines) {
      if (seen.has(l.seq)) continue;
      seen.set(l.seq, l);
      // a line the console already showed (a game script's error every frame) isn't news
      if (!texts.has(l.text)) { texts.add(l.text); fresh = true; }
    }
    if (seen.size > before) out = [...seen.values()].sort((a, b) => a.seq - b.seq);
    if (fresh) lastNew = Date.now();
    if (done) {
      if (done(out)) { finished = true; break; }
      continue;
    }
    // Every client answered and nothing new for a moment: done.
    const answered = new Set(out.map((l) => l.instance));
    if (sent.every((id) => answered.has(id)) && Date.now() - lastNew > 700) break;
  }
  return { states, sent, lines: out, finished };
}

/** One console line for the model; identical lines in a row arrive as one with a count. */
const logText = (l: LogLine) => `[client ${l.instance}] ${l.level}: ${l.text}${(l.repeat ?? 1) > 1 ? ` (×${l.repeat} in a row)` : ""}`;

/** Console lines with repeats folded (a game script erroring every frame becomes one line with a count). */
export function foldLines(lines: string[], max = 120): string[] {
  const count = new Map<string, number>();
  for (const l of lines) count.set(l, (count.get(l) ?? 0) + 1);
  const out: string[] = [];
  for (const [l, n] of count) out.push(n > 1 ? `${l} (×${n})` : l);
  return out.length > max ? [...out.slice(0, max), `… ${out.length - max} more different lines`] : out;
}

async function execute(targets: number[], source: string, wait: number, signal?: AbortSignal) {
  const { states, sent, lines } = await collect(targets, source, wait, signal);
  const output = foldLines(lines.map(logText)).join("\n");
  return clip({ clients: states, output: output || (sent.length ? `(nothing printed within ${wait} s; read_logs shows later output)` : "(not run)") });
}

// ---------- the game explorer and test runs ----------

const clientLabel = (i: Instance) => `Client ${i.id} (${i.sandbox ? "sandbox" : i.game_name ?? `place ${i.place_id ?? "?"}`})`;

/** The client to look inside: the one asked for, else the only one in a game, else the only ready one. */
async function exploreClient(id: unknown): Promise<Instance> {
  if (id != null) {
    const i = await readyClient(num(id, "client_id"));
    if (!i.luau_ready) throw new Error(`Client ${i.id} is still loading (${stage(i)}). Call wait_for_client first.`);
    return i;
  }
  const ready = (await instancesNow()).filter((i) => !i.ended_at && i.luau_ready);
  const games = ready.filter((i) => !i.sandbox);
  if (games.length === 1) return games[0];
  if (games.length > 1) throw new Error(`Several clients are in games (${games.map((i) => `${i.id}: ${i.game_name ?? i.place_id}`).join(", ")}). Give client_id.`);
  if (ready.length === 1) return ready[0];
  if (ready.length > 1) throw new Error(`Several sandboxes are open (${ready.map((i) => i.id).join(", ")}). Give client_id.`);
  throw new Error("No client is in a game with Luau ready. Join one (join_game) or open a sandbox (launch_sandbox), then wait_for_client.");
}

const errorLines = (lines: LogLine[]) => lines.filter((l) => l.level === "error").map((l) => l.text);

async function explore(tool: ExploreTool, input: Input, signal?: AbortSignal): Promise<string> {
  const target = await exploreClient(input.client_id);
  const { client_id, ...args } = input;
  void client_id;
  const nonce = newNonce();
  const wait = tool === "decompile" ? 20 : 12;
  const texts = (lines: LogLine[]) => lines.filter((l) => l.instance === target.id && l.level === "print").map((l) => l.text);
  const r = await collect([target.id], exploreSource(tool, args, nonce), wait, signal, (lines) => readChunks(nonce, texts(lines)) != null);
  const state = r.states.find((x) => x.id === target.id)?.state;
  if (!r.sent.length) throw new Error(`Client ${target.id} didn't take the script (${state ?? "not running"}).`);
  const text = readChunks(nonce, texts(r.lines));
  if (text == null) {
    const err = errorLines(r.lines)[0];
    throw new Error(err ? `Client ${target.id} failed to run the explorer: ${err}` : `Client ${target.id} didn't answer within ${wait} s; it may be busy or frozen. read_logs shows its console.`);
  }
  let answer: any;
  try { answer = JSON.parse(text); } catch { throw new Error(`Client ${target.id} sent back an answer that isn't valid JSON.`); }
  if (answer && typeof answer.error === "string") throw new Error(answer.error);
  return clip(formatExplore(tool, answer, clientLabel(target)));
}

// ---------- chat (TextChatService, or the legacy chat in games still on it) ----------

async function chat(action: ChatAction, input: Input, signal?: AbortSignal): Promise<string> {
  const target = await exploreClient(input.client_id);
  if (target.sandbox) throw new Error(`Client ${target.id} is a sandbox, which has no game chat. Use a client that is in a game.`);
  const { client_id, ...args } = input;
  void client_id;
  if (action === "send") {
    const why = chatRefusal(target.id, input.text);
    if (why) throw new Error(why);
  }
  const nonce = newNonce();
  const wait = action === "send" ? 14 : 6 + Math.min(15, Math.max(1, Number(input.listen_seconds ?? 6)));
  const texts = (lines: LogLine[]) => lines.filter((l) => l.instance === target.id && l.level === "print").map((l) => l.text);
  const r = await collect([target.id], chatSource(action, args, nonce), wait, signal, (lines) => readChunks(nonce, texts(lines)) != null);
  const state = r.states.find((x) => x.id === target.id)?.state;
  if (!r.sent.length) throw new Error(`Client ${target.id} didn't take the script (${state ?? "not running"}).`);
  if (action === "send") noteSent(target.id, String(input.text));
  const text = readChunks(nonce, texts(r.lines));
  if (text == null) {
    const err = errorLines(r.lines)[0];
    throw new Error(err ? `Client ${target.id} failed to ${action} the chat: ${err}` : `Client ${target.id} didn't answer within ${wait} s; read_logs shows its console.`);
  }
  let answer: any;
  try { answer = JSON.parse(text); } catch { throw new Error(`Client ${target.id} sent back an answer that isn't valid JSON.`); }
  if (answer && typeof answer.error === "string") throw new Error(answer.error);
  if (action === "read") return clip(formatChat(answer, clientLabel(target)));
  const status = String(answer?.status ?? "unknown");
  const said = `${clientLabel(target)} ${answer?.sent ? "sent" : "did not send"} the message in ${answer?.channel ?? "chat"}: status ${status}`;
  const delivered = answer?.delivered_text != null ? `; Roblox delivered it as “${answer.delivered_text}”${answer.filtered ? " (changed by Roblox's filter)" : ""}` : "";
  const why: Record<string, string> = {
    Floodchecked: " Roblox's rate limit stopped it: wait before sending again.",
    MessageTooLong: " It was too long for Roblox chat.",
    InvalidTextChannelPermissions: " This account can't chat in that channel.",
    InvalidPrivacySettings: " The account's privacy or age settings don't allow chat.",
    TextFilterFailed: " Roblox's filter refused it.",
    ModerationTimeout: " The account is in a chat timeout.",
  };
  return `${said}${delivered}.${why[status] ?? ""}${answer?.note ? ` ${answer.note}` : ""}`;
}

// ---------- the character (sit, stand, jump, walk_to, touch) ----------

/** Where a client is: its place and server, for noticing a teleport. */
const whereNow = (i: Instance) => `${i.place_id ?? "?"}/${i.job_id ?? "?"}`;

/** Says so when a client left for another place or server while a tool ran (a round starting, a game's teleport). */
async function movedOn(before: Instance): Promise<string | null> {
  const now = (await instancesNow()).find((i) => i.id === before.id);
  if (!now) return null;
  if (now.ended_at) return `Client ${before.id} ended (${stage(now)}).`;
  if (whereNow(now) === whereNow(before) && now.phase !== "teleporting") return null;
  return `Client ${before.id} was teleported by the game (from place ${before.place_id ?? "?"} to place ${now.place_id ?? "?"}, stage: ${stage(now)}). It keeps its client id. wait_for with a teleported condition (or wait_for_client) waits until it is ready, then observe: the new place has a different map, so find things again.`;
}

async function move(action: MoveAction, input: Input, signal?: AbortSignal): Promise<string> {
  const target = await exploreClient(input.client_id);
  const { client_id, ...args } = input;
  void client_id;
  const nonce = newNonce();
  const wait = moveWait(action, args);
  const texts = (lines: LogLine[]) => lines.filter((l) => l.instance === target.id && l.level === "print").map((l) => l.text);
  const r = await collect([target.id], moveSource(action, args, nonce), wait, signal, (lines) => readChunks(nonce, texts(lines)) != null);
  const state = r.states.find((x) => x.id === target.id)?.state;
  if (!r.sent.length) throw new Error(`Client ${target.id} didn't take the script (${state ?? "not running"}).`);
  const text = readChunks(nonce, texts(r.lines));
  if (text == null) {
    const left = await movedOn(target);
    if (left) throw new Error(left);
    // The tool answers its own failures (xpcall), so error lines here are the game's own scripts.
    throw new Error(`Client ${target.id} didn't answer within ${wait} s (it may be busy, frozen or in a cutscene). observe or read_logs shows what is going on.`);
  }
  let answer: any;
  try { answer = JSON.parse(text); } catch { throw new Error(`Client ${target.id} sent back an answer that isn't valid JSON.`); }
  if (answer && typeof answer.error === "string") throw new Error(answer.error);
  return clip(formatMove(action, answer, clientLabel(target)));
}

// ---------- wait_for: hooks that wait until something happens ----------

async function waitFor_(input: Input, signal?: AbortSignal): Promise<string> {
  const plan = planWait(input);
  const all = await instancesNow();
  let wanted: number[] = [];
  if (Array.isArray(input.client_ids) && input.client_ids.length) wanted = ids(input.client_ids, "client_ids");
  else if (input.client_id != null) wanted = [num(input.client_id, "client_id")];
  else wanted = [(await exploreClient(undefined)).id];
  if (wanted.length > 20) throw new Error("At most 20 clients in one wait.");
  const clients = wanted.map((id) => {
    const i = all.find((x) => x.id === id);
    if (!i) throw new Error(`Unknown client id ${id}. Use list_clients.`);
    if (i.ended_at && !plan.app.some((c) => c.kind === "client_state")) throw new Error(`Client ${id} isn't running (${stage(i)}), so nothing can happen in it.`);
    if (i.sandbox && plan.conditions.some((c) => c.kind === "teleported" || c.kind === "player_joined" || c.kind === "player_left" || c.kind === "chat_message"))
      throw new Error(`Client ${id} is a sandbox: no players, chat or teleports happen there.`);
    return i;
  });
  return clip(await runWait(plan, clients, { call, sleep, now: () => Date.now() }, signal));
}

/** Where a test runs: the client asked for, else a sandbox (reused, or started). */
async function sandboxClient(signal?: AbortSignal): Promise<{ box: Instance; note: string }> {
  let box = (await instancesNow()).find((i) => i.sandbox && live(i) && i.luau_ready) ?? (await instancesNow()).find((i) => i.sandbox && live(i));
  let note = "";
  if (!box) {
    const r = await launch({ accounts: [], sandbox: 1, target: {}, server_mode: "any", stagger_seconds: 0, options: options(true) }, signal);
    if (!r.ids.length) throw new Error("The sandbox didn't start. Try launch_sandbox.");
    box = (await instancesNow()).find((i) => i.id === r.ids[0])!;
    note = `Started sandbox client ${box.id}. `;
  }
  for (let t = 0; t < 40 && !box.luau_ready; t++) {
    await sleep(500, signal);
    box = (await instancesNow()).find((i) => i.id === box!.id) ?? box;
    if (box.ended_at) throw new Error(`The sandbox ended: ${stage(box)}`);
  }
  if (!box.luau_ready) throw new Error("The sandbox isn't ready after 20 s.");
  return { box, note };
}

async function testScript(input: Input, signal?: AbortSignal): Promise<string> {
  const source = text(input.source, "source");
  let target: Instance, note = "";
  if (input.client_id != null) {
    target = await readyClient(num(input.client_id, "client_id"));
    if (!target.luau_ready) throw new Error(`Client ${target.id} is still loading (${stage(target)}). Call wait_for_client first.`);
  } else ({ box: target, note } = await sandboxClient(signal));
  const wait = Math.min(30, Math.max(1, Math.floor(Number(input.wait_seconds) || 6)));
  const watch = Math.min(10, Math.max(0, Math.floor(Number(input.watch_seconds ?? 1))));
  const nonce = newNonce();
  let endedAt = 0;
  const own = (lines: LogLine[]) => lines.filter((l) => l.instance === target.id);
  const report = (lines: LogLine[]): TestReport | null => {
    for (const l of own(lines)) {
      const t = l.level === "print" ? readTest(nonce, l.text) : null;
      if (t && "report" in t) return t.report;
    }
    return null;
  };
  // After the script returns, keep listening for watch seconds: errors from threads it spawned show up then.
  const r = await collect([target.id], testSource(source, nonce), wait + watch, signal, (lines) => {
    if (!report(lines)) return false;
    endedAt ||= Date.now();
    return Date.now() - endedAt >= watch * 1000;
  });
  if (!r.sent.length) throw new Error(`Client ${target.id} didn't take the script (${r.states[0]?.state ?? "not running"}).`);
  const rep = report(r.lines);
  const started = own(r.lines).some((l) => l.level === "print" && (readTest(nonce, l.text) as { start?: true } | null)?.start);
  let afterEnd = false;
  const output: string[] = [];
  const later: string[] = [];
  for (const l of own(r.lines)) {
    const tagged = l.level === "print" ? readTest(nonce, l.text) : null;
    if (tagged) { if ("report" in tagged) afterEnd = true; continue; }
    if (/^\[rove-ai[ -]/.test(l.text)) continue;
    const line = `${l.level}: ${l.text.length > 400 ? `${l.text.slice(0, 400)}…` : l.text}`;
    (afterEnd ? later : output).push(line);
  }
  const status = rep?.status ?? (started ? "still_running" : "no_answer");
  const verdict =
    status === "ok" ? (later.some((l) => l.startsWith("error")) ? "Ran without an error, but something it started errored afterwards." : "Ran without errors.")
    : status === "error" ? `Failed with a runtime error${rep?.line ? ` on line ${rep.line}` : ""}.`
    : status === "compile_error" ? `Didn't compile${rep?.line ? ` (line ${rep.line})` : ""}; nothing ran.`
    : status === "still_running" ? `Still running after ${wait} s (it yields or loops). It keeps running in the client; output so far is below.`
    : `Client ${target.id} didn't answer within ${wait} s.`;
  return note + clip({
    client: target.id, sandbox: target.sandbox || undefined, status, verdict,
    error: rep?.error, line: rep?.line, stack: rep?.stack, returned: rep?.returned, seconds: rep?.seconds,
    output: output.length ? output.slice(-60) : ["(printed nothing)"], output_lines: output.length > 60 ? output.length : undefined,
    after_return: later.length ? later.slice(0, 20) : undefined,
  });
}

async function readyClient(id: number) {
  const i = (await instancesNow()).find((x) => x.id === id);
  if (!i) throw new Error(`Unknown client id ${id}. Use list_clients.`);
  if (i.ended_at) throw new Error(`Client ${id} isn't running (${stage(i)}).`);
  return i;
}

/** Leaves (if needed) and launches the same account again, optionally on a given server. */
async function relaunch(i: Instance, jobId: string | null, signal?: AbortSignal) {
  if (i.sandbox || !i.account_id) throw new Error("Sandboxes don't join servers; use launch_sandbox for a fresh one.");
  if (i.private) throw new Error("That client is on a private server; use join_private_server to go back.");
  if (!i.place_id) throw new Error("Rove doesn't know which game that client was in.");
  if (!i.ended_at) {
    await call("instances_stop", { ids: [i.id] });
    for (let t = 0; t < 20; t++) {
      await sleep(400, signal);
      if ((await instancesNow()).find((x) => x.id === i.id)?.ended_at) break;
    }
  }
  return launch(gameRequest([i.account_id], { place_id: i.place_id, job_id: jobId, game_name: i.game_name }), signal);
}

async function universeOf(placeId: number) {
  const g = await call<GameDetails>("game_details", { placeId });
  if (!g.universe_id) throw new Error("Couldn't find that game's universe.");
  return g;
}

async function findFriend(accountId: string, who: string): Promise<Friend> {
  const want = who.trim().replace(/^@/, "").toLowerCase();
  let offset: number | null = 0;
  for (let page = 0; page < 10 && offset != null; page++) {
    const p: FriendsPage = await call<FriendsPage>("friends_list", { accountId, offset });
    const hit = p.friends.find((f) => String(f.user_id) === want || f.name?.toLowerCase() === want || f.display_name?.toLowerCase() === want);
    if (hit) return hit;
    offset = p.next;
  }
  throw new Error(`No friend called “${who}” on that account. Use list_friends.`);
}

type GuiItem = { id: string; class: string; name: string; text?: string; x: number; y: number; w: number; h: number; clickable?: boolean };

// ---------- the network inspector, remote spy and packet controls ----------
// Per client, off by default. Capture is turned on only for as long as a tool
// watches and then put back the way it was. The controls change what the
// client sends; games' anti-cheat may kick or ban for that, so every result
// that changes them says so.

const NET_BLOCK: NetBlockCategory[] = ["movement", "physics", "animation", "chat", "remotes", "touches"];
const NET_IGNORE: NetIgnoreCategory[] = ["other_physics", "other_animation"];
const KICK_WARNING = "Warning: games' anti-cheat may kick or ban an account whose traffic stops, stalls or changes like this; test on an alt, not a main account.";
const remotePath = (v: unknown) => text(v, "remote path", 500).trim();

/** The client to inspect: the one asked for, else the only one in a game. Sandboxes have no connection. */
async function netClient(id: unknown): Promise<Instance> {
  if (id != null) {
    const i = await readyClient(num(id, "client_id"));
    if (i.sandbox) throw new Error(`Client ${i.id} is a sandbox: it has no game connection to inspect.`);
    return i;
  }
  const games = (await instancesNow()).filter((i) => !i.ended_at && !i.sandbox);
  if (games.length === 1) return games[0];
  if (games.length > 1) throw new Error(`Several clients are in games (${games.map((i) => `${i.id}: ${i.game_name ?? i.place_id}`).join(", ")}). Give client_id.`);
  throw new Error("No client is in a game. Join one (join_game), then wait_for_client.");
}

function pickList<T extends string>(v: unknown, allowed: readonly T[], what: string): T[] {
  if (v == null) return [];
  const list = (Array.isArray(v) ? v : [v]).map(String);
  const bad = list.filter((x) => !allowed.includes(x as T));
  if (bad.length) throw new Error(`Unknown ${what}: ${bad.join(", ")}. Use ${allowed.join(", ")}.`);
  return [...new Set(list)] as T[];
}

const kb = (bytes: number) => Math.round((bytes / 1024) * 10) / 10;
const secs = (ms: number) => Math.round(ms / 100) / 10;

/** The controls that are on, in words (empty when everything is off). */
function controlsText(c: NetControls | undefined): string[] {
  if (!c) return [];
  const out: string[] = [];
  if (c.freeze) out.push("character frozen (movement and physics not sent)");
  const blocked = NET_BLOCK.filter((k) => c.block?.[k]);
  if (blocked.length) out.push(`blocking ${blocked.join(", ")}`);
  if (c.block_remotes?.length) out.push(`blocking remote${c.block_remotes.length > 1 ? "s" : ""} ${c.block_remotes.join(", ")}`);
  if (c.hold?.active) out.push(`holding outgoing traffic (${secs(c.hold.remaining_ms)} s left, ${c.hold.queued} packets queued)`);
  if (c.hold?.delay_ms) out.push(`delaying outgoing traffic by ${c.hold.delay_ms} ms`);
  const ignored = NET_IGNORE.filter((k) => c.ignore?.[k]).map((k) => (k === "other_physics" ? "other players' physics" : "other players' animations"));
  if (ignored.length) out.push(`ignoring ${ignored.join(" and ")}`);
  return out;
}
function controlsResult(c: NetControls, did: string) {
  const on = controlsText(c);
  return clip({
    done: did, active: on.length ? on : ["nothing: the client sends and receives normally"],
    counters: c.counters, warning: on.length ? KICK_WARNING : undefined,
  });
}

/** Turns capture (log or spy) on for `seconds`, runs `read`, and puts it back as it was, also on abort or error. */
async function captured<T>(instance: number, kind: "log" | "spy", seconds: number, signal: AbortSignal | undefined, read: (after?: number) => Promise<T>) {
  const before = await call<NetStats>("net_stats", { instance });
  const wasOn = !!before[kind];
  if (seconds <= 0) return { result: await read(), wasOn, before, watched: 0 };
  let turnedOn = false;
  try {
    if (!wasOn) {
      await call("net_set", { instance, [kind]: true });
      turnedOn = true;
    }
    const start = kind === "log"
      ? (await call<NetLog>("net_log", { instance, limit: 1 })).seq
      : (await call<NetSpy>("net_spy", { instance, limit: 1 })).seq;
    await sleep(seconds * 1000, signal);
    return { result: await read(start), wasOn, before, watched: seconds };
  } finally {
    if (turnedOn) await call("net_set", { instance, [kind]: false }).catch(() => undefined);
  }
}

function packetLine(p: NetPacket) {
  const summary = p.summary.length > 160 ? `${p.summary.slice(0, 159)}…` : p.summary;
  return `${(p.t / 1000).toFixed(2)}s ${p.dir} ${p.name} ${p.category} ${p.size} B${p.action ? ` [${p.action}]` : ""}: ${summary}`;
}

function packetSummary(packets: NetPacket[]) {
  const byCategory: Record<string, { in: number; out: number; bytes: number }> = {};
  const byType = new Map<string, { dir: string; name: string; packets: number; bytes: number }>();
  for (const p of packets) {
    const c = (byCategory[p.category] ??= { in: 0, out: 0, bytes: 0 });
    c[p.dir] += 1;
    c.bytes += p.size;
    const key = `${p.dir} ${p.name}`;
    const t = byType.get(key) ?? { dir: p.dir, name: p.name, packets: 0, bytes: 0 };
    t.packets += 1;
    t.bytes += p.size;
    byType.set(key, t);
  }
  const acted = packets.filter((p) => p.action);
  return {
    by_category: byCategory,
    top_types: [...byType.values()].sort((a, b) => b.packets - a.packets).slice(0, 10),
    controls_acted: acted.length ? Object.fromEntries(["blocked", "held", "ignored"].map((a) => [a, acted.filter((p) => p.action === a).length])) : undefined,
  };
}

function spySummary(calls: NetRemoteCall[]) {
  type Row = { path: string; class: string; out: number; in: number; kinds: Record<string, number>; first_args?: string; last_args?: string;
    scripts: string[]; returns?: number; last_return?: string; errors?: number; last_error?: string; blocked?: number };
  const rows = new Map<string, Row>();
  const argsText = (a: string[]) => { const t = `(${a.join(", ")})`; return t.length > 200 ? `${t.slice(0, 199)}…` : t; };
  for (const c of calls) {
    const r = rows.get(c.path) ?? { path: c.path, class: c.class, out: 0, in: 0, kinds: {}, scripts: [] };
    r[c.dir] += 1;
    r.kinds[c.kind] = (r.kinds[c.kind] ?? 0) + 1;
    if (c.kind === "Return") { r.returns = (r.returns ?? 0) + 1; r.last_return = argsText(c.args); }
    else if (c.kind === "Error") { r.errors = (r.errors ?? 0) + 1; r.last_error = c.args.join(", ").slice(0, 200); }
    else {
      r.first_args ??= argsText(c.args);
      r.last_args = argsText(c.args);
    }
    if (c.script && !r.scripts.includes(c.script) && r.scripts.length < 5) r.scripts.push(c.script);
    if (c.blocked) r.blocked = (r.blocked ?? 0) + 1;
    rows.set(c.path, r);
  }
  return [...rows.values()]
    .sort((a, b) => b.out + b.in - (a.out + a.in))
    .slice(0, 40)
    .map((r) => ({ ...r, scripts: r.scripts.length ? r.scripts : undefined, last_args: r.last_args === r.first_args ? undefined : r.last_args }));
}

function statsForModel(s: NetStats, i: Instance) {
  const top = (dir: "in" | "out") => (s.types ?? []).filter((t) => t.dir === dir).sort((a, b) => b.bytes - a.bytes).slice(0, 8)
    .map((t) => ({ type: t.name, packets: t.packets, kb: kb(t.bytes) }));
  const on = controlsText(s.controls);
  return {
    client: i.id, game: i.game_name ?? undefined, connected: s.connected, uptime_s: Math.round(s.uptime_ms / 1000),
    capture: { packet_log: s.log, remote_spy: s.spy, buffered_packets: s.log_size, buffered_calls: s.spy_size },
    rates: { in_packets_s: Math.round(s.rates.in_pps), out_packets_s: Math.round(s.rates.out_pps), in_kb_s: kb(s.rates.in_bps), out_kb_s: kb(s.rates.out_bps) },
    totals: { in: { packets: s.totals.in.packets, kb: kb(s.totals.in.bytes) }, out: { packets: s.totals.out.packets, kb: kb(s.totals.out.bytes) } },
    top_in: top("in"), top_out: top("out"),
    categories: (s.categories ?? []).map((c) => ({ dir: c.dir, category: c.category, packets: c.packets, kb: kb(c.bytes) })),
    controls: on.length ? on : "all off", counters: s.controls?.counters,
  };
}

/** Runs tagged Luau in one client and returns its JSON answer (the explorer's protocol). */
async function taggedRun(target: Instance, source: (nonce: string) => string, wait: number, signal?: AbortSignal): Promise<any> {
  const nonce = newNonce();
  const texts = (lines: LogLine[]) => lines.filter((l) => l.instance === target.id && l.level === "print").map((l) => l.text);
  const r = await collect([target.id], source(nonce), wait, signal, (lines) => readChunks(nonce, texts(lines)) != null);
  if (!r.sent.length) throw new Error(`Client ${target.id} didn't take the script (${r.states.find((x) => x.id === target.id)?.state ?? "not running"}).`);
  const out = readChunks(nonce, texts(r.lines));
  if (out == null) {
    const err = errorLines(r.lines)[0];
    throw new Error(err ? `Client ${target.id} failed: ${err}` : `Client ${target.id} didn't answer within ${wait} s. read_logs shows its console.`);
  }
  let answer: any;
  try { answer = JSON.parse(out); } catch { throw new Error(`Client ${target.id} sent back an answer that isn't valid JSON.`); }
  if (answer && typeof answer.error === "string") throw new Error(answer.error);
  return answer;
}

async function network(name: string, input: Input, signal?: AbortSignal): Promise<string> {
  if (name === "fire_remote") {
    const target = await exploreClient(input.client_id);
    if (target.sandbox) throw new Error(`Client ${target.id} is a sandbox: it has no game server to fire remotes at.`);
    const path = remotePath(input.path);
    let args: unknown = input.args ?? [];
    if (typeof input.args_json === "string" && input.args_json.trim()) {
      try { args = JSON.parse(input.args_json); } catch { throw new Error("args_json isn't valid JSON: give a JSON array like [1, \"Sword\"]."); }
    }
    if (!Array.isArray(args)) throw new Error("The arguments must be a JSON array, in order.");
    if (args.length > 32) throw new Error("At most 32 arguments.");
    if (JSON.stringify(args).length > 20_000) throw new Error("The arguments are too large (max 20,000 characters of JSON).");
    const method = input.method == null ? undefined : String(input.method);
    if (method && method !== "FireServer" && method !== "InvokeServer") throw new Error("method is FireServer or InvokeServer.");
    const timeout = Math.min(30, Math.max(1, Math.floor(Number(input.timeout_seconds) || 10)));
    const answer = await taggedRun(target, (nonce) => fireRemoteSource({ path, args, method, timeout }, nonce), timeout + 8, signal);
    const verdict = answer.fired ? `Fired ${answer.path} with ${plural(answer.args, "argument")}.`
      : answer.timed_out ? `Invoked ${answer.path}; the server didn't answer within ${timeout} s.`
      : answer.error ? `Invoked ${answer.path}; it raised an error.`
      : `Invoked ${answer.path}; it returned ${plural(answer.returned?.length ?? 0, "value")}.`;
    return clip({ client: target.id, verdict, ...answer, note: "Sent through the game's own remote, like a script in the client would. The game's server decides what it does." });
  }
  const target = await netClient(input.client_id);
  const instance = target.id;
  switch (name) {
    case "packet_stats":
      return clip(statsForModel(await call<NetStats>("net_stats", { instance }), target));
    case "packet_log": {
      const seconds = input.seconds == null ? 5 : Math.min(30, Math.max(0, Math.floor(Number(input.seconds) || 0)));
      const limit = Math.min(200, Math.max(1, Math.floor(Number(input.limit) || 40)));
      const filter = {
        dir: input.dir === "in" || input.dir === "out" ? input.dir : undefined,
        category: typeof input.category === "string" && input.category ? input.category : undefined,
        text: typeof input.text === "string" && input.text.trim() ? input.text.trim().slice(0, 100) : undefined,
      };
      const { result: log, wasOn, watched } = await captured(instance, "log", seconds, signal,
        (after) => call<NetLog>("net_log", { instance, after, limit: 2000, ...filter }));
      const stats = await call<NetStats>("net_stats", { instance });
      const packets = log.packets ?? [];
      if (!packets.length) {
        return !watched && !wasOn
          ? "The packet log is off for this client, so nothing is buffered. Call packet_log with seconds to capture for a while."
          : `No packets${Object.values(filter).some(Boolean) ? " matching those filters" : ""} ${watched ? `in ${watched} s` : "in the buffer"}.`;
      }
      return clip({
        client: instance, captured: watched ? `${watched} s (capture ${wasOn ? "was already on" : "turned on for this and off again"})` : "what was buffered",
        packets: packets.length, rates: statsForModel(stats, target).rates, ...packetSummary(packets),
        last: packets.slice(-limit).map(packetLine), earlier_rows_not_shown: packets.length > limit ? packets.length - limit : undefined,
      });
    }
    case "spy_remotes": {
      const seconds = input.seconds == null ? 10 : Math.min(60, Math.max(0, Math.floor(Number(input.seconds) || 0)));
      const filter = typeof input.text === "string" && input.text.trim() ? input.text.trim().slice(0, 100) : undefined;
      const { result: spy, wasOn, watched } = await captured(instance, "spy", seconds, signal,
        (after) => call<NetSpy>("net_spy", { instance, after, limit: 2000, text: filter }));
      const calls = spy.calls ?? [];
      if (!calls.length) {
        return !watched && !wasOn
          ? "The remote spy is off for this client, so nothing is buffered. Call spy_remotes with seconds to watch for a while."
          : `No remote calls${filter ? ` matching “${filter}”` : ""} ${watched ? `in ${watched} s` : "in the buffer"}. Many games only fire remotes when the player does something.`;
      }
      return clip({
        client: instance, watched: watched ? `${watched} s (spy ${wasOn ? "was already on" : "turned on for this and off again"})` : "what was buffered",
        calls: calls.length, outgoing: calls.filter((c) => c.dir === "out").length, incoming: calls.filter((c) => c.dir === "in").length,
        remotes: spySummary(calls),
      });
    }
    case "freeze_character": {
      const on = input.on !== false;
      const seconds = input.seconds == null ? 0 : Math.min(60, Math.max(0, Math.floor(Number(input.seconds) || 0)));
      if (!on) return controlsResult(await call<NetControls>("net_control", { instance, freeze: false }), `Unfroze client ${instance}: its character's movement is sent again and the server catches up.`);
      const c = await call<NetControls>("net_control", { instance, freeze: true });
      if (!seconds) return controlsResult(c, `Froze client ${instance}: it keeps simulating locally but stops sending its character's movement and physics. Call freeze_character with on false to release.`);
      try {
        await sleep(seconds * 1000, signal);
      } finally {
        await call<NetControls>("net_control", { instance, freeze: false }).catch(() => undefined);
      }
      const after = (await call<NetStats>("net_stats", { instance })).controls;
      return controlsResult(after, `Froze client ${instance} for ${seconds} s, then released it; the server caught up with where the character is now. Check list_clients that it is still in the game.`);
    }
    case "block_traffic": {
      const cats = pickList(input.categories, NET_BLOCK, "category");
      const ignore = pickList(input.ignore, NET_IGNORE, "ignore option");
      const paths: string[] = (Array.isArray(input.remote_paths) ? input.remote_paths : input.remote_paths == null ? [] : [input.remote_paths]).map(remotePath);
      if (paths.length > 20) throw new Error("At most 20 remote paths at once.");
      const hold = input.hold_seconds == null ? undefined : Math.min(60, Math.max(0, Math.floor(Number(input.hold_seconds) || 0)));
      const delay = input.delay_ms == null ? undefined : Math.min(5000, Math.max(0, Math.floor(Number(input.delay_ms) || 0)));
      if (!cats.length && !ignore.length && !paths.length && !hold && !delay) throw new Error("Nothing to block: give categories, remote_paths, ignore, hold_seconds or delay_ms.");
      const patch: NetControlPatch = {};
      if (cats.length) patch.block = Object.fromEntries(cats.map((k) => [k, true]));
      if (ignore.length) patch.ignore = Object.fromEntries(ignore.map((k) => [k, true]));
      if (hold) patch.hold_seconds = hold;
      if (delay) patch.delay_ms = delay;
      let c = await call<NetControls>("net_control", { instance, ...patch });
      for (const p of paths) c = await call<NetControls>("net_control", { instance, block_remote: p });
      const did = [cats.length ? `blocked ${cats.join(", ")}` : "", paths.length ? `blocked ${paths.join(", ")}` : "",
        hold ? `holding outgoing traffic for ${hold} s, then releasing it in order` : "", delay ? `delaying outgoing traffic by ${delay} ms` : "",
        ignore.length ? `ignoring ${ignore.join(", ")}` : ""].filter(Boolean).join("; ");
      return controlsResult(c, `Client ${instance}: ${did}. Keepalives, acks and login traffic always go through.`);
    }
    case "unblock_traffic": {
      if (input.all === true) return controlsResult(await call<NetControls>("net_control", { instance, reset: true }), `Turned every control off for client ${instance} and released anything held.`);
      const cats = pickList(input.categories, NET_BLOCK, "category");
      const ignore = pickList(input.ignore, NET_IGNORE, "ignore option");
      const paths: string[] = (Array.isArray(input.remote_paths) ? input.remote_paths : input.remote_paths == null ? [] : [input.remote_paths]).map(remotePath);
      const stopHold = input.stop_hold === true;
      if (!cats.length && !ignore.length && !paths.length && !stopHold) throw new Error("Nothing to unblock: give categories, remote_paths, ignore, stop_hold, or all: true.");
      const patch: NetControlPatch = {};
      if (cats.length) patch.block = Object.fromEntries(cats.map((k) => [k, false]));
      if (ignore.length) patch.ignore = Object.fromEntries(ignore.map((k) => [k, false]));
      if (stopHold) { patch.hold_seconds = 0; patch.delay_ms = 0; }
      let c = await call<NetControls>("net_control", { instance, ...patch });
      for (const p of paths) c = await call<NetControls>("net_control", { instance, unblock_remote: p });
      return controlsResult(c, `Client ${instance}: turned those controls off${stopHold ? " and released held traffic" : ""}.`);
    }
    default:
      throw new Error(`Rove doesn't know how to ${name.replace(/_/g, " ")}.`);
  }
}

// ---------- the catalog ----------

/** Plain-language one-liner for the action card. */
export function describe(name: string, input: Input): string {
  const s = useStore.getState();
  const acct = (id: string) => { const a = s.accounts.find((x) => x.id === id); return a ? a.alias || a.display_name || a.name : id; };
  const who = (list: unknown, fallback = "your first account") => (Array.isArray(list) && list.length ? list.map((x) => acct(String(x))).join(", ") : fallback);
  const script = (id: unknown) => s.scripts.find((x) => x.id === id)?.name ?? String(id);
  const clients = (list: unknown) => { const l = Array.isArray(list) ? list : []; return `client${l.length > 1 ? "s" : ""} ${l.join(", ")}`; };
  const gameName = (i: Input) => i.game_name || (i.place_id ? `place ${i.place_id}` : "the game");
  const on = (i: Input) => (i.client_id ? ` (client ${i.client_id})` : "");
  const clipText = (t: string, max: number) => (t.length > max ? `${t.slice(0, max - 1)}…` : t);
  switch (name) {
    case "list_accounts": return "List your accounts";
    case "check_accounts": return input.account_ids?.length ? `Check the sign-in of ${who(input.account_ids)}` : "Check every account's sign-in";
    case "update_account": return `Update ${acct(String(input.account_id))}'s label`;
    case "remove_accounts": return `Remove ${who(input.account_ids, "accounts")} from Rove`;
    case "list_clients": return "List clients";
    case "wait_for_client": return input.client_ids?.length ? `Wait for ${clients(input.client_ids)} to get in` : "Wait for the new clients to get in";
    case "read_logs": return input.client_id ? `Read client ${input.client_id}'s console` : "Read the console";
    case "client_history": return `Read client ${input.client_id}'s memory over time`;
    case "leave_clients": return `Leave ${clients(input.client_ids)}`;
    case "rejoin": return `Rejoin client ${input.client_id}${input.same_server === false ? " on a new server" : ""}`;
    case "clear_ended": return "Clear ended clients from the list";
    case "cancel_launch": return "Stop the launch in progress";
    case "launch_sandbox": return `Open ${input.count > 1 ? `${input.count} sandboxes` : "a sandbox"}`;
    case "leave_all": return "Leave every running game";
    case "search_games": return `Search games for “${input.query}”`;
    case "game_details": return `Look up place ${input.place_id}`;
    case "list_favorites": return "List your favorite games";
    case "list_recents": return "List recent games";
    case "favorite_game": return `${input.favorite === false ? "Unstar" : "Star"} place ${input.place_id}`;
    case "find_player": return `Find @${String(input.username ?? "").replace(/^@/, "")}`;
    case "join_game": return `Join ${gameName(input)} with ${who(input.account_ids)}${input.job_id ? " on a chosen server" : input.private_link ? " (private server)" : ""}`;
    case "list_servers": return `List servers of place ${input.place_id}`;
    case "join_server": return `Join server ${String(input.job_id ?? "").slice(0, 8)}… of ${gameName(input)} with ${who(input.account_ids)}`;
    case "server_hop": return `Move client ${input.client_id} to another server`;
    case "list_friends": return `List ${input.account_id ? `${acct(String(input.account_id))}'s` : "your"} friends`;
    case "join_friend": return `Join ${input.friend} with ${who(input.account_ids, input.via_account_id ? acct(String(input.via_account_id)) : "your first account")}`;
    case "private_server_info": return `Check private servers in place ${input.place_id}`;
    case "create_private_server": return `Create a free private server in place ${input.place_id}`;
    case "join_private_server": return `Join private server ${input.server_id} with ${who(input.account_ids, input.owner_account_id ? acct(String(input.owner_account_id)) : "its owner")}`;
    case "run_script": return `Run a script in ${clients(input.client_ids)}`;
    case "run_saved_script": return `Run “${script(input.script_id)}” in ${clients(input.client_ids)}`;
    case "run_in_sandbox": return "Run a script in a sandbox";
    case "list_scripts": return "List saved scripts";
    case "read_script": return `Read script ${script(input.script_id)}`;
    case "save_script": return input.script_id ? `Overwrite script ${script(input.script_id)}` : `Save script “${input.name || "untitled"}”`;
    case "rename_script": return `Rename ${script(input.script_id)} to “${input.name}”`;
    case "set_autoexec": return `${input.on ? "Auto-run" : "Stop auto-running"} ${script(input.script_id)}`;
    case "delete_script": return `Delete script ${script(input.script_id)}`;
    case "test_script": return `Test a script in ${input.client_id ? `client ${input.client_id}` : "a sandbox"}`;
    case "find_instances": {
      const what = [input.name ? `“${input.name}”` : "", input.class_name ? `${input.class_name}s` : ""].filter(Boolean).join(" ") || "instances";
      return `Find ${what} in ${input.root || "the game"}${on(input)}`;
    }
    case "get_tree": return `Map ${input.path || "the game"}${input.depth ? ` ${input.depth} levels deep` : ""}${on(input)}`;
    case "get_properties": return `Read the properties of ${input.path}${on(input)}`;
    case "list_remotes": return `List remotes in ${input.root || "the game"}${on(input)}`;
    case "list_scripts_in_game": return `List the scripts in ${input.root || "the game"}${on(input)}`;
    case "decompile": return `Decompile ${input.path}${input.start_line > 1 ? ` from line ${input.start_line}` : ""}${on(input)}`;
    case "sit": return `Sit ${input.path ? `in ${input.path}` : "in the nearest seat"}${on(input)}`;
    case "stand": return `Stand up${on(input)}`;
    case "jump": return `Jump${on(input)}`;
    case "walk_to": return `Walk to ${input.path ?? (Array.isArray(input.position) ? `(${input.position.join(", ")})` : "a spot")}${on(input)}`;
    case "touch": return `Touch ${input.path}${on(input)}`;
    case "observe": return `Look around the character${on(input)}`;
    case "interact": return `Use ${input.path}${on(input)}`;
    case "wait_for": return describeWait(input);
    case "read_chat": return `Read the chat${on(input)}`;
    case "send_chat": return `Say “${clipText(String(input.text ?? ""), 70)}” in chat${on(input)}`;
    case "remember": return `Remember “${clipText(String(input.fact ?? ""), 70)}”`;
    case "forget": {
      const f = useMemory.getState().facts.find((x) => x.id === input.fact_id);
      return f ? `Forget “${clipText(f.text, 70)}”` : `Forget note ${input.fact_id}`;
    }
    case "list_files": return input.folder ? `List files in ${input.folder}` : "List workspace files";
    case "read_file": return `Read ${input.path}`;
    case "write_file": return `${input.overwrite ? "Write (replacing)" : "Write"} ${input.path}`;
    case "make_folder": return `Make folder ${input.path}`;
    case "rename_file": return `Rename ${input.from} to ${input.to}`;
    case "delete_file": return `Delete ${input.path}`;
    case "read_gui": return `Read client ${input.client_id}'s screen`;
    case "click_gui": return `Click ${input.text ? `“${clipText(String(input.text), 40)}”` : input.element_id} in client ${input.client_id}`;
    case "type_gui": return `Type into ${input.element_id} in client ${input.client_id}${input.submit ? " and press Enter" : ""}`;
    case "get_settings": return "Read settings";
    case "change_settings": return `Change settings: ${JSON.stringify(input.patch)}`;
    case "open_page": return `Open ${input.page}`;
    case "app_info": return "Check Rove's version";
    case "wait": return `Wait ${input.seconds} s`;
    case "report_bug": return `Report a bug${input.priority && input.priority !== "low" ? ` (${input.priority})` : ""}`;
    case "my_reports": return "Check your bug reports";
    case "packet_log": return input.seconds === 0 ? `Read the packet log${on(input)}` : `Capture ${input.seconds ?? 5} s of packets${on(input)}`;
    case "spy_remotes": return `Watch remote calls${input.seconds === 0 ? "" : ` for ${input.seconds ?? 10} s`}${on(input)}`;
    case "packet_stats": return `Read network stats${on(input)}`;
    case "freeze_character": return input.on === false ? `Unfreeze the character${on(input)}` : `Freeze the character${input.seconds ? ` for ${input.seconds} s` : ""}${on(input)}`;
    case "block_traffic": {
      const parts = [...(Array.isArray(input.categories) ? input.categories : []), ...(Array.isArray(input.remote_paths) ? input.remote_paths : []),
        ...(input.hold_seconds ? [`hold ${input.hold_seconds} s`] : []), ...(input.delay_ms ? [`delay ${input.delay_ms} ms`] : []),
        ...(Array.isArray(input.ignore) ? input.ignore.map((x: string) => `ignore ${String(x).replace("_", " ")}`) : [])];
      return `Block ${parts.join(", ") || "traffic"}${on(input)}`;
    }
    case "unblock_traffic": return input.all ? `Turn every network control off${on(input)}` : `Unblock ${[...(Array.isArray(input.categories) ? input.categories : []), ...(Array.isArray(input.remote_paths) ? input.remote_paths : []), ...(input.stop_hold ? ["held traffic"] : []), ...(Array.isArray(input.ignore) ? input.ignore.map((x: string) => String(x).replace("_", " ")) : [])].join(", ") || "traffic"}${on(input)}`;
    case "fire_remote": {
      let n = Array.isArray(input.args) ? input.args.length : 0;
      try { if (typeof input.args_json === "string" && input.args_json.trim()) n = (JSON.parse(input.args_json) as unknown[]).length ?? 0; } catch { /* shown as 0 */ }
      const shown = typeof input.args_json === "string" && input.args_json.length <= 80 ? ` ${input.args_json}` : "";
      return `${input.method === "InvokeServer" ? "Invoke" : "Fire"} ${input.path} with ${n} argument${n === 1 ? "" : "s"}${shown}${on(input)}`;
    }
    default: return name.replace(/_/g, " ");
  }
}

export async function runTool(name: string, input: Input, signal?: AbortSignal): Promise<string> {
  const store = useStore.getState();
  switch (name) {
    // ---------- accounts ----------
    case "list_accounts": {
      await store.refreshAccounts();
      await useStore.getState().refreshAccountInfo();
      const s = useStore.getState();
      return clip(s.accounts.map((a) => account(a, s.presence)));
    }
    case "check_accounts": {
      const wanted = Array.isArray(input.account_ids) ? input.account_ids.map(String) : [];
      for (const id of wanted) knownAccount(id);
      const list = await call<Account[]>("accounts_check", { ids: wanted });
      if (Array.isArray(list) && list.length) store.setAccounts(list);
      const shown = (Array.isArray(list) ? list : []).filter((a) => !wanted.length || wanted.includes(a.id));
      const expired = shown.filter((a) => a.status === "expired").length;
      return clip({ summary: `${shown.length - expired} signed in, ${expired} expired${expired ? " (the user signs those in again on the Accounts page)" : ""}.`, accounts: shown.map((a) => account(a)) });
    }
    case "update_account": {
      const a = knownAccount(input.account_id);
      const patch: Record<string, unknown> = {};
      for (const k of ["alias", "note", "group"] as const) if (typeof input[k] === "string") patch[k] = input[k];
      if (typeof input.favorite === "boolean") patch.favorite = input.favorite;
      if (!Object.keys(patch).length) throw new Error("Nothing to change: give alias, note, group or favorite.");
      const list = await call<Account[]>("accounts_update", { ids: [a.id], patch });
      store.setAccounts(list);
      return clip(account(list.find((x) => x.id === a.id) ?? a));
    }
    case "remove_accounts": {
      const list = (Array.isArray(input.account_ids) ? input.account_ids : []).map(String);
      if (!list.length) throw new Error("account_ids is missing");
      for (const id of list) knownAccount(id);
      const left = await call<Account[]>("accounts_remove", { ids: list });
      store.setAccounts(left);
      return `Removed ${plural(list.length, "account")}.`;
    }

    // ---------- clients ----------
    case "list_clients": {
      const list = await instancesNow();
      return list.length ? clip(list.map(client)) : "No clients. Use join_game or launch_sandbox.";
    }
    case "wait_for_client": {
      const timeout = Math.min(120, Math.max(5, Number(input.timeout_seconds) || 60));
      const targets = Array.isArray(input.client_ids) && input.client_ids.length ? ids(input.client_ids, "client_ids") : null;
      if (!targets && !lastLaunch) {
        const pending = (await instancesNow()).filter((i) => !settled(i)).map((i) => i.id);
        if (!pending.length) return "Nothing is joining right now. list_clients shows every client.";
        return waitFor(pending, timeout, signal);
      }
      return waitFor(targets, timeout, signal);
    }
    case "read_logs": {
      const limit = Math.min(300, Math.max(1, Number(input.limit) || 80));
      const only = input.client_id ? num(input.client_id, "client_id") : null;
      const levels: string[] | null = Array.isArray(input.levels) && input.levels.length ? input.levels.map(String) : null;
      const needle = typeof input.contains === "string" && input.contains.trim() ? input.contains.trim().toLowerCase() : null;
      const lines = (await call<LogLine[]>("logs_get", { instance: only, limit: levels || needle ? 1500 : Math.max(limit, 300) }))
        .filter((l) => (only == null || l.instance === only) && (!levels || levels.includes(l.level)) && (!needle || l.text.toLowerCase().includes(needle)));
      // Fold repeats (a game script erroring every frame) so the rest stays readable.
      const folded = foldLines(lines.map(logText), 100000);
      return clip(folded.slice(-limit).join("\n") || "(no output yet)");
    }
    case "client_history": {
      const id = num(input.client_id, "client_id");
      const samples = await call<[number, number][]>("instance_history", { id });
      if (!samples?.length) return `No memory samples for client ${id} yet.`;
      const t0 = samples[0][0];
      const mb = (b: number) => Math.round((b / 1048576) * 10) / 10;
      const step = Math.max(1, Math.ceil(samples.length / 24));
      const picked = samples.filter((_, i) => i % step === 0 || i === samples.length - 1);
      const values = samples.map((x) => x[1]);
      return clip({
        client: id, span_s: Math.round((samples.at(-1)![0] - t0) / 1000), start_mb: mb(values[0]), now_mb: mb(values.at(-1)!),
        min_mb: mb(Math.min(...values)), max_mb: mb(Math.max(...values)),
        samples: picked.map(([t, b]) => ({ s: Math.round((t - t0) / 1000), mb: mb(b) })),
      });
    }
    case "leave_clients": {
      const targets = ids(input.client_ids, "client_ids");
      await store.stop(targets);
      return `Leaving ${plural(targets.length, "client")}. They close within a few seconds.`;
    }
    case "rejoin": {
      const id = num(input.client_id, "client_id");
      const i = (await instancesNow()).find((x) => x.id === id);
      if (!i) throw new Error(`Unknown client id ${id}. Use list_clients.`);
      const same = input.same_server !== false && !!i.job_id;
      const r = await relaunch(i, same ? i.job_id : null, signal);
      return launchText(`Rejoining ${i.game_name ?? `place ${i.place_id}`} as ${i.user_name ?? i.label}${same ? " on the same server" : ""}`, r);
    }
    case "clear_ended": {
      const n = (await instancesNow()).filter((i) => i.ended_at && !i.rejoin_at).length;
      if (!n) return "No ended clients to clear.";
      await store.clearEnded();
      return `Cleared ${plural(n, "ended client")}.`;
    }
    case "cancel_launch": {
      const batch = useStore.getState().batch;
      if (!batch || batch.done) return "Nothing is launching right now.";
      await call("batch_cancel", { id: batch.id });
      return `Stopped the launch after ${batch.launched} of ${batch.total}. Clients already launched keep running.`;
    }
    case "launch_sandbox": {
      const n = Math.min(4, Math.max(1, Math.floor(Number(input.count) || 1)));
      const r = await launch({ accounts: [], sandbox: n, target: {}, server_mode: "any", stagger_seconds: 0, options: options(true) }, signal);
      return launchText(`Opening ${plural(n, "sandbox")}`, r).replace("Joining takes 10-60 seconds", "Sandboxes are ready in a second or two");
    }
    case "leave_all": {
      const n = (await instancesNow()).filter(live).length;
      await store.stopAll();
      return `Leaving ${plural(n, "client")}.`;
    }

    // ---------- games ----------
    case "search_games": {
      const games = await call<GameCard[]>("games_search", { query: text(input.query, "query", 80) });
      return games.length ? clip(games.slice(0, 10).map(({ place_id, name, creator, players, approval }) => ({ place_id, name, creator, players, approval }))) : "No games found.";
    }
    case "game_details": {
      const g = await call<GameDetails>("game_details", { placeId: num(input.place_id, "place_id") });
      return clip({ ...g, description: g.description.slice(0, 600), icon: undefined, thumbnail: undefined });
    }
    case "list_favorites":
    case "list_recents": {
      const saved = await call<{ favorites: GameRef[]; recents: GameRef[] }>("games_saved");
      const list = name === "list_favorites" ? saved.favorites : saved.recents;
      return list.length ? clip(list.map(game)) : name === "list_favorites" ? "No favorite games yet." : "No recent games yet.";
    }
    case "favorite_game": {
      const placeId = num(input.place_id, "place_id");
      const want = input.favorite !== false;
      const saved = await call<{ favorites: GameRef[]; recents: GameRef[] }>("games_saved");
      const known = saved.favorites.find((g) => g.place_id === placeId);
      if (!!known === want) return want ? `${known!.name} is already a favorite.` : "That game isn't a favorite.";
      let ref = known ?? saved.recents.find((g) => g.place_id === placeId);
      if (!ref) {
        const g = await call<GameDetails>("game_details", { placeId });
        ref = { place_id: g.place_id, universe_id: g.universe_id, name: g.name, creator: g.creator, icon: g.icon, last_played: 0 };
      }
      await call("game_favorite", { game: { ...ref, last_played: 0 } });
      await store.refreshSaved();
      return want ? `Added ${ref.name} to favorites.` : `Removed ${ref.name} from favorites.`;
    }
    case "find_player": {
      const username = text(input.username, "username", 21).replace(/^@/, "");
      const f = await call<{ user_id: number; name: string; display_name: string; presence: Presence | null } | null>("user_follow", { name: username });
      if (!f?.user_id) throw new Error(`Couldn't find a Roblox user called ${username}.`);
      const p = f.presence;
      return clip({
        user_id: f.user_id, username: f.name, display_name: f.display_name, now: where(p ?? undefined) ?? "unknown (no signed-in account to ask with)",
        place_id: p?.place_id ?? undefined, server: p?.job_id ?? undefined,
        joinable: !!(p?.place_id && p?.job_id), note: p?.kind === 2 && !p.job_id ? "Their server is hidden by their privacy settings." : undefined,
      });
    }

    // ---------- play ----------
    case "join_game": {
      const chosen = chooseAccounts(input.account_ids);
      if (!input.place_id && !input.private_link) throw new Error("place_id or private_link is required");
      if (input.job_id && !JOB.test(String(input.job_id))) throw new Error("A server id looks like 8-4-4-4-12 hex digits. Use list_servers.");
      const r = await launch(gameRequest(chosen, {
        place_id: input.place_id ? num(input.place_id, "place_id") : null, job_id: input.job_id ? String(input.job_id).toLowerCase() : null,
        private_link: input.private_link || null, game_name: input.game_name || null,
      }, input.server_mode), signal);
      return launchText(`Launching ${plural(chosen.length, "client")}`, r);
    }
    case "list_servers": {
      const r = await call<{ servers: Server[] }>("servers_list", { placeId: num(input.place_id, "place_id"), cursor: null, emptiest: input.sort === "empty" });
      if (!r.servers.length) return "No public servers right now.";
      return clip(r.servers.slice(0, 25).map((x) => ({ ...x, ping: x.ping == null ? undefined : Math.round(x.ping), fps: x.fps == null ? undefined : Math.round(x.fps) })));
    }
    case "join_server": {
      const job = String(input.job_id ?? "");
      if (!JOB.test(job)) throw new Error("A server id looks like 8-4-4-4-12 hex digits. Use list_servers.");
      const chosen = chooseAccounts(input.account_ids);
      const r = await launch(gameRequest(chosen, { place_id: num(input.place_id, "place_id"), job_id: job.toLowerCase(), game_name: input.game_name || null }), signal);
      return launchText(`Launching ${plural(chosen.length, "client")} into server ${job.slice(0, 8)}…`, r);
    }
    case "server_hop": {
      const i = await readyClient(num(input.client_id, "client_id"));
      if (!i.place_id) throw new Error("Rove doesn't know which game that client is in.");
      const { servers } = await call<{ servers: Server[] }>("servers_list", { placeId: i.place_id, cursor: null, emptiest: input.prefer === "empty" });
      const open = servers.filter((x) => x.id !== i.job_id && x.playing < x.max_players);
      if (!open.length) throw new Error("No other public server with room right now.");
      const pick = input.prefer === "empty" ? open.reduce((a, b) => (b.playing < a.playing ? b : a))
        : input.prefer === "full" ? open.reduce((a, b) => (b.playing > a.playing ? b : a))
        : open[Math.floor(Math.random() * open.length)];
      const r = await relaunch(i, pick.id, signal);
      return launchText(`Hopping ${i.user_name ?? i.label} to server ${pick.id} (${pick.playing}/${pick.max_players} players)`, r);
    }
    case "list_friends": {
      const owner = input.account_id ? knownAccount(input.account_id) : firstAccount();
      const p = await call<FriendsPage>("friends_list", { accountId: owner.id, offset: Math.max(0, Math.floor(Number(input.offset) || 0)) });
      const keep = (f: Friend) => input.filter === "in_game" ? ["joinable", "game", "hidden"].includes(f.status) : input.filter === "online" ? f.status !== "offline" : true;
      return clip({
        of: owner.name, total: p.total, in_game: p.in_game, online: p.online, next_offset: p.next ?? undefined,
        friends: p.friends.filter(keep).map((f) => ({ user_id: f.user_id, username: f.name, display_name: f.display_name, status: f.status, game: f.game ?? undefined, place_id: f.presence?.place_id ?? undefined, server: f.presence?.job_id ?? undefined })),
      });
    }
    case "join_friend": {
      const via = input.via_account_id ? knownAccount(input.via_account_id) : firstAccount();
      const f = await findFriend(via.id, text(input.friend, "friend", 40));
      const p = f.presence;
      if (f.status !== "joinable" || !p?.place_id || !p.job_id) {
        const why = f.status === "game" ? `is in ${f.game ?? "a game"} but Roblox hides their server${p?.place_id ? ` (join_game with place ${p.place_id} gets you into the same game)` : ""}`
          : f.status === "hidden" ? "is in a game their privacy settings hide" : f.status === "online" ? "is online but not in a game" : f.status === "studio" ? "is in Roblox Studio" : "is offline";
        throw new Error(`${f.display_name || f.name} ${why}.`);
      }
      const chosen = Array.isArray(input.account_ids) && input.account_ids.length ? chooseAccounts(input.account_ids) : [via.id];
      const r = await launch(gameRequest(chosen, { place_id: p.place_id, job_id: p.job_id, game_name: f.game }), signal);
      return launchText(`Joining ${f.display_name || f.name} in ${f.game ?? `place ${p.place_id}`}`, r);
    }

    // ---------- private servers ----------
    case "private_server_info": {
      const owner = input.account_id ? knownAccount(input.account_id) : firstAccount();
      const g = await universeOf(num(input.place_id, "place_id"));
      const info = await call<PrivateServerInfo>("private_server_info", { accountId: owner.id, universeId: g.universe_id });
      return clip({ game: g.name, owner: owner.name, owner_account_id: owner.id, allowed: info.available, price_robux_per_month: info.price, can_own: info.limit, robux: info.robux ?? undefined, owned: info.owned });
    }
    case "create_private_server": {
      const owner = input.account_id ? knownAccount(input.account_id) : firstAccount();
      const g = await universeOf(num(input.place_id, "place_id"));
      const info = await call<PrivateServerInfo>("private_server_info", { accountId: owner.id, universeId: g.universe_id });
      if (!info.available) throw new Error(`${g.name} doesn't allow private servers.`);
      if (info.price > 0) throw new Error(`A private server in ${g.name} costs R$ ${info.price} a month. Rove AI only makes free ones; the user can buy it on the Play page.`);
      if (info.owned.length >= info.limit) throw new Error(`${owner.name} already owns as many private servers here as Roblox allows: ${info.owned.map((x) => `${x.name} (${x.id})`).join(", ")}. Use join_private_server.`);
      const made = await call<PrivateServerLink>("private_server_create", { accountId: owner.id, universeId: g.universe_id, name: String(input.name || "rove").slice(0, 50), expectedPrice: 0 });
      return clip({ created: true, server_id: made.id, name: made.name, game: g.name, owner_account_id: owner.id, next: "join_private_server with this server_id" });
    }
    case "join_private_server": {
      const owner = input.owner_account_id ? knownAccount(input.owner_account_id) : firstAccount();
      const link = await call<PrivateServerLink>("private_server_link", { accountId: owner.id, serverId: num(input.server_id, "server_id") });
      const chosen = Array.isArray(input.account_ids) && input.account_ids.length ? chooseAccounts(input.account_ids) : [owner.id];
      // The link is a secret: it goes straight to the launch, never into the reply.
      const r = await launch(gameRequest(chosen, { private_link: link.link, game_name: input.game_name || link.name || "Private server" }), signal);
      return launchText(`Joining private server ${link.name || link.id} with ${plural(chosen.length, "account")}`, r);
    }

    // ---------- scripts ----------
    case "run_script":
      return execute(ids(input.client_ids, "client_ids"), text(input.source, "source"), Math.min(20, Math.max(0, Number(input.wait_seconds ?? 3))), signal);
    case "run_saved_script": {
      const source = await call<string>("script_read", { id: String(input.script_id ?? "") });
      if (!source?.trim()) throw new Error("That script is empty or doesn't exist. Use list_scripts.");
      return execute(ids(input.client_ids, "client_ids"), source, Math.min(20, Math.max(0, Number(input.wait_seconds ?? 3))), signal);
    }
    case "run_in_sandbox": {
      const source = text(input.source, "source");
      const { box, note } = await sandboxClient(signal);
      return note + await execute([box.id], source, Math.min(20, Math.max(0, Number(input.wait_seconds ?? 3))), signal);
    }
    case "test_script":
      return testScript(input, signal);
    case "list_scripts": {
      await store.refreshScripts();
      const list = useStore.getState().scripts;
      return list.length ? clip(list.map((s: ScriptMeta) => ({ id: s.id, name: s.name, autoexec: s.autoexec }))) : "No saved scripts yet.";
    }
    case "read_script":
      return clip(await call<string>("script_read", { id: String(input.script_id) }));
    case "save_script": {
      if (typeof input.source !== "string") throw new Error("source is missing");
      if (input.script_id) {
        await call("script_save", { id: String(input.script_id), source: input.source });
        await store.refreshScripts();
        return `Saved over ${useStore.getState().scripts.find((x) => x.id === input.script_id)?.name ?? input.script_id}.`;
      }
      const meta = await call<ScriptMeta>("script_create", { name: String(input.name || "Rove AI script").slice(0, 60), source: input.source });
      await store.refreshScripts();
      return `Saved as “${meta.name}” (${meta.id}).`;
    }
    case "rename_script": {
      const name = text(input.name, "name", 60).trim();
      await call("script_rename", { id: String(input.script_id), name });
      await store.refreshScripts();
      return `Renamed to “${name}”.`;
    }
    case "set_autoexec": {
      const on = input.on === true;
      await call("script_autoexec", { id: String(input.script_id), on });
      await store.refreshScripts();
      const autoexec = useStore.getState().settings?.execution.autoexec;
      return on ? `It now runs in every client as it joins${autoexec === false ? " (once autoexec is turned on in settings: execution.autoexec is off)" : ""}.` : "It no longer runs on join.";
    }
    case "delete_script":
      await call("script_delete", { id: String(input.script_id) });
      await store.refreshScripts();
      return "Deleted.";

    // ---------- looking inside a game (read-only Luau in one client) ----------
    case "find_instances":
    case "get_tree":
    case "get_properties":
    case "list_remotes":
    case "list_scripts_in_game":
    case "decompile":
      return explore(name as ExploreTool, input, signal);

    // ---------- the character ----------
    case "sit":
    case "stand":
    case "jump":
    case "walk_to":
    case "touch":
    case "observe":
    case "interact":
      return move(name as MoveAction, input, signal);
    case "wait_for":
      return waitFor_(input, signal);

    // ---------- chat ----------
    case "read_chat":
      return chat("read", input, signal);
    case "send_chat":
      return chat("send", input, signal);

    // ---------- the network (per client, off by default) ----------
    case "packet_log":
    case "spy_remotes":
    case "packet_stats":
    case "freeze_character":
    case "block_traffic":
    case "unblock_traffic":
    case "fire_remote":
      return network(name, input, signal);

    // ---------- memory ----------
    case "remember": {
      const { fact, existed } = useMemory.getState().add(text(input.fact, "fact", 1000));
      return existed ? `Already remembered as ${fact.id}: “${fact.text}”.` : `Remembered as ${fact.id}: “${fact.text}”. It's kept on this device and comes with every chat.`;
    }
    case "forget": {
      const id = text(input.fact_id, "fact_id", 12).trim();
      const gone = useMemory.getState().remove(id);
      if (!gone) throw new Error(`There is no note ${id}. The remembered notes list the ids.`);
      return `Forgot ${gone.id}: “${gone.text}”.`;
    }

    // ---------- files ----------
    case "list_files": {
      const l = await call<{ entries: { path: string; kind: string; size: number; modified: number }[]; used: number; limit: number } | null>("files_list");
      if (!l) return "The workspace isn't available here.";
      const folder = typeof input.folder === "string" ? input.folder.replace(/^\/+|\/+$/g, "") : "";
      const entries = l.entries.filter((e) => !folder || e.path.startsWith(`${folder}/`));
      return clip({
        used_kb: Math.round(l.used / 1024), limit_mb: Math.round(l.limit / 1048576),
        entries: entries.slice(0, 300).map((e) => ({ path: e.path, kind: e.kind, size: e.kind === "file" ? e.size : undefined, modified: new Date(e.modified).toISOString() })),
        more: entries.length > 300 ? entries.length - 300 : undefined,
      });
    }
    case "read_file": {
      const f = await call<{ path: string; size: number; text?: string; base64?: string; too_large?: boolean } | null>("file_read", { path: text(input.path, "path", 260) });
      if (!f) throw new Error("The workspace isn't available here.");
      if (f.too_large) return `${f.path} is ${Math.round(f.size / 1024)} KB, too large to read here.`;
      if (f.text == null) return `${f.path} is a binary file (${f.size} bytes).`;
      return clip(f.text || "(empty file)");
    }
    case "write_file": {
      const path = text(input.path, "path", 260);
      if (typeof input.text !== "string") throw new Error("text is missing");
      if (looksLikeCookie(input.text)) throw new Error("That looks like a Roblox sign-in cookie. Rove AI never writes those.");
      if (input.overwrite !== true) {
        const l = await call<{ entries: { path: string }[] } | null>("files_list");
        if (l?.entries.some((e) => e.path === path.replace(/^\/+/, ""))) throw new Error(`${path} already exists. Read it first, then write with overwrite: true to replace it.`);
      }
      await call("file_write", { path, text: input.text });
      return `Wrote ${path} (${new Blob([input.text]).size} bytes).`;
    }
    case "make_folder": {
      const path = text(input.path, "path", 260);
      await call("folder_make", { path });
      return `Made ${path}.`;
    }
    case "rename_file": {
      const from = text(input.from, "from", 260), to = text(input.to, "to", 260);
      await call("file_rename", { from, to });
      return `Renamed ${from} to ${to}.`;
    }
    case "delete_file": {
      const path = text(input.path, "path", 260);
      await call("file_delete", { path });
      return `Deleted ${path}.`;
    }

    // ---------- a client's screen ----------
    case "read_gui": {
      const id = num(input.client_id, "client_id");
      await readyClient(id);
      const reply = await call<UiRenderReply>("ui_render", { instance: id });
      if (!reply?.frame) throw new Error("No picture of that client's screen yet. Try again in a moment.");
      const f = reply.frame;
      const q = typeof input.contains === "string" ? input.contains.toLowerCase() : "";
      const items: (GuiItem & { score: number })[] = f.gui
        .filter((o: UiGuiObject) => o.box[2] > 0 && o.box[3] > 0)
        .filter((o) => !q || `${o.name} ${o.text}`.toLowerCase().includes(q))
        .filter((o) => !input.interactive_only || o.interactive || o.class === "TextBox")
        .map((o) => ({
          id: o.id, class: o.class, name: o.name, text: o.text ? o.text.slice(0, 80) : undefined,
          x: Math.round(o.box[0]), y: Math.round(o.box[1]), w: Math.round(o.box[2]), h: Math.round(o.box[3]),
          clickable: o.interactive || o.class === "TextBox" || undefined,
          score: (o.interactive ? 2 : 0) + (o.text ? 1 : 0),
        }));
      const shown = items.length > 150 ? [...items].sort((a, b) => b.score - a.score).slice(0, 150) : items;
      return clip({
        screen: f.viewport, players_in_server: f.players?.length, elements: items.length, shown: shown.length,
        gui: shown.map(({ score, ...rest }) => { void score; return rest; }),
      });
    }
    case "click_gui": {
      const id = num(input.client_id, "client_id");
      await readyClient(id);
      const before = (await call<UiRenderReply>("ui_render", { instance: id }))?.frame;
      let element: string;
      let picked = "";
      if (typeof input.element_id === "string" && input.element_id.trim()) {
        element = text(input.element_id, "element_id", 128);
        const o = before?.gui.find((g) => g.id === element);
        if (before && !o) throw new Error(`There is no element ${element} on client ${id}'s screen now (the GUI may have changed). Call read_gui again, or click by text.`);
        picked = o ? guiName(o) : element;
      } else {
        const want = text(input.text, "element_id or text", 100);
        if (!before) throw new Error("No picture of that client's screen yet. Try again in a moment.");
        const hit = pickGui(before.gui, want, Number(input.index) || 1);
        if (!hit.found) throw new Error(hit.why);
        element = hit.found.id;
        picked = guiName(hit.found) + (hit.note ? ` (${hit.note})` : "");
      }
      await call("ui_gui", { instance: id, action: { kind: "click", id: element } });
      // Let the game react (menus fade out, frames open): look again every
      // half second for up to settle_ms, and stop once the screen changed.
      const settle = Math.min(8000, Math.max(0, Number(input.settle_ms ?? 3000)));
      let after = before;
      for (let waited = 0; waited < settle; waited += 500) {
        await sleep(500, signal);
        after = (await call<UiRenderReply>("ui_render", { instance: id }))?.frame ?? after;
        if (before && after && /^(Gone|New) /.test(guiChanges(before.gui, after.gui))) {
          await sleep(500, signal);
          after = (await call<UiRenderReply>("ui_render", { instance: id }))?.frame ?? after;
          break;
        }
      }
      return `Clicked ${picked}. ${before && after ? guiChanges(before.gui, after.gui) : "read_gui shows what changed."}`;
    }
    case "type_gui": {
      const id = num(input.client_id, "client_id");
      await readyClient(id);
      const el = text(input.element_id, "element_id", 128);
      if (typeof input.text !== "string" || input.text.length > 4096) throw new Error("text is missing or too long");
      if (!input.submit) {
        await call("ui_gui", { instance: id, action: { kind: "text", id: el, text: input.text } });
        return `Typed into ${el}.`;
      }
      // Pressing Enter goes through a focused TextBox, like a person typing.
      await call("ui_gui", { instance: id, action: { kind: "text_focus", id: el } });
      const r = await call<UiRenderReply>("ui_render", { instance: id });
      const focus = r?.frame?.textFocus;
      if (!focus || focus.id !== el) {
        await call("ui_gui", { instance: id, action: { kind: "text", id: el, text: input.text } });
        return `Typed into ${el}, but couldn't press Enter there (it didn't take focus).`;
      }
      await call("ui_gui", { instance: id, action: { kind: "text_edit", id: el, revision: focus.revision, text: input.text } });
      await call("ui_gui", { instance: id, action: { kind: "text_blur", id: el, revision: focus.revision, submitted: true } });
      return `Typed into ${el} and pressed Enter.`;
    }

    // ---------- settings and the app ----------
    case "get_settings": {
      const s = await call<Settings>("settings_get");
      const { identity, onboarding, ...shown } = s;
      void identity; void onboarding;
      return clip(shown);
    }
    case "change_settings": {
      const patch = input.patch;
      if (!patch || typeof patch !== "object" || Array.isArray(patch)) throw new Error("patch is missing");
      const sections = Object.keys(patch);
      const bad = sections.filter((k) => !["launch", "execution", "appearance"].includes(k));
      if (bad.length) throw new Error(`Rove AI can only change launch, execution and appearance settings, not ${bad.join(", ")}.`);
      if (!sections.length) throw new Error("patch is empty");
      const settings = await call<Settings>("settings_set", { patch });
      useStore.setState({ settings });
      applyAppearance(settings);
      return clip({ saved: true, now: Object.fromEntries(sections.map((k) => [k, settings[k as keyof Settings]])) });
    }
    case "open_page": {
      const pages: Page[] = ["home", "accounts", "play", "servers", "execute", "files", "monitor", "uipreview", "network", "settings"];
      if (!pages.includes(input.page)) throw new Error("unknown page");
      store.go(input.page);
      return `Opened ${input.page}.`;
    }
    case "app_info": {
      const i = useStore.getState().info ?? await call<AppInfo>("app_info");
      return clip({ version: i.version, platform: i.platform, arch: i.arch, engine_found: i.worker_found, web: i.web });
    }
    case "wait": {
      const seconds = Math.min(30, Math.max(1, Math.floor(Number(input.seconds) || 1)));
      await sleep(seconds * 1000, signal);
      return `Waited ${seconds} s.`;
    }

    // ---------- reports ----------
    case "report_bug": {
      const body = text(input.text, "text", 4000).trim();
      if (looksLikeCookie(body)) throw new Error("That text contains what looks like a Roblox sign-in cookie. Reports must never include one.");
      const priority: Priority = ["low", "medium", "high"].includes(input.priority) ? input.priority : "low";
      const id = await sendReport(`${body}\n\n(Filed by Rove AI for the user.)`, recentErrors(), buildReportContext(), priority);
      return `Report ${id} sent (${priority} priority). Replies show up under “your reports” in the report dialog.`;
    }
    case "my_reports": {
      await useTickets.getState().refresh();
      const { tickets, error } = useTickets.getState();
      if (error) throw new Error(error);
      if (!tickets.length) return "No reports from this device yet.";
      return clip(tickets.slice(0, 20).map((t) => ({
        id: t.id, sent: new Date(t.at).toISOString(), status: t.state, priority: t.priority, text: t.text.slice(0, 200),
        latest_reply: [...t.thread].reverse().find((m) => m.from === "rove")?.text.slice(0, 400),
      })));
    }

    default:
      throw new Error(`Rove doesn't know how to ${name.replace(/_/g, " ")}.`);
  }
}

export function toolError(e: unknown) {
  return errorText(e) || "It failed.";
}
