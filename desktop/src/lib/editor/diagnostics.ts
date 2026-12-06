// The main-thread side of the checker: sends each Luau model's text to the
// worker a moment after typing stops, turns the answer into Monaco markers
// (red squiggles for syntax errors, amber for lints, faded text for unused
// locals) and keeps the latest analysis for completion, hover and
// go-to-definition. Also the way to the worker's formatter.
import type * as Monaco from "monaco-editor";
import { unpack, type Analysis, type PackedAnalysis } from "./analyzer.ts";
import CheckWorker from "./check.worker.ts?worker";
import type { WorkerRequest, WorkerResponse } from "./check.worker.ts";

type M = typeof Monaco;

/** Globals Roblox scripts can read that the Rove environment dump doesn't list. */
const EXTRA_GLOBALS = ["script", "plugin", "_VERSION", "elapsedTime", "ElapsedTime", "ypcall", "DebuggerManager", "Game", "Workspace", "SecurityCapabilities", "Path2DControlPoint", "ValueCurveKey", "Secret"];

interface State { packed: PackedAnalysis | null; analysis: Analysis | null; version: number; timer: number; since: number; busy: boolean; again: boolean }

let worker: Worker | null = null;
let monacoRef: M | null = null;
const states = new Map<string, State>();
const formats = new Map<number, (r: Extract<WorkerResponse, { type: "formatted" }>) => void>();
let nextFormat = 1;
const listeners = new Set<(uri: string) => void>();

function send(m: WorkerRequest) {
  worker!.postMessage(m);
}

function start(monaco: M, globals: string[]) {
  if (worker) return;
  monacoRef = monaco;
  worker = new CheckWorker();
  worker.onmessage = (e: MessageEvent<WorkerResponse>) => {
    const m = e.data;
    if (m.type === "formatted") {
      formats.get(m.id)?.(m);
      formats.delete(m.id);
      return;
    }
    const state = states.get(m.id);
    const model = monaco.editor.getModel(monaco.Uri.parse(m.id));
    if (!state || !model || model.isDisposed()) return;
    state.busy = false;
    // Symbols are unpacked when something asks for them.
    state.packed = m.analysis;
    state.analysis = null;
    state.version = m.version;
    setMarkers(monaco, model, m.analysis.diagnostics);
    for (const l of listeners) l(m.id);
    // Typed again while the check ran: check the newer text too.
    if (state.again || model.getVersionId() !== m.version) {
      state.again = false;
      schedule(model, 60);
    }
  };
  send({ type: "globals", names: [...new Set([...globals, ...EXTRA_GLOBALS])] });
}

function setMarkers(monaco: M, model: Monaco.editor.ITextModel, diagnostics: Analysis["diagnostics"]) {
  const S = monaco.MarkerSeverity;
  monaco.editor.setModelMarkers(model, "luau", diagnostics.map((d) => ({
    startLineNumber: d.line, startColumn: d.col, endLineNumber: d.endLine, endColumn: d.endCol,
    message: d.message,
    severity: d.severity === "error" ? S.Error : d.severity === "warning" ? S.Warning : S.Hint,
    tags: d.severity === "hint" ? [monaco.MarkerTag.Unnecessary] : undefined,
    source: d.code ? "lint" : "luau",
    code: d.code,
  })));
}

function check(model: Monaco.editor.ITextModel) {
  const id = model.uri.toString();
  const state = states.get(id);
  if (!state || model.isDisposed()) return;
  if (state.busy) {
    state.again = true;
    return;
  }
  state.busy = true;
  send({ type: "check", id, version: model.getVersionId(), text: model.getValue() });
}

/** Checks run a moment after typing pauses, and at least this often while it doesn't. */
const MAX_WAIT = 600;

function schedule(model: Monaco.editor.ITextModel, delay?: number) {
  const state = states.get(model.uri.toString());
  if (!state) return;
  const now = performance.now();
  if (state.timer && now - state.since > MAX_WAIT && delay === undefined) return;
  window.clearTimeout(state.timer);
  if (!state.timer) state.since = now;
  // Longer scripts wait a little longer after the last keystroke.
  const wait = delay ?? (model.getLineCount() > 2000 ? 300 : 160);
  state.timer = window.setTimeout(() => {
    state.timer = 0;
    check(model);
  }, wait);
}

/** Starts checking every Luau model, now and as they're created. */
export function watchModels(monaco: M, globals: string[]) {
  start(monaco, globals);
  const attach = (model: Monaco.editor.ITextModel) => {
    // Diff views of saved versions are read-only copies: no need to check them.
    if (model.getLanguageId() !== "luau" || model.uri.scheme === "rove-diff") return;
    const id = model.uri.toString();
    if (states.has(id)) return;
    states.set(id, { packed: null, analysis: null, version: 0, timer: 0, since: 0, busy: false, again: false });
    const sub = model.onDidChangeContent(() => schedule(model));
    model.onWillDispose(() => {
      sub.dispose();
      const s = states.get(id);
      if (s) window.clearTimeout(s.timer);
      states.delete(id);
    });
    schedule(model, 0);
  };
  monaco.editor.getModels().forEach(attach);
  monaco.editor.onDidCreateModel(attach);
  monaco.editor.onDidChangeModelLanguage((e) => attach(e.model));
}

/** The latest analysis of a model (it may lag the text by one pause in typing). */
export function analysisOf(model: Monaco.editor.ITextModel): Analysis | null {
  const s = states.get(model.uri.toString());
  if (!s) return null;
  if (!s.analysis && s.packed) s.analysis = unpack(s.packed);
  return s.analysis;
}

/** Whether the analysis matches the model's text right now. */
export function analysisCurrent(model: Monaco.editor.ITextModel): boolean {
  const s = states.get(model.uri.toString());
  return !!s?.packed && s.version === model.getVersionId();
}

/** Called whenever a model's analysis is updated. */
export function onAnalysis(f: (uri: string) => void): () => void {
  listeners.add(f);
  return () => listeners.delete(f);
}

export interface FormatResult { text?: string; error?: string; fallback?: boolean; ms: number }

/** Formats Luau source with StyLua in the worker (re-indents only if StyLua can't load). */
export function formatLuau(text: string, tabSize: number, insertSpaces: boolean): Promise<FormatResult> {
  if (!worker) return Promise.resolve({ error: "The editor isn't ready yet", ms: 0 });
  const id = nextFormat++;
  return new Promise((resolve) => {
    formats.set(id, resolve);
    send({ type: "format", id, text, tabSize, insertSpaces });
  });
}

export const monacoInstance = () => monacoRef;
