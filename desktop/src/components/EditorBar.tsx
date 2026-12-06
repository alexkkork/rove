import { useEffect, useState } from "react";
import type * as Monaco from "monaco-editor";
import { live, useStore } from "../lib/store";
import { FONT_MAX, FONT_MIN, setEditorSettings, useEditorSettings } from "../lib/editor/settings";
import { Icon } from "./Icon";
import "../styles/editor.css";

/**
 * The strip under the editor: problems (click for the next one), the cursor,
 * and the editor's tools: find in tabs, format, saved versions, minimap,
 * live completion and text size. Its own state, so moving the cursor
 * re-renders this strip and nothing else.
 */
export default function EditorBar({ editor, monaco, panel, onPanel, onFormat, onRunSelection }: {
  editor: Monaco.editor.IStandaloneCodeEditor | null;
  monaco: typeof Monaco | null;
  panel: null | "history" | "search";
  onPanel: (p: "history" | "search") => void;
  onFormat: () => void;
  onRunSelection: () => void;
}) {
  const [cursor, setCursor] = useState<[number, number]>([1, 1]);
  const [selected, setSelected] = useState(0);
  const [problems, setProblems] = useState({ errors: 0, warnings: 0 });
  const settings = useEditorSettings();
  const client = useStore((s) => {
    const i = s.instances.find((x) => s.targets.includes(x.id) && live(x) && x.luau_ready);
    return i ? (i.sandbox ? i.label : i.display_name ?? i.label) : null;
  });

  useEffect(() => {
    if (!editor || !monaco) return;
    let frame = 0;
    const sync = () => {
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(() => {
        const p = editor.getPosition();
        if (p) setCursor([p.lineNumber, p.column]);
        const model = editor.getModel();
        const sel = editor.getSelection();
        setSelected(model && sel && !sel.isEmpty() ? model.getValueInRange(sel).length : 0);
      });
    };
    const count = () => {
      const model = editor.getModel();
      if (!model) return setProblems({ errors: 0, warnings: 0 });
      let errors = 0, warnings = 0;
      for (const m of monaco.editor.getModelMarkers({ resource: model.uri })) {
        if (m.severity === monaco.MarkerSeverity.Error) errors++;
        else if (m.severity === monaco.MarkerSeverity.Warning) warnings++;
      }
      setProblems((p) => (p.errors === errors && p.warnings === warnings ? p : { errors, warnings }));
    };
    const subs = [
      editor.onDidChangeCursorSelection(sync),
      editor.onDidChangeModel(() => { sync(); count(); }),
      monaco.editor.onDidChangeMarkers((uris) => {
        const model = editor.getModel();
        if (model && uris.some((u) => u.toString() === model.uri.toString())) count();
      }),
    ];
    sync();
    count();
    return () => { cancelAnimationFrame(frame); subs.forEach((s) => s.dispose()); };
  }, [editor, monaco]);

  const next = () => {
    editor?.focus();
    editor?.trigger("bar", "editor.action.marker.next", null);
  };
  const total = problems.errors + problems.warnings;
  return (
    <div className="ed-bar mono" role="toolbar" aria-label="Editor tools">
      <button className={`ed-problems ${problems.errors ? "bad" : problems.warnings ? "warn" : "ok"}`} onClick={next} disabled={!total}
        title={total ? "Go to the next problem (F8)" : "No problems"}>
        {total === 0 ? <><i className="sq ok" /> no problems</> : <>
          {problems.errors > 0 && <><i className="sq err" />{problems.errors} error{problems.errors === 1 ? "" : "s"}</>}
          {problems.warnings > 0 && <><i className="sq warn" />{problems.warnings} warning{problems.warnings === 1 ? "" : "s"}</>}
        </>}
      </button>
      {selected > 0 && (
        <button className="ed-chip" onClick={onRunSelection} title="Run only the selected code (⌘⇧↵)">
          <Icon name="play" size={11} /> run selection <span className="faint">{selected} chars</span>
        </button>
      )}
      <span className="grow" />
      <span className="ed-pos faint">Ln {cursor[0]}, Col {cursor[1]}</span>
      <span className="ed-sep" />
      <button className={`ed-tool ${settings.live && client ? "lit" : ""}`} onClick={() => setEditorSettings({ live: !settings.live })}
        title={settings.live ? (client ? `Completing instance paths with real children from ${client}. Click to turn off.` : "Live completion: select a running client to complete instance paths from it. Click to turn off.") : "Live completion is off. Click to turn on."}>
        <i className={`sq ${settings.live && client ? "on" : "off"}`} /> <span className="ed-tool-text">live</span>
      </button>
      <button className={`ed-tool ${panel === "search" ? "on" : ""}`} onClick={() => onPanel("search")} title="Find and replace in open tabs (⌘⇧F)" aria-label="Find in tabs"><Icon name="search" size={14} /></button>
      <button className="ed-tool" onClick={onFormat} title="Format document (⇧⌥F)" aria-label="Format document"><Icon name="format" size={14} /></button>
      <button className={`ed-tool ${panel === "history" ? "on" : ""}`} onClick={() => onPanel("history")} title="Saved versions" aria-label="Saved versions"><Icon name="history" size={14} /></button>
      <button className={`ed-tool ed-wide ${settings.minimap ? "on" : ""}`} onClick={() => setEditorSettings({ minimap: !settings.minimap })} title={settings.minimap ? "Hide the minimap" : "Show the minimap"} aria-label="Minimap"><Icon name="minimap" size={14} /></button>
      <span className="ed-font ed-wide">
        <button className="ed-tool" disabled={settings.fontSize <= FONT_MIN} onClick={() => setEditorSettings({ fontSize: settings.fontSize - 1 })} title="Smaller text (⌘−)" aria-label="Smaller text"><Icon name="minus" size={12} /></button>
        <button className="ed-size" onClick={() => setEditorSettings({ fontSize: 13.5 })} title="Reset text size (⌘0)">{settings.fontSize}</button>
        <button className="ed-tool" disabled={settings.fontSize >= FONT_MAX} onClick={() => setEditorSettings({ fontSize: settings.fontSize + 1 })} title="Larger text (⌘=)" aria-label="Larger text"><Icon name="plus" size={12} /></button>
      </span>
    </div>
  );
}
