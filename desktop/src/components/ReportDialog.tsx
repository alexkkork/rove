import { useEffect, useRef, useState } from "react";
import {
  buildReportContext, looksLikeCookie, recentErrors, sendReport, ticketMessage, ticketPriority, useReport, useTickets, watchTickets, TICKET_OPEN,
  type Priority, type Ticket,
} from "../lib/report";
import { useDiscord } from "../lib/discord";
import { useStore } from "../lib/store";
import { Modal, Segmented } from "./Controls";
import { Icon } from "./Icon";

const inWebPage = typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window);

const PRIORITIES: { value: Priority; label: string; hint: string }[] = [
  { value: "low", label: "low", hint: "No rush. It gets fixed when there's time." },
  { value: "medium", label: "medium", hint: "It gets in my way. Looked at soon." },
  { value: "high", label: "high", hint: "I can't use Rove. Looked at first." },
];

const STATES: Record<string, { label: string; tone: string }> = {
  new: { label: "waiting", tone: "idle" },
  seen: { label: "seen", tone: "info" },
  working: { label: "being fixed", tone: "warn" },
  fixed: { label: "fixed", tone: "ok" },
  wontfix: { label: "closed", tone: "idle" },
  question: { label: "Rove asked you something", tone: "ask" },
};

function ago(at: number): string {
  const s = Math.max(0, Math.round((Date.now() - at) / 1000));
  if (s < 60) return "just now";
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  if (s < 86400) return `${Math.floor(s / 3600)} h ago`;
  return new Date(at).toLocaleDateString(undefined, { month: "short", day: "numeric" });
}

/** One of the sender's own reports, as a conversation: the report itself,
 *  Rove's replies and yours, with a reply box at the bottom. */
export function TicketCard({ t, open, fresh, onToggle }: { t: Ticket; open: boolean; fresh: boolean; onToggle: () => void }) {
  const toast = useStore((s) => s.toast);
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const st = STATES[t.state] ?? { label: t.state, tone: "idle" };
  const end = useRef<HTMLDivElement>(null);
  const box = useRef<HTMLTextAreaElement>(null);
  useEffect(() => {
    if (open) end.current?.scrollIntoView({ block: "nearest" });
  }, [open, t.thread.length]);
  useEffect(() => {
    const el = box.current;
    if (!el) return;
    el.style.height = "0px";
    el.style.height = `${Math.min(180, Math.max(48, el.scrollHeight))}px`;
  }, [text, open]);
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
  const waitingOnYou = last?.from === "rove" || t.state === "question";
  return (
    <div className={`tk-card tone-${st.tone} ${open ? "open" : ""}`}>
      <button className="tk-top" onClick={onToggle} aria-expanded={open}>
        <span className={`rp-state tone-${st.tone}`}><i />{st.label}</span>
        <span className={`rp-prio ${t.priority}`}>{t.priority.toUpperCase()}</span>
        {fresh && <span className="tk-new">new reply</span>}
        <span className="rp-spacer" />
        <span className="rp-when">{ago(last?.at ?? t.at)}</span>
      </button>
      {!open && (
        <button className="tk-preview" onClick={onToggle}>
          <span className="tk-preview-text">{t.text || "No description; errors and details attached."}</span>
          {last && (
            <span className={`tk-preview-last ${last.from}`}>
              <span className="tk-clamp"><b>{last.from === "rove" ? "Rove" : "You"}:</b> {last.text}</span>
            </span>
          )}
          {waitingOnYou && TICKET_OPEN(t) && <span className="tk-preview-cta">reply →</span>}
        </button>
      )}
      {open && (
        <div className="tk-body">
          <div className="tk-thread">
            <div className="tk-msg you first">
              <span className="tk-who">your report · {ago(t.at)}</span>
              {t.text || "No description; errors and details attached."}
            </div>
            {t.thread.map((m, i) => (
              <div key={i} className={`tk-msg ${m.from}`}>
                <span className="tk-who">{m.from === "rove" ? "Rove" : "you"} · {ago(m.at)}</span>
                {m.text}
              </div>
            ))}
            {t.thread.length === 0 && (
              <div className="tk-hint">{TICKET_OPEN(t) ? "Rove replies here. Add anything that helps: what you clicked, which game, what you expected." : "This one is closed. Write below if it's still happening."}</div>
            )}
            <div ref={end} />
          </div>
          <div className="tk-reply">
            <textarea ref={box} className="textarea" value={text} placeholder={waitingOnYou ? "Reply to Rove…" : "Add a message for Rove…"} onChange={(e) => setText(e.target.value)}
              onKeyDown={(e) => { if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) { e.preventDefault(); if (text.trim() && !busy) void send(); } }} />
            <button className="btn primary" disabled={busy || !text.trim()} onClick={send}><Icon name="upload" size={14} /> {busy ? "sending…" : "send"}</button>
          </div>
          <div className="tk-urgency">
            <span className="faint">How urgent is it?</span>
            <Segmented<Priority> value={t.priority} options={PRIORITIES.map((p) => ({ value: p.value, label: p.label }))}
              onChange={(p) => { if (p !== t.priority && !busy) void run(() => ticketPriority(t.id, p), "The priority wasn't changed"); }} />
            <span className="faint tk-id mono">Enter to send · Shift+Enter for a new line · #{t.id.slice(-8)}</span>
          </div>
        </div>
      )}
    </div>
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
        <span>signed in as <b>{user.name}</b></span>
        <span className="rp-spacer" />
        <button className="btn sm ghost" onClick={signOut}>sign out</button>
      </div>
    );
  }
  if (code) {
    return (
      <div className="tk-discord wait">
        <Icon name="discord" size={15} />
        <span>Finish in your browser. It should show the code <b className="mono">{code}</b>.</span>
        <span className="rp-spacer" />
        <button className="btn sm ghost" onClick={cancel}>cancel</button>
      </div>
    );
  }
  return (
    <div className={`tk-discord ${required ? "need" : ""}`}>
      <Icon name="discord" size={15} />
      <span>{error || (required ? "Sign in with Discord to send a report." : "Sign in to see your reports on any device. Optional.")}</span>
      <span className="rp-spacer" />
      <button className="btn sm discord" onClick={() => void signIn()}>sign in with Discord</button>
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
  const [sending, setSending] = useState(false);
  const [expanded, setExpanded] = useState<string | null>(null);
  // Replies that were new when the list was opened keep their badge until it closes.
  const [freshIds, setFreshIds] = useState<string[]>([]);
  const errors = open ? recentErrors() : [];

  useEffect(() => { watchTickets(); }, []);
  useEffect(() => { if (open) void discord.load(); }, [open]);
  useEffect(() => {
    if (open) { setText(prefill ? `It said: ${prefill}\n\n` : ""); setPriority("low"); }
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

  const send = async () => {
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
  return (
    <Modal open={open} onClose={hide} width={tab === "mine" ? 880 : 640} title={tab === "mine" ? "Your reports" : "Report a problem"}
      subtitle={tab === "new"
        ? "Say what you were doing and what went wrong. You can follow it, add to it and change how urgent it is afterwards."
        : discord.user ? "Your reports: where each one stands, and replies from Rove." : "Your reports from this device: where each one stands, and replies from Rove."}
      footer={tab === "new" ? (
        <>
          {inWebPage && <a className="btn ghost tk-page-link" href="./report" target="_blank" rel="noreferrer">open the report page <Icon name="arrowUpRight" size={13} /></a>}
          <button className="btn" onClick={hide}>cancel</button>
          <button className="btn primary" disabled={sending || mustSignIn || cookie || (!text.trim() && !(include && errors.length))} onClick={send}
            title={mustSignIn ? "Sign in with Discord first" : cookie ? "Take the cookie out first" : undefined}>
            <Icon name="upload" size={14} /> {sending ? "sending…" : "send report"}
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
            { value: "mine", label: <>your reports{tickets.length ? ` · ${openCount || tickets.length}` : ""}{unread.length > 0 && <i className="tk-dot" />}</> },
          ]} />
      </div>
      <DiscordRow />
      {tab === "new" ? (
        <>
          <textarea className="textarea" rows={6} value={text} onChange={(e) => setText(e.target.value)} autoFocus
            placeholder="e.g. I pressed run in Execute and the client stopped with …" />
          {cookie && <p className="bug-warn"><Icon name="shield" size={14} /> That looks like a Roblox sign-in cookie. Take it out before sending: anyone who has it can use your account.</p>}
          <div className="tk-urgency">
            <span className="faint">How urgent is it?</span>
            <Segmented<Priority> value={priority} onChange={setPriority} options={PRIORITIES.map((p) => ({ value: p.value, label: p.label }))} />
            <span className="faint tk-urgency-hint">{PRIORITIES.find((p) => p.value === priority)!.hint}</span>
          </div>
          <label className="row" style={{ gap: 8, fontSize: 13, cursor: "pointer" }}>
            <input type="checkbox" checked={include} onChange={(e) => setInclude(e.target.checked)} />
            include details: the last {errors.length} error{errors.length === 1 ? "" : "s"}, your {instances.length} client{instances.length === 1 ? "" : "s"} (game, server id, status), every client's console log, settings and browser
          </label>
          {include && errors.length > 0 && (
            <div className="report-errors mono">
              {errors.slice(0, 12).map((e, i) => (
                <div key={i}><span className="faint">{e.source}</span> {e.text}</div>
              ))}
              {errors.length > 12 && <div className="faint">…and {errors.length - 12} more</div>}
            </div>
          )}
        </>
      ) : (
        <div className="tk-list">
          {!loaded && tickets.length === 0 ? <div className="tk-empty">Loading…</div>
            : tickets.length === 0 ? (
              <div className="tk-empty">
                {error ? `Couldn't load your reports: ${error}` : "Nothing here yet. When you send a report it shows up here, with its status and any replies."}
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
