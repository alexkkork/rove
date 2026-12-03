// Accounts in owner-vault mode (rovesource /play): up to a million accounts
// kept on the server. Rows load in blocks as they scroll into view; actions
// apply to explicit picks or to "everything matching" (optionally the first
// N), so nothing ever sends or renders a million rows.
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Avatar, Check, Modal } from "../components/Controls";
import { Icon } from "../components/Icon";
import { ACCOUNT_COLORS, ago, compact } from "../lib/format";
import { useDebounced } from "../lib/hooks";
import { errorText, on } from "../lib/ipc";
import { accountLabel, useStore } from "../lib/store";
import type { Account } from "../lib/types";
import {
  type CheckStatus, type ImportProgress, type VaultFilter, type VaultSelection, type VaultStats,
  useVaultRows, vaultCheck, vaultCheckCancel, vaultCheckResume, vaultCount, vaultExport, vaultImportFile, vaultInfo,
  vaultPageInfo, vaultRemove, vaultUpdate,
} from "../lib/vault";
import { AddAccounts } from "./Accounts";

const ROW = 58;
/** Browsers cap element heights (~17M px in Firefox); longer lists scroll proportionally. */
const MAX_HEIGHT = 15_000_000;
const PRESENCE = ["offline", "online", "in game", "in Studio", "invisible"];

type Sel =
  | { kind: "none" }
  | { kind: "ids"; ids: Set<string> }
  | { kind: "filter"; filter: VaultFilter; first?: number; exclude: Set<string> };

function toSelection(sel: Sel): VaultSelection | null {
  if (sel.kind === "ids") return { ids: [...sel.ids] };
  if (sel.kind === "filter") return { filter: sel.filter, first: sel.first, exclude: [...sel.exclude] };
  return null;
}

const n = (v: number) => v.toLocaleString();

export function OwnerAccounts() {
  const toast = useStore((s) => s.toast);
  const avatars = useStore((s) => s.avatars);
  const presence = useStore((s) => s.presence);
  const [query, setQuery] = useState("");
  const q = useDebounced(query.trim(), 300);
  const [status, setStatus] = useState<string>("all");
  const [group, setGroup] = useState<string>("");
  const [favorites, setFavorites] = useState(false);
  const [sort, setSort] = useState<NonNullable<VaultFilter["sort"]>>("order");
  const [desc, setDesc] = useState(false);
  const filter = useMemo<VaultFilter>(() => ({
    query: q || undefined, status: status === "all" ? undefined : status, group: group || undefined,
    favorite: favorites || undefined, sort, desc,
  }), [q, status, group, favorites, sort, desc]);
  const filterKey = JSON.stringify(filter);

  const [version, setVersion] = useState(0);
  const bump = useCallback(() => setVersion((v) => v + 1), []);
  const { total, rowAt, ensure } = useVaultRows(filter, version);
  const [stats, setStats] = useState<VaultStats | null>(null);
  const [check, setCheck] = useState<CheckStatus | null>(null);
  const [sel, setSel] = useState<Sel>({ kind: "none" });
  const [firstN, setFirstN] = useState(100);
  const [adding, setAdding] = useState(false);
  const [importing, setImporting] = useState(false);
  const [editing, setEditing] = useState<{ selection: VaultSelection; count: number; single?: Account } | null>(null);
  const [busy, setBusy] = useState(false);

  // A new filter clears a selection made under the old one.
  useEffect(() => setSel({ kind: "none" }), [filterKey]);

  const refreshInfo = useCallback(() => {
    vaultInfo().then((i) => { setStats(i.stats); setCheck(i.check); }).catch(() => {});
  }, []);
  useEffect(refreshInfo, [refreshInfo, version]);

  // Other tabs, imports and check progress.
  useEffect(() => {
    let changedTimer: ReturnType<typeof setTimeout> | null = null;
    let lastCheckBump = 0;
    const offs: Promise<() => void>[] = [
      on("rove://vault-changed", () => {
        if (changedTimer) clearTimeout(changedTimer);
        changedTimer = setTimeout(bump, 400);
      }),
      on<CheckStatus>("rove://vault-check", (c) => {
        setCheck(c);
        // Refresh the rows on screen every few seconds while checks land.
        if (Date.now() - lastCheckBump > 3000 || !c.running) {
          lastCheckBump = Date.now();
          bump();
        }
      }),
    ];
    const open = () => setAdding(true);
    window.addEventListener("rove:add-account", open);
    return () => {
      offs.forEach((p) => p.then((off) => off()));
      window.removeEventListener("rove:add-account", open);
      if (changedTimer) clearTimeout(changedTimer);
    };
  }, [bump]);

  // ----- virtual list -----
  const box = useRef<HTMLDivElement>(null);
  const [scrollTop, setScrollTop] = useState(0);
  const [height, setHeight] = useState(600);
  useLayoutEffect(() => {
    const el = box.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setHeight(el.clientHeight));
    ro.observe(el);
    setHeight(el.clientHeight);
    return () => ro.disconnect();
  }, []);
  useEffect(() => {
    box.current?.scrollTo({ top: 0 });
    setScrollTop(0);
  }, [filterKey]);
  const frame = useRef(0);
  const onScroll = () => {
    cancelAnimationFrame(frame.current);
    frame.current = requestAnimationFrame(() => setScrollTop(box.current?.scrollTop ?? 0));
  };
  const count = total ?? 0;
  const full = count * ROW;
  const inner = Math.min(full, MAX_HEIGHT);
  const ratio = inner > height && full > inner ? (full - height) / (inner - height) : 1;
  const virtTop = scrollTop * ratio;
  const first = Math.max(0, Math.floor(virtTop / ROW) - 6);
  const last = Math.min(count - 1, Math.floor((virtTop + height) / ROW) + 6);
  useEffect(() => {
    if (count) ensure(first, last);
  });

  // Avatars and presence for the rows on screen, once scrolling settles.
  const visibleIds = useDebounced(`${filterKey}|${first}|${last}|${version}|${count}`, 700);
  useEffect(() => {
    const ids: string[] = [];
    const s = useStore.getState();
    for (let i = first; i <= last; i++) {
      const a = rowAt(i);
      if (a && a.user_id && a.status !== "expired" && (!s.avatars[a.user_id] || !s.presence[a.user_id])) ids.push(a.id);
    }
    if (!ids.length) return;
    vaultPageInfo(ids.slice(0, 200))
      .then((info) => useStore.setState((st) => ({ avatars: { ...st.avatars, ...info.avatars }, presence: { ...st.presence, ...info.presence } })))
      .catch(() => {});
  }, [visibleIds]); // eslint-disable-line react-hooks/exhaustive-deps

  // ----- selection -----
  const isOn = (a: Account, index: number) => {
    if (sel.kind === "ids") return sel.ids.has(a.id);
    if (sel.kind === "filter") return !sel.exclude.has(a.id) && (sel.first == null || index < sel.first);
    return false;
  };
  const toggle = (a: Account, index: number) => {
    setSel((s) => {
      if (s.kind === "filter") {
        const exclude = new Set(s.exclude);
        if (isOn(a, index)) exclude.add(a.id);
        else if (s.first == null || index < s.first) exclude.delete(a.id);
        else return s; // outside the first N: leave it
        return { ...s, exclude };
      }
      const ids = new Set(s.kind === "ids" ? s.ids : []);
      if (ids.has(a.id)) ids.delete(a.id);
      else ids.add(a.id);
      return ids.size ? { kind: "ids", ids } : { kind: "none" };
    });
  };
  const selCount = sel.kind === "ids" ? sel.ids.size : sel.kind === "filter" ? Math.max(0, Math.min(sel.first ?? count, count) - sel.exclude.size) : 0;
  const selectAll = () => setSel(sel.kind === "filter" && sel.first == null ? { kind: "none" } : { kind: "filter", filter, exclude: new Set() });
  const selectFirst = (k: number) => setSel({ kind: "filter", filter, first: Math.max(1, Math.floor(k)), exclude: new Set() });
  const selection = toSelection(sel);

  // ----- actions -----
  const run = async (label: string, f: () => Promise<string | void>) => {
    setBusy(true);
    try {
      const msg = await f();
      if (msg) toast("ok", msg);
    } catch (e) {
      toast("error", label, errorText(e));
    } finally {
      setBusy(false);
      bump();
    }
  };
  const remove = (s: VaultSelection, k: number) => {
    if (k > 1 && !confirm(`Remove ${n(k)} accounts from the vault? Their cookies are deleted from this server.`)) return;
    void run("Could not remove", async () => {
      const r = await vaultRemove(s);
      setSel({ kind: "none" });
      return `Removed ${n(r.removed)} account${r.removed === 1 ? "" : "s"}`;
    });
  };
  const favorite = (s: VaultSelection, on: boolean) =>
    run("Not saved", async () => {
      const r = await vaultUpdate(s, { favorite: on });
      return `${on ? "Starred" : "Unstarred"} ${n(r.changed)}`;
    });
  const checkSel = async (s: VaultSelection, k: number) => {
    const rate = 5;
    if (k > 500 && !confirm(`Check ${n(k)} sign-ins with Roblox? At about ${rate} a second that takes ${k > rate * 3600 ? `${(k / rate / 3600).toFixed(1)} hours` : `${Math.ceil(k / rate / 60)} minutes`}. It runs on the server; you can close this tab, and stop it any time.`)) return;
    try {
      setCheck(await vaultCheck(s, 4, rate));
    } catch (e) {
      toast("error", "Could not start the check", errorText(e));
    }
  };
  const checkVisible = () => {
    const ids: string[] = [];
    for (let i = Math.max(0, Math.floor(virtTop / ROW)); i <= Math.min(count - 1, Math.floor((virtTop + height) / ROW)); i++) {
      const a = rowAt(i);
      if (a) ids.push(a.id);
    }
    if (ids.length) void checkSel({ ids }, ids.length);
  };
  const launch = (s: VaultSelection, k: number) => {
    sessionStorage.setItem("rove:launch-selection", JSON.stringify({ selection: s, count: k }));
    useStore.getState().go("play");
  };

  const checking = !!check && (check.running || check.queued > 0);
  const groups = stats?.groups ?? [];
  const head = stats ? `${n(stats.total)} saved · ${n(stats.valid)} signed in · ${n(stats.unchecked)} unchecked · ${n(stats.expired)} expired` : "loading…";

  return (
    <div className="page owner-accounts">
      <div className="page-head">
        <div>
          <h1 className="page-title">accounts<span className="accent">.</span></h1>
          <div className="page-sub">{head}</div>
          <div className="faint" style={{ fontSize: 11.5, marginTop: 6 }}>
            Kept on this server in an encrypted vault (AES-256-GCM, one sealed cookie per account). Checks go straight to Roblox with each account's own cookie.
          </div>
        </div>
        <div className="row">
          <button className="btn" onClick={checkVisible} disabled={!count} title="Check the accounts on screen"><Icon name="refresh" size={15} /> check visible</button>
          <button className="btn" onClick={() => void vaultExport()} disabled={!stats?.total} title="Download every account (with cookies) as a text file"><Icon name="file" size={15} /> export</button>
          <button className="btn" onClick={() => setImporting(true)}><Icon name="upload" size={15} /> import file</button>
          <button className="btn primary" data-tour="add-account" onClick={() => setAdding(true)}><Icon name="plus" size={15} /> add</button>
        </div>
      </div>

      {checking && check && <CheckBar check={check} onCancel={() => void vaultCheckCancel().then(setCheck)} onResume={() => void vaultCheckResume().then(setCheck)} />}

      <div className="toolbar">
        <div className="search" style={{ width: 250 }}>
          <Icon name="search" size={15} />
          <input className="input" placeholder="Name, @user, user id or group…" value={query} onChange={(e) => setQuery(e.target.value)} />
        </div>
        <div className="chips">
          {(["all", "valid", "unchecked", "expired"] as const).map((st) => (
            <button key={st} className={`chip ${status === st ? "on" : ""}`} onClick={() => setStatus(st)}>
              {st}<span className="chip-n">{stats ? compact(st === "all" ? stats.total : stats[st]) : ""}</span>
            </button>
          ))}
          <button className={`chip ${favorites ? "on" : ""}`} onClick={() => setFavorites(!favorites)}>
            <Icon name="starFill" size={11} /> favorites<span className="chip-n">{stats ? compact(stats.favorites) : ""}</span>
          </button>
        </div>
        <select className="input sm-select" value={group} onChange={(e) => setGroup(e.target.value)} title="Group">
          <option value="">every group</option>
          {groups.map((g) => <option key={g.name} value={g.name}>{g.name} ({compact(g.count)})</option>)}
        </select>
        <select className="input sm-select" value={`${sort}:${desc ? 1 : 0}`} onChange={(e) => { const [s, d] = e.target.value.split(":"); setSort(s as typeof sort); setDesc(d === "1"); }} title="Sort">
          <option value="order:0">list order</option>
          <option value="name:0">name A–Z</option>
          <option value="name:1">name Z–A</option>
          <option value="added:1">newest first</option>
          <option value="added:0">oldest first</option>
          <option value="checked:1">checked recently</option>
          <option value="checked:0">least recently checked</option>
        </select>
      </div>

      <div className="toolbar owner-selbar">
        <span className="mono muted" style={{ fontSize: 12 }}>{total == null ? "…" : `${n(count)} match`}</span>
        <span className="row" style={{ gap: 6 }}>
          <span className="faint" style={{ fontSize: 12.5 }}>select the first</span>
          <input className="input mono sm-num" type="number" min={1} value={firstN} onChange={(e) => setFirstN(Number(e.target.value) || 1)} />
          <button className="btn sm" disabled={!count} onClick={() => selectFirst(firstN)}>select</button>
          <button className="btn sm" disabled={!count} onClick={selectAll}>all {total == null ? "" : n(count)}</button>
        </span>
        {selection && selCount > 0 && (
          <div className="bulk">
            <span className="mono muted" style={{ fontSize: 12 }}>{n(selCount)} selected</span>
            <button className="btn sm" disabled={busy} onClick={() => launch(selection, selCount)}><Icon name="play" size={12} /> launch</button>
            <button className="btn sm" disabled={busy} onClick={() => setEditing({ selection, count: selCount })}><Icon name="edit" size={13} /> group</button>
            <button className="btn sm" disabled={busy} onClick={() => favorite(selection, true)} title="Star"><Icon name="starFill" size={12} /></button>
            <button className="btn sm" disabled={busy} onClick={() => favorite(selection, false)} title="Unstar"><Icon name="star" size={12} /></button>
            <button className="btn sm" disabled={busy} onClick={() => checkSel(selection, selCount)}><Icon name="refresh" size={13} /> check</button>
            <button className="btn sm danger" disabled={busy} onClick={() => remove(selection, selCount)}><Icon name="trash" size={13} /> remove</button>
            <button className="btn sm ghost" onClick={() => setSel({ kind: "none" })}>clear</button>
          </div>
        )}
      </div>

      <div className="card table owner-table">
        <div className="thead acc-grid">
          <Check on={sel.kind === "filter" && sel.first == null && sel.exclude.size === 0} onClick={selectAll} />
          <span />
          <span>account</span>
          <span>group</span>
          <span>presence</span>
          <span>robux</span>
          <span>sign-in</span>
          <span />
        </div>
        <div className="vlist" ref={box} onScroll={onScroll}>
          <div style={{ height: inner, position: "relative" }}>
            {total === 0 && (
              <div className="faint" style={{ padding: 22 }}>
                {stats?.total ? "No accounts match." : "No accounts yet. Import a file (one cookie per line, or user:pass:cookie) or add a few."}
              </div>
            )}
            {count > 0 && Array.from({ length: last - first + 1 }, (_, k) => {
              const i = first + k;
              const a = rowAt(i);
              const top = scrollTop + (i * ROW - virtTop);
              if (!a) return <div key={`s${i}`} className="trow acc-grid vrow skel" style={{ top }}><span /><span /><span className="faint mono">#{i + 1}</span></div>;
              const p = presence[a.user_id];
              const onRow = isOn(a, i);
              return (
                <div key={a.id} className={`trow acc-grid vrow ${onRow ? "sel" : ""}`} style={{ top }}>
                  <Check on={onRow} onClick={() => toggle(a, i)} />
                  <span className="acc-tag" style={{ background: a.color || "transparent" }} />
                  <div className="row" style={{ gap: 12, minWidth: 0 }}>
                    <Avatar src={avatars[a.user_id]} name={accountLabel(a)} size={34} />
                    <div style={{ minWidth: 0 }}>
                      <div className="row" style={{ gap: 7 }}>
                        <span className="acc-name ellipsis">{accountLabel(a)}</span>
                        {a.alias && <span className="faint ellipsis" style={{ fontSize: 12.5 }}>{a.display_name}</span>}
                      </div>
                      <div className="mono faint ellipsis" style={{ fontSize: 11.5 }}>{a.name ? `@${a.name}` : "unchecked"} · {a.user_id || "id unknown"}{a.note ? ` · ${a.note}` : ""}</div>
                    </div>
                  </div>
                  <span className="muted ellipsis">{a.group || <span className="faint">—</span>}</span>
                  <span className="row" style={{ gap: 8, minWidth: 0 }}>
                    <span className={`dot ${p?.kind === 2 ? "live" : p?.kind === 1 ? "busy" : p?.kind === 3 ? "warm" : ""}`} />
                    <span className="ellipsis muted">{p ? (p.kind === 2 && p.location ? p.location : PRESENCE[p.kind] ?? "offline") : "—"}</span>
                  </span>
                  <span className="num muted">{a.robux == null ? "—" : a.robux.toLocaleString()}</span>
                  <span>
                    <span className={`pill ${a.status === "valid" ? "ok" : a.status === "expired" ? "bad" : ""}`}>{a.status}</span>
                    <span className="mono faint" style={{ fontSize: 11, marginLeft: 8 }}>{a.checked_at ? ago(a.checked_at) : ""}</span>
                  </span>
                  <span className="row-actions">
                    <button className={`iconbtn ${a.favorite ? "on" : ""}`} onClick={() => favorite({ ids: [a.id] }, !a.favorite)} title="Favorite"><Icon name={a.favorite ? "starFill" : "star"} size={15} /></button>
                    <button className="iconbtn" onClick={() => launch({ ids: [a.id] }, 1)} title="Launch"><Icon name="play" size={13} /></button>
                    <button className="iconbtn" onClick={() => setEditing({ selection: { ids: [a.id] }, count: 1, single: a })} title="Edit"><Icon name="edit" size={15} /></button>
                  </span>
                </div>
              );
            })}
          </div>
        </div>
      </div>

      <AddAccounts open={adding} onClose={() => { setAdding(false); bump(); }} groups={groups.map((g) => g.name)} />
      <ImportFile open={importing} onClose={() => { setImporting(false); bump(); }} groups={groups.map((g) => g.name)} />
      <EditSelection target={editing} groups={groups.map((g) => g.name)} onClose={() => setEditing(null)}
        onSaved={(msg) => { setEditing(null); toast("ok", msg); bump(); }}
        onRemove={(s, k) => { setEditing(null); remove(s, k); }} />
    </div>
  );
}

function CheckBar({ check, onCancel, onResume }: { check: CheckStatus; onCancel: () => void; onResume: () => void }) {
  const all = check.done + check.queued;
  const pct = all ? (check.done / all) * 100 : 0;
  const wait = check.waiting_until ? Math.max(0, Math.round((check.waiting_until - Date.now()) / 1000)) : 0;
  return (
    <div className="card owner-check">
      <div className="row" style={{ justifyContent: "space-between", gap: 12 }}>
        <span>
          <b>{check.running ? "Checking sign-ins" : "Check paused"}</b>
          <span className="muted mono" style={{ fontSize: 12, marginLeft: 10 }}>
            {n(check.done)} done · {n(check.queued)} left · {n(check.valid)} valid · {n(check.expired)} expired
            {check.errors ? ` · ${n(check.errors)} errors` : ""}{check.skipped ? ` · ${n(check.skipped)} test cookies skipped` : ""}
          </span>
        </span>
        <span className="row" style={{ gap: 6 }}>
          {!check.running && check.queued > 0 && <button className="btn sm" onClick={onResume}>resume</button>}
          <button className="btn sm ghost" onClick={onCancel}>stop</button>
        </span>
      </div>
      <div className="owner-bar"><i style={{ width: `${pct}%` }} /></div>
      <div className="faint" style={{ fontSize: 11.5 }}>
        {wait ? `Roblox asked Rove to slow down; resuming in ${wait} s.` : `${check.concurrency} at a time, up to ${check.rate}/s.`}
        {check.last_error ? ` Last error: ${check.last_error}` : ""}
      </div>
    </div>
  );
}

function ImportFile({ open, onClose, groups }: { open: boolean; onClose: () => void; groups: string[] }) {
  const toast = useStore((s) => s.toast);
  const [file, setFile] = useState<File | null>(null);
  const [group, setGroup] = useState("");
  const [progress, setProgress] = useState<ImportProgress | null>(null);
  const [running, setRunning] = useState(false);
  const [error, setError] = useState("");
  const abort = useRef<AbortController | null>(null);
  const started = useRef(0);
  useEffect(() => {
    if (open) { setFile(null); setProgress(null); setError(""); }
  }, [open]);
  const start = async () => {
    if (!file) return;
    setRunning(true);
    setError("");
    abort.current = new AbortController();
    started.current = Date.now();
    try {
      const done = await vaultImportFile(file, group.trim(), setProgress, abort.current.signal);
      toast("ok", `Imported ${n(done.added)} new account${done.added === 1 ? "" : "s"}`, `${n(done.updated)} updated · ${n(done.duplicates)} duplicates · ${n(done.invalid)} unreadable lines`);
    } catch (e) {
      setError(errorText(e));
    } finally {
      setRunning(false);
    }
  };
  const pct = progress && progress.total ? (progress.received / progress.total) * 100 : 0;
  const secs = (Date.now() - started.current) / 1000;
  return (
    <Modal open={open} onClose={() => { abort.current?.abort(); onClose(); }} width={600} title="Import accounts"
      subtitle="A text file with one account per line: a cookie, user:pass:cookie, or user_id:cookie. Any size; duplicates are merged by user id and cookie. Passwords are never stored."
      footer={<>
        <button className="btn ghost" onClick={() => { abort.current?.abort(); onClose(); }}>{progress?.done ? "done" : running ? "stop" : "cancel"}</button>
        <button className="btn primary" disabled={!file || running || !!progress?.done} onClick={start}>{running ? "importing…" : "import"}</button>
      </>}>
      <label className="field">
        <span>File</span>
        <input className="input" type="file" accept=".txt,.csv,text/plain" disabled={running} onChange={(e) => { setFile(e.target.files?.[0] ?? null); setProgress(null); }} />
      </label>
      <label className="field">
        <span>Group for new accounts (optional)</span>
        <input className="input" list="rove-groups-import" value={group} onChange={(e) => setGroup(e.target.value)} placeholder="e.g. batch 12" disabled={running} />
        <datalist id="rove-groups-import">{groups.map((g) => <option key={g} value={g} />)}</datalist>
      </label>
      {file && <div className="faint mono" style={{ fontSize: 12 }}>{file.name} · {(file.size / 1e6).toFixed(1)} MB</div>}
      {progress && (
        <div style={{ marginTop: 12 }}>
          <div className="owner-bar"><i style={{ width: `${pct}%` }} /></div>
          <div className="mono muted" style={{ fontSize: 12, marginTop: 6 }}>
            {pct.toFixed(0)}% · {n(progress.lines)} lines · {n(progress.added)} new · {n(progress.updated)} updated · {n(progress.duplicates)} duplicates · {n(progress.invalid)} unreadable
            {secs > 1 && ` · ${n(Math.round(progress.lines / secs))}/s`}
          </div>
          <div className="faint" style={{ fontSize: 11.5, marginTop: 4 }}>New accounts are saved as unchecked. Check them from the list when you want; Rove never checks a whole file at once.</div>
        </div>
      )}
      {error && <div style={{ color: "var(--red)", marginTop: 10 }}>{error}</div>}
    </Modal>
  );
}

function EditSelection({ target, groups, onClose, onSaved, onRemove }: {
  target: { selection: VaultSelection; count: number; single?: Account } | null;
  groups: string[];
  onClose: () => void;
  onSaved: (msg: string) => void;
  onRemove: (s: VaultSelection, count: number) => void;
}) {
  const single = target?.single;
  const [alias, setAlias] = useState("");
  const [note, setNote] = useState("");
  const [group, setGroup] = useState("");
  const [color, setColor] = useState("");
  const [exact, setExact] = useState<number | null>(null);
  const [err, setErr] = useState("");
  useEffect(() => {
    if (!target) return;
    setAlias(single?.alias ?? "");
    setNote(single?.note ?? "");
    setGroup(single?.group ?? "");
    setColor(single?.color ?? "");
    setErr("");
    setExact(null);
    if (!single) vaultCount(target.selection).then(setExact).catch(() => {});
  }, [target, single]);
  const save = async () => {
    if (!target) return;
    const patch: Record<string, unknown> = { group, color };
    if (single) Object.assign(patch, { alias, note });
    try {
      const r = await vaultUpdate(target.selection, patch);
      onSaved(single ? "Saved" : `Updated ${n(r.changed)} accounts`);
    } catch (e) {
      setErr(errorText(e));
    }
  };
  const k = exact ?? target?.count ?? 0;
  return (
    <Modal open={!!target} onClose={onClose} title={single ? accountLabel(single) : `Edit ${n(k)} accounts`}
      subtitle={single ? `${single.name ? `@${single.name} · ` : ""}user ${single.user_id || "unknown"}` : "The group and colour apply to every selected account."}
      footer={<>
        <button className="btn ghost danger" style={{ marginRight: "auto" }} onClick={() => target && onRemove(target.selection, k)}><Icon name="trash" size={14} /> remove</button>
        <button className="btn ghost" onClick={onClose}>cancel</button>
        <button className="btn primary" onClick={save}>save</button>
      </>}>
      {single && (
        <label className="field">
          <span>Alias</span>
          <input className="input" value={alias} onChange={(e) => setAlias(e.target.value)} placeholder={single.display_name} maxLength={40} />
        </label>
      )}
      <label className="field">
        <span>Group</span>
        <input className="input" list="rove-groups-owner" value={group} onChange={(e) => setGroup(e.target.value)} placeholder="none" />
        <datalist id="rove-groups-owner">{groups.map((g) => <option key={g} value={g} />)}</datalist>
      </label>
      <div className="field">
        <span>Colour</span>
        <div className="row" style={{ gap: 8 }}>
          {ACCOUNT_COLORS.map((c) => (
            <button key={c || "none"} className={`swatch ${color === c ? "on" : ""}`} style={{ background: c || "transparent" }} onClick={() => setColor(c)} title={c || "none"}>
              {!c && <Icon name="x" size={12} />}
            </button>
          ))}
        </div>
      </div>
      {single && (
        <label className="field">
          <span>Note</span>
          <textarea className="textarea" rows={3} value={note} onChange={(e) => setNote(e.target.value)} placeholder="Anything you want to remember" style={{ fontFamily: "var(--font)", fontSize: 13.5 }} />
        </label>
      )}
      {err && <div style={{ color: "var(--red)" }}>{err}</div>}
    </Modal>
  );
}
