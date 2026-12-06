import { CodeBlock } from "../components/CodeBlock";
import { AnimatePresence, motion } from "motion/react";
import { useEffect, useMemo, useRef, useState } from "react";
import { DotMatrix, MatrixPill } from "../components/DotMatrix";
import { Icon } from "../components/Icon";
import { WizardSprite, parseRich, type Pose } from "../tour/Wizard";
import { MODES, useWizard, type Item } from "./agent";
import type { ToolInfo } from "./tools";
import "../styles/wizard-ai.css";

const STARTERS = [
  "Join Greenville with my main account",
  "What's running right now?",
  "Make every client jump",
  "Find a quiet Brookhaven server and join it",
  "Turn physics off for new clients",
  "Show my saved scripts",
];
const FRIENDLY: Record<string, string> = {
  list_accounts: "List accounts", list_clients: "List clients", search_games: "Search games", game_details: "Game details", list_servers: "Browse servers",
  read_logs: "Read console", list_scripts: "List scripts", read_script: "Read a script", get_settings: "Read settings", open_page: "Open a page",
  join_game: "Join a game", run_script: "Run a script", leave_clients: "Leave clients", save_script: "Save a script", change_settings: "Change settings",
  leave_all: "Leave everything", remove_accounts: "Remove accounts", delete_script: "Delete a script",
  packet_log: "Capture packets", spy_remotes: "Spy on remotes", packet_stats: "Network stats", freeze_character: "Freeze character",
  block_traffic: "Block traffic", unblock_traffic: "Unblock traffic", fire_remote: "Fire a remote",
};
const RISK_LABEL = { read: "looks", act: "acts", danger: "risky" } as const;

function Rich({ text }: { text: string }) {
  // ``` fences become code blocks; everything else uses the wizard's inline markup.
  const parts = text.split(/```(?:[a-z]*)\n?([\s\S]*?)```/g);
  return (
    <>
      {parts.map((part, i) =>
        i % 2 ? (
          <CodeBlock key={i} code={part.trimEnd()} className="wz-code" />
        ) : (
          part.split(/\n{2,}/).filter((p) => p.trim()).map((para, j) => (
            <p key={`${i}-${j}`}>
              {parseRich(para).map((seg, k) =>
                seg.k === "b" ? <b key={k}>{seg.t}</b> : seg.k === "code" ? <code key={k}>{seg.t}</code> : seg.k === "kbd" ? <kbd key={k}>{seg.t}</kbd> : <span key={k}>{seg.t}</span>,
              )}
            </p>
          ))
        ),
      )}
    </>
  );
}

/** "12 s", "4 min 05 s", "1 h 02 min". */
export function elapsedText(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  if (s < 60) return `${s} s`;
  if (s < 3600) return `${Math.floor(s / 60)} min ${String(s % 60).padStart(2, "0")} s`;
  return `${Math.floor(s / 3600)} h ${String(Math.floor((s % 3600) / 60)).padStart(2, "0")} min`;
}

/** How long a running tool has been going, ticking once a second (shown after 3 s, or at once for wait_for). */
function Elapsed({ since, waiting }: { since: number; waiting: boolean }) {
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(t);
  }, []);
  const ms = now - since;
  if (!waiting && ms < 3000) return <>working</>;
  return <>{waiting ? "waiting" : "working"} {elapsedText(ms)}</>;
}

function ToolCard({ item }: { item: Extract<Item, { kind: "tool" }> }) {
  const decide = useWizard((s) => s.decide);
  const [open, setOpen] = useState(false);
  const icon = { waiting: "clock", approval: "shield", running: "bolt", done: "check", failed: "x", denied: "x" }[item.status] as any;
  return (
    <motion.div layout className={`wz-tool ${item.status} risk-${item.risk}`} initial={{ opacity: 0, y: 6, scale: 0.98 }} animate={{ opacity: 1, y: 0, scale: 1 }} transition={{ duration: 0.28, ease: [0.16, 1, 0.3, 1] }}>
      <button className="wz-tool-head" onClick={() => setOpen(!open)} aria-expanded={open}>
        <span className="wz-tool-icon">{item.status === "running" ? <DotMatrix pattern="searching" size={14} /> : <Icon name={icon} size={13} />}</span>
        <span className="wz-tool-label">{item.label}</span>
        <span className="wz-tool-state">{item.status === "approval" ? "needs your OK" : item.status === "denied" ? "skipped" : item.status === "failed" ? "failed" : item.status === "running" ? (item.started ? <Elapsed since={item.started} waiting={item.name === "wait_for"} /> : "working") : item.status === "done" ? (item.name === "wait_for" && item.started && item.ended ? `done after ${elapsedText(item.ended - item.started)}` : "done") : ""}</span>
        <Icon name={open ? "chevronDown" : "chevronRight"} size={12} />
      </button>
      {item.status === "approval" && (
        <div className="wz-approve">
          <span>{item.risk === "danger" ? "This one is risky. Allow it?" : "Allow this action?"}</span>
          <button className="btn sm" onClick={() => decide(item.id, false)}>Skip</button>
          <button className="btn sm primary" onClick={() => decide(item.id, true)} autoFocus>Allow</button>
        </div>
      )}
      <AnimatePresence initial={false}>
        {open && (
          <motion.div className="wz-tool-body" initial={{ height: 0, opacity: 0 }} animate={{ height: "auto", opacity: 1 }} exit={{ height: 0, opacity: 0 }}>
            <div className="wz-kv"><span>command</span><code>{item.name}</code></div>
            <pre>{JSON.stringify(item.input, null, 2)}</pre>
            {item.result && <><div className="wz-kv"><span>result</span></div><pre className={item.status === "failed" ? "err" : ""}>{item.result}</pre></>}
          </motion.div>
        )}
      </AnimatePresence>
    </motion.div>
  );
}

function Spellbook({ tools, onPick }: { tools: ToolInfo[]; onPick: (text: string) => void }) {
  const [q, setQ] = useState("");
  const groups = useMemo(() => {
    const shown = tools.filter((t) => !q || `${t.name} ${FRIENDLY[t.name] ?? ""} ${t.description} ${t.example}`.toLowerCase().includes(q.toLowerCase()));
    const by = new Map<string, ToolInfo[]>();
    for (const t of shown) by.set(t.group, [...(by.get(t.group) ?? []), t]);
    return [...by.entries()];
  }, [tools, q]);
  return (
    <aside className="wz-book">
      <div className="wz-book-head">
        <span className="label">spellbook</span>
        <span className="faint mono">{tools.length}</span>
      </div>
      <label className="wz-search"><Icon name="search" size={13} /><input value={q} onChange={(e) => setQ(e.target.value)} placeholder="search commands" /></label>
      <div className="wz-book-list">
        {groups.map(([group, list]) => (
          <section key={group}>
            <h4>{group}</h4>
            {list.map((t) => (
              <button key={t.name} className="wz-spell" onClick={() => onPick(t.example)} title={t.description}>
                <span className="wz-spell-top"><span>{FRIENDLY[t.name] ?? t.name}</span><span className={`wz-risk ${t.risk}`}>{RISK_LABEL[t.risk]}</span></span>
                <span className="wz-spell-ex">“{t.example}”</span>
              </button>
            ))}
          </section>
        ))}
        {!tools.length && <p className="faint wz-book-empty">Loading the spellbook…</p>}
      </div>
    </aside>
  );
}

export function WizardPanel() {
  const { open, setOpen, items, busy, send, stop, reset, mode, setMode, tools, enabled, perHour, noticeSeen, ackNotice } = useWizard();
  const [text, setText] = useState("");
  const input = useRef<HTMLTextAreaElement>(null);
  const feed = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!open) return;
    const t = window.setTimeout(() => input.current?.focus(), 120);
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        if (busy) stop();
        else setOpen(false);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => {
      window.clearTimeout(t);
      window.removeEventListener("keydown", onKey);
    };
  }, [open, busy, stop, setOpen]);

  useEffect(() => {
    feed.current?.scrollTo({ top: feed.current.scrollHeight, behavior: "smooth" });
  }, [items]);

  const last = items.at(-1);
  const pose: Pose = busy ? (items.some((i) => i.kind === "tool" && i.status === "approval") ? "pointing" : "working")
    : last?.kind === "error" ? "error" : last?.kind === "text" ? "success" : text ? "talking" : "idle";

  const submit = (value = text) => {
    if (!value.trim() || busy) return;
    setText("");
    void send(value);
  };

  return (
    <AnimatePresence>
      {open && (
        <motion.div className="wz-overlay" initial={{ opacity: 0 }} animate={{ opacity: 1 }} exit={{ opacity: 0 }} transition={{ duration: 0.22 }}>
          <div className="wz-backdrop" onClick={() => !busy && setOpen(false)} />
          <motion.div className="wz-shell" role="dialog" aria-label="Ask the wizard" initial={{ opacity: 0, y: 18, scale: 0.985 }} animate={{ opacity: 1, y: 0, scale: 1 }} exit={{ opacity: 0, y: 10, scale: 0.99 }} transition={{ duration: 0.38, ease: [0.16, 1, 0.3, 1] }}>
            <Spellbook tools={tools} onPick={(t) => { setText(t); input.current?.focus(); }} />
            <section className="wz-main">
              <header className="wz-head">
                <div className="wz-title">
                  <span className="label">the wizard</span>
                  <span className="faint">{enabled === false ? "resting · the Rove admin hasn't switched it on yet" : enabled === null ? "can't reach rove.wtf right now" : `ask anything · ${perHour} questions an hour`}</span>
                </div>
                <div className="wz-modes" role="radiogroup" aria-label="Permission mode">
                  {MODES.map((m) => (
                    <button key={m.id} role="radio" aria-checked={mode === m.id} className={`wz-mode ${m.id}`} onClick={() => setMode(m.id)} title={m.hint}>
                      <span>{m.label}</span>
                    </button>
                  ))}
                </div>
                <div className="wz-head-actions">
                  <button className="btn ghost sm" onClick={reset} disabled={!items.length}><Icon name="plus" size={12} /> new</button>
                  <button className="btn ghost icon" onClick={() => setOpen(false)} aria-label="Close"><Icon name="x" size={14} /></button>
                </div>
              </header>

              <div className="wz-feed" ref={feed}>
                <div className="wz-stage">
                  <div className={`wz-orb ${busy ? "casting" : ""}`} aria-hidden="true" />
                  <WizardSprite pose={pose} scale={items.length ? 0.62 : 0.9} />
                </div>
                {!items.length && (
                  <div className="wz-hello">
                    <h2>What should I do?</h2>
                    <p className="faint">Join games, run scripts, manage clients, change settings. Say it plainly and I'll handle the steps.</p>
                    <div className="wz-starters">
                      {STARTERS.map((s) => <button key={s} onClick={() => submit(s)}>{s}</button>)}
                    </div>
                  </div>
                )}
                {!noticeSeen && (
                  <div className="wz-notice">
                    <Icon name="shield" size={14} />
                    <span>The wizard runs on rove.wtf. Your questions, and the Roblox usernames of accounts you add to Rove, go there so it can answer and stop abuse. Nothing else does: cookies stay on this computer.</span>
                    <button className="btn sm" onClick={ackNotice}>Got it</button>
                  </div>
                )}
                {items.map((item) =>
                  item.kind === "user" ? (
                    <motion.div key={item.id} className="wz-user" initial={{ opacity: 0, y: 8 }} animate={{ opacity: 1, y: 0 }}>{item.text}</motion.div>
                  ) : item.kind === "text" ? (
                    <motion.div key={item.id} className="wz-say" initial={{ opacity: 0, y: 8 }} animate={{ opacity: 1, y: 0 }}><Rich text={item.text} /></motion.div>
                  ) : item.kind === "tool" ? (
                    <ToolCard key={item.id} item={item} />
                  ) : (
                    <motion.div key={item.id} className={`wz-${item.kind}`} initial={{ opacity: 0 }} animate={{ opacity: 1 }}>{item.text}</motion.div>
                  ),
                )}
                {busy && !items.some((i) => i.kind === "tool" && (i.status === "approval" || i.status === "running")) && (
                  <div className="wz-thinking"><MatrixPill pattern="thinking" label="Casting" /></div>
                )}
              </div>

              <form className="wz-composer" onSubmit={(e) => { e.preventDefault(); submit(); }}>
                <textarea
                  ref={input}
                  rows={1}
                  value={text}
                  placeholder={busy ? "the wizard is working…" : "Ask the wizard to do something"}
                  onChange={(e) => {
                    setText(e.target.value);
                    e.target.style.height = "auto";
                    e.target.style.height = Math.min(e.target.scrollHeight, 180) + "px";
                  }}
                  onKeyDown={(e) => {
                    if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
                      e.preventDefault();
                      submit();
                    }
                  }}
                />
                {busy ? (
                  <button type="button" className="btn wz-send stop" onClick={stop} aria-label="Stop"><Icon name="stop" size={13} /></button>
                ) : (
                  <button type="submit" className="btn primary wz-send" disabled={!text.trim()} aria-label="Send"><Icon name="arrowUpRight" size={14} /></button>
                )}
              </form>
              <div className="wz-foot faint mono">
                <span>{MODES.find((m) => m.id === mode)!.hint}</span>
                <span>esc to {busy ? "stop" : "close"}</span>
              </div>
            </section>
          </motion.div>
        </motion.div>
      )}
    </AnimatePresence>
  );
}
