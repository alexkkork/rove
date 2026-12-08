import { useEffect, useRef, useState } from "react";
import type * as Monaco from "monaco-editor";
import { call } from "../lib/ipc";

type M = typeof Monaco;
const models = new Map<string, Monaco.editor.ITextModel>();
const views = new Map<string, Monaco.editor.ICodeEditorViewState | null>();
let monacoRef: M | null = null;

let liveEditor: Monaco.editor.IStandaloneCodeEditor | null = null;
/** The mounted editor, for the recording demo (ROVE_DEMO) only. */
export function demoEditor(): Monaco.editor.IStandaloneCodeEditor | null {
  return liveEditor;
}

export function cachedSource(id: string): string | undefined {
  return models.get(id)?.getValue();
}

export function dropModel(id: string) {
  models.get(id)?.dispose();
  models.delete(id);
  views.delete(id);
}

interface Handlers {
  onRun: (source: string, selection: boolean) => void;
  onDirty: (id: string) => void;
  onSaved: (id: string) => void;
  onCursor?: (line: number, col: number) => void;
}

// Models outlive the editor, so their listeners reach the mounted editor's
// callbacks through module state. (Closures made inside the component would
// keep its first instance, and the page around it, alive for good.)
const NO_HANDLERS: Handlers = { onRun: () => {}, onDirty: () => {}, onSaved: () => {} };
const handlers: { current: Handlers } = { current: NO_HANDLERS };
const timers = new Map<string, number>();

async function save(id: string) {
  const model = models.get(id);
  if (!model) return;
  window.clearTimeout(timers.get(id));
  await call("script_save", { id, source: model.getValue() });
  handlers.current.onSaved(id);
}

/** Autosave: 700 ms after the last edit. */
function watch(model: Monaco.editor.ITextModel, id: string) {
  model.onDidChangeContent(() => {
    handlers.current.onDirty(id);
    window.clearTimeout(timers.get(id));
    timers.set(id, window.setTimeout(() => void save(id), 700));
  });
}

/** Monaco with the Luau language, one model per script, autosave and ⌘↵. */
export function Editor({ scriptId, onRun, onDirty, onSaved, onCursor }: {
  scriptId: string | null;
  onRun: (source: string, selection: boolean) => void;
  onDirty: (id: string) => void;
  onSaved: (id: string) => void;
  onCursor?: (line: number, col: number) => void;
}) {
  const host = useRef<HTMLDivElement>(null);
  const editor = useRef<Monaco.editor.IStandaloneCodeEditor | null>(null);
  const current = useRef<string | null>(null);
  handlers.current = { onRun, onDirty, onSaved, onCursor };
  const [ready, setReady] = useState(false);

  useEffect(() => {
    let disposed = false;
    const actions: Monaco.IDisposable[] = [];
    (async () => {
      await Promise.all([document.fonts.load("13px RoveCode"), document.fonts.load("500 13px RoveCode")]).catch(() => {});
      const { setupLuau } = await import("../lib/luau");
      if (disposed || !host.current) return;
      const monaco = setupLuau() as unknown as M;
      monacoRef = monaco;
      const ed = monaco.editor.create(host.current, {
        theme: "rove",
        language: "luau",
        fontFamily: "RoveCode, ui-monospace, Menlo, monospace",
        fontSize: 13.5,
        lineHeight: 22,
        letterSpacing: 0,
        fontLigatures: false,
        minimap: { enabled: false },
        padding: { top: 16, bottom: 16 },
        scrollBeyondLastLine: false,
        smoothScrolling: true,
        cursorSmoothCaretAnimation: "on",
        cursorBlinking: "smooth",
        cursorWidth: 2,
        renderLineHighlight: "all",
        roundedSelection: true,
        automaticLayout: true,
        fixedOverflowWidgets: true,
        tabSize: 4,
        insertSpaces: true,
        lineNumbersMinChars: 3,
        glyphMargin: false,
        folding: true,
        showFoldingControls: "mouseover",
        overviewRulerLanes: 0,
        hideCursorInOverviewRuler: true,
        overviewRulerBorder: false,
        guides: { indentation: true, bracketPairs: false },
        bracketPairColorization: { enabled: false },
        scrollbar: { verticalScrollbarSize: 10, horizontalScrollbarSize: 10, useShadows: false },
        suggest: { showWords: false, preview: true, insertMode: "replace" },
        wordBasedSuggestions: "off",
        quickSuggestions: { other: true, comments: false, strings: true },
        stickyScroll: { enabled: false },
        contextmenu: true,
        model: null,
      });
      liveEditor = ed;
      editor.current = ed;
      // Actions, disposed below, not addCommand: a standalone editor's
      // keybindings live in a registry shared by every editor, and disposing
      // the editor doesn't remove them. Each visit to the page kept the old
      // editor alive, and with it the whole page it was in (console rows
      // included): ~4,000 DOM nodes per visit with a busy console.
      actions.push(ed.addAction({
        id: "rove.run",
        label: "Run in the selected clients",
        keybindings: [monaco.KeyMod.CtrlCmd | monaco.KeyCode.Enter],
        run: () => {
          const model = ed.getModel();
          if (!model) return;
          const selection = ed.getSelection();
          const selected = selection && !selection.isEmpty() ? model.getValueInRange(selection) : "";
          handlers.current.onRun(selected || model.getValue(), !!selected);
        },
      }));
      actions.push(ed.addAction({
        id: "rove.save",
        label: "Save the script",
        keybindings: [monaco.KeyMod.CtrlCmd | monaco.KeyCode.KeyS],
        run: () => {
          if (current.current) void save(current.current);
        },
      }));
      ed.onDidChangeCursorPosition((e) => handlers.current.onCursor?.(e.position.lineNumber, e.position.column));
      monaco.editor.remeasureFonts();
      setReady(true);
    })();
    return () => {
      disposed = true;
      if (liveEditor === editor.current) liveEditor = null;
      actions.forEach((a) => a.dispose());
      handlers.current = NO_HANDLERS;
      editor.current?.dispose();
      editor.current = null;
    };
  }, []);

  useEffect(() => {
    const ed = editor.current;
    const monaco = monacoRef;
    if (!ready || !ed || !monaco) return;
    if (current.current && current.current !== scriptId) views.set(current.current, ed.saveViewState());
    current.current = scriptId;
    if (!scriptId) {
      ed.setModel(null);
      return;
    }
    let cancelled = false;
    (async () => {
      let model = models.get(scriptId);
      if (!model) {
        const source = await call<string>("script_read", { id: scriptId }).catch(() => "");
        if (cancelled) return;
        model = models.get(scriptId);
        if (!model) {
          model = monaco.editor.createModel(source, "luau", monaco.Uri.parse(`rove://script/${scriptId}.luau`));
          models.set(scriptId, model);
          watch(model, scriptId);
        }
      }
      if (cancelled || current.current !== scriptId) return;
      ed.setModel(model);
      const view = views.get(scriptId);
      if (view) ed.restoreViewState(view);
      ed.focus();
    })();
    return () => { cancelled = true; };
  }, [scriptId, ready]);

  return (
    <div className="editor-host" data-native-cursor>
      <div ref={host} style={{ position: "absolute", inset: 0 }} />
      {!ready && (
        <div className="editor-loading">
          {Array.from({ length: 9 }, (_, i) => <span key={i} className="skel" style={{ width: `${30 + ((i * 37) % 55)}%` }} />)}
        </div>
      )}
      {ready && !scriptId && <div className="editor-empty faint">Open or create a script to start writing Luau.</div>}
    </div>
  );
}
