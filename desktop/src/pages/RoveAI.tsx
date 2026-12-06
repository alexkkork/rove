// Rove AI: the Rove agent (Claude through rove.wtf). You say what to do; it
// plans and runs Rove's skills (search, join, servers, scripts, output,
// settings) and the purple dot matrix shows what it is doing. Each skill has
// its own animation (components/skillAnims.ts). A join keeps going on the
// side panel through finding a server, connecting and replicating.
import { AnimatePresence, motion } from "motion/react";
import { useDiscord } from "../lib/discord";
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { DotMatrix } from "../components/DotMatrix";
import { CodeBlock } from "../components/CodeBlock";
import { Icon } from "../components/Icon";
import { JoinPill, joinState, type JoinState } from "../components/JoinPill";
import { SKILLS, skillAnim } from "../components/skillAnims";
import { mb } from "../lib/format";
import { useNow } from "../lib/hooks";
import { live, useStore } from "../lib/store";
import type { Instance } from "../lib/types";
import { MODES, registerAccounts, useWizard, type Item, type Mode } from "../wizard-ai/agent";
import { canRate, useRatings, voteFor, type Vote } from "../wizard-ai/learn";
import { RoveAIHistory } from "./RoveAIHistory";

type ToolItem = Extract<Item, { kind: "tool" }>;
type Turn = { id: number; user?: string; blocks: ({ kind: "text"; id: number; text: string } | { kind: "steps"; id: number; steps: ToolItem[] } | { kind: "error" | "note"; id: number; text: string })[] };

const JOINS = new Set(["join_game", "join_server", "server_hop", "rejoin", "join_friend", "join_private_server"]);
const IDLE: JoinState = { stage: "idle", tone: "violet", label: "Ready", progress: 0, still: true };
const MODE_LABEL: Record<Mode, string> = { ask: "Ask first", auto: "Auto", bypass: "Full access" };
const STARTERS: { skill: string; title: string; prompt: string }[] = [
  { skill: "join_game", title: "Join a game", prompt: "Join Grow a Garden on my first account" },
  { skill: "list_servers", title: "Find a quiet server", prompt: "Show me emptier servers of Brookhaven" },
  { skill: "run_script", title: "Run Luau in a client", prompt: "Print how many players are in client 1's server" },
  { skill: "read_logs", title: "Read the output", prompt: "What did my clients print in the last minute?" },
  { skill: "list_clients", title: "Check my clients", prompt: "What's running right now and how much memory does it use?" },
  { skill: "change_settings", title: "Tune Rove", prompt: "Turn physics off and use 64 MB of Luau memory" },
];

/** The conversation as turns: a question, then what Rove said and did. */
function toTurns(items: Item[]): Turn[] {
  const turns: Turn[] = [];
  let cur: Turn | null = null;
  for (const it of items) {
    if (it.kind === "user") { cur = { id: it.id, user: it.text, blocks: [] }; turns.push(cur); continue; }
    if (!cur) { cur = { id: it.id, blocks: [] }; turns.push(cur); }
    const last = cur.blocks.at(-1);
    if (it.kind === "tool") {
      if (last?.kind === "steps") last.steps.push(it);
      else cur.blocks.push({ kind: "steps", id: it.id, steps: [it] });
    } else cur.blocks.push({ kind: it.kind, id: it.id, text: it.text } as Turn["blocks"][number]);
  }
  return turns;
}

export function RoveAI() {
  const w = useWizard();
  const accounts = useStore((s) => s.accounts);
  const instances = useStore((s) => s.instances);
  const go = useStore((s) => s.go);
  const [text, setText] = useState("");
  const box = useRef<HTMLTextAreaElement>(null);
  const scroll = useRef<HTMLDivElement>(null);
  useNow(250);
  const now = Date.now();
  const discord = useDiscord();
  // Rove AI is yours through Discord (chats and notes follow you on every Roblox account);
  // only a Rove without Discord sign-in falls back to a Roblox account.
  const noAccount = discord.enabled ? !discord.user : !accounts.length && !discord.user;
  // replies already in the conversation when the page opens show at once
  useState(() => { for (const it of useWizard.getState().items) if (it.kind === "text") streamed.add(it.id); return 0; });

  useEffect(() => { void w.loadConfig(); void registerAccounts(); }, [accounts.length]);
  useEffect(() => { void discord.load(); }, []); // eslint-disable-line react-hooks/exhaustive-deps // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => { if (matchMedia("(pointer: fine)").matches) box.current?.focus(); }, []);
  useEffect(() => {
    const el = scroll.current;
    if (!el) return;
    // Phones scroll the whole page (the chat isn't its own scroll box there).
    if (getComputedStyle(el).overflowY === "visible") { if (w.items.length) el.querySelector(".ai-thread")?.lastElementChild?.scrollIntoView({ block: "end", behavior: "smooth" }); }
    else el.scrollTo({ top: el.scrollHeight, behavior: "smooth" });
  }, [w.items]);
  useEffect(() => {
    const el = box.current;
    if (!el) return;
    el.style.height = "0px";
    el.style.height = `${Math.min(168, el.scrollHeight)}px`;
  }, [text]);

  // the client a join_game started, followed until it's in
  const lastJoin = [...w.items].reverse().find((i): i is ToolItem => i.kind === "tool" && JOINS.has(i.name) && i.status === "done");
  const joinAt = useRef<{ id: number; at: number } | null>(null);
  if (lastJoin && joinAt.current?.id !== lastJoin.id) joinAt.current = { id: lastJoin.id, at: Date.now() };
  const joining = joinAt.current && now - joinAt.current.at < 180_000
    ? [...instances].reverse().find((i) => !i.sandbox && i.started_at >= joinAt.current!.at - 10_000) : undefined;

  // what the matrix shows
  const running = [...w.items].reverse().find((i): i is ToolItem => i.kind === "tool" && (i.status === "running" || i.status === "approval" || i.status === "waiting"));
  const last = w.items.at(-1);
  let pill: JoinState = IDLE, pillText: string | undefined, detail = noAccount ? "Sign in with Discord to start" : "Waiting for you";
  if (running) {
    const s = skillAnim(running.name);
    pill = running.status === "approval" ? { stage: "pulse", tone: "violet", label: "Needs your OK", progress: 0 } : { stage: s.anim, tone: "violet", label: s.label, progress: 0 };
    detail = running.label;
  } else if (joining && (!joining.luau_ready || now - (joining.connected_at ?? now) < 8000)) {
    pill = joinState(joining, now);
    pillText = pill.stage === "joined" ? "Joined" : undefined;
    detail = joining.game_name ?? `place ${joining.place_id ?? "…"}`;
  } else if (w.busy) { pill = { stage: "thinking", tone: "violet", label: "Thinking", progress: 0 }; detail = "Planning the next step"; }
  else if (last?.kind === "error") { pill = { stage: "error", tone: "bad", label: "Stopped", progress: 0, still: true }; detail = "Something went wrong; see the chat"; }
  else if (last && last.kind !== "user") { pill = { stage: "joined", tone: "ok", label: "Done", progress: 1, still: true }; detail = "Ready for the next thing"; }

  const turns = useMemo(() => toTurns(w.items), [w.items]);
  /** Each turn's place among the user's questions (what thumbs and the lessons it used are keyed by). */
  const asked = useMemo(() => { let n = -1; return turns.map((t) => (t.user ? ++n : n)); }, [turns]);
  const send = (t: string) => { const q = t.trim(); if (!q || w.busy || noAccount) return; setText(""); void w.send(q); };
  const onKey = (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) { e.preventDefault(); send(text); }
    if (e.key === "Escape" && w.busy) w.stop();
  };
  const running_clients = instances.filter(live);

  return (
    <div className="ai">
      <section className="ai-main">
        <header className="ai-head">
          <div className="ai-title">
            <span className="ai-avatar"><DotMatrix stage={pill.stage} tone={pill.tone} progress={pill.progress} size={20} /></span>
            <div>
              <h1>Rove AI</h1>
              <p>Tell it what to do. It runs Rove for you.</p>
            </div>
          </div>
          <div className="ai-head-actions">
            <div className="ai-seg" role="radiogroup" aria-label="What Rove AI may do without asking">
              {MODES.map((m) => (
                <button key={m.id} type="button" role="radio" aria-checked={w.mode === m.id} title={m.hint} onClick={() => w.setMode(m.id)}>{MODE_LABEL[m.id]}</button>
              ))}
            </div>
            <RoveAIHistory />
            <button type="button" className="ai-btn" onClick={() => w.reset()} disabled={!w.items.length}><Icon name="plus" size={14} /> New chat</button>
          </div>
        </header>

        <div className="ai-scroll" ref={scroll}>
          {turns.length === 0 ? (
            <div className="ai-empty">
              <JoinPill state={pill} size="lg" text={pillText} />
              <h2>What should Rove do?</h2>
              <p>Rove AI can search games, join them, find servers, run Luau in your clients, read their output and change settings. You see every step it takes.</p>
              <div className="ai-starters">
                {STARTERS.map((s) => (
                  <button key={s.title} type="button" className="ai-starter" onClick={() => send(s.prompt)} disabled={noAccount || w.busy}>
                    <span className="ai-starter-icon"><DotMatrix stage={skillAnim(s.skill).anim} size={18} /></span>
                    <span><b>{s.title}</b><small>{s.prompt}</small></span>
                  </button>
                ))}
              </div>
              {noAccount && (
                <div className="ai-signin">
                  {discord.enabled ? (
                    <>
                      <button type="button" className="ai-btn primary" onClick={() => void discord.signIn()}><Icon name="discord" size={14} /> Sign in with Discord</button>
                      <small className="ai-signin-note">Rove AI goes with your Discord: the same chats and notes whichever Roblox account you play on.</small>
                    </>
                  ) : (
                    <button type="button" className="ai-btn" onClick={() => go("accounts")}><Icon name="users" size={14} /> Add a Roblox account</button>
                  )}
                </div>
              )}
              {w.enabled === false && <p className="ai-warn">Rove AI is resting right now. Try again later.</p>}
            </div>
          ) : (
            <div className="ai-thread">
              {turns.map((t, ti) => (
                <div key={t.id} className="ai-turn">
                  {t.user && <div className="ai-user"><div>{t.user}</div></div>}
                  {(t.blocks.length > 0 || (ti === turns.length - 1 && w.busy)) && (
                    <div className="ai-reply">
                      <span className="ai-reply-mark"><DotMatrix stage={ti === turns.length - 1 && w.busy ? pill.stage : "idle"} size={14} /></span>
                      <div className="ai-reply-body">
                        {t.blocks.map((b) =>
                          b.kind === "text" ? <StreamText key={b.id} id={b.id} text={b.text} />
                            : b.kind === "steps" ? <Steps key={b.id} steps={b.steps} onDecide={w.decide} />
                            : <div key={b.id} className={`ai-inline ${b.kind}`}><Icon name={b.kind === "error" ? "x" : "dot"} size={12} /> {b.text}</div>)}
                        {ti === turns.length - 1 && w.busy && !running && <div className="ai-typing"><i /><i /><i /></div>}
                        {t.user && !(ti === turns.length - 1 && w.busy) && t.blocks.some((b) => b.kind === "text") && <Rate chatId={w.chatId} turn={asked[ti]} />}
                      </div>
                    </div>
                  )}
                </div>
              ))}
            </div>
          )}
        </div>

        <footer className="ai-compose">
          <div className={`ai-box ${w.busy ? "busy" : ""}`}>
            <textarea ref={box} rows={1} value={text} onChange={(e) => setText(e.target.value)} onKeyDown={onKey}
              placeholder={noAccount ? "Sign in with Discord or add a Roblox account to use Rove AI" : "Ask Rove to join a game, run a script, find a server…"} aria-label="Message Rove AI" disabled={noAccount} />
            {w.busy ? (
              <button type="button" className="ai-send stop" onClick={() => w.stop()} aria-label="Stop"><svg width="11" height="11" viewBox="0 0 12 12"><rect width="12" height="12" rx="2.5" fill="currentColor" /></svg></button>
            ) : (
              <button type="button" className="ai-send" onClick={() => send(text)} disabled={!text.trim() || noAccount} aria-label="Send">
                <svg width="15" height="15" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round"><path d="M8 13V3M3.5 7.5 8 3l4.5 4.5" /></svg>
              </button>
            )}
          </div>
          <p className="ai-fine">Enter to send · Shift+Enter for a new line · {MODES.find((m) => m.id === w.mode)?.hint}</p>
        </footer>
      </section>

      <aside className="ai-side">
        <Card title="Status">
          <div className="ai-status">
            <JoinPill state={pill} size="md" text={pillText} />
            <p>{detail}</p>
          </div>
        </Card>
        {joining && <JoinCard inst={joining} now={now} />}
        <Card title="Clients" extra={<button type="button" className="ai-link" onClick={() => go("monitor")}>monitor</button>}>
          {running_clients.length === 0 ? <p className="ai-muted">Nothing running.</p> : (
            <ul className="ai-clients">
              {running_clients.slice(0, 6).map((i) => (
                <li key={i.id}>
                  <span className={`ai-dot ${i.luau_ready ? "ok" : "busy"}`} />
                  <span className="ellipsis">{i.sandbox ? "Sandbox" : i.game_name ?? `Place ${i.place_id ?? "…"}`}</span>
                  <span className="mono ai-muted">{mb(i.rss)} MB</span>
                </li>
              ))}
              {running_clients.length > 6 && <li className="ai-muted">and {running_clients.length - 6} more</li>}
            </ul>
          )}
        </Card>
        <Card title="Skills" extra={<span className="mono ai-muted">{w.tools.length}</span>}>
          <ul className="ai-skills">
            {w.tools.map((t) => {
              const s = skillAnim(t.name);
              return (
                <li key={t.name}>
                  <button type="button" onClick={() => setText(t.example)} title={t.description} disabled={noAccount}>
                    <DotMatrix stage={s.anim} size={14} />
                    <span className="ellipsis">{s.label}</span>
                    {t.risk === "danger" && <em>asks</em>}
                  </button>
                </li>
              );
            })}
          </ul>
          <p className="ai-muted ai-soon">{Object.keys(SKILLS).filter((n) => !w.tools.some((t) => t.name === n)).length} more skills are on the way.</p>
        </Card>
      </aside>
    </div>
  );
}

/** Thumbs up/down on an answer: it tells Rove which answers work, and the lessons the answer used gain or lose. */
function Rate({ chatId, turn }: { chatId: string | null; turn: number }) {
  useRatings((s) => s.version);
  if (!chatId || turn < 0 || !canRate()) return null;
  const vote = voteFor(chatId, turn);
  const rate = (v: Vote) => void useRatings.getState().rate(chatId, turn, vote === v ? null : v);
  const thumb = (down: boolean) => (
    <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinejoin="round" aria-hidden="true" style={down ? { transform: "scaleY(-1)" } : undefined}>
      <path d="M5 7v7H2.5V7H5Zm0 0 2.6-4.6c.3-.6 1-.9 1.6-.6.6.3.9 1 .7 1.6L9.3 6h3.4c.9 0 1.5.8 1.3 1.7l-1.2 5c-.2.8-.8 1.3-1.6 1.3H5" />
    </svg>
  );
  return (
    <div className="ai-rate" role="group" aria-label="Rate this answer">
      <button type="button" aria-pressed={vote === "up"} aria-label="Good answer" title="Good answer" onClick={() => rate("up")}>{thumb(false)}</button>
      <button type="button" aria-pressed={vote === "down"} aria-label="Bad answer" title="Bad answer" onClick={() => rate("down")}>{thumb(true)}</button>
      {vote && <span className="ai-rate-note">{vote === "up" ? "Thanks. The notes it used count as having worked." : "Thanks. The notes it used count as not having worked."}</span>}
    </div>
  );
}

function Card({ title, extra, children }: { title: string; extra?: ReactNode; children: ReactNode }) {
  return (
    <section className="ai-card">
      <header><h3>{title}</h3>{extra}</header>
      {children}
    </section>
  );
}

const JOIN_STEPS: { stage: string; label: string }[] = [
  { stage: "thinking", label: "Signing in" },
  { stage: "locating", label: "Finding a server" },
  { stage: "connecting", label: "Connecting" },
  { stage: "replicating", label: "Replicating the world" },
  { stage: "joined", label: "In game" },
];
function JoinCard({ inst, now }: { inst: Instance; now: number }) {
  const js = joinState(inst, now);
  const at = js.stage === "error" ? -1 : JOIN_STEPS.findIndex((s) => s.stage === js.stage);
  return (
    <Card title="Joining" extra={<span className="mono ai-muted">#{inst.id}</span>}>
      <p className="ai-join-game ellipsis">{inst.game_name ?? `Place ${inst.place_id ?? "…"}`}</p>
      <ol className="ai-join">
        {JOIN_STEPS.map((s, i) => {
          const state = js.stage === "error" ? (i === 0 ? "fail" : "todo") : i < at || js.stage === "joined" ? "done" : i === at ? "now" : "todo";
          return (
            <li key={s.stage} className={state}>
              <span className="ai-join-icon">{state === "now" ? <DotMatrix stage={s.stage} progress={js.progress} size={14} /> : state === "done" ? <Icon name="check" size={12} /> : state === "fail" ? <Icon name="x" size={12} /> : <i />}</span>
              <span>{s.label}</span>
              {state === "now" && s.stage === "replicating" && <span className="mono ai-muted">{Math.round(js.progress * 100)}%</span>}
            </li>
          );
        })}
      </ol>
      {js.stage === "replicating" && <div className="ai-bar"><i style={{ width: `${Math.round(js.progress * 100)}%` }} /></div>}
      {js.stage === "error" && inst.end_reason && <p className="ai-warn">{inst.end_reason}</p>}
    </Card>
  );
}

function Steps({ steps, onDecide }: { steps: ToolItem[]; onDecide: (id: number, ok: boolean) => void }) {
  const active = steps.some((s) => s.status === "running" || s.status === "waiting" || s.status === "approval");
  const failed = steps.some((s) => s.status === "failed");
  const [open, setOpen] = useState<boolean | null>(null);
  const shown = open ?? active;
  const cur = steps.find((s) => s.status === "running" || s.status === "approval" || s.status === "waiting");
  return (
    <div className={`ai-steps ${active ? "active" : ""}`}>
      <button type="button" className="ai-steps-head" onClick={() => setOpen(!shown)} aria-expanded={shown}>
        <span className="ai-steps-icon">{active ? <DotMatrix stage={skillAnim(cur!.name).anim} size={14} /> : failed ? <Icon name="x" size={12} /> : <Icon name="check" size={12} />}</span>
        <span>{active ? `${skillAnim(cur!.name).label}…` : `Used ${steps.length} skill${steps.length === 1 ? "" : "s"}`}</span>
        <span className="ai-steps-names ai-muted ellipsis">{!active && steps.map((s) => skillAnim(s.name).label).join(" · ")}</span>
        <Icon name="more" size={14} />
      </button>
      <AnimatePresence initial={false}>
        {shown && (
          <motion.ol className="ai-steps-list" initial={{ height: 0, opacity: 0 }} animate={{ height: "auto", opacity: 1 }} exit={{ height: 0, opacity: 0 }} transition={{ duration: 0.22, ease: [0.16, 1, 0.3, 1] }}>
            {steps.map((s) => <Step key={s.id} s={s} onDecide={onDecide} />)}
          </motion.ol>
        )}
      </AnimatePresence>
    </div>
  );
}

function Step({ s, onDecide }: { s: ToolItem; onDecide: (id: number, ok: boolean) => void }) {
  const [open, setOpen] = useState(false);
  const a = skillAnim(s.name);
  const live = s.status === "running" || s.status === "waiting" || s.status === "approval";
  const result = s.result ?? "";
  return (
    <li className={`ai-step ${s.status}`}>
      <div className="ai-step-row">
        <span className="ai-step-icon">{live ? <DotMatrix stage={a.anim} size={14} /> : s.status === "done" ? <Icon name="check" size={12} /> : <Icon name="x" size={12} />}</span>
        <span className="ai-step-label ellipsis">{s.label}</span>
        {s.status === "approval" ? (
          <span className="ai-step-ask">
            <button type="button" className="ai-btn primary sm" onClick={() => onDecide(s.id, true)}>Allow</button>
            <button type="button" className="ai-btn sm" onClick={() => onDecide(s.id, false)}>Deny</button>
          </span>
        ) : result ? (
          <button type="button" className="ai-link" onClick={() => setOpen(!open)}>{open ? "hide" : s.status === "failed" ? "why" : "result"}</button>
        ) : (
          <span className="ai-muted mono">{s.status === "denied" ? "declined" : live ? "running" : ""}</span>
        )}
      </div>
      {open && result && <pre className="ai-result">{result}</pre>}
    </li>
  );
}

// Replies stream in: words appear one after another with a short fade, at a
// pace that finishes even a long answer in about two seconds. A reply that
// was already on screen (or came before the page opened) shows at once.
const streamed = new Set<number>();

function StreamText({ id, text }: { id: number; text: string }) {
  const instant = streamed.has(id) || id < 0 || matchMedia("(prefers-reduced-motion: reduce)").matches;
  const [n, setN] = useState(instant ? text.length : 0);
  useEffect(() => {
    if (instant) { streamed.add(id); return; }
    let raf = 0, last = performance.now(), shown = 0;
    const cps = Math.min(900, Math.max(110, text.length / 1.8));
    const tick = (now: number) => {
      shown = Math.min(text.length, shown + ((now - last) / 1000) * cps);
      last = now;
      // stop on a word boundary so half-words never show
      let cut = Math.floor(shown);
      while (cut < text.length && !/\s/.test(text[cut])) cut++;
      setN(cut);
      if (cut < text.length) raf = requestAnimationFrame(tick);
      else streamed.add(id);
    };
    raf = requestAnimationFrame(tick);
    return () => { cancelAnimationFrame(raf); streamed.add(id); };
  }, [id]); // eslint-disable-line react-hooks/exhaustive-deps
  const done = n >= text.length;
  return <div className={`ai-md ${done ? "" : "streaming"}`}>{rich(text.slice(0, n), !done)}</div>;
}

/** Paragraphs, lists, `code`, ```blocks```, **bold** and *italics* in replies. */
function rich(text: string, anim = false): ReactNode {
  const out: ReactNode[] = [];
  let off = 0;
  const parts = text.split(/```(?:\w+)?\n?([\s\S]*?)```/g);
  parts.forEach((part, i) => {
    if (i % 2 === 1) { out.push(<CodeBlock key={`c${i}`} code={part.replace(/\n$/, "")} />); off += part.length + 6; return; }
    const lines = part.split("\n");
    let list: { text: string; at: number }[] = [];
    const flush = (k: string) => { if (list.length) { out.push(<ul key={k}>{list.map((l, j) => <li key={j}>{inline(l.text, anim, l.at)}</li>)}</ul>); list = []; } };
    lines.forEach((line, j) => {
      const at = off;
      off += line.length + 1;
      const m = /^(\s*(?:[-*•]|\d+\.)\s+)(.*)$/.exec(line);
      if (m) { list.push({ text: m[2], at: at + m[1].length }); return; }
      flush(`${i}-${j}-l`);
      const h = /^(#{1,3}\s+)(.*)$/.exec(line);
      if (h) { out.push(<p key={`${i}-${j}`} className="ai-h"><b>{inline(h[2], anim, at + h[1].length)}</b></p>); return; }
      if (line.trim()) out.push(<p key={`${i}-${j}`}>{inline(line, anim, at)}</p>);
    });
    flush(`${i}-end`);
  });
  return out;
}
function inline(line: string, anim: boolean, base: number): ReactNode[] {
  let pos = base;
  return line.split(/(`[^`]+`|\*\*[^*]+\*\*|\*[^*\s][^*]*\*)/g).map((p) => {
    const at = pos;
    pos += p.length;
    if (p.length > 2 && p.startsWith("`") && p.endsWith("`")) return <code key={at} className={anim ? "ai-w" : undefined}>{p.slice(1, -1)}</code>;
    if (p.length > 4 && p.startsWith("**") && p.endsWith("**")) return <b key={at}>{words(p.slice(2, -2), anim, at + 2)}</b>;
    if (p.length > 2 && (p.startsWith("*") && p.endsWith("*"))) return <i key={at}>{words(p.slice(1, -1), anim, at + 1)}</i>;
    return <span key={at}>{words(p, anim, at)}</span>;
  });
}
/** While streaming, each word is its own element keyed by where it sits in the reply, so only new words fade in. */
function words(s: string, anim: boolean, base: number): ReactNode {
  if (!anim) return s;
  let pos = base;
  return s.split(/(\s+)/).map((w) => {
    const at = pos;
    pos += w.length;
    return !w || /^\s+$/.test(w) ? w : <span key={at} className="ai-w">{w}</span>;
  });
}
