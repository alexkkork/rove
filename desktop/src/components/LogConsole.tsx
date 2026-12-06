// The output console on the Execute page. Lines come from lib/logs.ts (rings
// outside React state); this view keeps its own filtered list up to date
// incrementally and renders only the rows in view. Search goes to the
// server, which keeps every line the session's clients printed.
import { memo, useEffect, useRef, useState } from "react";
import { Segmented } from "./Controls";
import { Icon } from "./Icon";
import { VirtualList, type ListControl } from "./VirtualList";
import { Window } from "./Window";
import { clock, tagColor } from "../lib/format";
import { call, errorText } from "../lib/ipc";
import { logStore, useLogVersion, type Ring } from "../lib/logs";
import { useStore } from "../lib/store";
import type { LogHit, LogLine, LogSearchPage } from "../lib/types";

type Level = "all" | "output" | "errors";
const OUTPUT = new Set(["print", "warn", "result", "error", "input"]);
const ERRORS = new Set(["error", "warn"]);
const shows = (l: LogLine, level: Level) =>
  l.level !== "debug" && (level === "all" || (level === "output" ? OUTPUT.has(l.level) || l.level === "skipped" : ERRORS.has(l.level)));
/** While the reader is scrolled up, lines are kept for them up to this many. */
const PAUSED_KEEP = 15000;
const PAGE = 100;

/** The console's filtered lines, extended as lines arrive (never rescanned
 *  unless the filter changes or the output is cleared). */
class LiveView {
  items: LogLine[] = [];
  unseen = 0;
  private key = "";
  private epoch = -1;
  private ring: Ring | undefined;
  private scanned = 0;
  private version = -1;

  sync(version: number, client: number | null, level: Level, paused: boolean) {
    const ring = client == null ? logStore.all : logStore.client(client);
    const key = `${client}|${level}`;
    if (key !== this.key || logStore.epoch !== this.epoch || ring !== this.ring) {
      this.key = key;
      this.epoch = logStore.epoch;
      this.ring = ring;
      this.items = [];
      this.scanned = ring?.start ?? 0;
      this.unseen = 0;
      this.version = -1;
    }
    if (version === this.version || !ring) return;
    this.version = version;
    for (let p = Math.max(this.scanned, ring.start); p < ring.end; p++) {
      const line = ring.at(p);
      if (!shows(line, level)) continue;
      this.items.push(line);
      if (paused) this.unseen++;
    }
    this.scanned = ring.end;
    // Following: show what the ring holds. Scrolled up: keep the lines the
    // reader may be reading, within a bound.
    let drop = 0;
    if (!paused) {
      const oldest = ring.size ? ring.at(ring.start).seq : Infinity;
      while (drop < this.items.length && this.items[drop].seq < oldest) drop++;
    } else if (this.items.length > PAUSED_KEEP) {
      drop = this.items.length - PAUSED_KEEP;
    }
    if (drop) this.items.splice(0, drop);
  }

  seen() {
    this.unseen = 0;
  }
}

interface Search {
  hits: LogHit[];
  next: number | null;
  loading: boolean;
  error: string | null;
  took: number;
  full: boolean;
}
const NO_SEARCH: Search = { hits: [], next: null, loading: false, error: null, took: 0, full: true };

/** Searches the whole history on the server, debounced; pages of older matches on demand. */
function useLogSearch(query: string, instance: number | null, level: Level, regex: boolean, matchCase: boolean) {
  const [state, setState] = useState<Search>(NO_SEARCH);
  const request = useRef(0);
  const args = { query, instance, level, regex, case: matchCase, limit: PAGE };
  useEffect(() => {
    const id = ++request.current;
    if (!query.trim()) {
      setState(NO_SEARCH);
      return;
    }
    setState((s) => ({ ...s, loading: true, error: null }));
    const timer = setTimeout(async () => {
      try {
        const page = await call<LogSearchPage>("logs_search", args);
        if (id !== request.current) return;
        setState({ hits: page.hits.slice().reverse(), next: page.next_before, loading: false, error: null, took: page.took_ms, full: page.full_history });
      } catch (e) {
        if (id === request.current) setState({ ...NO_SEARCH, error: errorText(e) });
      }
    }, 250);
    return () => clearTimeout(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [query, instance, level, regex, matchCase]);
  const older = async () => {
    if (state.next == null || state.loading) return;
    const id = request.current;
    setState((s) => ({ ...s, loading: true }));
    try {
      const page = await call<LogSearchPage>("logs_search", { ...args, before_seq: state.next });
      if (id !== request.current) return;
      setState((s) => ({ ...s, hits: [...page.hits.slice().reverse(), ...s.hits], next: page.next_before, loading: false, took: page.took_ms }));
    } catch (e) {
      if (id === request.current) setState((s) => ({ ...s, loading: false, error: errorText(e) }));
    }
  };
  return { ...state, older };
}

export function LogConsole() {
  const version = useLogVersion();
  const instances = useStore((s) => s.instances);
  const clearLogs = useStore((s) => s.clearLogs);
  const consoleFilter = useStore((s) => s.consoleFilter);
  const setConsoleFilter = useStore((s) => s.setConsoleFilter);
  const [level, setLevel] = useState<Level>("all");
  const [stuck, setStuck] = useState(true);
  const [finding, setFinding] = useState(false);
  const [query, setQuery] = useState("");
  const [regex, setRegex] = useState(false);
  const [matchCase, setMatchCase] = useState(false);
  const [around, setAround] = useState<{ hit: LogHit; lines: LogLine[] | null; error?: string } | null>(null);
  const list = useRef<ListControl | null>(null);
  const live = useRef(new LiveView()).current;
  live.sync(version, consoleFilter, level, !stuck);
  const search = useLogSearch(finding ? query : "", consoleFilter, level, regex, matchCase);
  const names = new Map<number, string>(instances.map((i) => [i.id, i.sandbox ? i.label : i.display_name ?? i.label]));
  names.set(0, "rove");
  const searching = finding && query.trim() !== "";
  // A seq at or below this was on screen before the last update: no fade-in.
  const freshAfter = useRef(0);
  const shownUpTo = freshAfter.current;
  useEffect(() => {
    freshAfter.current = logStore.lastSeq();
  });

  const closeFind = () => {
    setFinding(false);
    setQuery("");
    setAround(null);
  };
  const open = async (hit: LogHit) => {
    setAround({ hit, lines: null });
    try {
      const lines = await call<LogLine[]>("logs_around", { instance: hit.instance, seq: hit.seq, before: 60, after: 60 });
      setAround((a) => (a?.hit === hit ? { hit, lines } : a));
    } catch (e) {
      setAround((a) => (a?.hit === hit ? { hit, lines: [], error: errorText(e) } : a));
    }
  };
  useEffect(() => setAround(null), [query, consoleFilter, level, regex, matchCase]);

  const lineText = (l: { ts: number; instance: number; text: string; repeat?: number }) =>
    `${clock(l.ts)} [${names.get(l.instance) ?? l.instance}] ${l.text}${(l.repeat ?? 1) > 1 ? ` ×${l.repeat}` : ""}`;
  const copy = () => {
    const rows: { ts: number; instance: number; text: string; repeat?: number }[] = around ? around.lines ?? [] : searching ? search.hits : live.items;
    void navigator.clipboard.writeText(rows.map(lineText).join("\n"));
  };

  const errors = logStore.errors;
  let status = "";
  if (searching) {
    if (search.loading && !search.hits.length) status = "searching…";
    else if (search.error) status = search.error;
    else status = `${search.hits.length}${search.next != null ? "+" : ""} match${search.hits.length === 1 && search.next == null ? "" : "es"} · ${search.took} ms`;
  }

  return (
    <Window className="w-console" title={<b>output</b>}
      bar={
        <div className="row" style={{ gap: 8, marginLeft: 6 }}>
          <Segmented<Level> value={level} onChange={setLevel} options={[
            { value: "all", label: "all" }, { value: "output", label: "output" },
            { value: "errors", label: <>errors{errors > 0 && <span className="count">{errors}</span>}</> },
          ]} />
          <select className="mini-select" value={consoleFilter ?? ""} onChange={(e) => setConsoleFilter(e.target.value ? Number(e.target.value) : null)}>
            <option value="">every client</option>
            {instances.map((i) => <option key={i.id} value={i.id}>{names.get(i.id)} #{i.id}</option>)}
          </select>
        </div>
      }
      actions={<>
        <button className={`iconbtn ${finding ? "on" : ""}`} title="Search all output" aria-pressed={finding} onClick={() => (finding ? closeFind() : setFinding(true))}><Icon name="search" size={14} /></button>
        <button className="iconbtn" title="Copy output" onClick={copy}><Icon name="copy" size={14} /></button>
        <button className="iconbtn" title="Clear" onClick={clearLogs}><Icon name="trash" size={14} /></button>
      </>}>
      {finding && (
        <div className="console-find">
          <Icon name="search" size={13} />
          <input className="console-find-input" autoFocus placeholder="Search everything your clients printed" value={query} spellCheck={false}
            onChange={(e) => setQuery(e.target.value)} onKeyDown={(e) => { if (e.key === "Escape") closeFind(); }} />
          <span className={`console-find-meta mono ${search.error ? "bad" : ""}`} title={searching && !search.full ? "Only recent output was searched" : undefined}>{status}</span>
          <button className={`find-opt mono ${matchCase ? "on" : ""}`} title="Match case" aria-pressed={matchCase} onClick={() => setMatchCase(!matchCase)}>Aa</button>
          <button className={`find-opt mono ${regex ? "on" : ""}`} title="Regular expression" aria-pressed={regex} onClick={() => setRegex(!regex)}>.*</button>
        </div>
      )}
      {around ? (
        <>
          <div className="console-around mono">
            <button className="link-btn" onClick={() => setAround(null)}>← matches</button>
            <span className="faint ellipsis">{names.get(around.hit.instance) ?? `#${around.hit.instance}`} around {clock(around.hit.ts)}</span>
          </div>
          <VirtualList className="console selectable has-find has-around" items={around.lines ?? []} keyOf={(l) => l.seq} follow={false} focus={around.lines ? around.hit.seq : null}
            render={(l) => <ConsoleLine line={l} name={names.get(l.instance)} repeat={l.repeat ?? 1} hit={l.seq === around.hit.seq} />}>
            {around.lines == null && <div className="console-empty">Loading…</div>}
            {around.error && <div className="console-empty">{around.error}</div>}
          </VirtualList>
        </>
      ) : searching ? (
        <VirtualList className="console selectable has-find" items={search.hits} keyOf={(h) => h.seq} follow={false} focus={search.hits.at(-1)?.seq ?? null}
          render={(h) => <ConsoleLine line={h} name={names.get(h.instance)} repeat={h.repeat ?? 1} mark={h.at} onPick={() => void open(h)} />}>
          {search.next != null && (
            <button className="console-older mono" disabled={search.loading} onClick={() => void search.older()}>{search.loading ? "loading…" : "↑ load older matches"}</button>
          )}
          {!search.loading && !search.error && search.hits.length === 0 && <div className="console-empty">Nothing your clients printed matches that.</div>}
        </VirtualList>
      ) : (
        <>
          <VirtualList className={`console selectable ${finding ? "has-find" : ""}`} items={live.items} keyOf={(l) => l.seq} version={version} control={list}
            onStuck={(s) => { if (s) live.seen(); setStuck(s); }}
            render={(l) => <ConsoleLine line={l} name={names.get(l.instance)} repeat={l.repeat ?? 1} fresh={stuck && l.seq > shownUpTo} />}>
            {live.items.length === 0 && <div className="console-empty">Output from your clients appears here: prints, warnings, errors and returned values.</div>}
          </VirtualList>
          {!stuck && (
            <button className="console-pill mono" onClick={() => { live.seen(); list.current?.toBottom(); }}>
              {live.unseen > 0 ? `${live.unseen.toLocaleString()} new line${live.unseen === 1 ? "" : "s"}` : "latest"} <span aria-hidden>↓</span>
            </button>
          )}
        </>
      )}
    </Window>
  );
}

// Memoised on what it shows: a new batch renders only new rows, and a repeat
// count going up re-renders just that row.
const ConsoleLine = memo(function ConsoleLine({ line: l, name, repeat, fresh, mark, hit, onPick }: {
  line: { seq: number; instance: number; ts: number; level: string; text: string };
  name: string | undefined;
  repeat: number;
  fresh?: boolean;
  mark?: [number, number];
  hit?: boolean;
  onPick?: () => void;
}) {
  const text = mark ? <>{l.text.slice(0, mark[0])}<mark>{l.text.slice(mark[0], mark[1])}</mark>{l.text.slice(mark[1])}</> : l.text;
  return (
    <div className={`cl lv-${l.level}${fresh ? " fresh" : ""}${hit ? " hit" : ""}${onPick ? " pick" : ""}`} onClick={onPick}
      title={onPick ? "Show the lines around this one" : undefined}>
      <span className="cl-time">{clock(l.ts)}</span>
      <span className="cl-tag" style={l.instance ? { color: tagColor(l.instance) } : undefined}>{name ?? `#${l.instance}`}</span>
      <span className="cl-glyph">{GLYPH[l.level] ?? "·"}</span>
      <span className="cl-text">{text}{repeat > 1 && <span className="cl-rep" title={`${repeat.toLocaleString()} times in a row`}>×{repeat.toLocaleString()}</span>}</span>
    </div>
  );
});

const GLYPH: Record<string, string> = { input: "›", print: " ", warn: "!", error: "×", result: "=", notice: "·", job: "·", skipped: "»" };
