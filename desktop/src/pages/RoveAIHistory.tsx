// Rove AI's history and memory: a "History" button for the Rove AI header
// that opens a drawer with two panels. Chats lists the conversations saved on
// this device (newest first); one click reopens a chat to read or continue
// it, and each can be deleted. Memory lists the notes Rove AI keeps about the
// user across chats, with delete, and lets the user add one by hand. Both are
// stored in this device's localStorage per Roblox account (wizard-ai/history.ts
// and wizard-ai/memory.ts); notes travel only inside Rove AI's own requests.
import { AnimatePresence, motion } from "motion/react";
import { useEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { DotMatrix } from "../components/DotMatrix";
import { Icon } from "../components/Icon";
import { ago } from "../lib/format";
import { useStore } from "../lib/store";
import { useWizard } from "../wizard-ai/agent";
import { listChats, MAX_CHATS, useHistory } from "../wizard-ai/history";
import { useDiscord } from "../lib/discord";
import { currentUserId, MAX_FACT_CHARS, MAX_FACTS, useMemory } from "../wizard-ai/memory";

type Tab = "chats" | "memory";

export function RoveAIHistory() {
  const [open, setOpen] = useState(false);
  const [tab, setTab] = useState<Tab>("chats");
  const trigger = useRef<HTMLButtonElement>(null);
  const close = () => { setOpen(false); trigger.current?.focus(); };
  return (
    <>
      <button ref={trigger} type="button" className="ai-btn aih-trigger" onClick={() => setOpen(true)} aria-haspopup="dialog" aria-expanded={open}>
        <Icon name="clock" size={14} /> History
      </button>
      {createPortal(
        <AnimatePresence>
          {open && <Drawer key="drawer" tab={tab} setTab={setTab} onClose={close} />}
        </AnimatePresence>,
        document.body,
      )}
    </>
  );
}

function Drawer({ tab, setTab, onClose }: { tab: Tab; setTab: (t: Tab) => void; onClose: () => void }) {
  const panel = useRef<HTMLDivElement>(null);
  const accounts = useStore((s) => s.accounts);
  const discordId = useDiscord((d) => d.user?.id ?? "");
  const uid = useMemo(() => currentUserId(), [accounts, discordId]); // eslint-disable-line react-hooks/exhaustive-deps
  const version = useHistory((s) => s.version);
  const chats = useMemo(() => listChats(uid), [uid, version]);
  const facts = useMemory((s) => s.facts);
  useEffect(() => { useMemory.getState().sync(); }, [uid]);
  useEffect(() => {
    panel.current?.focus();
    const onKey = (e: KeyboardEvent) => { if (e.key === "Escape") { e.stopPropagation(); onClose(); } };
    addEventListener("keydown", onKey, true);
    return () => removeEventListener("keydown", onKey, true);
  }, []); // eslint-disable-line react-hooks/exhaustive-deps

  return (
    <div className="aih-layer">
      <motion.div className="aih-scrim" onClick={onClose} initial={{ opacity: 0 }} animate={{ opacity: 1 }} exit={{ opacity: 0 }} transition={{ duration: 0.18 }} />
      <motion.div
        ref={panel} className="aih-drawer" role="dialog" aria-modal="true" aria-label="Rove AI history and memory" tabIndex={-1}
        initial={{ x: 32, opacity: 0 }} animate={{ x: 0, opacity: 1 }} exit={{ x: 32, opacity: 0 }} transition={{ duration: 0.24, ease: [0.16, 1, 0.3, 1] }}
      >
        <header className="aih-head">
          <span className="aih-cap">
            <DotMatrix pattern={tab === "chats" ? "clock" : "pin"} size={16} />
            <span>{tab === "chats" ? "History" : "Memory"}</span>
          </span>
          <button type="button" className="aih-icon" onClick={onClose} aria-label="Close"><Icon name="x" size={14} /></button>
        </header>
        <div className="aih-tabs" role="tablist" aria-label="History or memory">
          <button type="button" role="tab" aria-selected={tab === "chats"} onClick={() => setTab("chats")}>
            Chats <span className="aih-count">{chats.length}</span>
          </button>
          <button type="button" role="tab" aria-selected={tab === "memory"} onClick={() => setTab("memory")}>
            Memory <span className="aih-count">{facts.length}</span>
          </button>
        </div>
        {uid == null ? (
          <Empty pattern="idle" title="Add a Roblox account first" text="Chats and memory are kept per Roblox account on this device." />
        ) : tab === "chats" ? <Chats chats={chats} onOpened={onClose} /> : <Memory />}
      </motion.div>
    </div>
  );
}

function Empty({ pattern, title, text }: { pattern: string; title: string; text: string }) {
  return (
    <div className="aih-empty">
      <span className="aih-empty-mark"><DotMatrix pattern={pattern} size={28} /></span>
      <b>{title}</b>
      <p>{text}</p>
    </div>
  );
}

function Chats({ chats, onOpened }: { chats: ReturnType<typeof listChats>; onOpened: () => void }) {
  const current = useWizard((s) => s.chatId);
  const busy = useWizard((s) => s.busy);
  const [confirm, setConfirm] = useState<string | null>(null);
  const [failed, setFailed] = useState<string | null>(null);
  useEffect(() => {
    if (!confirm) return;
    const t = setTimeout(() => setConfirm(null), 3500);
    return () => clearTimeout(t);
  }, [confirm]);
  const open = (id: string) => {
    if (id === current) return onOpened();
    if (useWizard.getState().openChat(id)) onOpened();
    else setFailed(id);
  };
  if (!chats.length) return <Empty pattern="clock" title="No saved chats yet" text="Every conversation with Rove AI is saved here as you go, so you can reopen it later and carry on." />;
  return (
    <>
      <ul className="aih-list" aria-label="Saved chats">
        {chats.map((c) => (
          <li key={c.id} className={`aih-chat ${c.id === current ? "current" : ""}`}>
            <button type="button" className="aih-chat-open" onClick={() => open(c.id)} title={c.id === current ? "This chat is open" : busy ? "Opens this chat and stops the current task" : "Reopen this chat"}>
              <span className="aih-chat-title ellipsis">{c.title}</span>
              <span className="aih-chat-meta">
                {c.id === current && <em>open</em>}
                <span>{ago(c.updated)}</span>
                {c.steps > 0 && <span>· {c.steps} skill{c.steps === 1 ? "" : "s"}</span>}
                {failed === c.id && <span className="aih-bad">· couldn't be read</span>}
              </span>
            </button>
            {confirm === c.id ? (
              <button type="button" className="aih-del sure" onClick={() => { setConfirm(null); useWizard.getState().deleteChat(c.id); }} aria-label={`Delete “${c.title}” for good`}>Delete</button>
            ) : (
              <button type="button" className="aih-icon" onClick={() => setConfirm(c.id)} aria-label={`Delete “${c.title}”`} title="Delete"><Icon name="trash" size={13} /></button>
            )}
          </li>
        ))}
      </ul>
      <p className="aih-fine">The last {MAX_CHATS} chats are kept on this device. Long results are shortened when a chat is saved.</p>
    </>
  );
}

function Memory() {
  const facts = useMemory((s) => s.facts);
  const [text, setText] = useState("");
  const [error, setError] = useState<string | null>(null);
  const add = () => {
    if (!text.trim()) return;
    try {
      useMemory.getState().add(text);
      setText("");
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };
  return (
    <>
      {facts.length === 0 ? (
        <Empty pattern="pin" title="Nothing remembered yet" text="Tell Rove AI “remember that my main account is Orbit”, or add a note below. It reads these notes in every chat." />
      ) : (
        <ul className="aih-list" aria-label="Remembered notes">
          {facts.map((f) => (
            <li key={f.id} className="aih-fact">
              <span className="aih-fact-id mono">{f.id}</span>
              <span className="aih-fact-text selectable">{f.text}</span>
              <button type="button" className="aih-icon" onClick={() => useMemory.getState().remove(f.id)} aria-label={`Forget “${f.text}”`} title="Forget"><Icon name="x" size={12} /></button>
            </li>
          ))}
        </ul>
      )}
      <form className="aih-add" onSubmit={(e) => { e.preventDefault(); add(); }}>
        <input value={text} onChange={(e) => { setText(e.target.value); setError(null); }} maxLength={MAX_FACT_CHARS} placeholder="Add a note for Rove AI" aria-label="New note" disabled={facts.length >= MAX_FACTS} />
        <button type="submit" className="ai-btn sm" disabled={!text.trim()}>Add</button>
      </form>
      {error && <p className="aih-error" role="alert">{error}</p>}
      <p className="aih-fine">{facts.length} of {MAX_FACTS} notes. They stay on this device and are sent only to Rove AI with your questions, marked as your notes. Never put passwords or cookies here.</p>
    </>
  );
}
