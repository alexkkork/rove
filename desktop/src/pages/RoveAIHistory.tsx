// Rove AI's history and memory: a "History" button for the Rove AI header
// that opens a drawer with three panels. Chats lists the conversations saved on
// this device (newest first); one click reopens a chat to read or continue
// it, and each can be deleted. Memory lists the notes Rove AI keeps about the
// user across chats, with delete, and lets the user add one by hand. Both are
// stored in this device's localStorage per Roblox account (wizard-ai/history.ts
// and wizard-ai/memory.ts); notes travel only inside Rove AI's own requests.
// Learned lists the lessons Rove AI wrote after tasks (kept on rove.wtf per
// Discord account, wizard-ai/learn.ts) and the community notes it uses, with
// edit, turn off and delete, and the switch that stops it learning.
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
import { canRate, useLearned, type CommunityLesson, type Lesson } from "../wizard-ai/learn";
import "../styles/ai-learn.css";

type Tab = "chats" | "memory" | "learned";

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
  const learnedCount = useLearned((s) => s.lessons.length);
  useEffect(() => { useMemory.getState().sync(); }, [uid]);
  useEffect(() => { void useLearned.getState().refresh(); }, [uid, discordId]);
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
            <DotMatrix pattern={tab === "chats" ? "clock" : tab === "learned" ? "star" : "pin"} size={16} />
            <span>{tab === "chats" ? "History" : tab === "learned" ? "Learned" : "Memory"}</span>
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
          <button type="button" role="tab" aria-selected={tab === "learned"} onClick={() => setTab("learned")}>
            Learned <span className="aih-count">{learnedCount}</span>
          </button>
        </div>
        {tab === "learned" ? (
          canRate() ? <Learned /> : <Empty pattern="star" title="Sign in with Discord" text="Rove AI keeps what it learns with your Discord account, so it follows you to every device and to the Discord bot." />
        ) : uid == null ? (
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

type Row = { kind: "you"; l: Lesson } | { kind: "community"; l: CommunityLesson };
type Filter = "all" | "you" | "community";

/** What Rove AI learned: its own lessons for this person and the community notes it uses, by game. */
function Learned() {
  const s = useLearned();
  const [filter, setFilter] = useState<Filter>("all");
  const [sure, setSure] = useState(false);
  useEffect(() => {
    if (!sure) return;
    const t = setTimeout(() => setSure(false), 3500);
    return () => clearTimeout(t);
  }, [sure]);
  const groups = useMemo(() => {
    const rows: Row[] = [
      ...(filter !== "community" ? s.lessons.map((l) => ({ kind: "you" as const, l })) : []),
      ...(filter !== "you" ? s.community.map((l) => ({ kind: "community" as const, l })) : []),
    ];
    const by = new Map<string, { title: string; rows: Row[] }>();
    for (const r of rows) {
      const k = r.l.scope === "game" ? `g${r.l.placeId}` : "general";
      const title = r.l.scope === "game" ? r.l.game || `Place ${r.l.placeId}` : "General";
      by.set(k, { title, rows: [...(by.get(k)?.rows ?? []), r] });
    }
    return [...by.entries()].sort(([a, x], [b, y]) => (a === "general" ? -1 : b === "general" ? 1 : x.title.localeCompare(y.title))).map(([k, g]) => ({ key: k, ...g }));
  }, [s.lessons, s.community, filter]);
  const counts: Record<Filter, number> = { all: s.lessons.length + s.community.length, you: s.lessons.length, community: s.community.length };

  return (
    <>
      <label className="ail-switch">
        <span>
          <b>Let Rove AI learn from my chats</b>
          <small>After a task it writes a few short notes and reads the right ones back later. With this on, notes several people learned can also become community notes.</small>
        </span>
        <input type="checkbox" role="switch" checked={s.learn} onChange={(e) => void s.setLearn(e.target.checked)} />
        <i aria-hidden="true" />
      </label>
      <p className="ail-honest">These are notes, not training: the AI model itself never changes. Rove AI reads the notes that fit your question as hints, and you can edit, turn off or delete any of them.</p>
      <div className="ail-filter" role="radiogroup" aria-label="Show">
        {(["all", "you", "community"] as Filter[]).map((f) => (
          <button key={f} type="button" role="radio" aria-checked={filter === f} onClick={() => setFilter(f)}>
            {f === "all" ? "All" : f === "you" ? "From you" : "Community"} <span className="aih-count">{counts[f]}</span>
          </button>
        ))}
      </div>
      {s.error && <p className="aih-error" role="alert">{s.error}</p>}
      {!s.loaded ? (
        <div className="aih-empty"><span className="aih-empty-mark"><DotMatrix pattern="searching" size={28} /></span><p>Loading what Rove AI learned…</p></div>
      ) : !groups.length ? (
        <Empty pattern="star" title={filter === "community" ? "No community notes here yet" : "Nothing learned yet"}
          text={filter === "community" ? "When several people's chats learn the same thing about a game, it shows up here for everyone." : "After a task with a few steps, Rove AI notes what worked. You can also say “remember how you did that”."} />
      ) : (
        <div className="ail-scroll">
          {groups.map((g) => (
            <section key={g.key} className="ail-group" aria-label={g.title}>
              <h4>{g.title}</h4>
              <ul className="ail-list">
                {g.rows.map((r) => (r.kind === "you" ? <MineRow key={r.l.id} l={r.l} /> : <CommunityRow key={r.l.id} l={r.l} />))}
              </ul>
            </section>
          ))}
        </div>
      )}
      <div className="ail-foot">
        <p className="aih-fine">Kept on rove.wtf with your Discord account, so the Discord bot uses them too. Never secrets: notes with cookies, passwords or private server links are refused.</p>
        {s.lessons.length > 0 && (sure
          ? <button type="button" className="aih-del sure" onClick={() => { setSure(false); void s.clear(); }}>Delete all {s.lessons.length}</button>
          : <button type="button" className="ail-clear" onClick={() => setSure(true)}>Delete all</button>)}
      </div>
    </>
  );
}

const plural = (n: number, w: string) => `${n} ${w}${n === 1 ? "" : "s"}`;
const num = (n: number) => String(Math.round(n * 10) / 10);

function MineRow({ l }: { l: Lesson }) {
  const s = useLearned();
  const [edit, setEdit] = useState<string | null>(null);
  const [sure, setSure] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    if (!sure) return;
    const t = setTimeout(() => setSure(false), 3500);
    return () => clearTimeout(t);
  }, [sure]);
  const save = async () => {
    if (edit == null) return;
    try { await s.edit(l.id, edit); setEdit(null); setError(null); } catch (e) { setError(e instanceof Error ? e.message : String(e)); }
  };
  const meta = [
    l.uses ? `used ${l.uses}×` : "not used yet",
    l.wins || l.losses ? `worked ${num(l.wins)} · didn't ${num(l.losses)}` : "",
    l.kind === "pitfall" ? "pitfall" : "",
    l.source === "user" ? "edited by you" : "",
    l.lastUsed ? `last ${ago(Date.parse(l.lastUsed))}` : "",
  ].filter(Boolean);
  return (
    <li className={`ail-row ${l.off ? "off" : ""} ${l.retired ? "retired" : ""}`}>
      <div className="ail-row-top">
        <span className="ail-src you">learned from you</span>
        {l.retired && <span className="ail-badge bad" title="It kept not working, so Rove AI stopped using it. Turn it on to try it again.">retired</span>}
        {l.off && !l.retired && <span className="ail-badge">off</span>}
      </div>
      {edit == null ? <p className="ail-text selectable">{l.text}</p> : (
        <form className="ail-edit" onSubmit={(e) => { e.preventDefault(); void save(); }}>
          <textarea value={edit} maxLength={240} rows={3} onChange={(e) => setEdit(e.target.value)} aria-label="Lesson text" autoFocus
            onKeyDown={(e) => { if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); void save(); } if (e.key === "Escape") { e.stopPropagation(); setEdit(null); } }} />
          <div><button type="button" className="ail-btn" onClick={() => setEdit(null)}>Cancel</button><button type="submit" className="ail-btn primary" disabled={edit.trim().length < 10}>Save</button></div>
        </form>
      )}
      {error && <p className="aih-error" role="alert">{error}</p>}
      <div className="ail-row-foot">
        <span className="ail-meta">{meta.join(" · ")}</span>
        {edit == null && (
          <span className="ail-acts">
            <button type="button" onClick={() => setEdit(l.text)} aria-label={`Edit “${l.text}”`} title="Edit"><Icon name="edit" size={12} /></button>
            <button type="button" onClick={() => void s.toggle(l.id, !(l.off || l.retired))} aria-pressed={!(l.off || l.retired)} title={l.off || l.retired ? "Turn on" : "Turn off"}>{l.off || l.retired ? "Turn on" : "Turn off"}</button>
            {sure
              ? <button type="button" className="aih-del sure" onClick={() => void s.remove(l.id)}>Delete</button>
              : <button type="button" onClick={() => setSure(true)} aria-label={`Delete “${l.text}”`} title="Delete"><Icon name="trash" size={12} /></button>}
          </span>
        )}
      </div>
    </li>
  );
}

function CommunityRow({ l }: { l: CommunityLesson }) {
  const s = useLearned();
  const meta = [
    `learned by ${plural(l.people || 2, "person").replace("persons", "people")}`,
    l.wins || l.losses ? `worked ${num(l.wins)} · didn't ${num(l.losses)}` : "",
    l.pinned ? "pinned by Rove" : "",
  ].filter(Boolean);
  return (
    <li className={`ail-row community ${l.muted ? "off" : ""} ${l.retired ? "retired" : ""}`}>
      <div className="ail-row-top">
        <span className="ail-src community" title="Several people's chats learned this independently; it was filtered and is shown to everyone as a hint.">learned from the community</span>
        {l.retired && <span className="ail-badge bad">retired</span>}
        {l.muted && <span className="ail-badge">hidden for you</span>}
      </div>
      <p className="ail-text selectable">{l.text}</p>
      <div className="ail-row-foot">
        <span className="ail-meta">{meta.join(" · ")}</span>
        <span className="ail-acts">
          <button type="button" onClick={() => void s.toggle(l.id, !l.muted)} aria-pressed={!l.muted} title={l.muted ? "Use it again in your chats" : "Don't use it in your chats"}>{l.muted ? "Show to Rove AI" : "Hide for me"}</button>
        </span>
      </div>
    </li>
  );
}
