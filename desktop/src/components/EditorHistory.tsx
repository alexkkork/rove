import { useEffect, useMemo, useRef, useState } from "react";
import type * as Monaco from "monaco-editor";
import { ago, clock } from "../lib/format";
import { lineDelta, onVersions, versions, type Version } from "../lib/editor/history";
import { editorSettings } from "../lib/editor/settings";
import { Icon } from "./Icon";

const KIND: Record<Version["kind"], string> = { save: "saved", auto: "autosave", run: "ran", restore: "before restore", format: "formatted" };

/**
 * A script's saved versions: pick one to see how it differs from the text
 * now (a read-only diff, unchanged stretches folded), and restore it.
 */
export default function EditorHistory({ scriptId, name, model, monaco, onClose, onRestore }: {
  scriptId: string;
  name: string;
  model: Monaco.editor.ITextModel;
  monaco: typeof Monaco;
  onClose: () => void;
  onRestore: (source: string) => void;
}) {
  const [list, setList] = useState<Version[] | null>(null);
  const [pick, setPick] = useState<number | null>(null);
  const [now, setNow] = useState(() => model.getValue());
  const host = useRef<HTMLDivElement>(null);
  const wide = typeof matchMedia === "function" && !matchMedia("(max-width: 720px)").matches;

  useEffect(() => {
    let alive = true;
    const load = () => void versions(scriptId).then((v) => {
      if (!alive) return;
      setList(v);
      setPick((p) => (p != null && v.some((x) => x.key === p) ? p : wide ? v[0]?.key ?? null : p));
    });
    load();
    const off = onVersions((id) => id === scriptId && load());
    const sub = model.onDidChangeContent(() => setNow(model.getValue()));
    return () => { alive = false; off(); sub.dispose(); };
  }, [scriptId, model, wide]);

  // Line counts against the text now, for the rows on screen.
  const deltas = useMemo(() => new Map((list ?? []).slice(0, 60).map((v) => [v.key!, lineDelta(v.source, now)])), [list, now]);
  const chosen = list?.find((v) => v.key === pick) ?? null;

  useEffect(() => {
    if (!chosen || !host.current) return;
    const original = monaco.editor.createModel(chosen.source, "luau", monaco.Uri.parse(`rove-diff://version/${chosen.key}.luau`));
    const size = editorSettings().fontSize;
    const diff = monaco.editor.createDiffEditor(host.current, {
      theme: "rove",
      readOnly: true,
      originalEditable: false,
      renderSideBySide: wide,
      useInlineViewWhenSpaceIsLimited: true,
      automaticLayout: true,
      fontFamily: "RoveCode, ui-monospace, Menlo, monospace",
      fontSize: size,
      lineHeight: Math.round(size * 1.63),
      minimap: { enabled: false },
      scrollBeyondLastLine: false,
      renderOverviewRuler: false,
      hideUnchangedRegions: { enabled: true, contextLineCount: 3, minimumLineCount: 4, revealLineCount: 20 },
      glyphMargin: false,
      folding: false,
      lineNumbersMinChars: 3,
      scrollbar: { verticalScrollbarSize: 10, horizontalScrollbarSize: 10, useShadows: false },
      wordWrap: wide ? "off" : "on",
      padding: { top: 10, bottom: 10 },
    });
    diff.setModel({ original, modified: model });
    return () => {
      diff.dispose();
      original.dispose();
    };
  }, [chosen, model, monaco, wide]);

  useEffect(() => {
    const key = (e: KeyboardEvent) => { if (e.key === "Escape") onClose(); };
    window.addEventListener("keydown", key);
    return () => window.removeEventListener("keydown", key);
  }, [onClose]);

  const showList = wide || pick == null;
  return (
    <div className="ed-panel ed-history" role="dialog" aria-label={`Saved versions of ${name}`}>
      <div className="ed-panel-head">
        {!wide && pick != null && (
          <button className="ed-tool" onClick={() => setPick(null)} aria-label="Back to the list"><Icon name="chevronDown" size={14} style={{ transform: "rotate(90deg)" }} /></button>
        )}
        <span className="ed-panel-title"><b>history</b> · {name}.luau</span>
        {chosen && (
          <span className="ed-panel-sub faint">
            {wide ? <>left: {KIND[chosen.kind]} {clock(chosen.at)} · right: now</> : <>{KIND[chosen.kind]} {clock(chosen.at)} → now</>}
          </span>
        )}
        <span className="grow" />
        {chosen && (
          <button className="btn sm primary ed-restore" disabled={chosen.source === now} onClick={() => onRestore(chosen.source)}>
            <Icon name="history" size={13} /> restore
          </button>
        )}
        <button className="ed-tool" onClick={onClose} title="Close (Esc)" aria-label="Close"><Icon name="x" size={14} /></button>
      </div>
      <div className="ed-history-body">
        {showList && (
          <div className="ed-versions">
            {list === null && <div className="ed-note faint">Loading…</div>}
            {list?.length === 0 && <div className="ed-note faint">No saved versions yet. Each save keeps one (the last 50), and ⌘S always does.</div>}
            {list?.map((v) => {
              const d = deltas.get(v.key!);
              const same = d && !d.added && !d.removed;
              return (
                <button key={v.key} className={`ed-version ${v.key === pick ? "on" : ""}`} onClick={() => setPick(v.key!)}>
                  <span className="ed-version-top">
                    <span>{clock(v.at)}</span>
                    <span className={`ed-kind k-${v.kind}`}>{KIND[v.kind]}</span>
                  </span>
                  <span className="ed-version-meta faint">
                    {ago(v.at)} · {v.source.split("\n").length} lines
                    {d && (same ? <> · <span>same as now</span></> : <> · <span className="add">+{d.added}</span> <span className="del">−{d.removed}</span></>)}
                  </span>
                </button>
              );
            })}
          </div>
        )}
        {(wide || pick != null) && (
          <div className="ed-diff">
            {!chosen && <div className="ed-note faint">Pick a version to compare it with the script now.</div>}
            <div ref={host} className="ed-diff-host" style={{ visibility: chosen ? "visible" : "hidden" }} />
          </div>
        )}
      </div>
    </div>
  );
}
