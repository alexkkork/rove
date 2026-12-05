// Luau for Monaco: highlighting, the "rove" theme, and completions driven by
// the Roblox API dump (typed member chains) and the globals Rove exposes.
import * as monaco from "monaco-editor/esm/vs/editor/edcore.main";
import EditorWorker from "monaco-editor/esm/vs/editor/editor.worker?worker";
import data from "./api-data.json";

type ClassInfo = { s: string; p: [string, string][]; f: [string, string, string][]; e: string[] };
const API = data as unknown as {
  services: string[];
  classes: Record<string, ClassInfo>;
  enums: Record<string, string[]>;
  globals: Record<string, string>;
};

(self as unknown as { MonacoEnvironment: unknown }).MonacoEnvironment = {
  getWorker: () => new EditorWorker(),
};

const KEYWORDS = [
  "and", "break", "continue", "do", "else", "elseif", "end", "false", "for", "function", "if", "in", "local", "nil",
  "not", "or", "repeat", "return", "then", "true", "until", "while", "export", "type", "typeof",
];
const TOP_GLOBALS = Object.keys(API.globals).filter((g) => !g.includes("."));

let registered = false;

export function setupLuau(): typeof monaco {
  if (registered) return monaco;
  registered = true;
  monaco.languages.register({ id: "luau", extensions: [".luau", ".lua"], aliases: ["Luau", "luau"] });
  monaco.languages.setLanguageConfiguration("luau", {
    comments: { lineComment: "--", blockComment: ["--[[", "]]"] },
    brackets: [["{", "}"], ["[", "]"], ["(", ")"]],
    autoClosingPairs: [
      { open: "{", close: "}" }, { open: "[", close: "]" }, { open: "(", close: ")" },
      { open: '"', close: '"', notIn: ["string"] }, { open: "'", close: "'", notIn: ["string", "comment"] },
      { open: "`", close: "`", notIn: ["string", "comment"] },
    ],
    surroundingPairs: [{ open: "(", close: ")" }, { open: '"', close: '"' }, { open: "'", close: "'" }, { open: "{", close: "}" }],
    indentationRules: {
      increaseIndentPattern: /^\s*((function|local\s+function)\b.*|.*\b(do|then|repeat)\b\s*(--.*)?$|.*\bfunction\s*\(.*\)\s*$|.*[{(]\s*$)/,
      decreaseIndentPattern: /^\s*(end|else|elseif|until|\}|\))/,
    },
    onEnterRules: [],
  });
  monaco.languages.setMonarchTokensProvider("luau", {
    defaultToken: "",
    keywords: KEYWORDS,
    globals: TOP_GLOBALS,
    brackets: [
      { open: "{", close: "}", token: "delimiter.curly" },
      { open: "[", close: "]", token: "delimiter.square" },
      { open: "(", close: ")", token: "delimiter.parenthesis" },
    ],
    tokenizer: {
      root: [
        [/--\[(=*)\[/, { token: "comment", next: "@blockComment.$1" }],
        [/--.*$/, "comment"],
        [/\[(=*)\[/, { token: "string", next: "@longString.$1" }],
        [/`/, { token: "string.interp", next: "@interp" }],
        [/"/, { token: "string", next: "@dstring" }],
        [/'/, { token: "string", next: "@sstring" }],
        [/0[xX][0-9a-fA-F_]+/, "number"],
        [/0[bB][01_]+/, "number"],
        [/\d[\d_]*(\.\d[\d_]*)?([eE][+-]?\d+)?/, "number"],
        [/(:)(\s*)([A-Za-z_]\w*)(?=\s*[("{'])/, ["delimiter", "", "method"]],
        [/\.\s*([A-Za-z_]\w*)/, "member"],
        [/[A-Za-z_]\w*(?=\s*[("{'`])/, { cases: { "@keywords": "keyword", "@globals": "global.call", "@default": "call" } }],
        [/[A-Za-z_]\w*/, { cases: { "@keywords": "keyword", "@globals": "global", "@default": "identifier" } }],
        [/[{}()[\]]/, "@brackets"],
        [/(\.\.\.|\.\.=?|[+\-*/%^#]=?|\/\/=?|==|~=|<=|>=|<|>|=|->|::)/, "operator"],
        [/[;,.:]/, "delimiter"],
        [/\s+/, "white"],
      ],
      blockComment: [
        [/\](=*)\]/, { cases: { "$1==$S2": { token: "comment", next: "@pop" }, "@default": "comment" } }],
        [/./, "comment"],
      ],
      longString: [
        [/\](=*)\]/, { cases: { "$1==$S2": { token: "string", next: "@pop" }, "@default": "string" } }],
        [/./, "string"],
      ],
      dstring: [[/[^\\"]+/, "string"], [/\\./, "string.escape"], [/"/, { token: "string", next: "@pop" }]],
      sstring: [[/[^\\']+/, "string"], [/\\./, "string.escape"], [/'/, { token: "string", next: "@pop" }]],
      interp: [
        [/\{/, { token: "delimiter.interp", next: "@interpExpr" }],
        [/[^`{\\]+/, "string.interp"],
        [/\\./, "string.escape"],
        [/`/, { token: "string.interp", next: "@pop" }],
      ],
      interpExpr: [[/\}/, { token: "delimiter.interp", next: "@pop" }], { include: "root" }],
    },
  } as monaco.languages.IMonarchLanguage);

  monaco.editor.defineTheme("rove", {
    base: "vs-dark",
    inherit: false,
    rules: [
      { token: "", foreground: "f1ede6" },
      { token: "comment", foreground: "6f6c66", fontStyle: "italic" },
      { token: "keyword", foreground: "ff9d2e" },
      { token: "string", foreground: "8fdcaa" },
      { token: "string.interp", foreground: "8fdcaa" },
      { token: "string.escape", foreground: "7fd6c8" },
      { token: "delimiter.interp", foreground: "ffc978" },
      { token: "number", foreground: "ffc978" },
      { token: "global", foreground: "7fd6c8" },
      { token: "global.call", foreground: "7fd6c8" },
      { token: "method", foreground: "ffd9a8" },
      { token: "call", foreground: "ffd9a8" },
      { token: "member", foreground: "cfcac1" },
      { token: "identifier", foreground: "f1ede6" },
      { token: "operator", foreground: "a29e97" },
      { token: "delimiter", foreground: "7d7a74" },
      { token: "delimiter.curly", foreground: "a29e97" },
      { token: "delimiter.square", foreground: "a29e97" },
      { token: "delimiter.parenthesis", foreground: "a29e97" },
    ],
    colors: {
      "editor.background": "#030303",
      "editor.foreground": "#f1ede6",
      "editorLineNumber.foreground": "#45433f",
      "editorLineNumber.activeForeground": "#a29e97",
      "editor.lineHighlightBackground": "#101010",
      "editor.lineHighlightBorder": "#00000000",
      "editor.selectionBackground": "#ff9d2e3d",
      "editor.inactiveSelectionBackground": "#ff9d2e1f",
      "editor.selectionHighlightBackground": "#ff9d2e14",
      "editor.wordHighlightBackground": "#ff9d2e14",
      "editor.findMatchBackground": "#7fd6c855",
      "editor.findMatchHighlightBackground": "#7fd6c826",
      "editorCursor.foreground": "#ff9d2e",
      "editorIndentGuide.background1": "#1c1b1a",
      "editorIndentGuide.activeBackground1": "#302e2b",
      "editorWhitespace.foreground": "#2c2b29",
      "editorBracketMatch.background": "#ff9d2e1a",
      "editorBracketMatch.border": "#ff9d2e55",
      "editorGutter.background": "#030303",
      "editorWidget.background": "#0b0b0a",
      "editorWidget.border": "#2e2d2a",
      "editorSuggestWidget.background": "#0b0b0a",
      "editorSuggestWidget.border": "#2e2d2a",
      "editorSuggestWidget.foreground": "#cfcac1",
      "editorSuggestWidget.selectedBackground": "#262523",
      "editorSuggestWidget.selectedForeground": "#f1ede6",
      "editorSuggestWidget.highlightForeground": "#ff9d2e",
      "editorSuggestWidget.focusHighlightForeground": "#ff9d2e",
      "editorHoverWidget.background": "#0b0b0a",
      "editorHoverWidget.border": "#2e2d2a",
      "input.background": "#030303",
      "input.border": "#2e2d2a",
      "focusBorder": "#ff9d2e66",
      "list.hoverBackground": "#151514",
      "scrollbarSlider.background": "#302f2c80",
      "scrollbarSlider.hoverBackground": "#45433f80",
      "scrollbarSlider.activeBackground": "#5a575280",
      "editorOverviewRuler.border": "#00000000",
      "minimap.background": "#030303",
    },
  });

  monaco.languages.registerCompletionItemProvider("luau", {
    triggerCharacters: [".", ":", '"', "'"],
    provideCompletionItems(model, position) {
      const line = model.getValueInRange({ startLineNumber: position.lineNumber, startColumn: 1, endLineNumber: position.lineNumber, endColumn: position.column });
      const word = model.getWordUntilPosition(position);
      const range = { startLineNumber: position.lineNumber, endLineNumber: position.lineNumber, startColumn: word.startColumn, endColumn: word.endColumn };
      const K = monaco.languages.CompletionItemKind;

      const service = line.match(/GetService\(\s*["']([A-Za-z]*)$/);
      if (service) {
        return {
          suggestions: API.services.map((name) => ({ label: name, kind: K.Module, insertText: name, range, detail: "service" })),
        };
      }
      const access = line.match(/([A-Za-z_][\w]*(?:\s*(?:[.:]\s*[A-Za-z_]\w*\s*(?:\([^()]*\))?|\[[^\]]*\]))*)\s*([.:])\s*\w*$/);
      if (access) {
        const expr = access[1];
        const op = access[2];
        const enumMatch = expr.match(/^Enum(?:\.(\w+))?$/);
        if (enumMatch) {
          const items = enumMatch[1] ? (API.enums[enumMatch[1]] ?? []) : Object.keys(API.enums);
          return { suggestions: items.map((n) => ({ label: n, kind: enumMatch[1] ? K.EnumMember : K.Enum, insertText: n, range })) };
        }
        if (!expr.includes(".") && !expr.includes(":") && op === "." && hasLibrary(expr)) {
          return { suggestions: libraryMembers(expr, range) };
        }
        const cls = resolve(expr, model.getValue(), 0);
        if (cls) return { suggestions: classMembers(cls, op, range) };
        return { suggestions: [] };
      }
      const locals = new Set<string>();
      for (const m of model.getValue().matchAll(/\blocal\s+(?:function\s+)?([A-Za-z_]\w*)/g)) locals.add(m[1]);
      const suggestions: monaco.languages.CompletionItem[] = [
        ...KEYWORDS.map((k) => ({ label: k, kind: K.Keyword, insertText: k, range })),
        ...TOP_GLOBALS.map((g) => ({
          label: g, kind: API.globals[g] === "function" ? K.Function : K.Variable, insertText: g, range,
          detail: API.globals[g],
        })),
        ...[...locals].map((l) => ({ label: l, kind: K.Variable, insertText: l, range, sortText: "0" + l })),
        ...SNIPPETS.map((s) => ({
          label: s.label, kind: K.Snippet, insertText: s.body, range, detail: s.detail,
          insertTextRules: monaco.languages.CompletionItemInsertTextRule.InsertAsSnippet,
        })),
      ];
      return { suggestions };
    },
  });
  return monaco;
}

const SNIPPETS = [
  { label: "service", detail: "local X = game:GetService(…)", body: 'local ${1:Players} = game:GetService("${1:Players}")' },
  { label: "fori", detail: "numeric for", body: "for ${1:i} = ${2:1}, ${3:10} do\n\t$0\nend" },
  { label: "forin", detail: "generic for", body: "for ${1:_}, ${2:item} in ${3:list} do\n\t$0\nend" },
  { label: "func", detail: "local function", body: "local function ${1:name}(${2})\n\t$0\nend" },
  { label: "connect", detail: "signal:Connect(…)", body: "${1:signal}:Connect(function(${2})\n\t$0\nend)" },
  { label: "spawn", detail: "task.spawn(…)", body: "task.spawn(function()\n\t$0\nend)" },
  { label: "pcall", detail: "protected call", body: "local ok, err = pcall(function()\n\t$0\nend)\nif not ok then warn(err) end" },
  { label: "descendants", detail: "loop every descendant", body: "for _, ${1:item} in ${2:workspace}:GetDescendants() do\n\tif ${1:item}:IsA(\"${3:BasePart}\") then\n\t\t$0\n\tend\nend" },
];

function hasLibrary(name: string) {
  return Object.keys(API.globals).some((g) => g.startsWith(name + "."));
}

function libraryMembers(name: string, range: monaco.IRange): monaco.languages.CompletionItem[] {
  const K = monaco.languages.CompletionItemKind;
  return Object.entries(API.globals)
    .filter(([g]) => g.startsWith(name + ".") && !g.slice(name.length + 1).includes("."))
    .map(([g, type]) => {
      const label = g.slice(name.length + 1);
      return { label, kind: type === "function" ? K.Function : K.Property, insertText: label, range, detail: type };
    });
}

function chain(cls: string): ClassInfo[] {
  const out: ClassInfo[] = [];
  let name: string | undefined = cls;
  while (name && API.classes[name] && out.length < 20) {
    out.push(API.classes[name]);
    name = API.classes[name].s;
  }
  return out;
}

function classMembers(cls: string, op: string, range: monaco.IRange): monaco.languages.CompletionItem[] {
  const K = monaco.languages.CompletionItemKind;
  const seen = new Set<string>();
  const out: monaco.languages.CompletionItem[] = [];
  chain(cls).forEach((info, depth) => {
    const sort = String(depth).padStart(2, "0");
    if (op === ":") {
      for (const [name, ret, params] of info.f) {
        if (seen.has(name)) continue;
        seen.add(name);
        out.push({ label: { label: name, detail: `(${params})`, description: ret }, kind: K.Method, insertText: name, range, sortText: sort + name });
      }
    } else {
      for (const [name, type] of info.p) {
        if (seen.has(name)) continue;
        seen.add(name);
        out.push({ label: { label: name, description: type }, kind: K.Property, insertText: name, range, sortText: sort + name });
      }
      for (const name of info.e) {
        if (seen.has(name)) continue;
        seen.add(name);
        out.push({ label: { label: name, description: "event" }, kind: K.Event, insertText: name, range, sortText: sort + name });
      }
    }
  });
  if (op === "." && cls === "DataModel") {
    for (const s of API.services) {
      if (seen.has(s)) continue;
      out.push({ label: { label: s, description: "service" }, kind: K.Module, insertText: s, range, sortText: "50" + s });
    }
  }
  return out;
}

const BASE: Record<string, string> = { game: "DataModel", workspace: "Workspace", script: "LocalScript", plugin: "Plugin" };

function memberType(cls: string, name: string, call: boolean): string | null {
  if (call && (name === "GetService" || name === "FindService")) return null;
  for (const info of chain(cls)) {
    if (call) {
      const f = info.f.find(([n]) => n === name);
      if (f) return API.classes[f[1]] ? f[1] : "Instance";
    } else {
      const p = info.p.find(([n]) => n === name);
      if (p) return API.classes[p[1]] ? p[1] : null;
      if (info.e.includes(name)) return "RBXScriptSignal";
    }
  }
  if (!call && (cls === "DataModel" || cls === "ServiceProvider") && API.services.includes(name)) return name;
  if (!call && API.classes[cls]) return "Instance";
  return null;
}

// Resolve a dotted / method-call expression to a class name.
function resolve(expr: string, doc: string, depth: number): string | null {
  if (depth > 4) return null;
  const parts = [...expr.matchAll(/([.:]?)\s*([A-Za-z_]\w*)\s*(\(([^()]*)\))?|\[[^\]]*\]/g)];
  if (!parts.length) return null;
  const [, , head, headCall] = parts[0];
  let cls: string | null = BASE[head] ?? null;
  if (!cls) {
    const local = doc.match(new RegExp(`local\\s+${head}\\s*(?::\\s*\\w+\\s*)?=\\s*([^\\n]+)`));
    if (local) {
      const rhs = local[1].trim();
      const svc = rhs.match(/^game\s*:\s*GetService\(\s*["'](\w+)["']\s*\)$/);
      const created = rhs.match(/^Instance\.new\(\s*["'](\w+)["']/);
      cls = svc ? svc[1] : created ? created[1] : resolve(rhs.replace(/\s+--.*$/, ""), doc, depth + 1);
    } else if (API.classes[head] && headCall === undefined) {
      cls = null;
    }
  }
  if (!cls) return null;
  for (const part of parts.slice(1)) {
    if (!part[2]) continue; // [index]
    const isCall = part[3] !== undefined;
    if (isCall && (part[2] === "GetService" || part[2] === "FindService")) {
      const svc = part[4]?.match(/["'](\w+)["']/);
      cls = svc ? svc[1] : "Instance";
      continue;
    }
    const next = memberType(cls, part[2], isCall);
    if (!next) return null;
    cls = next;
  }
  return API.classes[cls] ? cls : null;
}

export { monaco };
