import { AnimatePresence, motion } from "motion/react";
import { useEffect, useRef, useState } from "react";
import mark from "../assets/mark.svg";
import { bytes, mb } from "../lib/format";
import { accountLabel, live, useStore } from "../lib/store";
import type { Page } from "../lib/types";
import { Avatar, StatusDot } from "./Controls";
import { DotMatrix, Shimmer } from "./DotMatrix";
import { Icon, type IconName } from "./Icon";
import { call, inApp, inWeb } from "../lib/ipc";
import { useReport, useTickets } from "../lib/report";
import { usePluginTabs } from "../plugins/tabs";

export const NAV: { page: Page; label: string; key: string; icon: IconName; hint: string }[] = [
  { page: "home", label: "home", key: "1", icon: "home", hint: "Your running clients" },
  { page: "ai", label: "rove ai", key: "0", icon: "sparkles", hint: "Tell Rove what to do" },
  { page: "accounts", label: "accounts", key: "2", icon: "users", hint: "Sign-ins in the vault" },
  { page: "play", label: "play", key: "3", icon: "play", hint: "Join a game" },
  { page: "servers", label: "servers", key: "4", icon: "servers", hint: "Browse a game's servers" },
  { page: "execute", label: "execute", key: "5", icon: "code", hint: "Run Luau in your clients" },
  { page: "files", label: "files", key: "8", icon: "folder", hint: "Your workspace" },
  { page: "monitor", label: "monitor", key: "6", icon: "activity", hint: "Memory and CPU, live" },
  { page: "uipreview", label: "ui preview", key: "9", icon: "eye", hint: "A client's screen UI" },
  { page: "network", label: "network", key: "i", icon: "wifi", hint: "Packets, remotes and controls" },
  { page: "loadtest", label: "load test", key: "b", icon: "bolt", hint: "Bots that test your own game" },
  { page: "plugins", label: "plugins", key: "p", icon: "puzzle", hint: "Add pages, buttons and skills" },
  { page: "settings", label: "settings", key: "7", icon: "settings", hint: "Defaults and looks" },
];

/** Phones and tablets: the pages in the bottom dock (wide ones from 600 px). The rest are in the menu sheet. */
export const DOCK: { page: Page; wide?: boolean }[] = [
  { page: "home" }, { page: "ai" }, { page: "accounts", wide: true }, { page: "play" }, { page: "execute" }, { page: "monitor", wide: true },
];

export function TopBar() {
  const page = useStore((s) => s.page);
  const go = useStore((s) => s.go);
  const instances = useStore((s) => s.instances);
  const stopAll = useStore((s) => s.stopAll);
  const setPalette = useStore((s) => s.setPalette);
  const running = instances.filter(live);
  const unreadTickets = useTickets((s) => s.unread.length);
  const [menu, setMenu] = useState(false);
  const pluginTabs = usePluginTabs();
  return (
    <>
    <header className="topbar" data-tauri-drag-region>
      <div className="brand" data-tauri-drag-region>
        <img src={mark} alt="" draggable={false} />
        <span data-tauri-drag-region>rove</span>
      </div>
      <Island />
      <nav className="topnav">
        {NAV.map((n) => (
          <button key={n.page} data-tour={`nav-${n.page}`} aria-current={page === n.page ? "page" : undefined} onClick={() => go(n.page)} title={`⌘${n.key}`}>
            {n.label}
            {page === n.page && <motion.span layoutId="nav-underline" className="underline" transition={{ type: "spring", stiffness: 480, damping: 38 }} />}
          </button>
        ))}
        {pluginTabs.map((t) => (
          <button key={t.id} className="plugin-tab" data-plugin-tab={t.id} aria-current={t.current ? "page" : undefined} onClick={t.open} title={`${t.name} (plugin)`}>
            {t.title}
            {t.current && <motion.span layoutId="nav-underline" className="underline" transition={{ type: "spring", stiffness: 480, damping: 38 }} />}
          </button>
        ))}
      </nav>
      <div className="top-actions">
        {(inWeb || inApp) && (
          <button className="kbd-hint report-btn" onClick={() => (unreadTickets ? useReport.getState().showMine() : useReport.getState().show())}
            title={unreadTickets ? "Rove replied to your report" : "Report a problem"} aria-label={unreadTickets ? "Rove replied to your report" : "Report a problem"}>
            <Icon name="upload" size={14} /> <span className="kbd-text">report</span>{unreadTickets > 0 && <i className="tk-dot" />}
          </button>
        )}
        <ClipboardHistory />
        <button className="kbd-hint palette-btn" data-tour="palette-hint" onClick={() => setPalette(true)} title="Command menu" aria-label="Command menu">
          <Icon name="search" size={15} className="kbd-icon" /><span className="kbd-text">⌘K</span>
        </button>
        {running.length > 0 ? (
          <button className="topbar-cta danger" onClick={stopAll} aria-label="Stop all clients">
            <Icon name="stop" size={13} /> <span className="cta-text">stop all</span>
          </button>
        ) : (
          <button className="topbar-cta" onClick={() => go("play")} aria-label="Launch">
            <span className="cta-text">launch</span> <Icon name="arrowUpRight" size={13} />
          </button>
        )}
      </div>
    </header>
    <MobileDock menuOpen={menu} onMenu={() => setMenu((m) => !m)} />
    <MenuSheet open={menu} onClose={() => setMenu(false)} />
    </>
  );
}

/** Phones and tablets: the main pages in a capsule at the bottom, the rest behind "more". */
function MobileDock({ menuOpen, onMenu }: { menuOpen: boolean; onMenu: () => void }) {
  const page = useStore((s) => s.page);
  const go = useStore((s) => s.go);
  const inDock = DOCK.some((d) => d.page === page);
  return (
    <nav className="dock" aria-label="Pages">
      <div className="dock-in">
        {DOCK.map((d) => {
          const n = NAV.find((x) => x.page === d.page)!;
          const on = page === n.page && !menuOpen;
          return (
            <button key={n.page} className={`dock-item ${d.wide ? "wide" : ""}`} data-tour={`nav-${n.page}`} aria-current={page === n.page ? "page" : undefined} onClick={() => go(n.page)}>
              {on && <motion.span layoutId="dock-pill" className="dock-pill" transition={{ type: "spring", stiffness: 520, damping: 42 }} />}
              {n.page === "ai" ? <DotMatrix pattern={on ? "thinking" : "idle"} tone={on ? "accent" : "dim"} size={16} /> : <Icon name={n.icon} size={18} />}
              <span>{n.label}</span>
            </button>
          );
        })}
        <button className="dock-item" data-tour="nav-more" aria-expanded={menuOpen} aria-controls="app-menu" aria-current={!inDock && !menuOpen ? "page" : undefined} onClick={onMenu}>
          {(menuOpen || !inDock) && <motion.span layoutId="dock-pill" className="dock-pill" transition={{ type: "spring", stiffness: 520, damping: 42 }} />}
          <span className="dock-more" aria-hidden><i /><i /><i /><i /></span>
          <span>{menuOpen ? "close" : inDock ? "more" : NAV.find((n) => n.page === page)?.label.split(" ")[0] ?? "more"}</span>
        </button>
      </div>
    </nav>
  );
}

/** Every page, in a sheet that slides up from the dock. Swipe it down or tap outside to close. */
function MenuSheet({ open, onClose }: { open: boolean; onClose: () => void }) {
  const page = useStore((s) => s.page);
  const go = useStore((s) => s.go);
  const setPalette = useStore((s) => s.setPalette);
  const instances = useStore((s) => s.instances);
  const stopAll = useStore((s) => s.stopAll);
  const running = instances.filter(live);
  const pluginTabs = usePluginTabs();
  const sheet = useRef<HTMLDivElement>(null);
  const drag = useRef<{ y: number; dy: number } | null>(null);
  useEffect(() => {
    if (!open) return;
    const esc = (e: KeyboardEvent) => e.key === "Escape" && onClose();
    window.addEventListener("keydown", esc);
    return () => window.removeEventListener("keydown", esc);
  }, [open, onClose]);
  // Closing it whenever the page changes keeps the tour (and links) simple.
  useEffect(() => { onClose(); }, [page]); // eslint-disable-line react-hooks/exhaustive-deps
  const pick = (p: Page) => { go(p); onClose(); };
  const down = (e: React.PointerEvent) => {
    if (e.pointerType === "mouse") return;
    drag.current = { y: e.clientY, dy: 0 };
  };
  const move = (e: React.PointerEvent) => {
    const d = drag.current;
    if (!d || !sheet.current) return;
    d.dy = Math.max(0, e.clientY - d.y);
    sheet.current.style.transform = d.dy ? `translateY(${d.dy}px)` : "";
  };
  const up = () => {
    const d = drag.current;
    drag.current = null;
    if (!sheet.current) return;
    sheet.current.style.transform = "";
    if (d && d.dy > 80) onClose();
  };
  return (
    <AnimatePresence>
      {open && (
        <>
          <motion.div key="scrim" className="sheet-scrim" onClick={onClose} initial={{ opacity: 0 }} animate={{ opacity: 1 }} exit={{ opacity: 0 }} transition={{ duration: 0.2 }} aria-hidden />
          <motion.div key="sheet" id="app-menu" className="sheet" role="dialog" aria-modal="true" aria-label="Menu"
            initial={{ y: 40, opacity: 0 }} animate={{ y: 0, opacity: 1 }} exit={{ y: 30, opacity: 0, transition: { duration: 0.16 } }} transition={{ type: "spring", stiffness: 460, damping: 40 }}>
            <div ref={sheet} className="sheet-in" onPointerDown={down} onPointerMove={move} onPointerUp={up} onPointerCancel={up}>
              <div className="sheet-grip" aria-hidden />
              <div className="sheet-grid">
                {NAV.map((n) => (
                  <button key={n.page} className="sheet-link" data-tour={`nav-${n.page}`} aria-current={page === n.page ? "page" : undefined} onClick={() => pick(n.page)}>
                    <span className="sheet-icon">{n.page === "ai" ? <DotMatrix pattern="idle" size={16} /> : <Icon name={n.icon} size={17} />}</span>
                    <span className="sheet-text"><b>{n.label}</b><small>{n.hint}</small></span>
                  </button>
                ))}
                {pluginTabs.map((t) => (
                  <button key={t.id} className="sheet-link" aria-current={t.current ? "page" : undefined} onClick={() => { t.open(); onClose(); }}>
                    <span className="sheet-icon"><Icon name="puzzle" size={17} /></span>
                    <span className="sheet-text"><b>{t.title}</b><small>{t.name} · plugin</small></span>
                  </button>
                ))}
              </div>
              <div className="sheet-actions">
                <button className="btn" onClick={() => { onClose(); setPalette(true); }}><Icon name="search" size={15} /> command menu</button>
                {running.length > 0 ? (
                  <button className="btn danger" onClick={() => { onClose(); void stopAll(); }}><Icon name="stop" size={13} /> stop all {running.length}</button>
                ) : (
                  <button className="btn primary" onClick={() => pick("play")}><Icon name="play" size={13} /> launch</button>
                )}
              </div>
            </div>
          </motion.div>
        </>
      )}
    </AnimatePresence>
  );
}

function ago(at: number): string {
  const s = Math.max(0, Math.round((Date.now() - at) / 1000));
  if (s < 60) return `${s}s ago`;
  if (s < 3600) return `${Math.floor(s / 60)}m ago`;
  if (s < 86400) return `${Math.floor(s / 3600)}h ago`;
  return new Date(at).toLocaleDateString();
}

/** Everything scripts copied with setclipboard, newest first, to copy again. */
function ClipboardHistory() {
  const clips = useStore((s) => s.clips);
  const clear = useStore((s) => s.clearClips);
  const toast = useStore((s) => s.toast);
  const [open, setOpen] = useState(false);
  const [seen, setSeen] = useState(clips[0]?.at ?? 0);
  const ref = useRef<HTMLDivElement>(null);
  const unseen = clips.filter((c) => c.at > seen).length;
  useEffect(() => {
    if (!open) return;
    setSeen(clips[0]?.at ?? 0);
    const close = (e: MouseEvent) => { if (!ref.current?.contains(e.target as Node)) setOpen(false); };
    const esc = (e: KeyboardEvent) => e.key === "Escape" && setOpen(false);
    window.addEventListener("mousedown", close);
    window.addEventListener("keydown", esc);
    return () => { window.removeEventListener("mousedown", close); window.removeEventListener("keydown", esc); };
  }, [open, clips]);
  const copy = (text: string) =>
    navigator.clipboard.writeText(text).then(() => toast("ok", "Copied to your clipboard"), () => toast("error", "Your browser blocked the copy"));
  return (
    <div className="clips-wrap" ref={ref}>
      <button className="kbd-hint clips-btn" onClick={() => setOpen((o) => !o)} title="Clipboard history" aria-label="Clipboard history">
        <Icon name="copy" size={14} />
        {unseen > 0 && <span className="clips-badge">{unseen > 9 ? "9+" : unseen}</span>}
      </button>
      <AnimatePresence>
        {open && (
          <motion.div className="island-panel clips-panel" initial={{ opacity: 0, y: -6, scale: 0.98 }} animate={{ opacity: 1, y: 0, scale: 1 }}
            exit={{ opacity: 0, y: -6, scale: 0.98 }} transition={{ duration: 0.18 }}>
            <div className="row" style={{ padding: "6px 8px 8px", justifyContent: "space-between" }}>
              <span className="label">clipboard history</span>
              {clips.length > 0 && <button className="btn sm ghost" onClick={clear}><Icon name="trash" size={12} /> clear</button>}
            </div>
            {clips.length === 0 ? (
              <div className="faint" style={{ padding: "10px 8px 14px", fontSize: 13 }}>Nothing yet. Text your scripts copy with setclipboard shows up here.</div>
            ) : (
              <div className="clips-list">
                {clips.map((c) => (
                  <div key={`${c.at}-${c.client}`} className="clip-row">
                    <div style={{ minWidth: 0 }}>
                      <div className="clip-text mono">{c.text || <span className="faint">(empty)</span>}</div>
                      <div className="meta">client {c.client} · {ago(c.at)} · {c.text.length} chars</div>
                    </div>
                    <button className="iconbtn" title="Copy" aria-label="Copy" onClick={() => copy(c.text)}><Icon name="copy" size={13} /></button>
                  </div>
                ))}
              </div>
            )}
          </motion.div>
        )}
      </AnimatePresence>
    </div>
  );
}

function Island() {
  const instances = useStore((s) => s.instances);
  const batch = useStore((s) => s.batch);
  const accounts = useStore((s) => s.accounts);
  const avatars = useStore((s) => s.avatars);
  const go = useStore((s) => s.go);
  const [open, setOpen] = useState(false);
  const timer = useRef<number | undefined>(undefined);
  const running = instances.filter(live);
  const total = running.reduce((sum, i) => sum + i.rss, 0);
  const inGame = running.filter((i) => i.status === "in game" || i.status === "sandbox").length;
  useEffect(() => () => window.clearTimeout(timer.current), []);
  const enter = () => {
    window.clearTimeout(timer.current);
    if (running.length) setOpen(true);
  };
  const leave = () => {
    timer.current = window.setTimeout(() => setOpen(false), 180);
  };
  return (
    <div className="island-wrap" data-tour="island" onMouseEnter={enter} onMouseLeave={leave}>
      <motion.div layout className="island" transition={{ type: "spring", stiffness: 420, damping: 36 }} onClick={() => go("home")} role="button">
        <AnimatePresence mode="popLayout" initial={false}>
          {batch && !batch.done ? (
            <motion.span key="batch" className="island-batch" initial={{ opacity: 0, y: 6 }} animate={{ opacity: 1, y: 0 }} exit={{ opacity: 0, y: -6 }}>
              <DotMatrix pattern="replicating" size={18} progress={batch.launched / Math.max(1, batch.total)} />
              <span className="row" style={{ gap: 6 }}>
                <Shimmer>launching</Shimmer>
                <span><b>{batch.launched}</b>/{batch.total}</span>
              </span>
              {batch.current && <span className="faint ellipsis" style={{ maxWidth: 110 }}>{batch.current}</span>}
              <button
                className="island-stop"
                title="Stop launching the rest (clients already launched keep running)"
                onClick={(e) => {
                  e.stopPropagation();
                  void call("batch_cancel", { id: batch.id });
                }}
              >
                stop
              </button>
            </motion.span>
          ) : running.length ? (
            <motion.span key="live" className="row" style={{ gap: 10 }} initial={{ opacity: 0, y: 6 }} animate={{ opacity: 1, y: 0 }} exit={{ opacity: 0, y: -6 }}>
              <DotMatrix pattern={inGame ? "joined" : "thinking"} tone={inGame ? "ok" : "accent"} size={18} />
              <span>
                <b>{running.length}</b> {running.length === 1 ? "client" : "clients"}
              </span>
              <span className="sep" />
              <span className="island-mem">
                <b className="num">{mb(total)}</b> MB
              </span>
            </motion.span>
          ) : (
            <motion.span key="idle" className="row" style={{ gap: 9 }} initial={{ opacity: 0, y: 6 }} animate={{ opacity: 1, y: 0 }} exit={{ opacity: 0, y: -6 }}>
              <DotMatrix pattern="idle" size={18} />
              <span>no clients running</span>
            </motion.span>
          )}
        </AnimatePresence>
      </motion.div>
      <AnimatePresence>
        {open && running.length > 0 && (
          <motion.div className="island-panel" initial={{ opacity: 0, y: -6, scale: 0.98 }} animate={{ opacity: 1, y: 0, scale: 1 }} exit={{ opacity: 0, y: -6, scale: 0.98 }}
            transition={{ duration: 0.18 }}>
            <div className="row" style={{ padding: "6px 8px 8px", justifyContent: "space-between" }}>
              <span className="label">running</span>
              <span className="label">{bytes(total)}</span>
            </div>
            {running.slice(0, 8).map((i) => {
              const acc = accounts.find((a) => a.id === i.account_id);
              return (
                <div key={i.id} className="island-row">
                  <Avatar src={acc ? avatars[acc.user_id] : null} name={i.sandbox ? "sb" : accountLabel(acc) || i.label} size={26} />
                  <div style={{ minWidth: 0 }}>
                    <div className="name">{i.sandbox ? "Local sandbox" : i.display_name ?? i.label}</div>
                    <div className="meta">{i.game_name ?? (i.place_id ? `place ${i.place_id}` : "")}</div>
                  </div>
                  <div className="row" style={{ gap: 8 }}>
                    <span className="mono faint" style={{ fontSize: 11.5 }}>{mb(i.rss)} MB</span>
                    <StatusDot status={i.status} />
                  </div>
                </div>
              );
            })}
          </motion.div>
        )}
      </AnimatePresence>
    </div>
  );
}
