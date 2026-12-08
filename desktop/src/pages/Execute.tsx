import { motion } from "motion/react";
import { memo, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { cachedSource, dropModel, Editor } from "../components/Editor";
import { Check, Segmented, StatusDot } from "../components/Controls";
import { Icon } from "../components/Icon";
import { Window } from "../components/Window";
import { clock, mb, tagColor } from "../lib/format";
import { call, errorText, inApp, inWeb } from "../lib/ipc";
import { live, useStore } from "../lib/store";
import type { LogLine, ScriptMeta } from "../lib/types";
import { modKey } from "../lib/platform";

type Level = "all" | "output" | "errors";

function loadTabs(): { open: string[]; active: string | null } {
  try {
    return JSON.parse(localStorage.getItem("rove:tabs") ?? "") as { open: string[]; active: string | null };
  } catch {
    return { open: [], active: null };
  }
}

export function Execute() {
  const scripts = useStore((s) => s.scripts);
  const refreshScripts = useStore((s) => s.refreshScripts);
  // Which clients are live, as a string, so memory and status updates (twice a
  // second) don't re-render the editor page; the clients panel has its own.
  const liveKey = useStore((s) => s.instances.filter(live).map((i) => i.id).join(","));
  const targets = useStore((s) => s.targets);
  const execute = useStore((s) => s.execute);
  const toast = useStore((s) => s.toast);
  const [tabs, setTabs] = useState(loadTabs);
  const [dirty, setDirty] = useState<string[]>([]);
  const [renaming, setRenaming] = useState<string | null>(null);
  const [filter, setFilter] = useState("");
  const [flash, setFlash] = useState(0);
  const liveIds = useMemo(() => (liveKey ? liveKey.split(",").map(Number) : []), [liveKey]);
  const chosen = targets.filter((id) => liveIds.includes(id));

  useEffect(() => {
    localStorage.setItem("rove:tabs", JSON.stringify(tabs));
  }, [tabs]);
  // Drop tabs for deleted scripts; open something on first visit.
  useEffect(() => {
    if (!scripts.length) return;
    setTabs((t) => {
      const open = t.open.filter((id) => scripts.some((s) => s.id === id));
      if (!open.length) open.push(scripts[0].id);
      const active = t.active && open.includes(t.active) ? t.active : open[0];
      return { open, active };
    });
  }, [scripts]);

  const openScript = (id: string) => setTabs((t) => ({ open: t.open.includes(id) ? t.open : [...t.open, id], active: id }));
  const closeTab = (id: string) =>
    setTabs((t) => {
      const index = t.open.indexOf(id);
      const open = t.open.filter((x) => x !== id);
      return { open, active: t.active === id ? open[Math.min(index, open.length - 1)] ?? null : t.active };
    });

  const newScript = async (name = "untitled", source = "") => {
    try {
      const n = scripts.filter((s) => s.name.startsWith(name)).length;
      const meta = await call<ScriptMeta>("script_create", { name: n ? `${name} ${n + 1}` : name, source });
      await refreshScripts();
      openScript(meta.id);
      if (!source) setRenaming(meta.id);
    } catch (e) {
      toast("error", "Could not create a script", errorText(e));
    }
  };
  useEffect(() => {
    const onOpen = (e: Event) => openScript((e as CustomEvent<string>).detail);
    window.addEventListener("rove:open-script", onOpen);
    return () => window.removeEventListener("rove:open-script", onOpen);
  });
  useEffect(() => {
    const onNew = () => void newScript();
    window.addEventListener("rove:new-script", onNew);
    return () => window.removeEventListener("rove:new-script", onNew);
  });

  const openFile = async () => {
    if (inWeb) {
      const input = document.createElement("input");
      input.type = "file";
      input.accept = ".luau,.lua,.txt";
      input.onchange = async () => {
        const file = input.files?.[0];
        if (!file) return;
        if (file.size > 1024 * 1024) return toast("error", "Could not open that file", "Scripts are limited to 1 MiB");
        await newScript(file.name.replace(/\.(luau|lua|txt)$/, ""), await file.text());
      };
      input.click();
      return;
    }
    if (!inApp) return toast("info", "Opening files works in the app");
    const { open } = await import("@tauri-apps/plugin-dialog");
    const path = await open({ multiple: false, filters: [{ name: "Luau", extensions: ["luau", "lua", "txt"] }] });
    if (typeof path !== "string") return;
    try {
      const source = await call<string>("read_text_file", { path });
      await newScript(path.split("/").pop()!.replace(/\.(luau|lua|txt)$/, ""), source);
    } catch (e) {
      toast("error", "Could not open that file", errorText(e));
    }
  };

  const run = (source: string) => {
    if (!source.trim()) return;
    setFlash((f) => f + 1);
    void execute(source, chosen);
  };
  const runActive = () => {
    if (!tabs.active) return;
    const source = cachedSource(tabs.active);
    if (source != null) run(source);
  };
  useEffect(() => {
    const key = (e: KeyboardEvent) => {
      if (modKey(e) && e.key === "Enter" && !(e.target as Element)?.closest?.(".monaco-editor")) { e.preventDefault(); runActive(); }
      if (modKey(e) && e.key.toLowerCase() === "n") { e.preventDefault(); void newScript(); }
    };
    window.addEventListener("keydown", key);
    return () => window.removeEventListener("keydown", key);
  });

  const active = scripts.find((s) => s.id === tabs.active);
  const shown = scripts.filter((s) => !filter || s.name.toLowerCase().includes(filter.toLowerCase()));

  return (
    <div className="page exec-page">
      <div className="exec-head">
        <div>
          <h1 className="page-title">execute<span className="accent">.</span></h1>
          <div className="page-sub">Write Luau once and run it in any of your clients. <span className="mono faint">⌘↵ run · ⌘S save · ⌘N new</span></div>
        </div>
        <div className="row">
          <button className="btn" onClick={openFile}><Icon name="upload" size={15} /> open file</button>
          <motion.button key={flash} className="btn primary run-btn" disabled={!chosen.length} onClick={runActive}
            animate={flash ? { scale: [1, 0.96, 1] } : undefined} transition={{ duration: 0.25 }}>
            <Icon name="play" size={13} /> execute on {chosen.length || "—"} <span className="k">⌘↵</span>
          </motion.button>
        </div>
      </div>

      <div className="exec">
        <Window className="w-scripts" title={<><b>scripts</b> · {scripts.length}</>}
          actions={<button className="iconbtn" title="New script (⌘N)" onClick={() => newScript()}><Icon name="plus" size={15} /></button>}>
          <div className="scripts">
            <div className="search scripts-search">
              <Icon name="search" size={13} />
              <input className="input" placeholder="Filter" value={filter} onChange={(e) => setFilter(e.target.value)} />
            </div>
            <div className="script-list">
              {shown.map((s) => (
                <div key={s.id} className={`script-item ${tabs.active === s.id ? "on" : ""}`} onClick={() => openScript(s.id)} onDoubleClick={() => setRenaming(s.id)}>
                  <Icon name="file" size={14} />
                  {renaming === s.id ? (
                    <input className="rename" autoFocus defaultValue={s.name} onClick={(e) => e.stopPropagation()}
                      onBlur={async (e) => { await call("script_rename", { id: s.id, name: e.target.value }); setRenaming(null); void refreshScripts(); }}
                      onKeyDown={(e) => { if (e.key === "Enter") (e.target as HTMLInputElement).blur(); if (e.key === "Escape") setRenaming(null); }} />
                  ) : (
                    <span className="grow ellipsis">{s.name}</span>
                  )}
                  <button className={`iconbtn tiny ${s.autoexec ? "on" : ""}`} title={s.autoexec ? "Auto-executes in every client that joins" : "Auto-execute on join"}
                    onClick={async (e) => { e.stopPropagation(); await call("script_autoexec", { id: s.id, on: !s.autoexec }); void refreshScripts(); }}>
                    <Icon name="bolt" size={13} fill={s.autoexec} />
                  </button>
                  <button className="iconbtn tiny del" title="Delete"
                    onClick={async (e) => { e.stopPropagation(); await call("script_delete", { id: s.id }); dropModel(s.id); void refreshScripts(); }}>
                    <Icon name="trash" size={13} />
                  </button>
                </div>
              ))}
            </div>
            <div className="scripts-foot">
              <Icon name="bolt" size={12} fill /> <span>{scripts.filter((s) => s.autoexec).length} auto-execute on join</span>
            </div>
          </div>
        </Window>

        <Window className="w-editor" dots={false}
          bar={
            <div className="wtabs" role="tablist">
              {tabs.open.map((id) => {
                const s = scripts.find((x) => x.id === id);
                if (!s) return null;
                const on = tabs.active === id;
                return (
                  <button key={id} className="wtab" role="tab" aria-selected={on} onClick={() => setTabs((t) => ({ ...t, active: id }))}>
                    {on && <motion.span layoutId="editor-tab" className="wtab-pill" transition={{ type: "spring", stiffness: 520, damping: 40 }} />}
                    {s.autoexec && <Icon name="bolt" size={11} fill style={{ color: "var(--accent)" }} />}
                    {s.name}.luau
                    {dirty.includes(id) ? <span className="unsaved" /> : (
                      <span className="x" onClick={(e) => { e.stopPropagation(); closeTab(id); }}><Icon name="x" size={11} /></span>
                    )}
                  </button>
                );
              })}
            </div>
          }
          actions={<CursorReadout />}>
          <Editor scriptId={active?.id ?? null} onRun={(src) => run(src)}
            onDirty={(id) => setDirty((d) => (d.includes(id) ? d : [...d, id]))}
            onSaved={(id) => setDirty((d) => d.filter((x) => x !== id))}
            onCursor={setCursor} />
        </Window>

        <Targets />

        <Console />
      </div>
    </div>
  );
}

// The editor's line and column: typing updates only this, not the whole page.
let cursorPos = "Ln 1, Col 1";
const cursorSubs = new Set<() => void>();
function setCursor(line: number, col: number) {
  cursorPos = `Ln ${line}, Col ${col}`;
  cursorSubs.forEach((f) => f());
}
function CursorReadout() {
  const text = useSyncExternalStore((f) => {
    cursorSubs.add(f);
    return () => void cursorSubs.delete(f);
  }, () => cursorPos);
  return <span className="mono faint" style={{ fontSize: 11.5, paddingRight: 8 }}>{text} · Luau</span>;
}

function Targets() {
  const instances = useStore((s) => s.instances);
  const targets = useStore((s) => s.targets);
  const setTargets = useStore((s) => s.setTargets);
  const toggleTarget = useStore((s) => s.toggleTarget);
  const go = useStore((s) => s.go);
  const running = instances.filter(live);
  const chosen = targets.filter((id) => running.some((i) => i.id === id));
  const totalRam = running.filter((i) => chosen.includes(i.id)).reduce((n, i) => n + i.rss, 0);
  return (
    <Window className="w-targets" title={<><b>clients</b> · {chosen.length}/{running.length}</>}
      actions={running.length > 0 && (
        <button className="link-btn" onClick={() => setTargets(chosen.length === running.length ? [] : running.map((i) => i.id))}>
          {chosen.length === running.length ? "none" : "all"}
        </button>
      )}>
      <div className="targets">
        {running.length === 0 ? (
          <div className="targets-empty">
            <p>No clients are running.</p>
            <button className="btn sm" onClick={() => go("play")}><Icon name="play" size={12} /> launch</button>
          </div>
        ) : (
          running.map((i) => {
            const on = chosen.includes(i.id);
            return (
              <button key={i.id} className={`target ${on ? "on" : ""}`} onClick={() => toggleTarget(i.id)}>
                <Check on={on} />
                <span className="target-color" style={{ background: tagColor(i.id) }} />
                <span className="grow" style={{ minWidth: 0, textAlign: "left" }}>
                  <span className="target-name ellipsis">{i.sandbox ? i.label : i.display_name ?? i.label}</span>
                  <span className="target-meta ellipsis">{i.luau_ready ? i.game_name ?? "" : i.status}{i.pending ? ` · ${i.pending} queued` : ""}</span>
                </span>
                <span className="col" style={{ alignItems: "flex-end", gap: 3 }}>
                  <span className="mono" style={{ fontSize: 11.5 }}>{mb(i.rss)}<span className="faint"> MB</span></span>
                  <StatusDot status={i.status} />
                </span>
              </button>
            );
          })
        )}
      </div>
      {running.length > 0 && (
        <div className="targets-foot mono">
          <span>{chosen.length} selected</span>
          <span>{mb(totalRam)} MB</span>
        </div>
      )}
    </Window>
  );
}

// No props: Execute's own re-renders (typing, tabs) pass it by.
const Console = memo(function Console() {
  const logs = useStore((s) => s.logs);
  // Client names as one string: it changes when a client comes or goes, not
  // on every memory update.
  const nameKey = useStore((s) => s.instances.map((i) => `${i.id}\t${i.sandbox ? i.label : i.display_name ?? i.label}`).join("\n"));
  const clearLogs = useStore((s) => s.clearLogs);
  const consoleFilter = useStore((s) => s.consoleFilter);
  const setConsoleFilter = useStore((s) => s.setConsoleFilter);
  const [level, setLevel] = useState<Level>("all");
  const box = useRef<HTMLDivElement>(null);
  const stick = useRef(true);
  const names = useMemo(() => new Map(nameKey ? nameKey.split("\n").map((row) => {
    const tab = row.indexOf("\t");
    return [Number(row.slice(0, tab)), row.slice(tab + 1)] as const;
  }) : []), [nameKey]);
  const lines = useMemo(() => {
    const out: LogLine[] = [];
    for (const l of logs) {
      if (l.level === "debug") continue;
      if (consoleFilter != null && l.instance !== consoleFilter) continue;
      if (level === "output" && !["print", "warn", "result", "error", "input"].includes(l.level)) continue;
      if (level === "errors" && !["error", "warn"].includes(l.level)) continue;
      out.push(l);
    }
    return out.slice(-400);
  }, [logs, consoleFilter, level]);
  // New rows slide in when a few arrive (a script's output), not when a
  // client floods the console or the page opens on hundreds of old lines:
  // an entrance animation per row tripled the console's cost under load.
  const seen = useRef<number | null>(null);
  const fresh = useMemo(() => {
    const after = seen.current;
    if (after == null) return NONE;
    const added = lines.filter((l) => l.seq > after);
    return added.length <= 24 ? new Set(added.map((l) => l.seq)) : NONE;
  }, [lines]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => {
    seen.current = lines.length ? lines[lines.length - 1].seq : seen.current ?? 0;
  }, [lines]);
  useLayoutEffect(() => {
    if (stick.current && box.current) box.current.scrollTop = box.current.scrollHeight;
  }, [lines]);
  const errors = useMemo(() => logs.reduce((n, l) => n + (l.level === "error" ? 1 : 0), 0), [logs]);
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
            {[...names].map(([id, name]) => <option key={id} value={id}>{name} #{id}</option>)}
          </select>
        </div>
      }
      actions={<>
        <button className="iconbtn" title="Copy output" onClick={() => void navigator.clipboard.writeText(lines.map((l) => `${clock(l.ts)} [${names.get(l.instance) ?? l.instance}] ${l.text}`).join("\n"))}><Icon name="copy" size={14} /></button>
        <button className="iconbtn" title="Clear" onClick={clearLogs}><Icon name="trash" size={14} /></button>
      </>}>
      <div className="console selectable" ref={box} onScroll={(e) => {
        const el = e.currentTarget;
        stick.current = el.scrollHeight - el.scrollTop - el.clientHeight < 40;
      }}>
        {lines.length === 0 && <div className="console-empty">Output from your clients appears here: prints, warnings, errors and returned values.</div>}
        {/* Plain rows with a CSS fade: hundreds of animated components per batch froze the app. */}
        {lines.map((l) => <ConsoleLine key={l.seq} line={l} name={names.get(l.instance)} fresh={fresh.has(l.seq)} />)}
      </div>
    </Window>
  );
});

// Memoised: a new batch only renders its new rows, not every row again.
const NONE = new Set<number>();

const ConsoleLine = memo(function ConsoleLine({ line: l, name, fresh }: { line: LogLine; name: string | undefined; fresh: boolean }) {
  return (
    <div className={`cl lv-${l.level}${fresh ? " fresh" : ""}`}>
      <span className="cl-time">{clock(l.ts)}</span>
      <span className="cl-tag" style={{ color: tagColor(l.instance) }}>{name ?? `#${l.instance}`}</span>
      <span className="cl-glyph">{GLYPH[l.level] ?? "·"}</span>
      <span className="cl-text">{l.text}</span>
    </div>
  );
});

const GLYPH: Record<string, string> = { input: "›", print: " ", warn: "!", error: "×", result: "=", notice: "·", job: "·" };
