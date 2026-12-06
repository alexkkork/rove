// Design-preview backend for running the UI in a plain browser (never used
// inside the app). It simulates clients, logs and Roblox data so layouts can
// be reviewed and screenshotted without accounts or a network.
import { mockAiRun } from "./mock-explore";
import type { Account, GameCard, GameDetails, Instance, LogLine, ScriptMeta } from "./types";

type Listener = (payload: unknown) => void;
const listeners = new Map<string, Set<Listener>>();
const emit = (event: string, payload: unknown) => listeners.get(event)?.forEach((cb) => cb(payload));
const params = new URLSearchParams(location.search);
const empty = params.get("state") === "empty";

const GAMES: GameCard[] = [
  { place_id: 189707, universe_id: 65241, name: "Natural Disaster Survival", creator: "Stickmasterluke", verified: true, players: 9721, approval: 91.2, icon: null },
  { place_id: 192800, universe_id: 47545, name: "Work at a Pizza Place", creator: "Dued1", verified: true, players: 11034, approval: 93.4, icon: null },
  { place_id: 6516141723, universe_id: 2440500124, name: "DOORS", creator: "LSPLASH", verified: true, players: 38211, approval: 94.1, icon: null },
  { place_id: 286090429, universe_id: 111958650, name: "Arsenal", creator: "ROLVe Community", verified: true, players: 14802, approval: 89.6, icon: null },
  { place_id: 2753915549, universe_id: 994732206, name: "Blox Fruits", creator: "Gamer Robot Inc", verified: true, players: 402113, approval: 92.8, icon: null },
  { place_id: 4924922222, universe_id: 1686885941, name: "Brookhaven RP", creator: "Wolfpaq Games", verified: true, players: 512990, approval: 88.3, icon: null },
  { place_id: 920587237, universe_id: 383310974, name: "Adopt Me!", creator: "Uplift Games", verified: true, players: 151240, approval: 90.5, icon: null },
  { place_id: 142823291, universe_id: 66654135, name: "Murder Mystery 2", creator: "Nikilis", verified: true, players: 98110, approval: 87.9, icon: null },
];

let accounts: Account[] = [
  ["Orbit", "orbitfox", "main", "#bca0ff", true, 1284],
  ["Lumen", "lumen_alt01", "alts", "", false, 0],
  ["Quill", "quillstack", "alts", "#85d5cb", false, 45],
  ["Nova Byte", "novabyte_dev", "testing", "#e8c391", false, 0],
  ["Ash", "ashgrove22", "alts", "", false, 12],
  ["Kite", "kite_runner07", "", "", false, null],
].slice(0, empty ? 0 : 6).map(([display, name, group, color, fav, robux], i) => ({
  id: `acc${i + 1}`, user_id: 1_000_000 + i * 7919, name: name as string, display_name: display as string, alias: "", note: "",
  group: group as string, color: color as string, favorite: fav as boolean, order: i, added_at: Date.now() - (i + 2) * 86400e3,
  checked_at: Date.now() - (i + 1) * 3600e3, status: i === 5 ? "expired" : "valid", robux: robux as number | null,
}));

// ?alts=N adds N spare alts (the load test preview needs many accounts).
for (let i = 0; i < Math.min(60, Number(params.get("alts") ?? 0)); i++) {
  accounts.push({ id: `alt${i + 1}`, user_id: 2_000_000 + i, name: `tester_alt${String(i + 1).padStart(2, "0")}`, display_name: `Tester ${i + 1}`, alias: "", note: "",
    group: "load test", color: "", favorite: false, order: 10 + i, added_at: Date.now() - 86400e3, checked_at: Date.now() - 3600e3, status: "valid", robux: 0 });
}

let scripts: ScriptMeta[] = [
  { id: "s1", name: "hello world", autoexec: false, created: Date.now(), updated: Date.now() },
  { id: "s2", name: "esp boxes", autoexec: true, created: Date.now(), updated: Date.now() },
  { id: "s3", name: "server info", autoexec: false, created: Date.now(), updated: Date.now() },
];
const sources: Record<string, string> = {
  s1: `-- Welcome to Rove.\n-- Pick clients on the right, then press ⌘↵ to run this in every one of them.\n\nlocal Players = game:GetService("Players")\nlocal me = Players.LocalPlayer\n\nprint(("hello from %s in %s"):format(me.Name, tostring(game.PlaceId)))\n\nlocal parts = 0\nfor _, item in workspace:GetDescendants() do\n    if item:IsA("BasePart") then\n        parts += 1\n    end\nend\n\nreturn parts, "parts in workspace"\n`,
  s2: `local Players = game:GetService("Players")\nlocal RunService = game:GetService("RunService")\n\nfor _, player in Players:GetPlayers() do\n    print(player.DisplayName, player.UserId)\nend\n`,
  s3: `print(game.JobId, #game:GetService("Players"):GetPlayers(), "players")\nreturn workspace:GetServerTimeNow()\n`,
};

let favorites = [GAMES[1].place_id, GAMES[2].place_id];
const workspace = new Map<string, string | null>([
  ["configs", null],
  ["configs/settings.json", '{\n  "walkspeed": 32,\n  "esp": true\n}\n'],
  ["notes.txt", "written by writefile\n"],
]);

let nextId = 1;
let seq = 1;
const instances: (Instance & { _t0: number; _target: number })[] = [];
const logs: LogLine[] = [];
function log(instance: number, level: string, text: string) {
  const line = { seq: seq++, instance, ts: Date.now(), level, text };
  logs.push(line);
  if (logs.length > 20000) logs.splice(0, 5000);
  pendingLogs.push(line);
}
let pendingLogs: LogLine[] = [];
// The console stress harness (scripts/log-stress.mjs) sends floods of output through here.
(window as unknown as { __roveMockFlood: unknown }).__roveMockFlood = (rows: [number, string, string, Partial<LogLine>?][]) => {
  for (const [instance, level, text, extra] of rows) {
    log(instance, level, text);
    if (extra) Object.assign(pendingLogs[pendingLogs.length - 1], extra);
  }
  emit("rove://logs", pendingLogs);
  pendingLogs = [];
};
let mockDisplay: [number, number] = [1280, 720];

function makeInstance(label: string, accountId: string | null, game: GameCard | null, sandbox = false, age = 0): Instance & { _t0: number; _target: number } {
  const id = nextId++;
  const acc = accounts.find((a) => a.id === accountId);
  return {
    id, account_id: accountId, label, sandbox, user_name: acc?.name ?? null, display_name: acc?.display_name ?? null,
    user_id: acc?.user_id ?? null, place_id: game?.place_id ?? null, job_id: null, private: false,
    game_name: sandbox ? "Local sandbox" : game?.name ?? null, phase: "", status: "starting", luau_ready: false,
    rss: 0, peak: 0, cpu: 0, rtt_ms: null, active_jobs: 0, started_at: Date.now() - age, connected_at: null,
    ended_at: null, end_reason: null, failed: false, rejoin_at: null, generation: 1, pending: 0, ram: [],
    _t0: Date.now() - age, _target: 26e6 + Math.random() * 30e6,
  };
}

if (!empty) {
  const seeds: [string, string, GameCard][] = [
    ["Orbit", "acc1", GAMES[0]], ["Lumen", "acc2", GAMES[0]], ["Quill", "acc3", GAMES[2]],
  ];
  for (const [label, acc, game] of seeds) {
    const inst = makeInstance(label, acc, game, false, 60_000 + Math.random() * 900_000);
    instances.push(inst);
    for (let i = 0; i < 90; i++) inst.ram.push(inst._target * (0.8 + 0.2 * Math.min(1, i / 30)) + Math.sin(i / 5) * 1.2e6);
  }
  const sb = makeInstance("sandbox", null, null, true, 40_000);
  instances.push(sb);
  log(1, "notice", "Joined Natural Disaster Survival as Orbit · server 3f2a9c1e");
  log(1, "input", 'print(("hello from %s in %s"):format(me.Name, … (14 lines)');
  log(1, "print", "hello from orbitfox in 189707");
  log(1, "result", '412, "parts in workspace"');
  log(2, "notice", "Joined Natural Disaster Survival as Lumen · server 3f2a9c1e");
  log(3, "notice", "Joined DOORS as Quill · server 8b91de04");
  log(3, "warn", "Infinite yield possible on 'Workspace.CurrentRooms:WaitForChild(\"0\")'");
  log(4, "notice", "Local sandbox ready. Official Luau VM; fixture world; no Roblox connection.");
}

function step() {
  const now = Date.now();
  for (const inst of instances) {
    if (inst.ended_at) continue;
    const t = now - inst._t0;
    if (params.get("fail") === "join" && !inst.sandbox && t > 1600) {
      inst.ended_at = now; inst.failed = true; inst.status = "ended"; inst.luau_ready = false;
      inst.end_reason = "That server is full";
      log(inst.id, "error", inst.end_reason);
      continue;
    }
    const phase = inst.sandbox ? "sandbox" : t < 700 ? "authenticating" : t < 1700 ? "allocating" : t < 2700 ? "connecting" : "connected";
    if (phase !== inst.phase) {
      inst.phase = phase;
      if (phase === "connected" && !inst.connected_at) {
        inst.connected_at = now;
        inst.job_id = [...crypto.getRandomValues(new Uint8Array(16))].map((b) => b.toString(16).padStart(2, "0")).join("").replace(/(.{8})(.{4})(.{4})(.{4})(.{12})/, "$1-$2-$3-$4-$5");
      }
    }
    inst.luau_ready = inst.sandbox || t > 3400;
    inst.status = inst.sandbox ? "sandbox" : !inst.luau_ready ? ({ authenticating: "signing in", allocating: "joining", connecting: "connecting", connected: "loading" } as Record<string, string>)[phase] ?? "starting" : "in game";
    const base = Math.min(inst._target, 14e6 + t * 9000);
    inst.rss = Math.max(1, base + Math.sin(now / 2300 + inst.id) * 1.4e6 + (Math.random() - 0.5) * 6e5);
    inst.peak = Math.max(inst.peak, inst.rss);
    inst.cpu = inst.luau_ready ? 2 + Math.random() * 6 : 12 + Math.random() * 20;
    inst.rtt_ms = inst.sandbox || phase !== "connected" ? null : 38 + Math.random() * 18;
    inst.ram.push(inst.rss);
    if (inst.ram.length > 90) inst.ram.shift();
  }
  emit("rove://instances", instances.map(strip));
  if (pendingLogs.length) {
    emit("rove://logs", pendingLogs);
    pendingLogs = [];
  }
}
setInterval(step, 1000);
setTimeout(step, 50);

function strip(i: Instance & { _t0?: number; _target?: number }): Instance {
  const { _t0, _target, ...rest } = i;
  void _t0; void _target;
  return { ...rest, ram: [...rest.ram] };
}

function details(placeId: number): GameDetails {
  const g = GAMES.find((x) => x.place_id === placeId) ?? { ...GAMES[0], place_id: placeId, name: `Place ${placeId}` };
  return {
    place_id: g.place_id, universe_id: g.universe_id ?? 1, name: g.name,
    description: "Survive a series of natural disasters on a small island. Earthquakes, floods, tornadoes and more. The last ones standing win.",
    creator: g.creator, verified: g.verified, playing: g.players ?? 0, visits: 2_812_000_000, max_players: 30,
    favorites: 3_120_000, approval: g.approval, genre: "Survival", updated: new Date().toISOString(), icon: null, thumbnail: null,
  };
}

export function mockListen(event: string, cb: Listener): () => void {
  if (!listeners.has(event)) listeners.set(event, new Set());
  listeners.get(event)!.add(cb);
  return () => listeners.get(event)?.delete(cb);
}

export async function mockCall(cmd: string, a: Record<string, any>): Promise<unknown> {
  if (cmd.startsWith("ui_")) {
    // The UI preview polls at ~15 fps: answer like a local client would.
    await new Promise((r) => setTimeout(r, 8));
    const inst = instances.find((i) => i.id === Number(a.instance));
    if (!inst) throw "That client is gone";
    if (inst.ended_at) throw "That client isn't running";
    if (!inst.luau_ready && cmd !== "ui_asset") throw "That client is still loading";
    return (await import("./mock-ui")).mockUi(cmd, a);
  }
  if (cmd.startsWith("loadtest_")) return (await import("./mock-loadtest")).mockLoadTest(cmd, a, accounts);
  if (cmd.startsWith("net_")) {
    await new Promise((r) => setTimeout(r, 25));
    const inst = instances.find((i) => i.id === Number(a.instance));
    if (!inst) throw "That client is gone";
    if (inst.ended_at) throw "That client isn't running";
    if (inst.sandbox) throw "A sandbox has no network connection";
    return (await import("./mock-net")).mockNet(cmd, a, inst.started_at);
  }
  await new Promise((r) => setTimeout(r, 120));
  switch (cmd) {
    case "app_info":
      return { version: "0.1.0", worker: "~/Applications/Rove.app/Contents/MacOS/rove-session-worker", worker_found: true, data_dir: "~/Library/Application Support/wtf.rove.desktop", vault_error: null, platform: "macos", arch: "aarch64" };
    case "settings_get":
    case "settings_set":
      return mockSettings(a.patch);
    case "accounts_list":
      return accounts;
    case "accounts_info":
      return { avatars: {}, presence: Object.fromEntries(accounts.slice(0, 3).map((x, i) => [x.user_id, { user_id: x.user_id, kind: 2, location: i === 2 ? "DOORS" : "Natural Disaster Survival", place_id: null, job_id: null }])) };
    case "accounts_check":
      return accounts.map((x) => ({ ...x, checked_at: Date.now() }));
    case "accounts_add": {
      await new Promise((r) => setTimeout(r, 900));
      return (a.cookies as string[]).map((raw, i) => {
        const text = raw.trim();
        if (text.length < 100 || /\s/.test(text)) return { index: i, ok: false, error: "That doesn't look like a .ROBLOSECURITY cookie" };
        if (/EXPIRED/.test(text)) return { index: i, ok: false, error: "Roblox says this sign-in has expired" };
        const n = accounts.length + 1;
        const acc: Account = { id: `acc${Date.now()}${i}`, user_id: 2_000_000 + n, name: `wizard_apprentice${n}`, display_name: `Apprentice ${n}`, alias: "", note: "", group: a.group ?? "", color: "", favorite: false, order: n, added_at: Date.now(), checked_at: Date.now(), status: "valid", robux: 0 };
        accounts = [...accounts, acc];
        return { index: i, ok: true, name: acc.name, display_name: acc.display_name, user_id: acc.user_id, updated: false };
      });
    }
    case "accounts_update":
      accounts = accounts.map((x) => ((a.ids as string[]).includes(x.id) ? { ...x, ...a.patch } : x));
      return accounts;
    case "accounts_remove":
      accounts = accounts.filter((x) => !(a.ids as string[]).includes(x.id));
      return accounts;
    case "accounts_reorder":
      accounts = (a.ids as string[]).map((id, i) => ({ ...accounts.find((x) => x.id === id)!, order: i }));
      return accounts;
    case "games_search":
      return GAMES.filter((g) => g.name.toLowerCase().includes(String(a.query).toLowerCase()) || String(a.query).length < 3);
    case "game_details":
      return details(a.placeId);
    case "games_saved":
      return { favorites: favorites.map((id) => ref(GAMES.find((g) => g.place_id === id) ?? { ...GAMES[0], place_id: id, name: `Place ${id}` })), recents: [GAMES[0], GAMES[2], GAMES[3], GAMES[4]].map(ref) };
    case "game_favorite": {
      const id = Number(a.game?.place_id);
      favorites = favorites.includes(id) ? favorites.filter((x) => x !== id) : [...favorites, id];
      return favorites.includes(id);
    }
    case "servers_list":
      return {
        servers: Array.from({ length: 18 }, (_, i) => ({
          id: crypto.randomUUID(), playing: Math.max(1, 30 - i * 2 + Math.floor(Math.random() * 3)), max_players: 30,
          fps: 59 + Math.random(), ping: 40 + Math.random() * 120,
        })),
        next: null,
      };
    case "friends_list": {
      const offset = Number(a.offset ?? 0);
      const all = [
        { user_id: 501, name: "orbit_kid", display_name: "Orbit", status: "joinable", presence: { user_id: 501, kind: 2, location: GAMES[0].name, place_id: GAMES[0].place_id, job_id: crypto.randomUUID() }, game: GAMES[0].name },
        { user_id: 502, name: "lanternfish", display_name: "Lantern", status: "game", presence: { user_id: 502, kind: 2, location: GAMES[1].name, place_id: GAMES[1].place_id, job_id: null }, game: GAMES[1].name },
        { user_id: 503, name: "quietmoss", display_name: "Moss", status: "hidden", presence: { user_id: 503, kind: 2, location: "", place_id: null, job_id: null }, game: null },
        { user_id: 504, name: "pebble_04", display_name: "Pebble", status: "online", presence: { user_id: 504, kind: 1, location: "Website", place_id: null, job_id: null }, game: null },
        { user_id: 505, name: "dusk_builder", display_name: "Dusk", status: "studio", presence: { user_id: 505, kind: 3, location: "Studio", place_id: null, job_id: null }, game: null },
        { user_id: 506, name: "nightjar", display_name: "Nightjar", status: "offline", presence: { user_id: 506, kind: 0, location: "", place_id: null, job_id: null }, game: null },
      ].map((f) => ({ ...f, avatar: null }));
      return { total: all.length, in_game: 3, online: 1, offset, next: null, friends: all.slice(offset) };
    }
    case "private_server_info":
      return { universe_id: a.universeId, root_place_id: 1, available: true, price: Number(a.universeId) % 2 ? 100 : 0, limit: 1, owned: [], robux: 0 };
    case "private_server_link":
    case "private_server_create":
      return { id: 1, name: a.name ?? "rove", place_id: 1, link: "https://www.roblox.com/share?code=0123456789abcdef0123456789abcdef&type=Server" };
    case "user_follow":
      return { user_id: 156, name: a.name, display_name: a.name, avatar: null, presence: { user_id: 156, kind: 2, location: GAMES[2].name, place_id: GAMES[2].place_id, job_id: crypto.randomUUID() } };
    case "user_lookup":
      return { user_id: 42, name: a.name, display_name: a.name, avatar: null };
    case "launch": {
      const req = a.request;
      const game = GAMES.find((g) => g.place_id === req.target.place_id) ?? GAMES[0];
      const id = Math.random().toString(16).slice(2, 10);
      const list: (string | null)[] = req.sandbox ? Array(req.sandbox).fill(null) : req.accounts;
      let launched = 0;
      list.forEach((acc: string | null, i: number) =>
        setTimeout(() => {
          const account = accounts.find((x) => x.id === acc);
          const inst = makeInstance(account?.display_name ?? "sandbox", acc, req.sandbox ? null : game, !!req.sandbox);
          instances.push(inst);
          log(inst.id, "notice", req.sandbox ? "Starting a local sandbox (official Luau VM, fixture world, no Roblox connection)" : `Starting a client for ${game.name}`);
          launched++;
          emit("rove://batch", { id, total: list.length, launched, failed: 0, done: launched === list.length, cancelled: false, current: account?.display_name ?? "sandbox", note: "" });
        }, i * 900),
      );
      return id;
    }
    case "batch_cancel":
      return null;
    case "instances_list":
      return instances.map(strip);
    case "instances_stop":
    case "instances_stop_all": {
      const ids: number[] = cmd === "instances_stop_all" ? instances.map((i) => i.id) : a.ids;
      for (const inst of instances.filter((i) => ids.includes(i.id) && !i.ended_at)) {
        inst.ended_at = Date.now(); inst.status = "ended"; inst.luau_ready = false; inst.end_reason = "Left the game";
        log(inst.id, "notice", "Left the game");
      }
      return null;
    }
    case "instances_clear":
      for (const id of a.ids as number[]) {
        const index = instances.findIndex((i) => i.id === id && i.ended_at);
        if (index >= 0) instances.splice(index, 1);
      }
      return null;
    case "instance_history": {
      const inst = instances.find((i) => i.id === a.id);
      return (inst?.ram ?? []).map((v, i) => [Date.now() - (inst!.ram.length - i) * 1000, v]);
    }
    case "chat_history": {
      // Design preview: a little kept chat for the first account in a game.
      const live = instances.find((i) => !i.ended_at && !i.sandbox && i.user_id && i.place_id);
      if (!live) return { places: [], messages: [] };
      const now = Date.now() / 1000;
      const line = (ago: number, from: string, text: string, user: number, job = "a1") => ({ kind: "received", time: now - ago, channel: "RBXGeneral", from, display_name: from.toLowerCase(), user_id: user, text, status: "Success", message_id: `${user}-${ago}`, place_id: live.place_id, job_id: job });
      return {
        places: [{ user_id: live.user_id, place_id: live.place_id, messages: 5, last_time: now - 4 }],
        messages: [
          line(7200, "Lantern", "gg everyone", 11, "old"),
          line(95, "builderman", "anyone want to trade?", 156),
          line(60, "Lantern", "what are you trading", 11),
          line(30, "builderman", "the golden sword", 156),
          line(4, live.display_name ?? "you", "nice", live.user_id!),
        ],
      };
    }
    case "logs_get": {
      const mine = logs.filter((l) => a.instance == null || l.instance === a.instance);
      return mine.slice(-Math.min(5000, Number(a.limit) || 1500));
    }
    // The server keeps the whole history on disk; here it's the array above.
    case "logs_search": {
      const q = String(a.query ?? "");
      if (!q) throw "Type something to search for";
      let re: RegExp;
      try {
        re = new RegExp(a.regex ? q : q.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), a.case ? "" : "i");
      } catch {
        throw "Not a valid pattern";
      }
      const levels = a.level === "errors" ? ["error", "warn"] : a.level === "output" ? ["print", "warn", "result", "error", "input"] : null;
      const limit = Math.min(200, Number(a.limit) || 50);
      const before = a.before_seq ?? Infinity;
      const hits = [];
      for (let i = logs.length - 1; i >= 0 && hits.length < limit; i--) {
        const l = logs[i];
        if (l.seq >= before || l.level === "debug" || (a.instance != null && l.instance !== a.instance) || (levels && !levels.includes(l.level))) continue;
        const m = re.exec(l.text);
        if (m) hits.push({ seq: l.seq, instance: l.instance, ts: l.ts, level: l.level, text: l.text, at: [m.index, m.index + m[0].length] });
      }
      return { hits, next_before: hits.length >= limit ? hits[hits.length - 1].seq : null, took_ms: 1, full_history: true };
    }
    case "logs_around": {
      const mine = logs.filter((l) => l.instance === a.instance);
      const i = mine.findIndex((l) => l.seq >= a.seq);
      return i < 0 ? [] : mine.slice(Math.max(0, i - (a.before ?? 40)), i + (a.after ?? 40) + 1);
    }
    case "execute": {
      const src: string = a.source;
      return (a.ids as number[]).map((id) => {
        const inst = instances.find((i) => i.id === id);
        if (!inst || inst.ended_at) return { id, state: "ended" };
        log(id, "input", src.split("\n").find((l) => l.trim()) ?? "");
        // Rove AI's explorer and test runs answer like a real client would.
        const ai = mockAiRun(src);
        if (ai) {
          for (const line of ai) setTimeout(() => log(id, line.level, line.text), line.after);
          return { id, state: "sent" };
        }
        setTimeout(() => {
          const prints = [...src.matchAll(/print\(([^\n]*)\)/g)].slice(0, 3);
          for (const p of prints) log(id, "print", p[1].replace(/["']/g, "").slice(0, 80) || "(empty)");
          if (/error\(/.test(src)) log(id, "error", `persistent-source:1: ${src.match(/error\(["'](.*?)["']/)?.[1] ?? "error"}`);
          if (/return /.test(src)) log(id, "result", String(Math.floor(200 + Math.random() * 400)));
        }, 300 + Math.random() * 400);
        return { id, state: "sent" };
      });
    }
    // UI preview: one ScreenGui with a button that prints when clicked.
    case "ui_render": {
      const inst = instances.find((i) => i.id === a.instance);
      if (!inst || inst.ended_at) throw "That client isn't running";
      if (a.after === 1) return { ok: true, unchanged: true, sample: 1, age_ms: 40 };
      const [w, h] = mockDisplay;
      const c = (r: number, g: number, b: number) => ({ $color3: [r, g, b] });
      const gui = (id: string, cls: string, box: number[], extra: Record<string, unknown>) => ({
        id, class: cls, name: cls, box: [...box, 0], z: 1, text: "", image: "", interactive: false, pointerTarget: "",
        background: c(1, 1, 1), backgroundTransparency: 0, textColor: c(0, 0, 0), textSize: 14, textScaled: false,
        textTransparency: 0, imageTransparency: 0, textEditable: true, ...extra,
      });
      return {
        ok: true, sample: 1, age_ms: 40,
        frame: {
          version: 2, sequence: 1, viewport: [w, h], parts: [], players: [{ name: "mock", displayName: "Mock", local: true }],
          skippedParts: 0, skippedGui: 0, textFocus: { id: null, revision: 0 }, textEditor: { revision: 0, cursor: 1, anchor: -1 },
          gui: [
            gui("frame1", "Frame", [w / 2 - 150, h / 2 - 80, 300, 160], { background: c(0.12, 0.12, 0.16) }),
            gui("label1", "TextLabel", [w / 2 - 140, h / 2 - 70, 280, 40], { text: "Mock ScreenGui", textColor: c(1, 1, 1), backgroundTransparency: 1, textSize: 20, z: 2 }),
            gui("button1", "TextButton", [w / 2 - 80, h / 2, 160, 44], { text: "Click me", background: c(0.45, 0.35, 0.9), textColor: c(1, 1, 1), interactive: true, pointerTarget: "button1", z: 2 }),
          ],
        },
      };
    }
    case "ui_gui":
      if (a.action?.kind === "click") log(a.instance, "print", `clicked ${a.action.id}`);
      return { ok: true };
    case "ui_asset":
      throw "Assets aren't available in the design preview";
    case "ui_display":
      mockDisplay = a.display?.size ?? mockDisplay;
      return { ok: true, display: a.display, state: "applied_local" };
    // The scripts' workspace (readfile/writefile): folders map to null.
    case "files_list": {
      const entries = [...workspace].map(([path, body]) => ({ path, kind: body == null ? "folder" : "file", size: body?.length ?? 0, modified: Date.now() - 3600e3 }));
      return { entries, used: entries.reduce((n, e) => n + e.size, 0), limit: 256 * 1048576, file_limit: 100 * 1048576, keep_days: 30 };
    }
    case "file_read": {
      const body = workspace.get(a.path);
      if (body === undefined) throw "That file doesn't exist";
      if (body === null) throw "That's a folder";
      return { path: a.path, size: body.length, text: body };
    }
    case "file_write":
      if (workspace.get(a.path) === null) throw "A folder has that name";
      for (let i = a.path.indexOf("/"); i > 0; i = a.path.indexOf("/", i + 1)) workspace.set(a.path.slice(0, i), null);
      workspace.set(a.path, a.text ?? (a.base64 ? atob(a.base64) : ""));
      return { path: a.path };
    case "folder_make":
      workspace.set(a.path, null);
      return { path: a.path };
    case "file_rename": {
      if (!workspace.has(a.from)) throw "That file doesn't exist";
      if (workspace.has(a.to)) throw "Something already has that name";
      for (const [path, body] of [...workspace]) {
        if (path === a.from || path.startsWith(`${a.from}/`)) { workspace.delete(path); workspace.set(a.to + path.slice(a.from.length), body); }
      }
      return { path: a.to };
    }
    case "file_delete":
      if (!workspace.has(a.path)) throw "That file doesn't exist";
      for (const path of [...workspace.keys()]) if (path === a.path || path.startsWith(`${a.path}/`)) workspace.delete(path);
      return null;
    case "scripts_list":
      return scripts;
    case "script_read":
      return sources[a.id] ?? "";
    case "script_create": {
      const meta = { id: `s${Date.now()}`, name: a.name, autoexec: false, created: Date.now(), updated: Date.now() };
      scripts = [...scripts, meta];
      sources[meta.id] = a.source ?? "";
      return meta;
    }
    case "script_save":
      sources[a.id] = a.source;
      return null;
    case "script_rename":
      scripts = scripts.map((s) => (s.id === a.id ? { ...s, name: a.name } : s));
      return null;
    case "script_autoexec":
      scripts = scripts.map((s) => (s.id === a.id ? { ...s, autoexec: a.on } : s));
      return null;
    case "script_delete":
      scripts = scripts.filter((s) => s.id !== a.id);
      return null;
    default:
      return null;
  }
}

function ref(g: GameCard) {
  return { place_id: g.place_id, universe_id: g.universe_id, name: g.name, creator: g.creator, icon: g.icon, last_played: Date.now() - 3600e3 };
}

let settings: any = {
  launch: { lightweight: false, physics: true, lua_memory_mib: 64, minutes: 60, stagger_seconds: 6, auto_rejoin: true, endless: true, server_mode: "same" },
  execution: { autoexec: true, clear_on_run: false },
  appearance: { accent: params.get("accent") ?? "amber", cursor: true, grain: true, reduced_motion: false, sounds: true },
  onboarding: { completed: params.get("tour") !== "on", skipped: false },
};
function mockSettings(patch?: any) {
  if (patch) {
    for (const k of Object.keys(patch)) settings[k] = { ...settings[k], ...patch[k] };
  }
  return JSON.parse(JSON.stringify(settings));
}
