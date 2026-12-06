// Luau for Monaco: highlighting, the "rove" theme, and the language features
// in lib/editor: inline errors from Luau's own parser (in a worker), hover
// docs, parameter hints, completion from the Roblox API dump, Rove's
// executor reference and the script's own locals, go-to-definition, quick
// fixes and StyLua formatting.
import * as monaco from "monaco-editor/esm/vs/editor/edcore.main";
import EditorWorker from "monaco-editor/esm/vs/editor/editor.worker?worker";
import data from "./api-data.json";
import executorDocs from "./editor/executor-docs.json";
import { setApiData, type ApiData, type ExecutorDocs } from "./editor/api";
import { watchModels } from "./editor/diagnostics";
import { registerProviders } from "./editor/providers";

const API = data as unknown as ApiData;
setApiData(API, executorDocs as unknown as ExecutorDocs);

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
      "minimapSlider.background": "#ff9d2e14",
      "minimapSlider.hoverBackground": "#ff9d2e24",
      "minimapSlider.activeBackground": "#ff9d2e33",
      // Bracket pairs: amber, teal, a pale amber, then round again.
      "editorBracketHighlight.foreground1": "#ff9d2e",
      "editorBracketHighlight.foreground2": "#7fd6c8",
      "editorBracketHighlight.foreground3": "#ffd9a8",
      "editorBracketHighlight.foreground4": "#ff9d2e",
      "editorBracketHighlight.foreground5": "#7fd6c8",
      "editorBracketHighlight.foreground6": "#ffd9a8",
      "editorBracketHighlight.unexpectedBracket.foreground": "#ff5f52",
      "editorBracketPairGuide.activeBackground1": "#ff9d2e55",
      "editorBracketPairGuide.activeBackground2": "#7fd6c855",
      "editorBracketPairGuide.activeBackground3": "#ffd9a855",
      // Problems: red for syntax errors, the accent for lints.
      "editorError.foreground": "#ff5f52",
      "editorWarning.foreground": "#ff9d2e",
      "editorInfo.foreground": "#7fd6c8",
      "editorUnnecessaryCode.opacity": "#00000080",
      "editorOverviewRuler.errorForeground": "#ff5f52",
      "editorOverviewRuler.warningForeground": "#ff9d2e99",
      "editorMarkerNavigation.background": "#0b0b0a",
      "editorMarkerNavigationError.background": "#ff5f52",
      "editorMarkerNavigationWarning.background": "#ff9d2e",
      "editorHoverWidget.statusBarBackground": "#101010",
      "editorHoverWidget.highlightForeground": "#ff9d2e",
      "textCodeBlock.background": "#101010",
      "textLink.foreground": "#ff9d2e",
      "textLink.activeForeground": "#ffc978",
      "editorLightBulb.foreground": "#ff9d2e",
      "editorLightBulbAutoFix.foreground": "#ff9d2e",
      "editorSuggestWidget.selectedIconForeground": "#f1ede6",
      "editorGhostText.foreground": "#6f6c66",
      "diffEditor.insertedTextBackground": "#46de8024",
      "diffEditor.removedTextBackground": "#ff5f5224",
      "diffEditor.insertedLineBackground": "#46de8012",
      "diffEditor.removedLineBackground": "#ff5f5212",
      "diffEditor.diagonalFill": "#1c1b1a",
      "diffEditorGutter.insertedLineBackground": "#46de8018",
      "diffEditorGutter.removedLineBackground": "#ff5f5218",
      "editorStickyScroll.background": "#030303",
    },
  });

  registerProviders(monaco);
  watchModels(monaco, TOP_GLOBALS);
  return monaco;
}

export { monaco };
