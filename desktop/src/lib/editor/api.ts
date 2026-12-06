// What the editor knows about Roblox and Rove: classes and their members
// (api-data.json, from the Roblox API dump), datatypes, Luau's libraries and
// Rove's executor functions (std-docs.ts, executor-docs.json). Resolves an
// expression like game:GetService("Players").LocalPlayer to a type, and
// answers hover and parameter-hint questions about it. No Monaco here.
import type { Chain, Segment } from "./expr.ts";
import { parseChain } from "./expr.ts";
import { stdDocs, type Doc } from "./std-docs.ts";

export type ClassInfo = {
  s: string;
  /** 1 when Instance.new can't create it. */
  n?: 1;
  p: ([string, string] | [string, string, 1])[];
  f: ([string, string, string] | [string, string, string, 1])[];
  e: [string, string][];
};
export interface ApiData {
  services: string[];
  classes: Record<string, ClassInfo>;
  enums: Record<string, string[]>;
  globals: Record<string, string>;
}
export type ExecutorDocs = Record<string, [string, string, string[]?]>;

let API: ApiData = { services: [], classes: {}, enums: {}, globals: {} };
let EXEC: ExecutorDocs = {};
let SERVICES = new Set<string>();

export function setApiData(data: ApiData, executor: ExecutorDocs) {
  API = data;
  EXEC = executor;
  SERVICES = new Set(data.services);
}
export const api = () => API;

// ---------- datatypes ----------

type DT = { p: [string, string][]; f: [string, string, string][] };
const V3 = (n: string): DT => ({
  p: [["X", "number"], ["Y", "number"], ["Z", "number"], ["Magnitude", "number"], ["Unit", n]],
  f: [["Dot", "number", `other: ${n}`], ["Cross", n, `other: ${n}`], ["Lerp", n, `goal: ${n}, alpha: number`], ["FuzzyEq", "boolean", `other: ${n}, epsilon: number?`],
    ["Angle", "number", `other: ${n}, axis: ${n}?`], ["Abs", n, ""], ["Ceil", n, ""], ["Floor", n, ""], ["Sign", n, ""], ["Max", n, `...: ${n}`], ["Min", n, `...: ${n}`]],
});
export const DATATYPES: Record<string, DT> = {
  RBXScriptSignal: { p: [], f: [["Connect", "RBXScriptConnection", "callback: (...any) -> ()"], ["Once", "RBXScriptConnection", "callback: (...any) -> ()"], ["Wait", "...any", ""], ["ConnectParallel", "RBXScriptConnection", "callback: (...any) -> ()"]] },
  RBXScriptConnection: { p: [["Connected", "boolean"]], f: [["Disconnect", "()", ""]] },
  Vector3: V3("Vector3"),
  Vector2: { p: [["X", "number"], ["Y", "number"], ["Magnitude", "number"], ["Unit", "Vector2"]], f: [["Dot", "number", "other: Vector2"], ["Cross", "number", "other: Vector2"], ["Lerp", "Vector2", "goal: Vector2, alpha: number"], ["FuzzyEq", "boolean", "other: Vector2, epsilon: number?"], ["Angle", "number", "other: Vector2, isSigned: boolean?"]] },
  CFrame: {
    p: [["Position", "Vector3"], ["X", "number"], ["Y", "number"], ["Z", "number"], ["LookVector", "Vector3"], ["RightVector", "Vector3"], ["UpVector", "Vector3"], ["XVector", "Vector3"], ["YVector", "Vector3"], ["ZVector", "Vector3"], ["Rotation", "CFrame"]],
    f: [["Inverse", "CFrame", ""], ["Lerp", "CFrame", "goal: CFrame, alpha: number"], ["Orthonormalize", "CFrame", ""], ["ToWorldSpace", "CFrame", "...: CFrame"], ["ToObjectSpace", "CFrame", "...: CFrame"],
      ["PointToWorldSpace", "Vector3", "...: Vector3"], ["PointToObjectSpace", "Vector3", "...: Vector3"], ["VectorToWorldSpace", "Vector3", "...: Vector3"], ["VectorToObjectSpace", "Vector3", "...: Vector3"],
      ["GetComponents", "...number", ""], ["ToEulerAnglesXYZ", "(number, number, number)", ""], ["ToEulerAnglesYXZ", "(number, number, number)", ""], ["ToOrientation", "(number, number, number)", ""], ["ToAxisAngle", "(Vector3, number)", ""], ["FuzzyEq", "boolean", "other: CFrame, epsilon: number?"]],
  },
  Color3: { p: [["R", "number"], ["G", "number"], ["B", "number"]], f: [["Lerp", "Color3", "goal: Color3, alpha: number"], ["ToHSV", "(number, number, number)", ""], ["ToHex", "string", ""]] },
  UDim: { p: [["Scale", "number"], ["Offset", "number"]], f: [] },
  UDim2: { p: [["X", "UDim"], ["Y", "UDim"], ["Width", "UDim"], ["Height", "UDim"]], f: [["Lerp", "UDim2", "goal: UDim2, alpha: number"]] },
  EnumItem: { p: [["Name", "string"], ["Value", "number"], ["EnumType", "Enum"]], f: [["IsA", "boolean", "enumName: string"]] },
  RaycastResult: { p: [["Instance", "BasePart"], ["Position", "Vector3"], ["Normal", "Vector3"], ["Material", "Enum.Material"], ["Distance", "number"]], f: [] },
  Ray: { p: [["Origin", "Vector3"], ["Direction", "Vector3"], ["Unit", "Ray"]], f: [["ClosestPoint", "Vector3", "point: Vector3"], ["Distance", "number", "point: Vector3"]] },
  BrickColor: { p: [["Name", "string"], ["Number", "number"], ["Color", "Color3"], ["r", "number"], ["g", "number"], ["b", "number"]], f: [] },
  Random: { p: [], f: [["NextNumber", "number", "min: number?, max: number?"], ["NextInteger", "number", "min: number, max: number"], ["NextUnitVector", "Vector3", ""], ["Shuffle", "()", "t: {any}"], ["Clone", "Random", ""]] },
  TweenInfo: { p: [["Time", "number"], ["EasingStyle", "Enum.EasingStyle"], ["EasingDirection", "Enum.EasingDirection"], ["RepeatCount", "number"], ["Reverses", "boolean"], ["DelayTime", "number"]], f: [] },
  DateTime: { p: [["UnixTimestamp", "number"], ["UnixTimestampMillis", "number"]], f: [["ToIsoDate", "string", ""], ["FormatLocalTime", "string", "format: string, locale: string"], ["FormatUniversalTime", "string", "format: string, locale: string"], ["ToLocalTime", "{[string]: number}", ""], ["ToUniversalTime", "{[string]: number}", ""]] },
  NumberRange: { p: [["Min", "number"], ["Max", "number"]], f: [] },
};

// ---------- classes ----------

export function isClass(name: string) {
  return !!API.classes[name];
}

export function chainOf(cls: string): { name: string; info: ClassInfo }[] {
  const out: { name: string; info: ClassInfo }[] = [];
  let name: string | undefined = cls;
  while (name && API.classes[name] && out.length < 20) {
    out.push({ name, info: API.classes[name] });
    name = API.classes[name].s;
  }
  return out;
}

export function isInstanceClass(cls: string) {
  return chainOf(cls).some((c) => c.name === "Instance");
}

export type Member =
  | { kind: "property"; owner: string; name: string; type: string; readonly: boolean }
  | { kind: "method"; owner: string; name: string; returns: string; params: string; yields: boolean }
  | { kind: "event"; owner: string; name: string; params: string };

/** A member of a class or datatype by name, searching superclasses. */
export function findMember(type: string, name: string): Member | null {
  const dt = DATATYPES[type];
  if (dt) {
    const p = dt.p.find(([n]) => n === name);
    if (p) return { kind: "property", owner: type, name, type: p[1], readonly: false };
    const f = dt.f.find(([n]) => n === name);
    if (f) return { kind: "method", owner: type, name, returns: f[1], params: f[2], yields: name === "Wait" };
    return null;
  }
  for (const { name: owner, info } of chainOf(type)) {
    const p = info.p.find(([n]) => n === name);
    if (p) return { kind: "property", owner, name, type: p[1], readonly: p[2] === 1 };
    const f = info.f.find(([n]) => n === name);
    if (f) return { kind: "method", owner, name, returns: f[1], params: f[2], yields: f[3] === 1 };
    const e = info.e.find(([n]) => n === name);
    if (e) return { kind: "event", owner, name, params: e[1] };
  }
  return null;
}

/** Every member of a type, nearest class first. */
export function members(type: string): { member: Member; depth: number }[] {
  const out: { member: Member; depth: number }[] = [];
  const seen = new Set<string>();
  const dt = DATATYPES[type];
  if (dt) {
    for (const [name, t] of dt.p) out.push({ member: { kind: "property", owner: type, name, type: t, readonly: false }, depth: 0 });
    for (const [name, r, params] of dt.f) out.push({ member: { kind: "method", owner: type, name, returns: r, params, yields: name === "Wait" }, depth: 0 });
    return out;
  }
  chainOf(type).forEach(({ name: owner, info }, depth) => {
    for (const [name, t, ro] of info.p) if (!seen.has(name) && seen.add(name)) out.push({ member: { kind: "property", owner, name, type: t, readonly: ro === 1 }, depth });
    for (const [name, r, params, y] of info.f) if (!seen.has(name) && seen.add(name)) out.push({ member: { kind: "method", owner, name, returns: r, params, yields: y === 1 }, depth });
    for (const [name, params] of info.e) if (!seen.has(name) && seen.add(name)) out.push({ member: { kind: "event", owner, name, params }, depth });
  });
  return out;
}

// ---------- resolving expressions ----------

/** One step from game to an instance: a property-or-child index, FindFirstChild/WaitForChild, or GetService. */
export type PathStep = { k: "i" | "c" | "s"; n: string };
export interface Resolved { type: string; path: PathStep[] | null }

export interface ResolveContext {
  /** A local visible at the cursor: its initializer and type annotation text. */
  local(name: string): { init: string | null; annotation: string | null } | null;
  /** The class of the instance at a path in a live client, when known. */
  liveClass?(path: PathStep[]): string | null;
}

/** Names that are usually a given class when looked up as a child. */
const CHILD_HINTS: Record<string, string> = {
  HumanoidRootPart: "Part", Head: "Part", Torso: "Part", UpperTorso: "MeshPart", LowerTorso: "MeshPart",
  Humanoid: "Humanoid", Animator: "Animator", PlayerGui: "PlayerGui", Backpack: "Backpack", PlayerScripts: "PlayerScripts",
  Camera: "Camera", Terrain: "Terrain", leaderstats: "Folder", Remotes: "Folder", Animate: "LocalScript",
};

const RETURNS_CLASS_ARG = new Set(["FindFirstChildOfClass", "FindFirstChildWhichIsA", "FindFirstAncestorOfClass", "FindFirstAncestorWhichIsA", "FindFirstDescendant"]);

function typeFromAnnotation(annotation: string): string | null {
  const name = annotation.replace(/\?$/, "").trim();
  return isClass(name) || DATATYPES[name] ? name : null;
}

/** The return type in a docs signature ("Vector3.new(...) -> Vector3"). */
function docReturn(name: string): string | null {
  const doc = docFor(name);
  const m = doc && /->\s*([A-Za-z]\w*)\s*$/.exec(doc.sig.split(" / ").pop()!);
  return m && (isClass(m[1]) || DATATYPES[m[1]]) ? m[1] : null;
}

function childType(parent: Resolved, name: string, ctx: ResolveContext, step: PathStep): Resolved {
  const path = parent.path ? [...parent.path, step] : null;
  const live = path && ctx.liveClass?.(path);
  const type = live || CHILD_HINTS[name] || (isClass(name) && isInstanceClass(name) && SERVICES.has(name) ? name : "Instance");
  return { type, path };
}

function step(cur: Resolved, seg: Segment, ctx: ResolveContext): Resolved | null {
  const { type } = cur;
  if (seg.kind === "index" || seg.kind === "key") {
    const name = seg.kind === "index" ? seg.name : seg.key;
    if (name == null) return null;
    const member = findMember(type, name);
    if (member?.kind === "property") {
      const t = member.type;
      const resolved = isClass(t) || DATATYPES[t] ? t : null;
      if (!resolved) return null;
      // Properties that hold instances keep a path (LocalPlayer, Character, Parent …).
      return { type: resolved, path: isClass(resolved) && cur.path ? [...cur.path, { k: "i", n: name }] : null };
    }
    if (member?.kind === "event") return { type: "RBXScriptSignal", path: null };
    if (member) return null;
    if ((type === "DataModel" || type === "ServiceProvider") && SERVICES.has(name)) return { type: name, path: cur.path ? [...cur.path, { k: "s", n: name }] : null };
    if (isInstanceClass(type)) return childType(cur, name, ctx, { k: "i", n: name });
    return null;
  }
  if (seg.kind === "method") {
    const arg = seg.args?.[0];
    if ((seg.name === "GetService" || seg.name === "FindService") && arg) return { type: isClass(arg) ? arg : "Instance", path: cur.path ? [...cur.path, { k: "s", n: arg }] : null };
    if ((seg.name === "WaitForChild" || seg.name === "FindFirstChild") && arg && isInstanceClass(type)) return childType(cur, arg, ctx, { k: "c", n: arg });
    if (RETURNS_CLASS_ARG.has(seg.name) && arg && isClass(arg)) return { type: arg, path: null };
    if (seg.name === "Clone") return { type, path: null };
    const member = findMember(type, seg.name);
    if (member?.kind !== "method") return null;
    const r = member.returns;
    return isClass(r) || DATATYPES[r] ? { type: r, path: null } : null;
  }
  return null;
}

/** The type of a chain (and its instance path from game, when it has one). */
export function resolve(chain: Chain, ctx: ResolveContext, depth = 0): Resolved | null {
  if (depth > 6) return null;
  let cur: Resolved | null = null;
  let segments = chain.segments;
  const local = ctx.local(chain.head);
  if (local) {
    const annotated = local.annotation ? typeFromAnnotation(local.annotation) : null;
    if (annotated) cur = { type: annotated, path: null };
    else if (local.init) {
      const inner = parseChain(local.init);
      cur = inner ? resolve(inner, ctx, depth + 1) : null;
    }
  } else if (chain.head === "game") cur = { type: "DataModel", path: [] };
  else if (chain.head === "workspace" || chain.head === "Workspace") cur = { type: "Workspace", path: [{ k: "s", n: "Workspace" }] };
  else if (chain.head === "script") cur = { type: "LocalScript", path: null };
  else if (API.globals[chain.head] === "table" || DATATYPES[chain.head]) {
    // Library calls: Instance.new("Part"), Vector3.new(…), CFrame.lookAt(…) …
    const [a, b] = segments;
    if (a?.kind !== "index" || b?.kind !== "call") return null;
    if (chain.head === "Instance" && a.name === "new") {
      const cls = b.args?.[0];
      cur = cls && isClass(cls) ? { type: cls, path: null } : { type: "Instance", path: null };
    } else {
      const ret = docReturn(`${chain.head}.${a.name}`);
      cur = ret ? { type: ret, path: null } : null;
    }
    segments = segments.slice(2);
  }
  for (const seg of segments) {
    if (!cur) return null;
    cur = step(cur, seg, ctx);
  }
  return cur;
}

// ---------- docs ----------

/** Docs for a global or library function by full name: Rove's executor functions first, then Luau and Roblox. */
export function docFor(name: string): Doc | null {
  const e = EXEC[name];
  if (e) return { sig: e[0], doc: e[1], notes: e[2] };
  return stdDocs().get(name) ?? null;
}

/** A member's signature line, as hover and completion show it. */
export function memberSignature(m: Member): string {
  if (m.kind === "property") return `${m.owner}.${m.name}: ${m.type}${m.readonly ? "  (read-only)" : ""}`;
  if (m.kind === "event") return `${m.owner}.${m.name}: RBXScriptSignal<${m.params}>`;
  return `${m.owner}:${m.name}(${m.params}): ${m.returns}`;
}

export function memberDoc(m: Member, on: string): string {
  const inherited = m.owner !== on ? ` (inherited by ${on})` : "";
  if (m.kind === "property") return `Property of ${m.owner}${inherited}.`;
  if (m.kind === "event") return `Event of ${m.owner}${inherited}. Connect with :Connect(function(${m.params.replace(/: [^,]+/g, "")}) … end).`;
  return `Method of ${m.owner}${inherited}.${m.yields ? " Yields." : ""}`;
}

/** Splits a parameter list on top-level commas. */
export function splitParams(list: string): string[] {
  const out: string[] = [];
  let depth = 0;
  let start = 0;
  for (let i = 0; i < list.length; i++) {
    const c = list[i];
    if (c === "(" || c === "{" || c === "[" || c === "<") depth++;
    else if (c === ")" || c === "}" || c === "]" || (c === ">" && list[i - 1] !== "-")) depth--;
    else if (c === "," && depth === 0) { out.push(list.slice(start, i).trim()); start = i + 1; }
  }
  const last = list.slice(start).trim();
  if (last) out.push(last);
  return out;
}

/** The parameter list inside a signature's first parentheses, with the offsets of each parameter. */
export function signatureParams(sig: string): { start: number; end: number }[] {
  const open = sig.indexOf("(");
  if (open === -1) return [];
  let depth = 0;
  let close = -1;
  for (let i = open; i < sig.length; i++) {
    if (sig[i] === "(") depth++;
    else if (sig[i] === ")" && --depth === 0) { close = i; break; }
  }
  if (close === -1) return [];
  const out: { start: number; end: number }[] = [];
  let at = open + 1;
  for (const p of splitParams(sig.slice(open + 1, close))) {
    const start = sig.indexOf(p, at);
    out.push({ start, end: start + p.length });
    at = start + p.length;
  }
  return out;
}
