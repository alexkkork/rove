import { useEffect, useMemo, useRef, useState } from "react";
import type * as Monaco from "monaco-editor";
import { Icon } from "./Icon";
import type { EditorTab } from "./Editor";

interface Hit { range: Monaco.IRange; line: string; before: string; match: string; after: string; groups: string[] | null }
interface TabHits { tab: EditorTab; hits: Hit[]; model: Monaco.editor.ITextModel }

const LIMIT = 2000;

/** Expands $1, $& and $$ in a regex replacement. */
function expand(replace: string, groups: string[] | null): string {
  if (!groups) return replace;
  return replace.replace(/\$(\$|&|\d+)/g, (_, g: string) => (g === "$" ? "$" : g === "&" ? groups[0] ?? "" : groups[Number(g)] ?? ""));
}

/** Find, and replace, across every open tab. */
export default function EditorSearch({ tabs, seed, loadModel, onReveal, onClose }: {
  tabs: EditorTab[];
  seed: string;
  loadModel: (id: string) => Promise<Monaco.editor.ITextModel | null>;
  onReveal: (id: string, range: Monaco.IRange) => void;
  onClose: () => void;
}) {
  const [query, setQuery] = useState(seed);
  const [replace, setReplace] = useState("");
  const [showReplace, setShowReplace] = useState(false);
  const [opts, setOpts] = useState({ cases: false, word: false, regex: false });
  const [loaded, setLoaded] = useState<Map<string, Monaco.editor.ITextModel>>(new Map());
  const [tick, setTick] = useState(0);
  const input = useRef<HTMLInputElement>(null);

  useEffect(() => { input.current?.focus(); input.current?.select(); }, []);
  // Every open tab's text, loading the ones not opened in the editor yet.
  const load = useRef(loadModel);
  load.current = loadModel;
  const ids = tabs.map((t) => t.id).join("\n");
  useEffect(() => {
    let alive = true;
    void Promise.all(ids.split("\n").filter(Boolean).map(async (id) => [id, await load.current(id)] as const)).then((pairs) => {
      if (alive) setLoaded(new Map(pairs.filter((p): p is readonly [string, Monaco.editor.ITextModel] => !!p[1])));
    });
    return () => { alive = false; };
  }, [ids]);
  // Results follow edits.
  useEffect(() => {
    let t = 0;
    const subs = [...loaded.values()].map((m) => m.onDidChangeContent(() => { window.clearTimeout(t); t = window.setTimeout(() => setTick((n) => n + 1), 150); }));
    return () => { window.clearTimeout(t); subs.forEach((s) => s.dispose()); };
  }, [loaded]);

  const badRegex = useMemo(() => {
    if (!opts.regex || !query) return false;
    try { new RegExp(query); return false; } catch { return true; }
  }, [query, opts.regex]);

  const results: TabHits[] = useMemo(() => {
    void tick;
    if (!query || badRegex) return [];
    let budget = LIMIT;
    const out: TabHits[] = [];
    for (const tab of tabs) {
      const model = loaded.get(tab.id);
      if (!model || budget <= 0) continue;
      const matches = model.findMatches(query, false, opts.regex, opts.cases, opts.word ? "`~!@#$%^&*()-=+[{]}\\|;:'\",.<>/? \t" : null, opts.regex, budget);
      budget -= matches.length;
      if (!matches.length) continue;
      out.push({
        tab, model,
        hits: matches.map((m) => {
          const line = model.getLineContent(m.range.startLineNumber);
          const start = m.range.startColumn - 1;
          const end = m.range.startLineNumber === m.range.endLineNumber ? m.range.endColumn - 1 : line.length;
          const lead = Math.max(0, start - 24);
          return { range: m.range, line, before: (lead ? "…" : "") + line.slice(lead, start).trimStart(), match: line.slice(start, end), after: line.slice(end, end + 60), groups: m.matches };
        }),
      });
    }
    return out;
  }, [query, opts, loaded, tabs, badRegex, tick]);

  const total = results.reduce((n, r) => n + r.hits.length, 0);

  const replaceIn = (r: TabHits, only?: Hit) => {
    const hits = only ? [only] : r.hits;
    r.model.pushEditOperations([], hits.map((h) => ({ range: h.range, text: opts.regex ? expand(replace, h.groups) : replace })), () => null);
    r.model.pushStackElement();
  };

  useEffect(() => {
    const key = (e: KeyboardEvent) => { if (e.key === "Escape") onClose(); };
    window.addEventListener("keydown", key);
    return () => window.removeEventListener("keydown", key);
  }, [onClose]);

  return (
    <div className="ed-panel ed-search" role="dialog" aria-label="Find in open tabs">
      <div className="ed-panel-head">
        <button className={`ed-tool ${showReplace ? "on" : ""}`} onClick={() => setShowReplace((v) => !v)} title="Replace" aria-label="Toggle replace">
          <Icon name="chevronDown" size={14} style={{ transform: showReplace ? undefined : "rotate(-90deg)", transition: "transform .2s" }} />
        </button>
        <span className="ed-panel-title"><b>find</b> · {tabs.length} open tab{tabs.length === 1 ? "" : "s"}</span>
        <span className="grow" />
        <button className="ed-tool" onClick={onClose} title="Close (Esc)" aria-label="Close"><Icon name="x" size={14} /></button>
      </div>
      <div className="ed-search-fields">
        <div className={`ed-field ${badRegex ? "bad" : ""}`}>
          <input ref={input} className="mono" placeholder="Find" value={query} spellCheck={false} onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => { if (e.key === "Enter" && results[0]) onReveal(results[0].tab.id, results[0].hits[0].range); }} />
          <button className={opts.cases ? "on" : ""} onClick={() => setOpts((o) => ({ ...o, cases: !o.cases }))} title="Match case" aria-pressed={opts.cases}>Aa</button>
          <button className={opts.word ? "on" : ""} onClick={() => setOpts((o) => ({ ...o, word: !o.word }))} title="Whole word" aria-pressed={opts.word}>ab</button>
          <button className={opts.regex ? "on" : ""} onClick={() => setOpts((o) => ({ ...o, regex: !o.regex }))} title="Regular expression" aria-pressed={opts.regex}>.*</button>
        </div>
        {showReplace && (
          <div className="ed-field">
            <input className="mono" placeholder={opts.regex ? "Replace ($1 for groups)" : "Replace"} value={replace} spellCheck={false} onChange={(e) => setReplace(e.target.value)} />
            <button className="wide" disabled={!total} onClick={() => results.forEach((r) => replaceIn(r))} title="Replace every match in every open tab">all</button>
          </div>
        )}
        <div className="ed-search-count faint">
          {badRegex ? "That regular expression doesn't parse." : !query ? "Searches every open tab." : total ? `${total}${total >= LIMIT ? "+" : ""} match${total === 1 ? "" : "es"} in ${results.length} tab${results.length === 1 ? "" : "s"}` : "No matches."}
        </div>
      </div>
      <div className="ed-search-results">
        {results.map((r) => (
          <div key={r.tab.id} className="ed-search-tab">
            <div className="ed-search-file">
              <Icon name="file" size={12} /> <span className="grow ellipsis">{r.tab.name}.luau</span>
              <span className="faint">{r.hits.length}</span>
              {showReplace && <button className="ed-mini" onClick={() => replaceIn(r)} title="Replace all in this tab">replace</button>}
            </div>
            {r.hits.slice(0, 300).map((h, i) => (
              <div key={i} className="ed-hit" role="button" tabIndex={0} onClick={() => onReveal(r.tab.id, h.range)}
                onKeyDown={(e) => { if (e.key === "Enter") onReveal(r.tab.id, h.range); }}>
                <span className="ed-hit-line faint">{h.range.startLineNumber}</span>
                <span className="ed-hit-text">
                  {h.before}
                  <mark className={showReplace && replace !== "" ? "del" : ""}>{h.match}</mark>
                  {showReplace && replace !== "" && <mark className="add">{opts.regex ? expand(replace, h.groups) : replace}</mark>}
                  {h.after}
                </span>
                {showReplace && <button className="ed-mini" onClick={(e) => { e.stopPropagation(); replaceIn(r, h); }} title="Replace this one">↵</button>}
              </div>
            ))}
            {r.hits.length > 300 && <div className="ed-note faint">{r.hits.length - 300} more in this tab</div>}
          </div>
        ))}
      </div>
    </div>
  );
}
