// Design preview only: answers Rove AI's explorer and test runs the way a
// real client would (the same tagged console lines), from a small fake game,
// so the whole explore → write → test → fix loop can be tried in a browser.
import { chunkLines, EXPLORE_HEADER, TEST_HEADER, testLine, unluaString, type TestReport } from "../wizard-ai/explore";
import { CHAT_HEADER } from "../wizard-ai/chat";
import { MOVE_HEADER } from "../wizard-ai/move";

type Node = { name: string; cls: string; kids?: Node[]; props?: Record<string, unknown>; attrs?: Record<string, unknown>; tags?: string[]; src?: string; nil?: boolean };
type Placed = { node: Node; parent: Placed | null };

const part = (name: string, pos: string, extra: Record<string, unknown> = {}): Node => ({ name, cls: "Part", props: { Position: pos, Size: "2, 1, 2", Anchored: true, CanCollide: true, Transparency: "0", Color: "#F5CD30", Material: "Enum.Material.Plastic", ...extra } });

const COIN_MODULE = `-- Reconstructed locally by Tovek V2.7; original source may differ.
local ReplicatedStorage = game:GetService("ReplicatedStorage")
local Remotes = ReplicatedStorage:WaitForChild("Remotes")

local CoinCollector = {}
CoinCollector.Radius = 12

function CoinCollector.collect(coin)
\tif not coin:IsA("BasePart") then
\t\treturn false
\tend
\tRemotes.CollectCoin:FireServer(coin)
\treturn true
end

function CoinCollector.nearest(root)
\tlocal best, bestDistance = nil, math.huge
\tfor _, coin in workspace.Map.Coins:GetChildren() do
\t\tlocal d = (coin.Position - root.Position).Magnitude
\t\tif d < bestDistance then
\t\t\tbest, bestDistance = coin, d
\t\tend
\tend
\treturn best, bestDistance
end

return CoinCollector`;

const WORLD: Node = {
  name: "Game", cls: "DataModel", kids: [
    { name: "Workspace", cls: "Workspace", props: { Gravity: "196.2", StreamingEnabled: false }, kids: [
      part("Baseplate", "0, -8, 0", { Size: "512, 16, 512", Color: "#5B5B5B" }),
      { name: "Map", cls: "Model", kids: [
        { name: "Spawn.Location", cls: "SpawnLocation", props: { Position: "0, 1, 0", Enabled: true, Neutral: true } },
        { name: "Lobby Area", cls: "Folder", kids: [part("Floor", "0, 0, 40"), { name: "ShopSign", cls: "Part", kids: [{ name: "ProximityPrompt", cls: "ProximityPrompt", props: { ActionText: "Open shop", HoldDuration: "0", MaxActivationDistance: "10", Enabled: true } }] }] },
        { name: "Coins", cls: "Folder", attrs: { RespawnSeconds: 30 }, kids: Array.from({ length: 12 }, (_, i) => ({ ...part(`Coin${i + 1}`, `${(i % 4) * 9 - 13}, 3, ${Math.floor(i / 4) * 9 - 9}`, { Size: "2, 2, 0.4" }), tags: ["Coin"], attrs: { Value: 5 } })) },
      ] },
      { name: "orbitfox", cls: "Model", props: { PrimaryPart: "Workspace.orbitfox.HumanoidRootPart" }, kids: [
        { name: "Humanoid", cls: "Humanoid", props: { Health: "100", MaxHealth: "100", WalkSpeed: "16", JumpPower: "50", RigType: "Enum.HumanoidRigType.R15" }, kids: [{ name: "Animator", cls: "Animator" }] },
        part("HumanoidRootPart", "0, 3, 0", { Transparency: "1", CanCollide: false }),
        part("Head", "0, 4.5, 0"),
        { name: "Animate", cls: "LocalScript", props: { Enabled: true }, src: "-- Reconstructed locally by Tovek V2.7; original source may differ.\nlocal Character = script.Parent\nlocal Humanoid = Character:WaitForChild(\"Humanoid\")\nprint(\"animating\", Humanoid)" },
      ] },
      { name: "Camera", cls: "Camera", props: { FieldOfView: "70" } },
    ] },
    { name: "Players", cls: "Players", props: { MaxPlayers: "30", LocalPlayer: "Players.orbitfox" }, kids: [
      { name: "orbitfox", cls: "Player", props: { DisplayName: "Orbit", UserId: "1000000", Character: "Workspace.orbitfox" }, kids: [
        { name: "PlayerGui", cls: "PlayerGui", kids: [
          { name: "ShopGui", cls: "ScreenGui", props: { Enabled: true }, kids: [
            { name: "Frame", cls: "Frame", props: { Visible: false, Size: "{0.4, 0}, {0.5, 0}" }, kids: [
              { name: "BuyButton", cls: "TextButton", props: { Text: "Buy speed (50 coins)", Visible: true } },
              { name: "Coins", cls: "TextLabel", props: { Text: "Coins: 120" } },
            ] },
          ] },
        ] },
        { name: "PlayerScripts", cls: "PlayerScripts", kids: [
          { name: "ClientMain", cls: "LocalScript", props: { Enabled: true }, src: "-- Reconstructed locally by Tovek V2.7; original source may differ.\nlocal CoinCollector = require(script.Parent.CoinCollector)\nprint(\"client ready\", CoinCollector.Radius)" },
          { name: "CoinCollector", cls: "ModuleScript", src: COIN_MODULE },
        ] },
        { name: "Backpack", cls: "Backpack" },
        { name: "leaderstats", cls: "Folder", kids: [{ name: "Coins", cls: "IntValue", props: { Value: "120" } }] },
      ] },
    ] },
    { name: "ReplicatedStorage", cls: "ReplicatedStorage", kids: [
      { name: "Remotes", cls: "Folder", kids: [
        { name: "CollectCoin", cls: "RemoteEvent" }, { name: "BuyItem", cls: "RemoteEvent" },
        { name: "GetShopData", cls: "RemoteFunction" }, { name: "UpdatePosition", cls: "UnreliableRemoteEvent" },
      ] },
      { name: "Modules", cls: "Folder", kids: [{ name: "Config", cls: "ModuleScript", src: "-- Reconstructed locally by Tovek V2.7; original source may differ.\nreturn {\n\tCoinValue = 5,\n\tSpeedPrice = 50,\n}" }] },
      { name: "RoundStarted", cls: "BindableEvent" },
    ] },
    { name: "Run Service", cls: "RunService" },
    { name: "Lighting", cls: "Lighting", props: { ClockTime: "14", Brightness: "2" } },
    { name: "StarterGui", cls: "StarterGui" },
  ],
};
const NIL: Node[] = [{ name: "HiddenRemote", cls: "RemoteEvent", nil: true }, { name: "dance3", cls: "Animation", nil: true }];

const BASES: Record<string, string[]> = {
  Part: ["BasePart", "PVInstance"], SpawnLocation: ["Part", "BasePart", "PVInstance"], Model: ["PVInstance"], Workspace: ["Model", "PVInstance"],
  LocalScript: ["Script", "BaseScript", "LuaSourceContainer"], ModuleScript: ["LuaSourceContainer"], Script: ["BaseScript", "LuaSourceContainer"],
  TextButton: ["GuiButton", "GuiObject", "GuiBase2d"], TextLabel: ["GuiLabel", "GuiObject", "GuiBase2d"], Frame: ["GuiObject", "GuiBase2d"], ScreenGui: ["LayerCollector", "GuiBase2d"],
  IntValue: ["ValueBase"], RemoteEvent: ["BaseRemoteEvent"], UnreliableRemoteEvent: ["BaseRemoteEvent"],
};
const isA = (n: Node, cls: string) => n.cls === cls || cls === "Instance" || (BASES[n.cls] ?? []).includes(cls);
const ident = (s: string) => /^[A-Za-z_][A-Za-z0-9_]*$/.test(s);
const quote = (s: string) => `["${s.replace(/\\/g, "\\\\").replace(/"/g, '\\"')}"]`;

function pathOf(p: Placed): string {
  if (!p.parent && p.node === WORLD) return "game";
  const names: string[] = [];
  let cur: Placed | null = p;
  while (cur && cur.node !== WORLD) { names.unshift(cur.node.name); cur = cur.parent; }
  let out = cur ? "" : "nil";
  for (const n of names) out = ident(n) ? (out ? `${out}.${n}` : n) : `${out || "game"}${quote(n)}`;
  return out;
}
const kidsOf = (p: Placed): Placed[] => (p.node.kids ?? []).map((node) => ({ node, parent: p }));
const ROOT: Placed = { node: WORLD, parent: null };

function segments(path: string): { name: string; quoted: boolean }[] {
  const out: { name: string; quoted: boolean }[] = [];
  const re = /\[\s*(["'])((?:\\.|(?!\1).)*)\1\s*\]|:(?:GetService|FindFirstChild|WaitForChild)\(\s*(["'])(.*?)\3\s*\)|([^.[:]+)/g;
  for (const m of path.trim().matchAll(re)) {
    if (m[2] !== undefined) out.push({ name: m[2].replace(/\\(.)/g, "$1"), quoted: true });
    else if (m[4] !== undefined) out.push({ name: m[4], quoted: true });
    else if (m[5]?.trim()) out.push({ name: m[5].trim(), quoted: false });
  }
  return out;
}

function resolve(path: unknown): Placed {
  const text = typeof path === "string" ? path : "";
  const segs = segments(text);
  let cur: Placed = ROOT;
  let k = 0;
  const low = segs[0]?.name.toLowerCase();
  if (segs[0] && !segs[0].quoted && (low === "game" || low === "datamodel")) k = 1;
  else if (low === "localplayer") { cur = kidsOf(kidsOf(ROOT).find((p) => p.node.name === "Players")!)[0]; k = 1; }
  else if (low === "nil") {
    const node = NIL.find((n) => n.name.toLowerCase() === segs[1]?.name.toLowerCase());
    if (!node) throw new Error(`no nil-parented instance named "${segs[1]?.name ?? ""}"`);
    cur = { node, parent: null }; k = 2;
  }
  while (k < segs.length) {
    const want = segs[k].name;
    let used = 1;
    const find = (name: string) => kidsOf(cur).find((p) => p.node.name === name) ?? kidsOf(cur).find((p) => p.node.name.toLowerCase() === name.toLowerCase())
      ?? (cur === ROOT ? kidsOf(cur).find((p) => p.node.cls.toLowerCase() === name.toLowerCase()) : undefined);
    let hit = find(want);
    if (!hit && !segs[k].quoted) {
      let joined = want;
      for (let extra = 1; extra < 6 && segs[k + extra] && !segs[k + extra].quoted; extra++) {
        joined += `.${segs[k + extra].name}`;
        hit = find(joined);
        if (hit) { used = extra + 1; break; }
      }
    }
    if (!hit) {
      const close = kidsOf(cur).map((p) => p.node.name).filter((n) => n.toLowerCase().includes(want.toLowerCase()) || want.toLowerCase().includes(n.toLowerCase())).slice(0, 6);
      throw new Error(`no instance at ${text} (${pathOf(cur)} has no child named "${want}"${close.length ? `; similar names there: ${close.join(", ")}` : `; it has ${kidsOf(cur).length} children, get_tree lists them`})`);
    }
    cur = hit;
    k += used;
  }
  return cur;
}

function walk(root: Placed, visit: (p: Placed) => void) {
  const stack = [root];
  while (stack.length) {
    const p = stack.pop()!;
    visit(p);
    stack.push(...kidsOf(p).reverse());
  }
}
const lower = (v: unknown) => (typeof v === "string" && v ? v.toLowerCase() : null);
const summary = (list: Placed[], top: number) => {
  const counts = new Map<string, number>();
  for (const p of list) counts.set(p.node.cls, (counts.get(p.node.cls) ?? 0) + 1);
  return [...counts].sort((a, b) => b[1] - a[1]).slice(0, top).map(([c, n]) => `${c} ×${n}`).join(", ");
};

function answer(tool: string, a: Record<string, any>): unknown {
  switch (tool) {
    case "find_instances": {
      const root = resolve(a.root);
      const name = lower(a.name), limit = Math.min(200, Number(a.limit) || 50);
      const matches: { path: string; class: string }[] = [];
      let found = 0;
      const check = (p: Placed) => {
        if (p === root) return;
        if (name && !p.node.name.toLowerCase().includes(name)) return;
        if (a.class_name && !isA(p.node, a.class_name)) return;
        found++;
        if (matches.length < limit) matches.push({ path: pathOf(p), class: p.node.cls });
      };
      walk(root, check);
      if (root === ROOT && (name || a.class_name) && a.include_nil !== false) for (const node of NIL) walk({ node, parent: null }, check);
      return { root: pathOf(root), found, matches, scanned: 64, note: found > matches.length ? `showing ${matches.length} of ${found}; narrow it with name, class_name or root` : found ? undefined : `nothing matched under ${pathOf(root)}` };
    }
    case "get_tree": {
      const root = resolve(a.path);
      const depth = Math.min(5, Number(a.depth) || 2);
      const lines: string[] = [];
      const visit = (p: Placed, d: number) => {
        const kids = kidsOf(p);
        const label = `${ident(p.node.name) ? p.node.name : quote(p.node.name)} · ${p.node.cls}`;
        lines.push(`${"  ".repeat(d)}${label}${d >= depth && kids.length ? `  (+${kids.length} children: ${summary(kids, 3)})` : ""}`);
        if (d < depth) kids.forEach((k) => visit(k, d + 1));
      };
      visit(root, 0);
      return { path: pathOf(root), class: root.node.cls, depth, lines, note: root === ROOT ? "CoreGui and CorePackages are left out" : undefined };
    }
    case "get_properties": {
      const p = resolve(a.path);
      const kids = kidsOf(p);
      return {
        path: pathOf(p), class: p.node.cls, name: p.node.name, parent: p.parent ? pathOf(p.parent) : "nil",
        properties: { Archivable: true, ...(p.node.props ?? {}) }, attributes: p.node.attrs, tags: p.node.tags,
        children: kids.length, child_classes: kids.length ? summary(kids, 6) : undefined,
      };
    }
    case "list_remotes": {
      const root = resolve(a.root);
      const name = lower(a.name);
      const remotes: { path: string; class: string }[] = [];
      const counts: Record<string, number> = {};
      const check = (p: Placed) => {
        if (!["RemoteEvent", "RemoteFunction", "UnreliableRemoteEvent", "BindableEvent", "BindableFunction"].includes(p.node.cls)) return;
        if (name && !p.node.name.toLowerCase().includes(name)) return;
        counts[p.node.cls] = (counts[p.node.cls] ?? 0) + 1;
        remotes.push({ path: pathOf(p), class: p.node.cls });
      };
      walk(root, check);
      if (root === ROOT && a.include_nil !== false) for (const node of NIL) walk({ node, parent: null }, check);
      return { root: pathOf(root), found: remotes.length, counts, remotes, searched_nil: root === ROOT || undefined };
    }
    case "list_scripts_in_game": {
      const root = resolve(a.root);
      const scripts: Record<string, unknown>[] = [];
      walk(root, (p) => {
        if (!["LocalScript", "ModuleScript"].includes(p.node.cls)) return;
        scripts.push({ path: pathOf(p), class: p.node.cls, ...(p.node.cls === "LocalScript" ? { enabled: true } : { required: true }), running: p.node.cls === "LocalScript" });
      });
      return { root: pathOf(root), found: scripts.length, scripts };
    }
    case "decompile": {
      const p = resolve(a.path);
      if (!p.node.src) throw new Error(`${pathOf(p)} is a ${p.node.cls}, not a LocalScript or ModuleScript`);
      const lines = p.node.src.split("\n");
      const from = Math.max(1, Number(a.start_line) || 1);
      const max = Math.min(8000, Number(a.max_chars) || 8000);
      const out: string[] = [];
      let used = 0, to = from - 1;
      for (let i = from; i <= lines.length; i++) {
        if (used + lines[i - 1].length + 1 > max && i > from) break;
        out.push(lines[i - 1]); used += lines[i - 1].length + 1; to = i;
      }
      return { path: pathOf(p), class: p.node.cls, total_lines: lines.length, total_chars: p.node.src.length, from_line: from, to_line: to, next_start_line: to < lines.length ? to + 1 : undefined, source: out.join("\n") };
    }
  }
  throw new Error(`unknown explorer tool ${tool}`);
}

/**
 * If `source` is one of Rove AI's explorer or test runs, the console lines a
 * client would print for it (with a delay in ms for each); otherwise null.
 */
/** The editor's live autocomplete lookup (lib/editor/live.ts): the children at a path of steps. */
function editorChildren(steps: [string, string][]): unknown {
  let cur: Placed = ROOT;
  for (const [kind, name] of steps) {
    const kids = kidsOf(cur);
    const hit = kids.find((p) => p.node.name === name) ?? (kind === "s" ? kids.find((p) => p.node.cls === name) : undefined);
    if (!hit) {
      // Properties that hold instances, as the mock world has them.
      if (name === "LocalPlayer" && cur.node.cls === "Players") { cur = kidsOf(cur)[0]; continue; }
      if (name === "Character" && cur.node.cls === "Player") { cur = resolve("Workspace.orbitfox"); continue; }
      return null;
    }
    cur = hit;
  }
  return { c: cur.node.cls, k: kidsOf(cur).map((p) => [p.node.name, p.node.cls]) };
}

export function mockAiRun(source: string): { level: string; text: string; after: number }[] | null {
  if (source.startsWith("-- Rove editor: lists children")) {
    const m = /^local NONCE, STEPS = ("(?:\\.|[^"\\])*"), ("(?:\\.|[^"\\])*")$/m.exec(source);
    if (!m) return [{ level: "error", text: "editor:2: malformed header", after: 100 }];
    const body = editorChildren(JSON.parse(unluaString(m[2])));
    return chunkLines(unluaString(m[1]), JSON.stringify(body), 3000).map((text, i) => ({ level: "print", text, after: 120 + i * 20 }));
  }
  if (source.startsWith(EXPLORE_HEADER)) {
    const m = /^local NONCE, TOOL, ARGS_JSON = ("(?:\\.|[^"\\])*"), ("(?:\\.|[^"\\])*"), ("(?:\\.|[^"\\])*")$/m.exec(source);
    if (!m) return [{ level: "error", text: "explore:1: malformed header", after: 200 }];
    const nonce = unluaString(m[1]), tool = unluaString(m[2]);
    let body: unknown;
    try { body = answer(tool, JSON.parse(unluaString(m[3]))); } catch (e) { body = { error: e instanceof Error ? e.message : String(e) }; }
    return chunkLines(nonce, JSON.stringify(body), 3000).map((text, i) => ({ level: "print", text, after: 250 + i * 30 }));
  }
  if (source.startsWith(CHAT_HEADER)) {
    const m = /^local NONCE, ACTION, ARGS_JSON = ("(?:\\.|[^"\\])*"), ("(?:\\.|[^"\\])*"), ("(?:\\.|[^"\\])*")$/m.exec(source);
    if (!m) return [{ level: "error", text: "chat:1: malformed header", after: 200 }];
    const nonce = unluaString(m[1]), action = unluaString(m[2]), args = JSON.parse(unluaString(m[3]));
    const body = action === "send"
      ? { chat_system: "TextChatService", channel: args.channel ?? "RBXGeneral", sent: true, status: "Success", delivered_text: String(args.text ?? ""), filtered: false }
      : { chat_system: "TextChatService", source: "history", me: "Orbit", channels: ["RBXGeneral", "RBXSystem (read-only)"], count: 3, messages: [
          { ago_s: 41, channel: "RBXGeneral", from: "Lantern", display_name: "lantern", text: "anyone got the golden coin yet?" },
          { ago_s: 22, channel: "RBXGeneral", from: "builderman", display_name: "builderman", text: "it's behind the waterfall" },
          { ago_s: 5, channel: "RBXGeneral", from: "Orbit", display_name: "Orbit", text: "thanks!", mine: true },
        ] };
    return chunkLines(nonce, JSON.stringify(body), 3000).map((text, i) => ({ level: "print", text, after: 300 + i * 30 }));
  }
  if (source.startsWith(MOVE_HEADER)) {
    const m = /^local NONCE, ACTION, ARGS_JSON = ("(?:\\.|[^"\\])*"), ("(?:\\.|[^"\\])*"), ("(?:\\.|[^"\\])*")$/m.exec(source);
    if (!m) return [{ level: "error", text: "move:1: malformed header", after: 200 }];
    const nonce = unluaString(m[1]), action = unluaString(m[2]), args = JSON.parse(unluaString(m[3]));
    const before = { position: [12, 3, -4], state: "Running", sit: false };
    const seat = String(args.path ?? "Workspace.Lobby.Car.VehicleSeat");
    const body = action === "sit" ? { action, seat, seat_class: "VehicleSeat", how: "path", seated: true, before, after: { position: [40, 4.6, 18], state: "Seated", seat, sit: true } }
      : action === "stand" ? { action, stood: true, before, after: { position: [40, 6, 18], state: "Jumping", sit: false } }
      : action === "jump" ? { action, states: ["Jumping", "Freefall", "Landed", "Running"], before, after: before }
      : action === "walk_to" ? { action, how: "path", goal: args.position ?? [30, 3, 8], arrived: true, distance_left: 0.6, before, after: { position: args.position ?? [30, 3, 8], state: "Running" } }
      : { action, part: String(args.path ?? "Workspace.Button"), how: "straight", touched: true, before, after: { position: [20, 3, 2], state: "Running" } };
    return chunkLines(nonce, JSON.stringify(body), 3000).map((text, i) => ({ level: "print", text, after: 600 + i * 30 }));
  }
  if (source.startsWith(TEST_HEADER)) {
    const m = /^local NONCE, SOURCE = ("(?:\\.|[^"\\])*"), ("(?:\\.|[^"\\])*")$/m.exec(source);
    if (!m) return [{ level: "error", text: "test:1: malformed header", after: 200 }];
    const nonce = unluaString(m[1]), src = unluaString(m[2]);
    const lines: { level: string; text: string; after: number }[] = [];
    // A pretend compile: unbalanced blocks and a marker the preview treats as a syntax error.
    const opens = (src.match(/\b(function|do|then)\b/g) ?? []).length - (src.match(/\belseif\b/g) ?? []).length;
    const ends = (src.match(/\bend\b/g) ?? []).length;
    if (/--\s*syntax error/.test(src) || opens !== ends) {
      const line = src.split("\n").length;
      lines.push({ level: "print", text: testLine(nonce, { status: "compile_error", error: `script:${line}: Expected 'end' (to close 'function' at line 1), got <eof>`, line }), after: 200 });
      return lines;
    }
    lines.push({ level: "print", text: testLine(nonce, "start"), after: 150 });
    let t = 200;
    for (const p of [...src.matchAll(/print\(([^\n]*)\)/g)].slice(0, 6)) lines.push({ level: "print", text: p[1].replace(/["']/g, "").replace(/\s*,\s*/g, " ").slice(0, 120) || "(empty)", after: (t += 40) });
    const err = /error\(\s*(["'])(.*?)\1/.exec(src);
    const report: TestReport = err
      ? { status: "error", seconds: 0.004, error: `script:${src.slice(0, err.index).split("\n").length}: ${err[2]}`, line: src.slice(0, err.index).split("\n").length, stack: [`script:${src.slice(0, err.index).split("\n").length}`] }
      : { status: "ok", seconds: 0.012, returned: /\breturn\s+\S/.test(src) ? [String(12)] : undefined };
    lines.push({ level: "print", text: testLine(nonce, report), after: t + 60 });
    return lines;
  }
  return null;
}

