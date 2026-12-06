import { lazy, Suspense, useEffect, useRef, useState } from "react";
import type * as Monaco from "monaco-editor";
import { call, inApp, inWeb } from "../lib/ipc";
import { useStore } from "../lib/store";
import type { VersionKind } from "../lib/editor/history";

// The tool strip loads with Monaco; the history and search panels with their first use.
const EditorBar = lazy(() => import("./EditorBar"));
const EditorHistory = lazy(() => import("./EditorHistory"));
const EditorSearch = lazy(() => import("./EditorSearch"));

type M = typeof Monaco;
const models = new Map<string, Monaco.editor.ITextModel>();
const views = new Map<string, Monaco.editor.ICodeEditorViewState | null>();
const loading = new Map<string, Promise<Monaco.editor.ITextModel | null>>();
let monacoRef: M | null = null;

let liveEditor: Monaco.editor.IStandaloneCodeEditor | null = null;
/** Saves a script's model now (set while an editor is mounted). */
let saveNow: ((id: string, kind: VersionKind) => Promise<void>) | null = null;

/** Narrow screens: wrap long lines (no sideways scrolling) and give the code more room. */
const NARROW = "(max-width: 720px)";
export function narrowOptions(pad = 16): Monaco.editor.IEditorOptions {
  const narrow = typeof matchMedia === "function" && matchMedia(NARROW).matches;
  return narrow
    ? { wordWrap: "on", wrappingIndent: "same", lineNumbersMinChars: 2, folding: false, lineDecorationsWidth: 6, padding: { top: 12, bottom: 12 } }
    : { wordWrap: "off", lineNumbersMinChars: 3, folding: true, lineDecorationsWidth: 10, padding: { top: pad, bottom: pad } };
}
/** Keeps an editor's wrapping in step with the window width. Returns a cleanup. */
export function followWidth(ed: Monaco.editor.IStandaloneCodeEditor, pad = 16): () => void {
  const m = matchMedia(NARROW);
  const sync = () => ed.updateOptions(narrowOptions(pad));
  m.addEventListener("change", sync);
  return () => m.removeEventListener("change", sync);
}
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

/** Saved versions load with the first save, not with the page. */
const keepVersion = (id: string, source: string, kind: VersionKind) => import("../lib/editor/history").then((h) => h.keepVersion(id, source, kind));

/** Keeps a version of a script as it is now (the execute button calls this when it runs one). */
export function snapshot(id: string, kind: VersionKind) {
  const source = models.get(id)?.getValue();
  if (source != null) void keepVersion(id, source, kind);
}

/** Line height for a font size: 13.5 px text keeps the original 22 px rows. */
const lineHeight = (size: number) => Math.round(size * 1.63);

export interface EditorTab { id: string; name: string }

/** Monaco with the Luau language, one model per script, autosave, versions and ⌘↵. */
export function Editor({ scriptId, onRun, onDirty, onSaved, onCursor, tabs, onOpen }: {
  scriptId: string | null;
  onRun: (source: string, selection: boolean) => void;
  onDirty: (id: string) => void;
  onSaved: (id: string) => void;
  onCursor?: (line: number, col: number) => void;
  /** The open tabs, for find and replace across them. */
  tabs?: EditorTab[];
  /** Switches to another tab (search results in other tabs). */
  onOpen?: (id: string) => void;
}) {
  const host = useRef<HTMLDivElement>(null);
  const editor = useRef<Monaco.editor.IStandaloneCodeEditor | null>(null);
  const current = useRef<string | null>(null);
  const timers = useRef(new Map<string, number>());
  const handlers = useRef({ onRun, onDirty, onSaved, onCursor });
  handlers.current = { onRun, onDirty, onSaved, onCursor };
  const [ready, setReady] = useState(false);
  const [panel, setPanel] = useState<null | "history" | "search">(null);
  const [searchSeed, setSearchSeed] = useState("");
  const toast = useStore((s) => s.toast);

  const save = async (id: string, kind: VersionKind = "auto") => {
    const model = models.get(id);
    if (!model) return;
    window.clearTimeout(timers.current.get(id));
    const source = model.getValue();
    await call("script_save", { id, source });
    handlers.current.onSaved(id);
    void keepVersion(id, source, kind);
  };
  saveNow = save;

  /** The script's model, loading its source the first time. */
  const ensureModel = (id: string): Promise<Monaco.editor.ITextModel | null> => {
    const monaco = monacoRef;
    const have = models.get(id);
    if (have) return Promise.resolve(have);
    if (!monaco) return Promise.resolve(null);
    let job = loading.get(id);
    if (!job) {
      job = (async () => {
        const source = await call<string>("script_read", { id }).catch(() => "");
        const existing = models.get(id);
        if (existing) return existing;
        const model = monaco.editor.createModel(source, "luau", monaco.Uri.parse(`rove://script/${id}.luau`));
        models.set(id, model);
        model.onDidChangeContent(() => {
          handlers.current.onDirty(id);
          window.clearTimeout(timers.current.get(id));
          timers.current.set(id, window.setTimeout(() => void save(id), 700));
        });
        return model;
      })().finally(() => loading.delete(id));
      loading.set(id, job);
    }
    return job;
  };

  const runSelection = (lineIfEmpty: boolean) => {
    const ed = editor.current;
    const model = ed?.getModel();
    if (!ed || !model) return;
    const selection = ed.getSelection();
    let text = selection && !selection.isEmpty() ? model.getValueInRange(selection) : "";
    if (!text && lineIfEmpty && selection) text = model.getLineContent(selection.positionLineNumber);
    if (text.trim()) handlers.current.onRun(text, true);
  };

  const format = async () => {
    const ed = editor.current;
    const model = ed?.getModel();
    if (!ed || !model) return;
    const { takeLastFormat } = await import("../lib/editor/providers");
    takeLastFormat();
    const before = model.getAlternativeVersionId();
    await ed.getAction("editor.action.formatDocument")?.run();
    const r = takeLastFormat();
    if (r?.error) {
      const problem = monacoRef?.editor.getModelMarkers({ resource: model.uri }).find((m) => m.severity === monacoRef!.MarkerSeverity.Error);
      toast("error", "Couldn't format this script", problem ? `Line ${problem.startLineNumber}: ${problem.message}` : r.error.split("\n")[0]);
    } else if (r?.fallback) toast("info", "Re-indented", "The full formatter couldn't load, so only indentation was fixed.");
    else if (r && model.getAlternativeVersionId() === before) toast("info", "Already formatted");
  };

  useEffect(() => {
    let disposed = false;
    let unfollow = () => {};
    let unsettings = () => {};
    (async () => {
      await Promise.all([document.fonts.load("13px RoveCode"), document.fonts.load("500 13px RoveCode")]).catch(() => {});
      const [{ setupLuau }, { editorSettings, onEditorSettings, setEditorSettings }] = await Promise.all([import("../lib/luau"), import("../lib/editor/settings")]);
      if (disposed || !host.current) return;
      const monaco = setupLuau() as unknown as M;
      monacoRef = monaco;
      const settings = editorSettings();
      const ed = monaco.editor.create(host.current, {
        theme: "rove",
        language: "luau",
        fontFamily: "RoveCode, ui-monospace, Menlo, monospace",
        fontSize: settings.fontSize,
        lineHeight: lineHeight(settings.fontSize),
        letterSpacing: 0,
        fontLigatures: false,
        minimap: { enabled: settings.minimap, renderCharacters: false, showSlider: "mouseover", maxColumn: 100 },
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
        overviewRulerLanes: 2,
        hideCursorInOverviewRuler: true,
        overviewRulerBorder: false,
        guides: { indentation: true, bracketPairs: "active", highlightActiveIndentation: true },
        bracketPairColorization: { enabled: true, independentColorPoolPerBracketType: false },
        matchBrackets: "always",
        scrollbar: { verticalScrollbarSize: 10, horizontalScrollbarSize: 10, useShadows: false },
        suggest: { showWords: false, preview: true, insertMode: "replace", showStatusBar: false, localityBonus: true },
        wordBasedSuggestions: "off",
        quickSuggestions: { other: true, comments: false, strings: true },
        parameterHints: { enabled: true, cycle: true },
        hover: { delay: 350, sticky: true },
        lightbulb: { enabled: "onCode" as unknown as Monaco.editor.ShowLightbulbIconMode },
        stickyScroll: { enabled: false },
        contextmenu: true,
        model: null,
        ...narrowOptions(),
      });
      unfollow = followWidth(ed);
      liveEditor = ed;
      editor.current = ed;
      // The browser preview (mock data) exposes the editor for its automated checks.
      if (!inApp && !inWeb) (window as unknown as { __roveEditor?: unknown }).__roveEditor = ed;
      const K = monaco.KeyMod, C = monaco.KeyCode;
      ed.addCommand(K.CtrlCmd | C.Enter, () => {
        const model = ed.getModel();
        if (!model) return;
        const selection = ed.getSelection();
        const selected = selection && !selection.isEmpty() ? model.getValueInRange(selection) : "";
        if (!selected && current.current) void keepVersion(current.current, model.getValue(), "run");
        handlers.current.onRun(selected || model.getValue(), !!selected);
      });
      ed.addAction({ id: "rove.runSelection", label: "Run selection (or this line)", keybindings: [K.CtrlCmd | K.Shift | C.Enter], contextMenuGroupId: "navigation", contextMenuOrder: 0, run: () => runSelection(true) });
      ed.addCommand(K.CtrlCmd | C.KeyS, () => {
        if (current.current) void save(current.current, "save");
      });
      ed.addCommand(K.Shift | K.Alt | C.KeyF, () => void format());
      ed.addAction({ id: "rove.findInTabs", label: "Find in open tabs", keybindings: [K.CtrlCmd | K.Shift | C.KeyF], run: () => {
        const sel = ed.getSelection();
        const text = sel && !sel.isEmpty() && sel.startLineNumber === sel.endLineNumber ? ed.getModel()?.getValueInRange(sel) ?? "" : "";
        setSearchSeed(text);
        setPanel("search");
      } });
      ed.addAction({ id: "rove.history", label: "Show saved versions", contextMenuGroupId: "9_history", run: () => setPanel("history") });
      ed.addCommand(K.CtrlCmd | C.Equal, () => setEditorSettings({ fontSize: editorSettings().fontSize + 1 }));
      ed.addCommand(K.CtrlCmd | C.Minus, () => setEditorSettings({ fontSize: editorSettings().fontSize - 1 }));
      ed.addCommand(K.CtrlCmd | C.Digit0, () => setEditorSettings({ fontSize: 13.5 }));
      ed.onDidChangeCursorPosition((e) => handlers.current.onCursor?.(e.position.lineNumber, e.position.column));
      unsettings = onEditorSettings(() => {
        const s = editorSettings();
        ed.updateOptions({ fontSize: s.fontSize, lineHeight: lineHeight(s.fontSize), minimap: { enabled: s.minimap } });
      });
      monaco.editor.remeasureFonts();
      setReady(true);
    })();
    return () => {
      disposed = true;
      unfollow();
      unsettings();
      editor.current?.dispose();
      editor.current = null;
      if (liveEditor && !liveEditor.getContainerDomNode().isConnected) liveEditor = null;
    };
  }, []);

  useEffect(() => {
    const ed = editor.current;
    if (!ready || !ed || !monacoRef) return;
    if (current.current && current.current !== scriptId) views.set(current.current, ed.saveViewState());
    current.current = scriptId;
    if (!scriptId) {
      ed.setModel(null);
      return;
    }
    let cancelled = false;
    (async () => {
      const model = await ensureModel(scriptId);
      if (cancelled || !model || current.current !== scriptId) return;
      ed.setModel(model);
      const view = views.get(scriptId);
      if (view) ed.restoreViewState(view);
      if (matchMedia("(pointer: fine)").matches) ed.focus();
    })();
    return () => { cancelled = true; };
  }, [scriptId, ready]);

  // Leaving the page: keep what was typed.
  useEffect(() => () => {
    for (const [id, t] of timers.current) {
      window.clearTimeout(t);
      if (models.get(id)) void saveNow?.(id, "auto");
    }
  }, []);

  const reveal = async (id: string, range: Monaco.IRange) => {
    if (id !== current.current) onOpen?.(id);
    // Wait for the tab switch to load the model into the editor.
    for (let i = 0; i < 40 && current.current !== id; i++) await new Promise((r) => setTimeout(r, 25));
    const ed = editor.current;
    if (!ed) return;
    for (let i = 0; i < 40 && ed.getModel() !== models.get(id); i++) await new Promise((r) => setTimeout(r, 25));
    ed.setSelection(range);
    ed.revealRangeInCenterIfOutsideViewport(range);
    ed.focus();
  };

  const name = tabs?.find((t) => t.id === scriptId)?.name ?? "script";
  return (
    <div className="editor-host" data-native-cursor>
      <div className="ed-main">
        <div ref={host} className="ed-monaco" />
        {!ready && (
          <div className="editor-loading">
            {Array.from({ length: 9 }, (_, i) => <span key={i} className="skel" style={{ width: `${30 + ((i * 37) % 55)}%` }} />)}
          </div>
        )}
        {ready && !scriptId && <div className="editor-empty faint">Open or create a script to start writing Luau.</div>}
        <Suspense fallback={null}>
          {panel === "history" && scriptId && models.get(scriptId) && (
            <EditorHistory key={scriptId} scriptId={scriptId} name={name} model={models.get(scriptId)!} monaco={monacoRef!}
              onClose={() => { setPanel(null); editor.current?.focus(); }}
              onRestore={async (source) => {
                const model = models.get(scriptId);
                const ed = editor.current;
                if (!model || !ed) return;
                await keepVersion(scriptId, model.getValue(), "restore");
                ed.pushUndoStop();
                ed.executeEdits("restore", [{ range: model.getFullModelRange(), text: source }]);
                ed.pushUndoStop();
                ed.setPosition({ lineNumber: 1, column: 1 });
                await save(scriptId, "save");
                setPanel(null);
                toast("ok", "Version restored", "⌘Z puts the newer text back.");
              }} />
          )}
          {panel === "search" && (
            <EditorSearch tabs={tabs ?? (scriptId ? [{ id: scriptId, name }] : [])} seed={searchSeed}
              loadModel={ensureModel} onReveal={reveal} onClose={() => { setPanel(null); editor.current?.focus(); }} />
          )}
        </Suspense>
      </div>
      {ready && (
        <Suspense fallback={<div className="ed-bar" />}>
          <EditorBar editor={editor.current} monaco={monacoRef} panel={panel}
            onPanel={(p) => setPanel((cur) => (cur === p ? null : p))}
            onFormat={() => void format()} onRunSelection={() => runSelection(false)} />
        </Suspense>
      )}
    </div>
  );
}
