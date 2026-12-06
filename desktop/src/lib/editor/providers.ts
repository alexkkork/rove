// Monaco providers for Luau: completion (locals in scope, members by type,
// services, enums, live children, snippets), hover docs, parameter hints,
// go-to-definition, quick fixes and Format Document. They read the latest
// analysis from the worker (diagnostics.ts) and know the API from api.ts.
import type * as Monaco from "monaco-editor";
import type { LuauSymbol, Range } from "./analyzer.ts";
import {
  api, DATATYPES, docFor, findMember, isClass, isInstanceClass, memberDoc, members, memberSignature, resolve,
  signatureParams, type Member, type ResolveContext,
} from "./api.ts";
import { analysisCurrent, analysisOf, formatLuau } from "./diagnostics.ts";
import { callContext, chainBefore, dottedName, memberAccess, stringArgument, type Chain } from "./expr.ts";
import { KEYWORDS } from "./lex.ts";
import { cachedClass, cachedNode, fetchNode, liveClient } from "./live.ts";
import { definitionOf, fieldsOf, visibleSymbols } from "./scope.ts";
import { editorSettings } from "./settings.ts";

type M = typeof Monaco;
type Model = Monaco.editor.ITextModel;
type Pos = Monaco.Position;

const LUAU_KEYWORDS = [...KEYWORDS, "continue", "export", "type", "typeof"];

export const SNIPPETS = [
  { label: "fori", detail: "numeric for loop", body: "for ${1:i} = ${2:1}, ${3:10} do\n\t$0\nend" },
  { label: "forin", detail: "for each in a table", body: "for ${1:key}, ${2:value} in ${3:t} do\n\t$0\nend" },
  { label: "forpairs", detail: "for k, v in pairs(…)", body: "for ${1:key}, ${2:value} in pairs(${3:t}) do\n\t$0\nend" },
  { label: "foripairs", detail: "for i, v in ipairs(…)", body: "for ${1:i}, ${2:value} in ipairs(${3:list}) do\n\t$0\nend" },
  { label: "forchildren", detail: "loop over GetChildren()", body: "for _, ${1:child} in ${2:workspace}:GetChildren() do\n\t$0\nend" },
  { label: "fordescendants", detail: "loop over descendants of a class", body: "for _, ${1:item} in ${2:workspace}:GetDescendants() do\n\tif ${1:item}:IsA(\"${3:BasePart}\") then\n\t\t$0\n\tend\nend" },
  { label: "while", detail: "while loop", body: "while ${1:true} do\n\t$0\n\ttask.wait(${2:1})\nend" },
  { label: "if", detail: "if … then … end", body: "if ${1:condition} then\n\t$0\nend" },
  { label: "ifelse", detail: "if … else … end", body: "if ${1:condition} then\n\t$2\nelse\n\t$0\nend" },
  { label: "func", detail: "local function", body: "local function ${1:name}(${2})\n\t$0\nend" },
  { label: "pcall", detail: "protected call", body: "local ok, err = pcall(function()\n\t$0\nend)\nif not ok then\n\twarn(err)\nend" },
  { label: "connect", detail: "signal:Connect(function … end)", body: "${1:signal}:Connect(function(${2})\n\t$0\nend)" },
  { label: "spawn", detail: "task.spawn(function … end)", body: "task.spawn(function()\n\t$0\nend)" },
  { label: "delay", detail: "task.delay(seconds, function … end)", body: "task.delay(${1:1}, function()\n\t$0\nend)" },
  { label: "heartbeat", detail: "run every frame", body: "game:GetService(\"RunService\").Heartbeat:Connect(function(${1:dt})\n\t$0\nend)" },
  { label: "service", detail: "local X = game:GetService(\"X\")", body: "local ${1:Players} = game:GetService(\"${1:Players}\")" },
  { label: "localplayer", detail: "the local player and character", body: "local Players = game:GetService(\"Players\")\nlocal player = Players.LocalPlayer\nlocal character = player.Character or player.CharacterAdded:Wait()\n$0" },
];

// ---------- helpers ----------

const BACK_LINES = 80;

/** The text before the cursor (up to BACK_LINES lines), which the expression readers scan. */
function textBefore(model: Model, pos: Pos): string {
  return model.getValueInRange({ startLineNumber: Math.max(1, pos.lineNumber - BACK_LINES), startColumn: 1, endLineNumber: pos.lineNumber, endColumn: pos.column });
}

const toRange = (r: Range): Monaco.IRange => ({ startLineNumber: r.line, startColumn: r.col, endLineNumber: r.endLine, endColumn: r.endCol });

/** A local's initializer found by a plain text search, for when the worker hasn't seen the newest lines yet. */
function scanLocal(model: Model, pos: Pos, name: string): { init: string | null; annotation: string | null } | null {
  const text = model.getValueInRange({ startLineNumber: 1, startColumn: 1, endLineNumber: pos.lineNumber, endColumn: 1 });
  const re = new RegExp(`\\blocal\\s+${name}\\s*(?::\\s*([\\w.?]+)\\s*)?(?:=\\s*([^\\n]+))?`, "g");
  let last: RegExpExecArray | null = null;
  for (let m = re.exec(text); m; m = re.exec(text)) last = m;
  return last ? { init: last[2]?.replace(/\s+--.*$/, "").trim() ?? null, annotation: last[1] ?? null } : null;
}

function resolveContext(model: Model, pos: Pos): ResolveContext {
  const a = analysisOf(model);
  const visible = a ? visibleSymbols(a, pos.lineNumber, pos.column) : [];
  const current = analysisCurrent(model);
  return {
    local(name) {
      const s = visible.find((v) => v.name === name);
      if (!s) return current ? null : scanLocal(model, pos, name);
      const init = s.kind === 0 && s.a ? model.getValueInRange(toRange(s.a)) : null;
      const annotation = (s.kind === 0 || s.kind === 2) && s.b ? model.getValueInRange(toRange(s.b)) : null;
      return { init, annotation };
    },
    liveClass: (path) => (editorSettings().live ? cachedClass(path) : null),
  };
}

function symbolAt(model: Model, name: string, pos: Pos): LuauSymbol | null {
  const a = analysisOf(model);
  return a ? definitionOf(a, name, pos.lineNumber, pos.column) : null;
}

const md = (code: string) => "```luau\n" + code + "\n```";

function docMarkdown(sig: string, doc?: string, notes?: string[]): Monaco.IMarkdownString[] {
  const out: Monaco.IMarkdownString[] = [{ value: md(sig) }];
  const text = [doc, ...(notes ?? []).map((n) => `- ${n}`)].filter(Boolean).join("\n\n");
  if (text) out.push({ value: text });
  return out;
}

/** How a symbol reads in hover text: "local name = …" or "function name(a, b)". */
function symbolSignature(model: Model, s: LuauSymbol): string {
  const text = (r: Range | null) => (r ? model.getValueInRange(toRange(r)) : "");
  if (s.kind === 1 || s.kind === 4) return `${s.kind === 1 ? "local " : ""}function ${s.name}${text(s.a) || "()"}${s.b ? `: ${text(s.b)}` : ""}`;
  if (s.kind === 2) return `(parameter) ${s.name}${s.b ? `: ${text(s.b)}` : ""}`;
  if (s.kind === 3) return `(loop variable) ${s.name}`;
  const init = text(s.a).replace(/\s+/g, " ");
  return `${s.kind === 5 ? "" : "local "}${s.name}${s.b ? `: ${text(s.b)}` : ""}${init ? ` = ${init.length > 80 ? `${init.slice(0, 77)}…` : init}` : ""}`;
}

/** The library a dotted global belongs to has members ("task" → task.wait …). */
function libraryMembers(name: string): [string, string][] {
  const g = api().globals;
  const prefix = `${name}.`;
  const out: [string, string][] = [];
  for (const key in g) if (key.startsWith(prefix) && !key.slice(prefix.length).includes(".")) out.push([key.slice(prefix.length), g[key]]);
  return out;
}

const isIdent = (s: string) => /^[A-Za-z_][A-Za-z0-9_]*$/.test(s);

// ---------- completion ----------

function memberItem(monaco: M, m: Member, on: string, range: Monaco.IRange, depth: number): Monaco.languages.CompletionItem {
  const K = monaco.languages.CompletionItemKind;
  const sort = String(depth).padStart(2, "0");
  if (m.kind === "method") {
    return { label: { label: m.name, detail: `(${m.params})`, description: m.returns }, kind: K.Method, insertText: m.name, range, sortText: `1${sort}${m.name}`, documentation: { value: `${md(memberSignature(m))}\n\n${memberDoc(m, on)}` } };
  }
  if (m.kind === "event") {
    return { label: { label: m.name, description: "event" }, kind: K.Event, insertText: m.name, range, sortText: `1${sort}${m.name}`, documentation: { value: `${md(memberSignature(m))}\n\n${memberDoc(m, on)}` } };
  }
  return { label: { label: m.name, description: m.type }, kind: K.Property, insertText: m.name, range, sortText: `1${sort}${m.name}`, documentation: { value: `${md(memberSignature(m))}\n\n${memberDoc(m, on)}` } };
}

function childItems(monaco: M, children: [string, string][], range: Monaco.IRange, dot: Monaco.IRange | null): Monaco.languages.CompletionItem[] {
  const K = monaco.languages.CompletionItemKind;
  return children.map(([name, cls]) => {
    const plain = isIdent(name);
    return {
      label: { label: name, description: cls },
      kind: K.Field,
      // Names that aren't identifiers become ["Name"], replacing the dot.
      insertText: plain ? name : `["${name.replace(/\\/g, "\\\\").replace(/"/g, '\\"')}"]`,
      filterText: name,
      range: plain || !dot ? range : { ...range, startColumn: dot.startColumn },
      sortText: `0${name}`,
      detail: `child · ${cls}`,
      documentation: { value: `A child of this instance in the selected client: **${name}** (${cls}).` },
    };
  });
}

async function completeMembers(monaco: M, model: Model, pos: Pos, access: NonNullable<ReturnType<typeof memberAccess>>, range: Monaco.IRange): Promise<Monaco.languages.CompletionItem[]> {
  const K = monaco.languages.CompletionItemKind;
  const { chain, op } = access;
  const dotted = dottedName(chain);
  // Enum.X and Enum.X.Y
  if (chain.head === "Enum" && dotted) {
    const parts = dotted.split(".");
    if (parts.length === 1) return Object.keys(api().enums).map((n) => ({ label: n, kind: K.Enum, insertText: n, range, detail: "enum" }));
    if (parts.length === 2) return (api().enums[parts[1]] ?? []).map((n, i) => ({ label: n, kind: K.EnumMember, insertText: n, range, detail: `Enum.${parts[1]}.${n}`, sortText: String(i).padStart(4, "0") }));
    return [];
  }
  // A local table with fields: M.foo, M:bar.
  const a = analysisOf(model);
  const local = !chain.segments.length ? symbolAt(model, chain.head, pos) : null;
  if (local && a) {
    const fields = fieldsOf(a, local);
    if (fields.length) {
      return fields.filter((f) => op === "." || f.kind === 1).map((f) => ({
        label: f.kind === 1 ? { label: f.name, detail: f.args ? model.getValueInRange(toRange(f.args)) : "()" } : f.name,
        kind: f.kind === 1 ? K.Function : K.Field, insertText: f.name, range, sortText: `0${f.name}`,
      }));
    }
  }
  // Libraries: task., string., Vector3., crypt., Drawing. …
  if (dotted && op === "." && !local) {
    const lib = libraryMembers(dotted);
    if (lib.length) {
      return lib.map(([name, type]) => {
        const doc = docFor(`${dotted}.${name}`);
        return {
          label: { label: name, description: doc ? undefined : type },
          kind: type === "function" ? K.Function : type === "table" ? K.Module : K.Constant,
          insertText: name, range, detail: doc?.sig, documentation: doc ? { value: [doc.doc, ...(doc.notes ?? []).map((n) => `- ${n}`)].join("\n\n") } : undefined,
        };
      });
    }
  }
  const ctx = resolveContext(model, pos);
  const resolved = resolve(chain, ctx);
  if (!resolved) return [];
  const out: Monaco.languages.CompletionItem[] = [];
  for (const { member, depth } of members(resolved.type)) {
    if (op === ":" ? member.kind !== "method" : member.kind === "method") continue;
    out.push(memberItem(monaco, member, resolved.type, range, depth));
  }
  if (op === "." && resolved.type === "DataModel") {
    for (const s of api().services) out.push({ label: { label: s, description: "service" }, kind: K.Module, insertText: s, range, sortText: `5${s}` });
  }
  // Children from the selected client.
  if (op === "." && resolved.path && isInstanceClass(resolved.type) && editorSettings().live && liveClient() != null) {
    const dot = { ...range, startColumn: range.startColumn - 1, endColumn: range.startColumn };
    const node = cachedNode(resolved.path) ?? (await fetchNode(resolved.path));
    if (node) {
      const taken = new Set(out.map((i) => (typeof i.label === "string" ? i.label : i.label.label)));
      out.unshift(...childItems(monaco, node.children.filter(([n]) => !taken.has(n)), range, dot));
    }
  }
  return out;
}

function completeString(monaco: M, model: Model, pos: Pos, arg: NonNullable<ReturnType<typeof stringArgument>>): Promise<Monaco.languages.CompletionItem[]> | Monaco.languages.CompletionItem[] {
  const K = monaco.languages.CompletionItemKind;
  const range = { startLineNumber: pos.lineNumber, endLineNumber: pos.lineNumber, startColumn: pos.column - arg.partial.length, endColumn: pos.column };
  const last = arg.callee.segments[arg.callee.segments.length - 1];
  const name = last && (last.kind === "method" || last.kind === "index") ? last.name : null;
  const classes = (filter: (c: string) => boolean, detail: string) => Object.keys(api().classes).filter(filter).map((c) => ({ label: c, kind: K.Class, insertText: c, range, detail }));
  if (name === "GetService" || name === "FindService") return api().services.map((s) => ({ label: s, kind: K.Module, insertText: s, range, detail: "service" }));
  if (dottedName(arg.callee) === "Instance.new") return classes((c) => !api().classes[c].n, "class");
  if (name && ["IsA", "FindFirstChildOfClass", "FindFirstChildWhichIsA", "FindFirstAncestorOfClass", "FindFirstAncestorWhichIsA", "GetDescendantsOfClass"].includes(name)) return classes(() => true, "class");
  const base: Chain = { ...arg.callee, segments: arg.callee.segments.slice(0, -1) };
  if (name === "GetPropertyChangedSignal" || name === "GetAttribute") {
    const r = resolve(base, resolveContext(model, pos));
    if (r && name === "GetPropertyChangedSignal") return members(r.type).filter((m) => m.member.kind === "property").map(({ member }) => ({ label: member.name, kind: K.Property, insertText: member.name, range, detail: (member as { type: string }).type }));
    return [];
  }
  if ((name === "WaitForChild" || name === "FindFirstChild") && editorSettings().live && liveClient() != null) {
    const r = resolve(base, resolveContext(model, pos));
    if (r?.path) {
      const path = r.path;
      return (async () => {
        const node = cachedNode(path) ?? (await fetchNode(path));
        return node ? node.children.map(([n, cls]) => ({ label: { label: n, description: cls }, kind: K.Field, insertText: n, range, detail: `child · ${cls}` })) : [];
      })();
    }
  }
  return [];
}

function completeGeneral(monaco: M, model: Model, pos: Pos, range: Monaco.IRange): Monaco.languages.CompletionItem[] {
  const K = monaco.languages.CompletionItemKind;
  const out: Monaco.languages.CompletionItem[] = [];
  const a = analysisOf(model);
  const seen = new Set<string>();
  if (!analysisCurrent(model)) {
    // The worker hasn't seen the newest lines yet: add the locals they declare
    // (a quick scan of the text above the cursor) until it answers.
    const text = model.getValueInRange({ startLineNumber: Math.max(1, pos.lineNumber - 200), startColumn: 1, endLineNumber: pos.lineNumber, endColumn: 1 });
    for (const m of text.matchAll(/\blocal\s+(?:function\s+)?([A-Za-z_]\w*)/g)) {
      if (seen.has(m[1])) continue;
      seen.add(m[1]);
      out.push({ label: m[1], kind: K.Variable, insertText: m[1], range, sortText: `0${m[1]}` });
    }
  }
  if (a) {
    for (const s of visibleSymbols(a, pos.lineNumber, pos.column)) {
      if (seen.has(s.name)) {
        const scanned = out.findIndex((i) => i.label === s.name);
        if (scanned >= 0) out.splice(scanned, 1);
      }
      seen.add(s.name);
      const fn = s.kind === 1 || s.kind === 4;
      out.push({
        label: fn ? { label: s.name, detail: s.a ? model.getValueInRange(toRange(s.a)) : "()", description: s.kind === 4 ? "global" : "local" } : { label: s.name, description: ["local", "", "param", "loop", "", "global"][s.kind] },
        kind: fn ? K.Function : s.kind === 2 ? K.TypeParameter : K.Variable,
        insertText: s.name, range, sortText: `0${s.name}`,
        documentation: { value: md(symbolSignature(model, s)) },
      });
    }
  }
  for (const k of LUAU_KEYWORDS) out.push({ label: k, kind: K.Keyword, insertText: k, range, sortText: `3${k}` });
  const g = api().globals;
  for (const name in g) {
    if (name.includes(".") || seen.has(name)) continue;
    const doc = docFor(name);
    const type = g[name];
    out.push({
      label: { label: name, description: doc ? undefined : type },
      kind: type === "function" ? K.Function : type === "table" ? K.Module : K.Variable,
      insertText: name, range, sortText: `2${name}`, detail: doc?.sig,
      documentation: doc ? { value: [doc.doc, ...(doc.notes ?? []).map((n) => `- ${n}`)].join("\n\n") } : undefined,
    });
  }
  for (const extra of ["script", "Enum", "game", "workspace"]) if (!(extra in g) && !seen.has(extra)) out.push({ label: extra, kind: K.Variable, insertText: extra, range, sortText: `2${extra}` });
  for (const s of SNIPPETS) {
    out.push({
      label: s.label, kind: K.Snippet, insertText: s.body, range, detail: s.detail, sortText: `4${s.label}`,
      insertTextRules: monaco.languages.CompletionItemInsertTextRule.InsertAsSnippet,
      documentation: { value: md(s.body.replace(/\$\{\d+:([^}]*)\}/g, "$1").replace(/\$\d/g, "")) },
    });
  }
  return out;
}

// ---------- hover ----------

function hover(model: Model, pos: Pos): Monaco.languages.Hover | null {
  const word = model.getWordAtPosition(pos);
  if (!word) return null;
  const range = { startLineNumber: pos.lineNumber, endLineNumber: pos.lineNumber, startColumn: word.startColumn, endColumn: word.endColumn };
  const lineText = model.getLineContent(pos.lineNumber);
  const before = lineText.slice(0, word.startColumn - 1).replace(/\s+$/, "");
  const op = before[before.length - 1];
  const name = word.word;
  if (op === "." || op === ":") {
    const text = textBefore(model, { lineNumber: pos.lineNumber, column: before.length } as Pos);
    const chain = chainBefore(text, text.length);
    if (!chain) return null;
    const dotted = dottedName(chain);
    if (dotted && op === ".") {
      if (dotted === "Enum") return api().enums[name] ? { range, contents: [{ value: md(`Enum.${name}`) }, { value: `${api().enums[name].length} items.` }] } : null;
      if (dotted.startsWith("Enum.") && dotted.split(".").length === 2) return { range, contents: [{ value: md(`${dotted}.${name}: EnumItem`) }] };
      const doc = docFor(`${dotted}.${name}`);
      if (doc) return { range, contents: docMarkdown(doc.sig, doc.doc, doc.notes) };
    }
    // A field of a local table.
    const a = analysisOf(model);
    const local = !chain.segments.length ? symbolAt(model, chain.head, pos) : null;
    if (local && a) {
      const f = fieldsOf(a, local).find((x) => x.name === name);
      if (f) return { range, contents: [{ value: md(f.kind === 1 ? `function ${chain.head}${op}${name}${f.args ? model.getValueInRange(toRange(f.args)) : "()"}` : `${chain.head}.${name}`) }, { value: `Field of local \`${chain.head}\`, set on line ${f.decl.line}.` }] };
    }
    const r = resolve(chain, resolveContext(model, pos));
    if (!r) return null;
    const m = findMember(r.type, name);
    if (m) return { range, contents: [{ value: md(memberSignature(m)) }, { value: memberDoc(m, r.type) }] };
    if (r.type === "DataModel" && api().services.includes(name)) return { range, contents: [{ value: md(`game.${name}: ${name}`) }, { value: "A service. game:GetService(\"" + name + "\") is the safer way to reach it." }] };
    if (r.path && isInstanceClass(r.type)) {
      const cls = cachedClass([...r.path, { k: "i", n: name }]);
      if (cls) return { range, contents: [{ value: md(`${name}: ${cls}`) }, { value: "A child, as the selected client has it." }] };
    }
    return null;
  }
  const s = symbolAt(model, name, pos);
  if (s) {
    const contents: Monaco.IMarkdownString[] = [{ value: md(symbolSignature(model, s)) }];
    if (s.kind === 0) {
      const r = resolve({ head: name, segments: [], text: name }, resolveContext(model, pos));
      if (r) contents.push({ value: `Type: \`${r.type}\`` });
    }
    if (s.decl.line !== pos.lineNumber) contents.push({ value: `Declared on line ${s.decl.line}.` });
    return { range, contents };
  }
  const doc = docFor(name);
  if (doc) return { range, contents: docMarkdown(doc.sig, doc.doc, doc.notes) };
  if (api().enums[name] && before.endsWith("Enum")) return null;
  if (DATATYPES[name] || (isClass(name) && api().globals[name])) return { range, contents: [{ value: md(name) }, { value: `Roblox datatype library: ${libraryMembers(name).map(([n]) => n).slice(0, 8).join(", ")}` }] };
  if (libraryMembers(name).length) return { range, contents: [{ value: md(`${name}: table`) }, { value: `Library: ${libraryMembers(name).map(([n]) => n).slice(0, 12).join(", ")}${libraryMembers(name).length > 12 ? " …" : ""}` }] };
  return null;
}

// ---------- parameter hints ----------

function signatures(model: Model, pos: Pos): { sigs: { label: string; doc?: string }[]; arg: number } | null {
  const text = textBefore(model, pos);
  const ctx = callContext(text, text.length);
  if (!ctx) return null;
  const { callee, arg } = ctx;
  const dotted = dottedName(callee);
  if (dotted) {
    // A local function or a field of a local table.
    const local = symbolAt(model, callee.head, pos);
    const a = analysisOf(model);
    if (local && a) {
      if (!callee.segments.length && (local.kind === 1 || local.kind === 4)) {
        return { sigs: [{ label: `${local.name}${local.a ? model.getValueInRange(toRange(local.a)) : "()"}${local.b ? `: ${model.getValueInRange(toRange(local.b))}` : ""}` }], arg };
      }
      const field = callee.segments.length === 1 ? fieldsOf(a, local).find((f) => f.name === (callee.segments[0] as { name: string }).name && f.kind === 1) : null;
      if (field) return { sigs: [{ label: `${dotted}${field.args ? model.getValueInRange(toRange(field.args)) : "()"}` }], arg };
      if (local) return null;
    }
    const doc = docFor(dotted);
    if (doc && doc.sig.includes("(")) return { sigs: doc.sig.split(" / ").map((label) => ({ label, doc: doc.doc })), arg };
    return null;
  }
  // Methods: x:Method( and signal:Connect(
  const last = callee.segments[callee.segments.length - 1];
  if (!last || (last.kind !== "method" && last.kind !== "index")) return null;
  const base: Chain = { ...callee, segments: callee.segments.slice(0, -1) };
  const rctx = resolveContext(model, pos);
  const r = resolve(base, rctx);
  if (!r) return null;
  if (r.type === "RBXScriptSignal" && last.kind === "method" && ["Connect", "Once", "ConnectParallel"].includes(last.name)) {
    const ev = base.segments[base.segments.length - 1];
    const owner = ev && ev.kind === "index" ? resolve({ ...base, segments: base.segments.slice(0, -1) }, rctx) : null;
    const m = owner && ev.kind === "index" ? findMember(owner.type, ev.name) : null;
    const params = m?.kind === "event" ? m.params : "...any";
    return { sigs: [{ label: `${m ? m.name : "signal"}:${last.name}(callback: (${params}) -> ())`, doc: m ? `Runs callback each time ${m.owner}.${m.name} fires${last.name === "Once" ? ", once" : ""}.` : undefined }], arg };
  }
  const m = findMember(r.type, last.name);
  if (m?.kind !== "method") return null;
  return { sigs: [{ label: `${m.owner}:${m.name}(${m.params}): ${m.returns}`, doc: memberDoc(m, r.type) }], arg };
}

// ---------- quick fixes ----------

function distance(a: string, b: string): number {
  if (Math.abs(a.length - b.length) > 2) return 3;
  const d = Array.from({ length: a.length + 1 }, (_, i) => [i, ...Array(b.length).fill(0)]);
  for (let j = 1; j <= b.length; j++) d[0][j] = j;
  for (let i = 1; i <= a.length; i++) for (let j = 1; j <= b.length; j++) d[i][j] = Math.min(d[i - 1][j] + 1, d[i][j - 1] + 1, d[i - 1][j - 1] + (a[i - 1] === b[j - 1] ? 0 : 1));
  return d[a.length][b.length];
}

function quickFixes(monaco: M, model: Model, markers: Monaco.editor.IMarkerData[]): Monaco.languages.CodeAction[] {
  const out: Monaco.languages.CodeAction[] = [];
  for (const mk of markers) {
    const code = typeof mk.code === "string" ? mk.code : mk.code?.value;
    const r = { startLineNumber: mk.startLineNumber, startColumn: mk.startColumn, endLineNumber: mk.endLineNumber, endColumn: mk.endColumn };
    const word = model.getValueInRange(r);
    const edit = (title: string, text: string, preferred = false): Monaco.languages.CodeAction => ({
      title, kind: "quickfix", diagnostics: [mk], isPreferred: preferred,
      edit: { edits: [{ resource: model.uri, versionId: model.getVersionId(), textEdit: { range: r, text } }] },
    });
    if (code === "DeprecatedGlobal") out.push(edit(`Use task.${word}`, `task.${word}`, true));
    else if (code === "LocalUnused" || code === "FunctionUnused" || code === "ImportUnused") out.push(edit(`Prefix '${word}' with _`, `_${word}`));
    else if (code === "UnknownGlobal") {
      const pos = new monaco.Position(mk.startLineNumber, mk.startColumn);
      const a = analysisOf(model);
      const names = [...(a ? visibleSymbols(a, pos.lineNumber, pos.column).map((s) => s.name) : []), ...Object.keys(api().globals).filter((g) => !g.includes("."))];
      const best = names.map((n) => [n, distance(word.toLowerCase(), n.toLowerCase())] as const).filter(([, d]) => d <= 2).sort((x, y) => x[1] - y[1]).slice(0, 2);
      for (const [n] of best) out.push(edit(`Change to '${n}'`, n, best.length === 1));
    }
  }
  return out;
}

// ---------- registration ----------

export function registerProviders(monaco: M) {
  monaco.languages.registerCompletionItemProvider("luau", {
    triggerCharacters: [".", ":", '"', "'"],
    async provideCompletionItems(model, position) {
      const text = textBefore(model, position);
      const word = model.getWordUntilPosition(position);
      const range = { startLineNumber: position.lineNumber, endLineNumber: position.lineNumber, startColumn: word.startColumn, endColumn: word.endColumn };
      const str = stringArgument(text, text.length);
      if (str) return { suggestions: await completeString(monaco, model, position, str) };
      // Inside a comment or other string: nothing.
      const lineBefore = model.getLineContent(position.lineNumber).slice(0, position.column - 1);
      if (/--/.test(lineBefore.replace(/"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'/g, ""))) return { suggestions: [] };
      // While the worker hasn't seen the latest text, ask again on the next
      // keystroke when the answer could still improve (a type it couldn't resolve yet).
      const stale = !analysisCurrent(model);
      const access = memberAccess(text, text.length);
      if (access) {
        const suggestions = await completeMembers(monaco, model, position, access, range);
        return { suggestions, incomplete: stale && !suggestions.length };
      }
      if (/\d\.?$/.test(lineBefore)) return { suggestions: [] };
      return { suggestions: completeGeneral(monaco, model, position, range), incomplete: stale };
    },
  });

  monaco.languages.registerHoverProvider("luau", { provideHover: (model, position) => hover(model, position) });

  monaco.languages.registerSignatureHelpProvider("luau", {
    signatureHelpTriggerCharacters: ["(", ","],
    signatureHelpRetriggerCharacters: [")"],
    provideSignatureHelp(model, position) {
      const found = signatures(model, position);
      if (!found) return null;
      return {
        value: {
          signatures: found.sigs.map(({ label, doc }) => {
            const params = signatureParams(label).map((p) => ({ label: [p.start, p.end] as [number, number] }));
            return { label, documentation: doc, parameters: params };
          }),
          activeSignature: 0,
          activeParameter: found.arg,
        },
        dispose() {},
      };
    },
  });

  monaco.languages.registerDefinitionProvider("luau", {
    provideDefinition(model, position) {
      const word = model.getWordAtPosition(position);
      if (!word) return null;
      const a = analysisOf(model);
      if (!a) return null;
      const lineText = model.getLineContent(position.lineNumber);
      const before = lineText.slice(0, word.startColumn - 1).replace(/\s+$/, "");
      if (before.endsWith(".") || before.endsWith(":")) {
        const text = textBefore(model, { lineNumber: position.lineNumber, column: before.length } as Pos);
        const chain = chainBefore(text, text.length);
        const local = chain && !chain.segments.length ? symbolAt(model, chain.head, position) : null;
        const f = local ? fieldsOf(a, local).find((x) => x.name === word.word) : null;
        return f ? { uri: model.uri, range: toRange(f.decl) } : null;
      }
      const s = definitionOf(a, word.word, position.lineNumber, position.column);
      return s ? { uri: model.uri, range: toRange(s.decl) } : null;
    },
  });

  monaco.languages.registerCodeActionProvider("luau", {
    provideCodeActions(model, _range, context) {
      return { actions: quickFixes(monaco, model, context.markers), dispose() {} };
    },
  }, { providedCodeActionKinds: ["quickfix"] });

  monaco.languages.registerDocumentFormattingEditProvider("luau", {
    displayName: "StyLua",
    async provideDocumentFormattingEdits(model, options) {
      const before = model.getValue();
      const version = model.getVersionId();
      const r = await formatLuau(before, options.tabSize, options.insertSpaces);
      lastFormat = r;
      if (r.error || r.text == null || r.text === before || model.getVersionId() !== version) return [];
      return [{ range: model.getFullModelRange(), text: r.text }];
    },
  });
}

let lastFormat: { error?: string; fallback?: boolean; ms: number } | null = null;

/** The last Format Document result (then forgets it), so the toolbar can say why nothing changed. */
export function takeLastFormat() {
  const r = lastFormat;
  lastFormat = null;
  return r;
}
