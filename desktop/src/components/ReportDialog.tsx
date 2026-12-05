import { useEffect, useLayoutEffect, useRef, useState, type ReactNode, type RefObject } from "react";
import {
  ago, buildReportContext, looksLikeCookie, recentErrors, sendReport, splitTopic, ticketMessage, ticketPriority, useReport, useTickets, watchTickets, TICKET_OPEN,
  type Priority, type Ticket,
} from "../lib/report";
import { useDiscord } from "../lib/discord";
import { useStore } from "../lib/store";
import { Modal, Segmented, Switch } from "./Controls";
import { Icon } from "./Icon";

const inWebPage = typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window);

export const PRIORITIES: { value: Priority; label: string; hint: string }[] = [
  { value: "low", label: "Low", hint: "No rush" },
  { value: "medium", label: "Medium", hint: "It gets in my way" },
  { value: "high", label: "High", hint: "I can't use Rove" },
];

const STATES: Record<string, { label: string; tone: string }> = {
  new: { label: "waiting", tone: "idle" },
  seen: { label: "seen", tone: "info" },
  working: { label: "being fixed", tone: "warn" },
  fixed: { label: "fixed", tone: "ok" },
  wontfix: { label: "closed", tone: "idle" },
  question: { label: "Rove asked you something", tone: "ask" },
};

/** How urgent a report is: three choices, each with what it means. */
export function Urgency({ value, onChange, compact = false }: { value: Priority; onChange: (p: Priority) => void; compact?: boolean }) {
  return (
    <div className={`urg ${compact ? "compact" : ""}`} role="radiogroup" aria-label="How urgent is it?">
      {PRIORITIES.map((p) => (
        <button key={p.value} type="button" role="radio" aria-checked={value === p.value} className={`urg-opt ${p.value} ${value === p.value ? "on" : ""}`}
          onClick={() => onChange(p.value)}>
          <span className="urg-led" />
          <span className="urg-text"><b>{p.label}</b><span>{p.hint}</span></span>
        </button>
      ))}
    </div>
  );
}

/** A message box for a conversation: grows as you type, Enter sends,
 *  Shift+Enter starts a new line. */
export function ChatBox({ value, onChange, onSend, busy, placeholder, label, boxRef, max = 220, foot }: {
  value: string;
  onChange: (v: string) => void;
  onSend: () => void;
  busy: boolean;
  placeholder: string;
  label: string;
  boxRef?: RefObject<HTMLTextAreaElement | null>;
  max?: number;
  foot?: ReactNode;
}) {
  const own = useRef<HTMLTextAreaElement>(null);
  const ref = boxRef ?? own;
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    el.style.height = "0px";
    el.style.height = `${Math.min(max, el.scrollHeight)}px`;
  }, [value, max]);
  const ready = !!value.trim() && !busy;
  return (
    <div className={`chatbox ${busy ? "busy" : ""}`}>
      <div className="chatbox-row">
        <textarea ref={ref} rows={1} value={value} placeholder={placeholder} aria-label={label} onChange={(e) => onChange(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) { e.preventDefault(); if (ready) onSend(); }
          }} />
        <button type="button" className="chatbox-send" disabled={!ready} onClick={onSend} aria-label={busy ? "Sending" : "Send"} title="Send (Enter)">
          <Icon name="send" size={17} />
        </button>
      </div>
      <div className={`chatbox-foot ${foot ? "" : "bare"}`}>
        {foot ?? <span />}
        <span className="chatbox-keys"><kbd>Enter</kbd> to send · <kbd>Shift</kbd>+<kbd>Enter</kbd> new line</span>
      </div>
    </div>
  );
}

/** Where a ticket stands, as four lights: sent, seen, being fixed, fixed. */
function Progress({ state }: { state: string }) {
  if (state === "wontfix") return <div className="tk-progress closed"><span className="on">sent</span><span className="on">closed</span></div>;
  const step = { new: 0, seen: 1, question: 1, working: 2, fixed: 3 }[state] ?? 0;
  return (
    <div className={`tk-progress ${state === "fixed" ? "done" : ""}`} aria-label={`Status: ${STATES[state]?.label ?? state}`}>
      {["sent", "seen", "being fixed", "fixed"].map((l, i) => <span key={l} className={i <= step ? (i === step ? "on now" : "on") : ""}>{l}</span>)}
    </div>
  );
}

/** One of the sender's own reports, as a conversation: the report itself,
 *  Rove's replies and yours, with a reply box at the bottom. */
export function TicketCard({ t, open, fresh, onToggle }: { t: Ticket; open: boolean; fresh: boolean; onToggle: () => void }) {
  const toast = useStore((s) => s.toast);
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const st = STATES[t.state] ?? { label: t.state, tone: "idle" };
  const end = useRef<HTMLDivElement>(null);
  const { topic, body } = splitTopic(t.text);
  // A message arriving while the conversation is open scrolls it into view;
  // opening one (or the page opening it for a new reply) leaves the page where it is.
  const seenLength = useRef(t.thread.length);
  const opening = useRef(false);
  useEffect(() => {
    if (open && (opening.current || t.thread.length > seenLength.current)) end.current?.scrollIntoView({ block: "nearest", behavior: "smooth" });
    opening.current = false;
    seenLength.current = t.thread.length;
  }, [open, t.thread.length]);
  const toggle = () => { opening.current = !open; onToggle(); };
  const run = async (what: () => Promise<void>, failed: string) => {
    setBusy(true);
    try {
      await what();
    } catch (e) {
      toast("error", failed, String((e as Error).message ?? e));
    } finally {
      setBusy(false);
    }
  };
  const send = () => run(async () => { await ticketMessage(t.id, text.trim()); setText(""); }, "The message wasn't sent");
  const last = t.thread.at(-1);
  const waitingOnYou = TICKET_OPEN(t) && (t.state === "question" || last?.from === "rove");
  return (
    <article className={`tk-card tone-${st.tone} ${open ? "open" : ""} ${fresh ? "fresh" : ""}`}>
      <button className="tk-top" onClick={toggle} aria-expanded={open}>
        <span className={`tk-state tone-${st.tone}`}><i />{st.label}</span>
        {t.priority !== "low" && <span className={`tk-prio ${t.priority}`}>{t.priority}</span>}
        {fresh && <span className="tk-new">new reply</span>}
        <span className="rp-spacer" />
        <span className="tk-when">{ago(last?.at ?? t.at)}</span>
        <Icon name="chevronDown" size={15} className="tk-chev" />
      </button>
      {!open && (
        <button className="tk-preview" onClick={toggle} tabIndex={-1}>
          <span className="tk-title">{topic && <em>{topic}</em>}{body || "No description; errors and details attached."}</span>
          {last && (
            <span className={`tk-last ${last.from}`}>
              <b>{last.from === "rove" ? "Rove" : "You"}</b>
              <span>{last.text}</span>
            </span>
          )}
          {waitingOnYou && <span className="tk-cta">Reply <Icon name="arrowRight" size={13} /></span>}
        </button>
      )}
      {open && (
        <div className="tk-body">
          <Progress state={t.state} />
          <div className="tk-thread">
            <div className="tk-msg you first">
              <span className="tk-who">Your report · {ago(t.at)}</span>
              {topic && <span className="tk-topic">{topic}</span>}
              {body || "No description; errors and details attached."}
            </div>
            {t.thread.map((m, i) => (
              <div key={i} className={`tk-msg ${m.from}`}>
                <span className="tk-who">{m.from === "rove" ? <><i className="tk-mark" />Rove</> : "You"} · {ago(m.at)}</span>
                {m.text}
              </div>
            ))}
            {t.thread.length === 0 && (
              <p className="tk-hint">{TICKET_OPEN(t) ? "Rove answers here. Add anything that helps: what you clicked, which game, what you expected." : "This one is closed. Write below if it's still happening."}</p>
            )}
          </div>
          <ChatBox value={text} onChange={setText} onSend={() => void send()} busy={busy} label="Your message to Rove"
            placeholder={waitingOnYou ? "Reply to Rove…" : TICKET_OPEN(t) ? "Add something for Rove…" : "Still happening? Tell Rove…"} />
          <div className="tk-foot" ref={end}>
            <span className="faint">Urgency</span>
            <Segmented<Priority> value={t.priority} options={PRIORITIES.map((p) => ({ value: p.value, label: p.label.toLowerCase() }))}
              onChange={(p) => { if (p !== t.priority && !busy) void run(() => ticketPriority(t.id, p), "The priority wasn't changed"); }} />
            <span className="tk-id mono" title={t.id}>#{t.id.slice(-8)}</span>
          </div>
        </div>
      )}
    </article>
  );
}

/** Discord sign-in, when the owner set it up: who is signed in, or the
 *  button. Signed in, reports carry the person's Discord name and follow
 *  them to their other devices. */
function DiscordRow() {
  const { enabled, required, user, code, error, signIn, signOut, cancel } = useDiscord();
  if (!enabled && !user) return null;
  if (user) {
    return (
      <div className="tk-discord in">
        <Icon name="discord" size={15} />
        <span>Signed in as <b>{user.name}</b>. Your reports follow you to any device.</span>
        <button className="btn sm ghost" onClick={signOut}>sign out</button>
      </div>
    );
  }
  if (code) {
    return (
      <div className="tk-discord wait">
        <Icon name="discord" size={15} />
        <span>Finish in your browser. It should show the code <b className="mono">{code}</b>.</span>
        <button className="btn sm ghost" onClick={cancel}>cancel</button>
      </div>
    );
  }
  return (
    <div className={`tk-discord ${required ? "need" : ""}`}>
      <Icon name="discord" size={15} />
      <span>{error || (required ? "Sign in with Discord to send a report." : "Sign in with Discord to see your reports on any device. Optional.")}</span>
      <button className="btn sm discord" onClick={() => void signIn()}>sign in</button>
    </div>
  );
}

/** "Report a problem": send a report (with how urgent it is), then follow it
 *  like a ticket: its status, replies from Rove, your own follow-ups. */
export function ReportDialog() {
  const { open, prefill, tab, focus, hide, setTab } = useReport();
  const toast = useStore((s) => s.toast);
  const page = useStore((s) => s.page);
  const instances = useStore((s) => s.instances);
  const { tickets, unread, loaded, error, refresh, markSeen } = useTickets();
  const discord = useDiscord();
  const mustSignIn = discord.enabled && discord.required && !discord.user;
  const [text, setText] = useState("");
  const cookie = looksLikeCookie(text);
  const [priority, setPriority] = useState<Priority>("low");
  const [include, setInclude] = useState(true);
  const [showSent, setShowSent] = useState(false);
  const [sending, setSending] = useState(false);
  const [expanded, setExpanded] = useState<string | null>(null);
  // Replies that were new when the list was opened keep their badge until it closes.
  const [freshIds, setFreshIds] = useState<string[]>([]);
  const errors = open ? recentErrors() : [];

  useEffect(() => { watchTickets(); }, []);
  useEffect(() => { if (open) void discord.load(); }, [open]);
  useEffect(() => {
    if (open) { setText(prefill ? `It said: ${prefill}\n\n` : ""); setPriority("low"); setShowSent(false); }
  }, [open, prefill]);
  useEffect(() => {
    if (!open || tab !== "mine") return;
    void refresh();
    const timer = setInterval(() => void refresh(), 20_000);
    return () => clearInterval(timer);
  }, [open, tab]);
  useEffect(() => {
    if (open && tab === "mine" && focus) setExpanded(focus);
  }, [open, tab, focus]);
  useEffect(() => {
    if (!open) { setFreshIds([]); return; }
    if (tab === "mine" && unread.length) {
      setFreshIds((ids) => [...new Set([...ids, ...unread])]);
      setExpanded((id) => id ?? unread[0]);
      markSeen();
    }
  }, [open, tab, unread]);

  const canSend = !sending && !mustSignIn && !cookie && (!!text.trim() || (include && errors.length > 0));
  const send = async () => {
    if (!canSend) return;
    setSending(true);
    try {
      const id = await sendReport(text.trim(), include ? errors : [], include ? buildReportContext() : { page, url: location.href }, priority);
      setText("");
      setExpanded(id);
      setTab("mine");
      toast("ok", "Report sent", "Replies show up under “your reports”.");
    } catch (e) {
      toast("error", "The report wasn't sent", String((e as Error).message ?? e));
    } finally {
      setSending(false);
    }
  };
  const openCount = tickets.filter(TICKET_OPEN).length;
  const attached = [
    errors.length ? `${errors.length} recent error${errors.length === 1 ? "" : "s"}` : "no errors",
    `${instances.length} client${instances.length === 1 ? "" : "s"}`,
    "console logs",
    "settings and browser",
  ];
  return (
    <Modal open={open} onClose={hide} width={tab === "mine" ? 760 : 620} title={tab === "mine" ? "Your reports" : "Report a problem"}
      subtitle={tab === "new"
        ? "Say what you were doing and what went wrong. You can follow it and add to it afterwards."
        : `${discord.user ? "Every report you sent" : "Reports sent from this device"}: where each one stands, and Rove's replies.`}
      footer={tab === "new" ? (
        <>
          {inWebPage && <a className="btn ghost tk-page-link" href="./report" target="_blank" rel="noreferrer">report page <Icon name="arrowUpRight" size={13} /></a>}
          <button className="btn" onClick={hide}>cancel</button>
          <button className="btn primary" disabled={!canSend} onClick={() => void send()}
            title={mustSignIn ? "Sign in with Discord first" : cookie ? "Take the cookie out first" : "Send (Ctrl+Enter)"}>
            <Icon name="send" size={14} /> {sending ? "sending…" : "send report"}
          </button>
        </>
      ) : (
        <>
          <button className="btn" onClick={() => setTab("new")}><Icon name="plus" size={14} /> new report</button>
          <button className="btn primary" onClick={hide}>done</button>
        </>
      )}>
      <div className="tk-tabs">
        <Segmented<"new" | "mine"> value={tab} onChange={setTab}
          options={[
            { value: "new", label: "new report" },
            { value: "mine", label: <>your reports{tickets.length ? <span className="tk-count">{openCount || tickets.length}</span> : null}{unread.length > 0 && <i className="tk-dot" />}</> },
          ]} />
      </div>
      <DiscordRow />
      {tab === "new" ? (
        <div className="rd-form">
          <label className="rd-field">
            <span className="rd-label">What happened?</span>
            <textarea className="textarea rd-text" rows={6} value={text} onChange={(e) => setText(e.target.value)} autoFocus
              placeholder="e.g. I pressed run in Execute and the client stopped with “attempt to call a nil value”."
              onKeyDown={(e) => { if ((e.metaKey || e.ctrlKey) && e.key === "Enter") { e.preventDefault(); void send(); } }} />
          </label>
          {cookie && <p className="bug-warn"><Icon name="shield" size={14} /> That looks like a Roblox sign-in cookie. Take it out before sending: anyone who has it can use your account.</p>}
          <div className="rd-field">
            <span className="rd-label">How urgent is it?</span>
            <Urgency value={priority} onChange={setPriority} />
          </div>
          <div className={`rd-attach ${include ? "on" : ""}`}>
            <div className="rd-attach-row">
              <Switch on={include} onChange={setInclude} label="Attach details" />
              <div className="rd-attach-text">
                <b>Attach details</b>
                <span>{include ? attached.join(" · ") : "Only your text is sent."}</span>
              </div>
              {include && errors.length > 0 && (
                <button className="btn sm ghost" onClick={() => setShowSent(!showSent)} aria-expanded={showSent}>{showSent ? "hide errors" : "see errors"}</button>
              )}
            </div>
            {include && showSent && errors.length > 0 && (
              <div className="report-errors mono">
                {errors.slice(0, 12).map((e, i) => (
                  <div key={i}><span className="faint">{e.source}</span> {e.text}</div>
                ))}
                {errors.length > 12 && <div className="faint">…and {errors.length - 12} more</div>}
              </div>
            )}
          </div>
          <p className="rd-keys faint"><span className="keys"><kbd>Ctrl</kbd>+<kbd>Enter</kbd> sends. </span>Never paste a cookie or password.</p>
        </div>
      ) : (
        <div className="tk-list">
          {!loaded && tickets.length === 0 ? <div className="tk-empty">Loading…</div>
            : tickets.length === 0 ? (
              <div className="tk-empty">
                <b>{error ? "Couldn't load your reports" : "No reports yet"}</b>
                <span>{error || "When you send one it shows up here, with where it stands and Rove's replies."}</span>
                {!error && <button className="btn sm" onClick={() => setTab("new")}><Icon name="plus" size={13} /> report a problem</button>}
              </div>
            ) : tickets.map((t) => (
              <TicketCard key={t.id} t={t} open={expanded === t.id} fresh={freshIds.includes(t.id)} onToggle={() => setExpanded(expanded === t.id ? null : t.id)} />
            ))}
          {error && tickets.length > 0 && <div className="tk-hint">Couldn't refresh just now: {error}</div>}
        </div>
      )}
    </Modal>
  );
}
