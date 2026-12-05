import { AnimatePresence, motion } from "motion/react";
import { useEffect, useRef, useState } from "react";
import mark from "../assets/mark.svg";
import { bytes, mb } from "../lib/format";
import { accountLabel, live, useStore } from "../lib/store";
import type { Page } from "../lib/types";
import { Avatar, StatusDot } from "./Controls";
import { DotMatrix, Shimmer } from "./DotMatrix";
import { Icon } from "./Icon";
import { useWizard } from "../wizard-ai/agent";
import { call, inApp, inWeb } from "../lib/ipc";
import { useReport, useTickets } from "../lib/report";
import { WizardSprite } from "../tour/Wizard";

export const NAV: { page: Page; label: string; key: string }[] = [
  { page: "home", label: "home", key: "1" },
  { page: "accounts", label: "accounts", key: "2" },
  { page: "play", label: "play", key: "3" },
  { page: "servers", label: "servers", key: "4" },
  { page: "execute", label: "execute", key: "5" },
  { page: "files", label: "files", key: "8" },
  { page: "monitor", label: "monitor", key: "6" },
  { page: "uipreview", label: "ui preview", key: "9" },
  { page: "settings", label: "settings", key: "7" },
];

export function TopBar() {
  const page = useStore((s) => s.page);
  const go = useStore((s) => s.go);
  const instances = useStore((s) => s.instances);
  const stopAll = useStore((s) => s.stopAll);
  const setPalette = useStore((s) => s.setPalette);
  const running = instances.filter(live);
  const unreadTickets = useTickets((s) => s.unread.length);
  return (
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
      </nav>
      <div className="top-actions">
        <button className="wizard-btn" data-tour="wizard" onClick={() => useWizard.getState().setOpen(true)} title="Ask the wizard" aria-label="Ask the wizard">
          <WizardSprite pose="idle" scale={0.5} />
        </button>
        {(inWeb || inApp) && (
          <button className="kbd-hint" onClick={() => (unreadTickets ? useReport.getState().showMine() : useReport.getState().show())}
            title={unreadTickets ? "Rove replied to your report" : "Report a problem"} aria-label={unreadTickets ? "Rove replied to your report" : "Report a problem"}>
            <Icon name="upload" size={14} /> report{unreadTickets > 0 && <i className="tk-dot" />}
          </button>
        )}
        <ClipboardHistory />
        <button className="kbd-hint" data-tour="palette-hint" onClick={() => setPalette(true)} title="Command menu">
          ⌘K
        </button>
        {running.length > 0 ? (
          <button className="topbar-cta danger" onClick={stopAll}>
            <Icon name="stop" size={13} /> stop all
          </button>
        ) : (
          <button className="topbar-cta" onClick={() => go("play")}>
            launch <Icon name="arrowUpRight" size={13} />
          </button>
        )}
      </div>
    </header>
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
