// Rove AI: the real Rove agent (Claude through rove.wtf, the same one as the
// wizard) with the dot matrix showing what it's doing. Every skill has its own
// animation (see components/skillAnims.ts): it searches, joins, reads output,
// runs scripts, changes settings and more, and a join keeps going on the
// matrix through finding a server, connecting and the world replicating.
import { AnimatePresence, motion } from "motion/react";
import { useEffect, useMemo, useRef, useState } from "react";
import { DotMatrix } from "../components/DotMatrix";
import { Icon } from "../components/Icon";
import { JoinPill, joinState, type JoinState } from "../components/JoinPill";
import { ANIMATIONS, SKILLS, skillAnim } from "../components/skillAnims";
import { useNow } from "../lib/hooks";
import { useStore } from "../lib/store";
import { MODES, registerAccounts, useWizard, type Item } from "../wizard-ai/agent";

const IDLE: JoinState = { stage: "idle", tone: "violet", label: "Ready", progress: 0, still: true };

export function RoveAI() {
  const w = useWizard();
  const accounts = useStore((s) => s.accounts);
  const instances = useStore((s) => s.instances);
  const go = useStore((s) => s.go);
  const [text, setText] = useState("");
  const [skillsOpen, setSkillsOpen] = useState(false);
  const input = useRef<HTMLInputElement>(null);
  const feed = useRef<HTMLDivElement>(null);
  useNow(200);
  const now = Date.now();

  useEffect(() => { void w.loadConfig(); void registerAccounts(); }, [accounts.length]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => { if (matchMedia("(pointer: fine)").matches) input.current?.focus(); }, []);
  useEffect(() => { feed.current?.scrollTo({ top: feed.current.scrollHeight, behavior: "smooth" }); }, [w.items]);

  // A join the agent started: follow the client it launched on the matrix until it's in.
  const lastJoin = [...w.items].reverse().find((i) => i.kind === "tool" && i.name === "join_game" && i.status === "done");
  const joinAt = useRef<{ id: number; at: number } | null>(null);
  if (lastJoin && joinAt.current?.id !== lastJoin.id) joinAt.current = { id: lastJoin.id, at: Date.now() };
  const joining = joinAt.current ? [...instances].reverse().find((i) => !i.sandbox && i.started_at >= joinAt.current!.at - 10_000) : undefined;

  let pill: { state: JoinState; text?: string } = { state: IDLE };
  const last = w.items.at(-1);
  const running = [...w.items].reverse().find((i) => i.kind === "tool" && (i.status === "running" || i.status === "approval" || i.status === "waiting"));
  if (running && running.kind === "tool") {
    if (running.status === "approval") pill = { state: { stage: "pulse", tone: "violet", label: "Needs your OK", progress: 0 } };
    else { const s = skillAnim(running.name); pill = { state: { stage: s.anim, tone: "violet", label: s.label, progress: 0 } }; }
  } else if (joining && joinAt.current && now - joinAt.current.at < 120_000 && (!joining.luau_ready || now - (joining.connected_at ?? now) < 8_000 || w.busy)) {
    const js = joinState(joining, now);
    pill = { state: js, text: js.stage === "joined" ? `In ${joining.game_name ?? "game"}` : undefined };
  } else if (w.busy) pill = { state: { stage: "thinking", tone: "violet", label: "Thinking", progress: 0 } };
  else if (last?.kind === "error") pill = { state: { stage: "error", tone: "bad", label: "Couldn't do it", progress: 0, still: true } };
  else if (last && last.kind !== "user") pill = { state: { stage: "joined", tone: "ok", label: "Done", progress: 1, still: true } };

  const examples = useMemo(() => {
    const picks = ["join_game", "list_clients", "search_games", "run_script", "read_logs", "list_servers"];
    const fromCatalog = picks.map((n) => w.tools.find((t) => t.name === n)?.example).filter(Boolean) as string[];
    return fromCatalog.length ? fromCatalog : ["join grow a garden", "what's running right now?", "find greenville", "make my character jump in client 1"];
  }, [w.tools]);

  const submit = () => {
    const t = text.trim();
    if (w.busy && !t) { w.stop(); return; }
    if (!t || w.busy) return;
    setText("");
    void w.send(t);
  };
  const noAccount = !accounts.length;

  return (
    <div className="rai">
      <div className="rai-head">
        <div className="rai-brand">rove <span>ai</span></div>
        <div className="rai-tools">
          <div className="rai-modes" role="radiogroup" aria-label="What Rove AI may do on its own">
            {MODES.map((m) => (
              <button key={m.id} type="button" role="radio" aria-checked={w.mode === m.id} title={m.hint} onClick={() => w.setMode(m.id)}>{m.label}</button>
            ))}
          </div>
          <button type="button" className="rai-pillbtn" onClick={() => setSkillsOpen(!skillsOpen)} aria-expanded={skillsOpen}>
            <Icon name="sparkles" size={13} /> skills
          </button>
          {w.items.length > 0 && <button type="button" className="rai-pillbtn" onClick={() => w.reset()}><Icon name="refresh" size={13} /> new chat</button>}
        </div>
      </div>

      <JoinPill state={pill.state} size="lg" text={pill.text} />

      <div className="rai-feed" ref={feed} aria-live="polite">
        {w.items.length === 0 && (
          <p className="rai-hello">
            Tell Rove what to do: join a game, find emptier servers, run Luau in a client, read what it printed, save a script, change settings.
            {w.enabled === false && <> <b>Rove AI is resting right now.</b></>}
          </p>
        )}
        <AnimatePresence initial={false}>
          {w.items.map((it) => <FeedItem key={it.id} it={it} onDecide={w.decide} />)}
        </AnimatePresence>
      </div>

      <form className={`rai-composer ${text.trim() ? "has-text" : ""} ${w.busy ? "busy" : ""}`} onSubmit={(e) => { e.preventDefault(); submit(); }} autoComplete="off">
        <input ref={input} value={text} onChange={(e) => setText(e.target.value)} placeholder={noAccount ? "Add a Roblox account first…" : "Tell Rove what to do…"} aria-label="Tell Rove what to do" spellCheck={false}
          onKeyDown={(e) => { if (e.key === "Escape" && w.busy) w.stop(); }} />
        <button className="rai-go" type="submit" aria-label={w.busy && !text.trim() ? "Stop" : "Send"}>
          {w.busy && !text.trim() ? <svg width="12" height="12" viewBox="0 0 12 12"><rect width="12" height="12" rx="2.5" fill="currentColor" /></svg>
            : <svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round"><path d="M8 13V3M3.5 7.5 8 3l4.5 4.5" /></svg>}
        </button>
      </form>
      {!w.busy && (
        <div className="rai-chips">
          {examples.map((g) => <button key={g} type="button" onClick={() => void w.send(g)} disabled={noAccount}>{g}</button>)}
        </div>
      )}
      <p className="rai-note">
        {noAccount ? <>Rove AI works for people signed in to Rove. <button type="button" className="rai-link" onClick={() => go("accounts")}><Icon name="users" size={12} /> add an account</button></>
          : <>{MODES.find((m) => m.id === w.mode)?.hint} {w.perHour} questions an hour.</>}
      </p>

      <AnimatePresence>
        {skillsOpen && (
          <motion.section className="rai-skills" initial={{ opacity: 0, y: 12 }} animate={{ opacity: 1, y: 0 }} exit={{ opacity: 0, y: 12 }}>
            <header>
              <b>What Rove AI can do</b>
              <span className="mono">{w.tools.length} skills now · {ANIMATIONS.length} animations</span>
              <button type="button" className="iconbtn" onClick={() => setSkillsOpen(false)} aria-label="Close"><Icon name="x" size={14} /></button>
            </header>
            <div className="rai-skill-grid">
              {w.tools.map((t) => {
                const s = skillAnim(t.name);
                return (
                  <button key={t.name} type="button" className={`rai-skill ${t.risk}`} onClick={() => { setSkillsOpen(false); void w.send(t.example); }} disabled={noAccount || w.busy} title={t.description}>
                    <DotMatrix stage={s.anim} size={22} />
                    <span><b>{s.label}</b><small>“{t.example}”</small></span>
                  </button>
                );
              })}
            </div>
            <h4>On the way</h4>
            <div className="rai-skill-grid soon">
              {Object.entries(SKILLS).filter(([n]) => !w.tools.some((t) => t.name === n)).map(([n, s]) => (
                <div key={n} className="rai-skill">
                  <DotMatrix stage={s.anim} size={22} />
                  <span><b>{s.label}</b><small className="mono">{n}</small></span>
                </div>
              ))}
            </div>
          </motion.section>
        )}
      </AnimatePresence>
    </div>
  );
}

function FeedItem({ it, onDecide }: { it: Item; onDecide: (id: number, ok: boolean) => void }) {
  const [open, setOpen] = useState(false);
  const anim = { initial: { opacity: 0, y: 8 }, animate: { opacity: 1, y: 0 }, transition: { type: "spring" as const, stiffness: 420, damping: 34 } };
  if (it.kind === "user") return <motion.div {...anim} className="rai-user">{it.text}</motion.div>;
  if (it.kind === "text") return <motion.div {...anim} className="rai-text">{rich(it.text)}</motion.div>;
  if (it.kind === "error") return <motion.div {...anim} className="rai-row fail"><span className="rai-mini"><span className="dot" /></span><span className="call">{it.text}</span></motion.div>;
  if (it.kind === "note") return <motion.div {...anim} className="rai-row hint"><span className="rai-mini" /><span className="call">{it.text}</span></motion.div>;
  const s = skillAnim(it.name);
  const live = it.status === "running" || it.status === "waiting" || it.status === "approval";
  const cls = it.status === "done" ? "done" : it.status === "failed" || it.status === "denied" ? "fail" : it.status === "approval" ? "ask" : "run";
  const result = it.result ?? "";
  const first = result.split("\n")[0].slice(0, 60);
  const long = result.length > 60 || result.includes("\n");
  return (
    <motion.div {...anim} className={`rai-row tool ${cls}`}>
      <span className="rai-mini">{live ? <DotMatrix stage={s.anim} size={14} /> : <span className="dot" />}</span>
      <button type="button" className="call" onClick={() => long && setOpen(!open)} aria-expanded={long ? open : undefined}>{it.label}</button>
      <span className="res">
        {it.status === "approval" ? (
          <>
            <button type="button" className="rai-act ok" onClick={() => onDecide(it.id, true)}>allow</button>
            <button type="button" className="rai-act" onClick={() => onDecide(it.id, false)}>no</button>
          </>
        ) : it.status === "denied" ? "declined"
          : it.status === "failed" ? first || "failed"
          : it.status === "done" ? (long ? <button type="button" className="rai-more" onClick={() => setOpen(!open)}>{open ? "hide" : "details"}</button> : first)
          : `${s.label.toLowerCase()}…`}
      </span>
      {open && result && <pre className="rai-result">{result}</pre>}
    </motion.div>
  );
}

/** Line breaks, `code` and **bold** in the agent's replies. */
function rich(text: string) {
  return text.split("\n").map((line, i) => (
    <p key={i}>
      {line.split(/(`[^`]+`|\*\*[^*]+\*\*)/g).map((part, j) =>
        part.startsWith("`") && part.endsWith("`") && part.length > 2 ? <code key={j}>{part.slice(1, -1)}</code>
          : part.startsWith("**") && part.endsWith("**") && part.length > 4 ? <b key={j}>{part.slice(2, -2)}</b> : part)}
    </p>
  ));
}
