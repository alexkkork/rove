// Network: one client's traffic. A live packet list (both ways, with a short
// summary of what each packet does), a remote spy (every RemoteEvent and
// RemoteFunction call in and out, with its arguments), and packet controls
// (freeze, block, hold, lag, ignore). The client keeps only cheap counters
// until capture or the spy is turned on.
import { useEffect, useMemo, useRef, useState } from "react";
import { Empty, Range, Segmented, Switch } from "../components/Controls";
import { DotMatrix, MatrixPill } from "../components/DotMatrix";
import { Icon } from "../components/Icon";
import { compact, duration } from "../lib/format";
import { call, errorText } from "../lib/ipc";
import { live, useStore } from "../lib/store";
import type {
  Instance, NetBlockCategory, NetCategory, NetControlPatch, NetControls, NetDir, NetIgnoreCategory, NetLog, NetPacket, NetRemoteCall, NetSpy, NetStats,
} from "../lib/types";
import "../styles/network.css";

type Tab = "packets" | "spy" | "controls";
type DirFilter = "all" | NetDir;

// Kept across tab switches.
let lastChoice: number | null = null;
let lastTab: Tab = "packets";

const MAX_ROWS = 3000;
const MAX_CALLS = 2000;
const SHOWN = 300;
const POLL_MS = 400;
const CATEGORIES: NetCategory[] = ["replication", "remotes", "movement", "physics", "animation", "chat", "touches", "connection", "other"];
const EXITED = /exited|is gone|isn't running/i;

const nameOf = (i: Instance) => (i.sandbox ? "Local sandbox" : i.display_name ?? i.user_name ?? i.label);
const secs = (t: number) => (t / 1000).toFixed(3);
const kb = (b: number) => (b >= 1024 * 1024 ? `${(b / 1048576).toFixed(1)} MB` : b >= 1024 ? `${(b / 1024).toFixed(1)} KB` : `${Math.round(b)} B`);
const visible = () => typeof document === "undefined" || document.visibilityState !== "hidden";

export function Network() {
  const instances = useStore((s) => s.instances);
  const consoleFilter = useStore((s) => s.consoleFilter);
  const targets = useStore((s) => s.targets);
  const go = useStore((s) => s.go);
  const running = useMemo(() => instances.filter((i) => live(i) && !i.sandbox), [instances]);
  const [choice, setChoice] = useState<number | null>(lastChoice);
  const [tab, setTab] = useState<Tab>(lastTab);
  const fallback = [choice, consoleFilter, ...targets].find((id) => id != null && running.some((i) => i.id === id)) ?? running[0]?.id ?? null;
  const known = choice != null && instances.some((i) => i.id === choice && !i.sandbox);
  const selected = known ? choice : fallback;
  useEffect(() => {
    lastChoice = selected;
    if (selected != null && choice !== selected) setChoice(selected);
  }, [selected]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => { lastTab = tab; }, [tab]);
  const instance = instances.find((i) => i.id === selected) ?? null;

  return (
    <div className="page net-page">
      <div className="page-head">
        <div>
          <h1 className="page-title">network<span className="accent">.</span></h1>
          <div className="page-sub">One client's packets, its remote calls, and switches for what it sends.</div>
        </div>
        {instance && (
          <div className="row net-head-controls">
            <select className="select net-picker" aria-label="Client" value={selected ?? ""} onChange={(e) => setChoice(Number(e.target.value))}>
              {!live(instance) && <option value={instance.id}>{nameOf(instance)} · {instance.game_name ?? "no game"} · exited · #{instance.id}</option>}
              {running.map((i) => (
                <option key={i.id} value={i.id}>{nameOf(i)} · {i.game_name ?? (i.place_id ? `place ${i.place_id}` : "no game")} · #{i.id}</option>
              ))}
            </select>
          </div>
        )}
      </div>
      {!instance ? (
        <div className="card" style={{ padding: 50 }}>
          <Empty icon="wifi" title="No client in a game" action={<button className="btn primary" onClick={() => go("play")}>launch a client</button>}>
            Join a game and its traffic shows up here: every packet, every remote call, and the controls for what it sends. Sandboxes have no network.
          </Empty>
        </div>
      ) : (
        <Client key={instance.id} instance={instance} tab={tab} setTab={setTab} />
      )}
    </div>
  );
}

function Client({ instance, tab, setTab }: { instance: Instance; tab: Tab; setTab: (t: Tab) => void }) {
  const id = instance.id;
  const ended = !!instance.ended_at;
  const [stats, setStats] = useState<NetStats | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (ended) return;
    let stop = false;
    const pull = async () => {
      if (!visible()) return;
      try {
        const s = await call<NetStats>("net_stats", { instance: id });
        if (!stop) { setStats(s); setError(null); }
      } catch (e) {
        if (!stop) setError(errorText(e));
      }
    };
    void pull();
    const t = setInterval(pull, 1000);
    return () => { stop = true; clearInterval(t); };
  }, [id, ended]);

  const capturing = !!stats?.log || !!stats?.spy;
  const controls = stats?.controls;
  const anyControl = !!controls && (controls.freeze || Object.values(controls.block).some(Boolean) || controls.block_remotes.length > 0
    || controls.hold.active || controls.hold.delay_ms > 0 || Object.values(controls.ignore).some(Boolean));

  return (
    <div className="net-wrap">
      <div className="card net-summary">
        <div className="net-status">
          {ended ? (
            <MatrixPill pattern="off" tone="dim" label="client exited" />
          ) : error && !stats ? (
            <MatrixPill pattern="error" tone="bad" label="no answer" />
          ) : (
            <MatrixPill pattern={capturing ? "connecting" : "idle"} tone={capturing ? "accent" : "dim"} label={capturing ? "capturing" : "counters only"} />
          )}
          {anyControl && !ended && <span className="net-flag"><DotMatrix pattern="error" tone="warn" size={12} /> controls on</span>}
        </div>
        <div className="net-reads">
          <Read label="in" value={stats ? `${compact(stats.rates.in_pps)}/s` : "—"} sub={stats ? `${kb(stats.rates.in_bps)}/s` : ""} dir="in" />
          <Read label="out" value={stats ? `${compact(stats.rates.out_pps)}/s` : "—"} sub={stats ? `${kb(stats.rates.out_bps)}/s` : ""} dir="out" />
          <Read label="received" value={stats ? compact(stats.totals.in.packets) : "—"} sub={stats ? kb(stats.totals.in.bytes) : ""} />
          <Read label="sent" value={stats ? compact(stats.totals.out.packets) : "—"} sub={stats ? kb(stats.totals.out.bytes) : ""} />
          <Read label="connected" value={stats ? duration(stats.uptime_ms) : "—"} sub={stats ? `${kb(stats.memory_bytes)} held` : ""} />
        </div>
      </div>
      {error && <div className="net-error">{EXITED.test(error) ? "This client isn't running any more." : error}</div>}
      <div className="net-tabs">
        <Segmented<Tab>
          value={tab}
          onChange={setTab}
          options={[
            { value: "packets", label: "packets" },
            { value: "spy", label: "remote spy" },
            { value: "controls", label: <span className="row" style={{ gap: 6 }}>controls{anyControl && <i className="net-dot" />}</span> },
          ]}
        />
      </div>
      {tab === "packets" && <Packets instance={instance} stats={stats} onStats={setStats} />}
      {tab === "spy" && <Spy instance={instance} stats={stats} onStats={setStats} />}
      {tab === "controls" && <ControlsTab instance={instance} controls={controls ?? null} onControls={(c) => setStats((s) => (s ? { ...s, controls: c } : s))} />}
    </div>
  );
}

function Read({ label, value, sub, dir }: { label: string; value: string; sub: string; dir?: NetDir }) {
  return (
    <div className="net-read">
      <span className="label">{dir && <span className={`net-arrow ${dir}`}>{dir === "in" ? "↓" : "↑"}</span>}{label}</span>
      <b className="num">{value}</b>
      <small className="mono faint">{sub}</small>
    </div>
  );
}

function useToggle(instance: Instance, stats: NetStats | null, onStats: (s: NetStats) => void, key: "log" | "spy") {
  const toast = useStore((s) => s.toast);
  const [busy, setBusy] = useState(false);
  const on = !!stats?.[key];
  const set = async (value: boolean) => {
    setBusy(true);
    try {
      onStats(await call<NetStats>("net_set", { instance: instance.id, [key]: value }));
    } catch (e) {
      toast("error", key === "log" ? "Couldn't change capture" : "Couldn't change the spy", errorText(e));
    } finally {
      setBusy(false);
    }
  };
  return { on, busy, set };
}

// ---------- packets ----------

function Packets({ instance, stats, onStats }: { instance: Instance; stats: NetStats | null; onStats: (s: NetStats) => void }) {
  const capture = useToggle(instance, stats, onStats, "log");
  const ended = !!instance.ended_at;
  const [rows, setRows] = useState<NetPacket[]>([]);
  const [paused, setPaused] = useState(false);
  const [dir, setDir] = useState<DirFilter>("all");
  const [cats, setCats] = useState<Set<NetCategory>>(new Set());
  const [text, setText] = useState("");
  const [open, setOpen] = useState<number | null>(null);
  const after = useRef(0);
  const toast = useStore((s) => s.toast);

  useEffect(() => {
    if (!capture.on || paused || ended) return;
    let stop = false;
    let busy = false;
    const pull = async () => {
      if (busy || !visible()) return;
      busy = true;
      try {
        const log = await call<NetLog>("net_log", { instance: instance.id, after: after.current, limit: 2000 });
        if (stop) return;
        // The buffer restarted (cleared, or a new session): start over.
        if (log.seq < after.current) after.current = 0;
        if (log.packets.length) {
          after.current = log.packets[log.packets.length - 1].seq;
          setRows((r) => {
            const next = r.concat(log.packets);
            return next.length > MAX_ROWS ? next.slice(next.length - MAX_ROWS) : next;
          });
        }
      } catch {
        // The header shows the error.
      } finally {
        busy = false;
      }
    };
    void pull();
    const t = setInterval(pull, POLL_MS);
    return () => { stop = true; clearInterval(t); };
  }, [capture.on, paused, ended, instance.id]);

  const needle = text.trim().toLowerCase();
  const filtered = useMemo(
    () => rows.filter((p) => (dir === "all" || p.dir === dir) && (!cats.size || cats.has(p.category))
      && (!needle || p.summary.toLowerCase().includes(needle) || p.name.toLowerCase().includes(needle) || String(p.id) === needle
        || p.items?.some((i) => i.toLowerCase().includes(needle)))),
    [rows, dir, cats, needle],
  );
  const shown = filtered.slice(-SHOWN).reverse();

  const clear = async () => {
    setRows([]);
    setOpen(null);
    try { onStats(await call<NetStats>("net_clear", { instance: instance.id })); } catch { /* the list is cleared anyway */ }
    after.current = 0;
  };
  const exportJson = () => {
    const doc = {
      client: { id: instance.id, account: instance.user_name ?? instance.label, game: instance.game_name, place_id: instance.place_id, server: instance.job_id },
      exported_at: new Date().toISOString(),
      filters: { dir, categories: [...cats], text: needle || null },
      packets: filtered,
    };
    saveBlob(`rove-packets-${instance.id}-${new Date().toISOString().slice(0, 19).replace(/[:T]/g, "-")}.json`, new Blob([JSON.stringify(doc, null, 1)], { type: "application/json" }));
    toast("ok", `Exported ${filtered.length} packets`);
  };
  const toggleCat = (c: NetCategory) => setCats((s) => {
    const n = new Set(s);
    if (n.has(c)) n.delete(c); else n.add(c);
    return n;
  });

  return (
    <div className="card net-panel">
      <div className="net-bar">
        <label className="net-switch">
          <Switch on={capture.on} onChange={(v) => void capture.set(v)} label="Capture packets" />
          <span><b>capture packets</b><small>Off by default. When off the client only counts packets, which costs nothing.</small></span>
        </label>
        {capture.on && (
          <div className="row net-bar-actions">
            <button className="btn sm" onClick={() => setPaused((p) => !p)}><Icon name={paused ? "play" : "stop"} size={12} /> {paused ? "resume" : "pause"}</button>
            <button className="btn sm ghost" onClick={() => void clear()}><Icon name="trash" size={13} /> clear</button>
            <button className="btn sm ghost" onClick={exportJson} disabled={!filtered.length}><Icon name="upload" size={13} /> export json</button>
          </div>
        )}
      </div>
      {!capture.on ? (
        <TypeTable stats={stats} />
      ) : (
        <>
          <div className="net-filters">
            <Segmented<DirFilter> value={dir} onChange={setDir} options={[{ value: "all", label: "all" }, { value: "in", label: "in ↓" }, { value: "out", label: "out ↑" }]} />
            <div className="net-search">
              <Icon name="search" size={14} />
              <input className="input" placeholder="Filter by text, name or ID" value={text} onChange={(e) => setText(e.target.value)} aria-label="Filter packets" />
            </div>
          </div>
          <div className="chips net-chips">
            {CATEGORIES.map((c) => (
              <button key={c} className={`chip ${cats.has(c) ? "on" : ""}`} onClick={() => toggleCat(c)}>
                <i className={`net-cat-dot c-${c}`} />{c}
              </button>
            ))}
            {cats.size > 0 && <button className="chip" onClick={() => setCats(new Set())}>all kinds</button>}
          </div>
          <div className="net-count mono faint">
            {paused ? "paused · " : ""}{filtered.length === rows.length ? `${rows.length} packets` : `${filtered.length} of ${rows.length} packets`}
            {filtered.length > SHOWN ? ` · showing the newest ${SHOWN}; export has all ${filtered.length}` : ""}
          </div>
          {shown.length === 0 ? (
            <div className="net-empty">
              <DotMatrix pattern={paused ? "idle" : "connecting"} tone="dim" size={30} />
              <span>{rows.length ? "Nothing matches these filters." : "Waiting for packets…"}</span>
            </div>
          ) : (
            <div className="net-list" role="list">
              {shown.map((p) => (
                <PacketRow key={p.seq} p={p} open={open === p.seq} onToggle={() => setOpen((o) => (o === p.seq ? null : p.seq))} />
              ))}
            </div>
          )}
        </>
      )}
    </div>
  );
}

function PacketRow({ p, open, onToggle }: { p: NetPacket; open: boolean; onToggle: () => void }) {
  const more = !!p.items?.length;
  return (
    <div className={`net-row ${p.action ? `act-${p.action}` : ""} ${open ? "open" : ""}`} role="listitem">
      <button className="net-row-main" onClick={more ? onToggle : undefined} aria-expanded={more ? open : undefined} disabled={!more}>
        <span className="net-time mono">{secs(p.t)}</span>
        <span className={`net-arrow ${p.dir}`} title={p.dir === "in" ? "received" : "sent"}>{p.dir === "in" ? "↓" : "↑"}</span>
        <span className="net-id mono" title={`ID ${p.id} (0x${p.id.toString(16).padStart(2, "0")})`}><span className="net-id-n">{p.id}</span><b>{p.name}</b></span>
        <span className={`net-cat c-${p.category}`}>{p.category}</span>
        <span className="net-size mono">{kb(p.size)}</span>
        <span className="net-sum">
          {p.action && <span className={`net-tag ${p.action}`}>{p.action}</span>}
          {p.summary}
          {more && <span className="net-more faint"> · {p.items!.length} items <Icon name={open ? "chevronDown" : "chevronRight"} size={11} /></span>}
        </span>
      </button>
      {open && more && (
        <ul className="net-items mono">
          {p.items!.map((item, i) => <li key={i}>{item}</li>)}
        </ul>
      )}
    </div>
  );
}

function TypeTable({ stats }: { stats: NetStats | null }) {
  const types = useMemo(() => [...(stats?.types ?? [])].sort((a, b) => b.packets - a.packets).slice(0, 40), [stats]);
  if (!stats) return <div className="net-empty"><DotMatrix pattern="thinking" tone="dim" size={30} /><span>Reading counters…</span></div>;
  if (!types.length) return <div className="net-empty"><DotMatrix pattern="idle" tone="dim" size={30} /><span>No packets yet.</span></div>;
  const max = Math.max(1, ...types.map((t) => t.packets));
  return (
    <div className="net-types">
      <div className="net-types-head label"><span>packet</span><span>packets</span><span>bytes</span></div>
      {types.map((t) => (
        <div key={`${t.dir}-${t.id}`} className="net-type">
          <span className="net-type-name">
            <span className={`net-arrow ${t.dir}`}>{t.dir === "in" ? "↓" : "↑"}</span>
            <span className="mono">{t.id}</span>
            <b className="mono ellipsis">{t.name}</b>
          </span>
          <span className="net-type-n">
            <span className="net-bar-fill" style={{ width: `${(t.packets / max) * 100}%` }} />
            <span className="num">{compact(t.packets)}</span>
          </span>
          <span className="mono muted">{kb(t.bytes)}</span>
        </div>
      ))}
    </div>
  );
}

// ---------- remote spy ----------

/** `ReplicatedStorage.Events["Buy Item"]` → Luau that reaches it. */
export function luauPath(path: string): string {
  const parts: string[] = [];
  let i = 0;
  let cur = "";
  while (i < path.length) {
    const c = path[i];
    if (c === "[") {
      if (cur) { parts.push(cur); cur = ""; }
      const end = path.indexOf("]", i);
      const seg = end < 0 ? path.slice(i) : path.slice(i, end + 1);
      parts.push(seg);
      i += seg.length;
    } else if (c === ".") {
      if (cur) { parts.push(cur); cur = ""; }
      i++;
    } else {
      cur += c;
      i++;
    }
  }
  if (cur) parts.push(cur);
  if (!parts.length) return "game";
  const head = parts[0].startsWith("[") ? parts[0].slice(1, -1) : JSON.stringify(parts[0]);
  let out = `game:GetService(${head})`;
  for (const seg of parts.slice(1)) out += seg.startsWith("[") ? seg : /^[A-Za-z_][A-Za-z0-9_]*$/.test(seg) ? `.${seg}` : `[${JSON.stringify(seg)}]`;
  return out;
}

export function callSnippet(c: NetRemoteCall): string {
  const remote = luauPath(c.path);
  const args = c.args.join(", ");
  switch (c.kind) {
    case "InvokeServer":
      return `local remote = ${remote}\nlocal result = remote:InvokeServer(${args})\nprint(result)`;
    case "OnClientEvent":
      return `local remote = ${remote}\nremote.OnClientEvent:Connect(function(...)\n\tprint(...)\nend)`;
    case "OnClientInvoke":
    case "Reply":
    case "Return":
    case "Error":
      return `local remote = ${remote}\n-- ${c.kind}: ${args}`;
    default:
      return `local remote = ${remote}\nremote:FireServer(${args})`;
  }
}

function Spy({ instance, stats, onStats }: { instance: Instance; stats: NetStats | null; onStats: (s: NetStats) => void }) {
  const spy = useToggle(instance, stats, onStats, "spy");
  const ended = !!instance.ended_at;
  const toast = useStore((s) => s.toast);
  const [calls, setCalls] = useState<NetRemoteCall[]>([]);
  const [text, setText] = useState("");
  const [grouped, setGrouped] = useState(false);
  const [paused, setPaused] = useState(false);
  const after = useRef(0);

  useEffect(() => {
    if (!spy.on || paused || ended) return;
    let stop = false;
    let busy = false;
    const pull = async () => {
      if (busy || !visible()) return;
      busy = true;
      try {
        const r = await call<NetSpy>("net_spy", { instance: instance.id, after: after.current, limit: 1000 });
        if (stop) return;
        if (r.seq < after.current) after.current = 0;
        if (r.calls.length) {
          after.current = r.calls[r.calls.length - 1].seq;
          setCalls((c) => {
            const next = c.concat(r.calls);
            return next.length > MAX_CALLS ? next.slice(next.length - MAX_CALLS) : next;
          });
        }
      } catch {
        // shown in the header
      } finally {
        busy = false;
      }
    };
    void pull();
    const t = setInterval(pull, POLL_MS);
    return () => { stop = true; clearInterval(t); };
  }, [spy.on, paused, ended, instance.id]);

  const needle = text.trim().toLowerCase();
  const filtered = useMemo(
    () => calls.filter((c) => !needle || c.path.toLowerCase().includes(needle) || c.kind.toLowerCase().includes(needle)
      || (c.script ?? "").toLowerCase().includes(needle) || c.args.some((a) => a.toLowerCase().includes(needle))),
    [calls, needle],
  );
  const groups = useMemo(() => {
    const m = new Map<string, { path: string; cls: string; out: number; in: number; last: NetRemoteCall }>();
    for (const c of filtered) {
      const g = m.get(c.path) ?? { path: c.path, cls: c.class, out: 0, in: 0, last: c };
      g[c.dir]++;
      g.last = c;
      m.set(c.path, g);
    }
    return [...m.values()].sort((a, b) => b.out + b.in - (a.out + a.in));
  }, [filtered]);

  const copy = (c: NetRemoteCall) =>
    navigator.clipboard.writeText(callSnippet(c)).then(
      () => toast("ok", "Copied a Luau snippet", c.path),
      () => toast("error", "Your browser blocked the copy"),
    );

  return (
    <div className="card net-panel">
      <div className="net-bar">
        <label className="net-switch">
          <Switch on={spy.on} onChange={(v) => void spy.set(v)} label="Remote spy" />
          <span><b>remote spy</b><small>Every RemoteEvent and RemoteFunction call in and out, with its arguments. Off by default.</small></span>
        </label>
        {spy.on && (
          <div className="row net-bar-actions">
            <button className="btn sm" onClick={() => setPaused((p) => !p)}><Icon name={paused ? "play" : "stop"} size={12} /> {paused ? "resume" : "pause"}</button>
            <button className="btn sm ghost" onClick={() => setCalls([])}><Icon name="trash" size={13} /> clear</button>
          </div>
        )}
      </div>
      {!spy.on ? (
        <div className="net-empty tall">
          <DotMatrix pattern="eye" tone="dim" size={40} />
          <span>Turn the spy on to see the game's remote calls as they happen. Tap a call to copy Luau that makes it again.</span>
        </div>
      ) : (
        <>
          <div className="net-filters">
            <Segmented<"calls" | "remotes"> value={grouped ? "remotes" : "calls"} onChange={(v) => setGrouped(v === "remotes")}
              options={[{ value: "calls", label: "calls" }, { value: "remotes", label: "by remote" }]} />
            <div className="net-search">
              <Icon name="search" size={14} />
              <input className="input" placeholder="Filter by path, argument or script" value={text} onChange={(e) => setText(e.target.value)} aria-label="Filter calls" />
            </div>
          </div>
          <div className="net-count mono faint">{paused ? "paused · " : ""}{filtered.length} calls{grouped ? ` · ${groups.length} remotes` : ""}</div>
          {filtered.length === 0 ? (
            <div className="net-empty">
              <DotMatrix pattern={paused ? "idle" : "connecting"} tone="dim" size={30} />
              <span>{calls.length ? "Nothing matches this filter." : "No remote calls yet."}</span>
            </div>
          ) : grouped ? (
            <div className="net-list">
              {groups.map((g) => (
                <button key={g.path} className="net-group" onClick={() => void copy(g.last)} title="Copy Luau for the latest call">
                  <span className="net-call-path mono">{g.path}</span>
                  <span className="faint net-call-class">{g.cls}</span>
                  <span className="net-group-n mono"><span className="net-arrow out">↑</span>{g.out}<span className="net-arrow in">↓</span>{g.in}</span>
                </button>
              ))}
            </div>
          ) : (
            <div className="net-list">
              {filtered.slice(-SHOWN).reverse().map((c) => (
                <button key={c.seq} className={`net-call ${c.dir} ${c.blocked ? "blocked" : ""}`} onClick={() => void copy(c)} title="Copy Luau for this call">
                  <span className="net-call-top">
                    <span className="net-time mono">{secs(c.t)}</span>
                    <span className={`net-kind ${c.dir}`}>{c.dir === "in" ? "↓" : "↑"} {c.kind}</span>
                    {c.blocked && <span className="net-tag blocked">blocked</span>}
                    <span className="net-call-path mono">{c.path}</span>
                    {c.request_id != null && <span className="faint mono net-req">#{c.request_id}</span>}
                  </span>
                  <span className="net-args mono">{c.args.length ? `(${c.args.join(", ")})` : "()"}</span>
                  {c.script && <span className="net-script faint">from <span className="mono">{c.script}</span></span>}
                </button>
              ))}
            </div>
          )}
        </>
      )}
    </div>
  );
}

// ---------- controls ----------

const BLOCKS: { key: NetBlockCategory; label: string; text: string }[] = [
  { key: "movement", label: "movement", text: "Your character's position, input and contacts. Others see you stand still." },
  { key: "physics", label: "owned-part physics", text: "Parts the server handed to this client, such as a car you drive." },
  { key: "animation", label: "animation", text: "Animation tracks your character plays. Others see you without them." },
  { key: "chat", label: "chat", text: "Chat messages this client sends." },
  { key: "remotes", label: "remote calls", text: "Every FireServer and InvokeServer; a blocked InvokeServer fails at once. Answers to the server's own invokes still go." },
  { key: "touches", label: "touches", text: "Touch events scripts send, such as firetouchinterest." },
];
const IGNORES: { key: NetIgnoreCategory; label: string; text: string }[] = [
  { key: "other_physics", label: "other players' physics", text: "Skip the physics packets with other players' poses; they freeze in place on this client. The server's instance-state packets are still read, so games that move players that way are unchanged." },
  { key: "other_animation", label: "other players' animations", text: "Skip their animation tracks. Saves CPU in busy servers." },
];

function ControlsTab({ instance, controls, onControls }: { instance: Instance; controls: NetControls | null; onControls: (c: NetControls) => void }) {
  const toast = useStore((s) => s.toast);
  const ended = !!instance.ended_at;
  const [path, setPath] = useState("");
  const [holdFor, setHoldFor] = useState(5);
  const [delay, setDelay] = useState<number | null>(null);
  const delayTimer = useRef<number | undefined>(undefined);
  useEffect(() => () => window.clearTimeout(delayTimer.current), []);

  const send = async (patch: NetControlPatch, done?: string) => {
    try {
      onControls(await call<NetControls>("net_control", { instance: instance.id, ...patch }));
      if (done) toast("ok", done);
    } catch (e) {
      toast("error", "The client didn't take that", errorText(e));
    }
  };
  if (ended) return <div className="card net-panel"><div className="net-empty tall"><DotMatrix pattern="off" tone="dim" size={30} /><span>This client has exited. Its controls ended with it.</span></div></div>;
  if (!controls) return <div className="card net-panel"><div className="net-empty tall"><DotMatrix pattern="thinking" tone="dim" size={30} /><span>Reading the client's controls…</span></div></div>;

  const delayShown = delay ?? controls.hold.delay_ms;
  const changeDelay = (v: number) => {
    setDelay(v);
    window.clearTimeout(delayTimer.current);
    delayTimer.current = window.setTimeout(() => { void send({ delay_ms: v }).then(() => setDelay(null)); }, 250);
  };
  const addPath = () => {
    const p = path.trim();
    if (!p) return;
    void send({ block_remote: p }).then(() => setPath(""));
  };
  const c = controls.counters;

  return (
    <div className="net-controls">
      <div className="net-warn" role="note">
        <DotMatrix pattern="error" tone="warn" size={22} />
        <div>
          <b>Games' anti-cheat may kick or ban for any of these.</b>
          <p>A server can notice a character that stops moving, a burst of late packets or a remote that never fires. Test on an alt, not an account you care about.</p>
        </div>
      </div>

      <div className="net-col">
      <section className="card net-section net-s-freeze">
        <ControlRow label="freeze character" text="Stop sending your character's movement and physics. The client keeps simulating; when you let go the server catches up to where you are."
          on={controls.freeze} onChange={(v) => void send({ freeze: v })} hot />
      </section>

      <section className="card net-section net-s-hold">
        <h3 className="label">hold and lag</h3>
        <div className="net-hold">
          <div className="net-ctl-text">
            <b>hold outgoing</b>
            <small>Queue what this client sends for a while, then send it all at once, in order.</small>
          </div>
          {controls.hold.active ? (
            <div className="net-hold-live">
              <DotMatrix pattern="replicating" tone="warn" size={22} progress={Math.min(1, controls.hold.queued / 400)} />
              <span className="mono">{(controls.hold.remaining_ms / 1000).toFixed(1)} s left · {controls.hold.queued} queued · {kb(controls.hold.queued_bytes)}</span>
              <button className="btn sm primary" onClick={() => void send({ hold_seconds: 0 }, "Released the held packets")}>release now</button>
            </div>
          ) : (
            <form className="row net-hold-form" onSubmit={(e) => { e.preventDefault(); void send({ hold_seconds: holdFor }); }}>
              <input className="input mono net-num" type="number" min={1} max={60} value={holdFor} aria-label="Seconds to hold"
                onChange={(e) => setHoldFor(Math.max(1, Math.min(60, Math.round(Number(e.target.value) || 1))))} />
              <span className="faint">seconds</span>
              <button className="btn" type="submit">hold</button>
            </form>
          )}
        </div>
        <div className="net-lag">
          <div className="net-ctl-text">
            <b>lag</b>
            <small>Delay every outgoing packet by this much.</small>
          </div>
          <div className="row net-lag-ctl">
            <Range value={delayShown} min={0} max={3000} step={50} onChange={changeDelay} />
            <span className="mono net-lag-n">{delayShown ? `${delayShown} ms` : "off"}</span>
          </div>
        </div>
        {controls.hold.queued > 0 && !controls.hold.active && (
          <div className="mono faint net-queued">{controls.hold.queued} packets waiting · {kb(controls.hold.queued_bytes)}</div>
        )}
      </section>

      <section className="card net-section net-s-ignore">
        <h3 className="label">ignore incoming <span className="faint">· performance</span></h3>
        {IGNORES.map((g) => (
          <ControlRow key={g.key} label={g.label} text={g.text} on={controls.ignore[g.key]} onChange={(v) => void send({ ignore: { [g.key]: v } })} />
        ))}
      </section>

      </div>
      <div className="net-col">
      <section className="card net-section net-s-block">
        <h3 className="label">block outgoing</h3>
        {BLOCKS.map((b) => (
          <ControlRow key={b.key} label={b.label} text={b.text} on={controls.block[b.key]} onChange={(v) => void send({ block: { [b.key]: v } })} />
        ))}
        <div className="net-remote-block">
          <div className="net-ctl-text"><b>a specific remote</b><small>Block calls to one RemoteEvent or RemoteFunction by its path, as the spy shows it.</small></div>
          <form className="row net-path-form" onSubmit={(e) => { e.preventDefault(); addPath(); }}>
            <input className="input mono" placeholder="like ReplicatedStorage.Events.Buy" value={path} onChange={(e) => setPath(e.target.value)} aria-label="Remote path" />
            <button className="btn" type="submit" disabled={!path.trim()}>block</button>
          </form>
          {controls.block_remotes.length > 0 && (
            <div className="net-paths">
              {controls.block_remotes.map((p) => (
                <span key={p} className="net-path">
                  <span className="mono ellipsis">{p}</span>
                  <button className="iconbtn" title="Unblock" aria-label={`Unblock ${p}`} onClick={() => void send({ unblock_remote: p })}><Icon name="x" size={13} /></button>
                </span>
              ))}
            </div>
          )}
        </div>
      </section>

      </div>

      <section className="card net-section net-foot">
        <div className="net-counters">
          {(["blocked", "held", "released", "ignored", "dropped"] as const).map((k) => (
            <div key={k} className="net-counter"><span className="label">{k}</span><b className="num">{compact(c[k])}</b></div>
          ))}
        </div>
        <p className="faint net-note">Keepalive, acknowledgements and login traffic are never blocked or held, so the connection itself stays up.</p>
        <button className="btn danger" onClick={() => void send({ reset: true }, "Every control is off")}><Icon name="refresh" size={13} /> reset all</button>
      </section>
    </div>
  );
}

function ControlRow({ label, text, on, onChange, hot }: { label: string; text: string; on: boolean; onChange: (v: boolean) => void; hot?: boolean }) {
  return (
    <label className={`net-ctl ${on ? "on" : ""} ${hot ? "hot" : ""}`}>
      <span className="net-ctl-text"><b>{label}</b><small>{text}</small></span>
      <Switch on={on} onChange={onChange} label={label} />
    </label>
  );
}

function saveBlob(name: string, blob: Blob) {
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = name;
  document.body.appendChild(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 2000);
}
