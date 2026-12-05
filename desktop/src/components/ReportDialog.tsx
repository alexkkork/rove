import { useEffect, useLayoutEffect, useRef, useState, type ReactNode, type RefObject } from "react";
import {
  ago, buildReportContext, looksLikeCookie, recentErrors, sendReport, splitTopic, ticketMessage, ticketPriority, useReport, useTickets, watchTickets, TICKET_OPEN,
  type Priority, type Ticket,
} from "../lib/report";
import { useDiscord } from "../lib/discord";
import { useMedia } from "../lib/hooks";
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

const waitingOnYou = (t: Ticket) => TICKET_OPEN(t) && (t.state === "question" || t.thread.at(-1)?.from === "rove");
const lastAt = (t: Ticket) => Math.max(t.at, t.thread.at(-1)?.at ?? 0);

type MineView = "needs" | "open" | "fixed" | "all";
const MINE_VIEWS: { value: MineView; label: string; test: (t: Ticket) => boolean }[] = [
  { value: "needs", label: "needs reply", test: waitingOnYou },
  { value: "open", label: "open", test: TICKET_OPEN },
  { value: "fixed", label: "fixed", test: (t) => t.state === "fixed" },
  { value: "all", label: "all", test: () => true },
];

/** One report in the list: where it stands, its title and the latest message. */
export function TicketRow({ t, on, unread, onPick }: { t: Ticket; on: boolean; unread: boolean; onPick: () => void }) {
  const st = STATES[t.state] ?? { label: t.state, tone: "idle" };
  const { topic, body } = splitTopic(t.text);
  const last = t.thread.at(-1);
  return (
    <button className={`ib-row mine ${on ? "on" : ""} ${unread ? "unread" : ""} ${TICKET_OPEN(t) ? "" : "done"}`} onClick={onPick}
      role="option" aria-selected={on} data-id={t.id}>
      <span className={`ib-row-dot ${unread ? "on" : ""}`} aria-label={unread ? "new reply" : undefined} />
      <span className="ib-row-main">
        <span className="ib-row-top">
          <span className={`ib-state tone-${st.tone}`}><i />{st.label}</span>
          {t.priority !== "low" && <span className={`ib-prio ${t.priority}`}>{t.priority}</span>}
          <span className="ib-row-when" title={new Date(lastAt(t)).toLocaleString()}>{ago(lastAt(t))}</span>
        </span>
        <span className="ib-row-title">{body || "No description; errors and details attached."}</span>
        {last && <span className="ib-row-last"><b>{last.from === "rove" ? "Rove" : "You"}:</b> {last.text}</span>}
        {(topic || unread || waitingOnYou(t)) && (
          <span className="ib-row-meta">
            {topic && <span className="ib-topic">{topic.split(" · ")[0]}</span>}
            {unread ? <span className="ib-needs">new reply</span> : waitingOnYou(t) ? <span className="ib-needs">your turn</span> : null}
          </span>
        )}
      </span>
    </button>
  );
}

/** One of the sender's own reports, open: where it stands, the conversation
 *  with Rove and a reply box that is always there. */
function TicketConversation({ t, narrow, draft, setDraft, onBack }: { t: Ticket; narrow: boolean; draft: string; setDraft: (v: string) => void; onBack: () => void }) {
  const toast = useStore((s) => s.toast);
  const [busy, setBusy] = useState(false);
  const st = STATES[t.state] ?? { label: t.state, tone: "idle" };
  const { topic, body } = splitTopic(t.text);
  const scroller = useRef<HTMLDivElement>(null);
  // Newest at the bottom, next to the reply box.
  useLayoutEffect(() => {
    const el = scroller.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [t.id, t.thread.length]);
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
  const send = () => run(async () => { await ticketMessage(t.id, draft.trim()); setDraft(""); }, "The message wasn't sent");
  const yourTurn = waitingOnYou(t);
  return (
    <div className="ib-conv">
      <header className="ib-conv-head">
        <div className="ib-conv-title-row">
          {narrow && <button className="ib-back" onClick={onBack} aria-label="Back to your reports"><Icon name="arrowLeft" size={18} /></button>}
          <div className="ib-conv-title">
            <div className="ib-conv-who">
              <span className={`ib-state big tone-${st.tone}`}><i />{st.label}</span>
              <span className="faint" title={new Date(t.at).toLocaleString()}>sent {ago(t.at)}</span>
              {topic && <span className="ib-topic">{topic}</span>}
              <span className="mono faint ib-tid" title={t.id}>#{t.id.slice(-8)}</span>
            </div>
            <h2>{body || "No description; errors and details attached."}</h2>
          </div>
        </div>
        <Progress state={t.state} />
      </header>

      <div className="ib-conv-scroll" ref={scroller}>
        <div className="ib-conv-inner">
          <div className="ib-thread selectable">
            <div className="ib-msg me first">
              <span className="ib-msg-who">Your report · {ago(t.at)}</span>
              {body || "No description; errors and details attached."}
            </div>
            {t.thread.map((m, i) => (
              <div key={i} className={`ib-msg ${m.from === "you" ? "me" : "them rove"}`}>
                <span className="ib-msg-who" title={new Date(m.at).toLocaleString()}>{m.from === "rove" ? <><i className="tk-mark" />Rove</> : "You"} · {ago(m.at)}</span>
                {m.text}
              </div>
            ))}
            {t.thread.length === 0 && (
              <p className="ib-quiet">{TICKET_OPEN(t) ? "Rove answers here. Add anything that helps: what you clicked, which game, what you expected." : "This one is closed. Write below if it's still happening."}</p>
            )}
          </div>
        </div>
      </div>

      <footer className="ib-composer">
        <ChatBox value={draft} onChange={setDraft} onSend={() => void send()} busy={busy} label="Your message to Rove" max={200}
          placeholder={yourTurn ? "Reply to Rove…" : TICKET_OPEN(t) ? "Add something for Rove…" : "Still happening? Tell Rove…"}
          foot={(
            <span className="ib-urg">
              <span>Urgency</span>
              <span className="ib-prio-pick" role="group" aria-label="How urgent is it?">
                {PRIORITIES.map((p) => (
                  <button key={p.value} type="button" className={`${p.value} ${t.priority === p.value ? "on" : ""}`} aria-pressed={t.priority === p.value}
                    disabled={busy || t.priority === p.value} title={p.hint}
                    onClick={() => void run(() => ticketPriority(t.id, p.value), "The priority wasn't changed")}>
                    {p.value}
                  </button>
                ))}
              </span>
            </span>
          )} />
      </footer>
    </div>
  );
}

/** The sender's own reports as an inbox, like the owner's: the list (search,
 *  needs reply / open / fixed / all, a marker on new replies) and the open
 *  report beside it. On a phone the list and the report each fill the space. */
export function TicketInbox({ tickets, unread, loaded, error, selected, onSelect, onNew, className = "" }: {
  tickets: Ticket[];
  /** Reports with a reply the sender hasn't looked at. */
  unread: string[];
  loaded: boolean;
  error: string;
  selected: string | null;
  onSelect: (id: string | null) => void;
  onNew?: () => void;
  className?: string;
}) {
  const narrow = useMedia("(max-width: 899px)");
  const [view, setView] = useState<MineView>("all");
  const [query, setQuery] = useState("");
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  const [read, setRead] = useState<string[]>([]);
  const list = useRef<HTMLDivElement>(null);
  const q = query.trim().toLowerCase();
  const found = tickets.filter((t) => !q || JSON.stringify([t.id, t.text, t.thread]).toLowerCase().includes(q));
  const shown = found
    .filter(MINE_VIEWS.find((v) => v.value === view)!.test)
    .sort((a, b) => Number(unread.includes(b.id)) - Number(unread.includes(a.id)) || Number(waitingOnYou(b)) - Number(waitingOnYou(a)) || lastAt(b) - lastAt(a));
  const current = tickets.find((t) => t.id === selected) ?? null;
  const isUnread = (id: string) => unread.includes(id) && !read.includes(id);
  const pick = (id: string) => { setRead((r) => (r.includes(id) ? r : [...r, id])); onSelect(id); };

  // On a wide screen a report is always open: the one asked for, else the first.
  useEffect(() => {
    if (narrow || !tickets.length) return;
    if (!current) { const first = shown[0] ?? tickets[0]; if (first) pick(first.id); }
  }, [narrow, tickets, selected, view, q]);
  useEffect(() => { if (selected) setRead((r) => (r.includes(selected) ? r : [...r, selected])); }, [selected]);

  const step = (dir: 1 | -1) => {
    if (!shown.length) return;
    const i = current ? shown.findIndex((t) => t.id === current.id) : -1;
    const next = shown[Math.max(0, Math.min(shown.length - 1, i < 0 ? 0 : i + dir))];
    pick(next.id);
    requestAnimationFrame(() => (list.current?.querySelector(`[data-id="${next.id}"]`) as HTMLElement | null)?.focus());
  };
  const inDetail = narrow && !!current;
  return (
    <div className={`ib ib-mine ${narrow ? "narrow" : ""} ${inDetail ? "in-detail" : ""} ${className}`}>
      <div className="ib-body">
        <aside className="ib-side">
          <div className="ib-search">
            <Icon name="search" size={15} />
            <input className="input" placeholder="Search your reports…" value={query} onChange={(e) => setQuery(e.target.value)} aria-label="Search your reports" />
            {query && <button className="ib-clear" onClick={() => setQuery("")} aria-label="Clear search"><Icon name="x" size={13} /></button>}
          </div>
          <nav className="ib-tabs" role="tablist" aria-label="Show">
            {MINE_VIEWS.map((v) => {
              const n = found.filter(v.test).length;
              return (
                <button key={v.value} role="tab" aria-selected={view === v.value} className={`ib-tab ${view === v.value ? "on" : ""} ${v.value === "needs" && n ? "hot" : ""}`} onClick={() => setView(v.value)}>
                  {v.label}<span className="ib-tab-n">{n}</span>
                </button>
              );
            })}
          </nav>
          <div className="ib-list ib-list-mine" ref={list} role="listbox" aria-label="Your reports"
            onKeyDown={(e) => { if (e.key === "ArrowDown" || e.key === "ArrowUp") { e.preventDefault(); step(e.key === "ArrowDown" ? 1 : -1); } }}>
            {!loaded && !tickets.length ? (
              <div className="ib-skel">{[0, 1, 2].map((i) => <div key={i} className="skel" />)}</div>
            ) : !tickets.length ? (
              <div className="ib-empty">
                <b>{error ? "Couldn't load your reports" : "No reports yet"}</b>
                <span>{error || "When you send one it shows up here, with where it stands and Rove's replies."}</span>
                {!error && onNew && <button className="btn sm" onClick={onNew}><Icon name="plus" size={13} /> report a problem</button>}
              </div>
            ) : !shown.length ? (
              <div className="ib-empty">
                <b>{q ? "Nothing matches" : view === "needs" ? "Nothing waiting on you" : view === "fixed" ? "Nothing fixed yet" : "Nothing open"}</b>
                <span>{q ? "Try other words." : view === "needs" ? "When Rove asks you something it shows up here." : "Your other reports are under “all”."}</span>
              </div>
            ) : shown.map((t) => <TicketRow key={t.id} t={t} on={current?.id === t.id} unread={isUnread(t.id)} onPick={() => pick(t.id)} />)}
          </div>
          {error && tickets.length > 0 && <div className="ib-keys">Couldn't refresh just now: {error}</div>}
        </aside>
        <main className="ib-detail">
          {current ? (
            <TicketConversation key={current.id} t={current} narrow={narrow} draft={drafts[current.id] ?? ""}
              setDraft={(v) => setDrafts((d) => ({ ...d, [current.id]: v }))} onBack={() => onSelect(null)} />
          ) : (
            <div className="ib-none">
              <Icon name="inbox" size={28} />
              <b>{tickets.length ? "Pick a report" : "Your reports show up here"}</b>
              <span>The conversation with Rove opens here, with a box to reply.</span>
            </div>
          )}
        </main>
      </div>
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
  const [selected, setSelected] = useState<string | null>(null);
  const narrow = useMedia("(max-width: 899px)");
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
    if (open && tab === "mine" && focus) setSelected(focus);
  }, [open, tab, focus]);
  useEffect(() => {
    if (!open) { setFreshIds([]); setSelected(null); return; }
    if (tab === "mine" && unread.length) {
      setFreshIds((ids) => [...new Set([...ids, ...unread])]);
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
      setSelected(id);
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
  const mine = tab === "mine";
  const tabs = (
    <div className="tk-tabs">
      <Segmented<"new" | "mine"> value={tab} onChange={setTab}
        options={[
          { value: "new", label: "new report" },
          { value: "mine", label: <>your reports{tickets.length ? <span className="tk-count">{openCount || tickets.length}</span> : null}{unread.length > 0 && <i className="tk-dot" />}</> },
        ]} />
      {mine && <span className="rp-spacer" />}
      {mine && <button className="btn sm" onClick={hide}>done</button>}
    </div>
  );
  return (
    <Modal open={open} onClose={hide} width={mine ? 1120 : 620} title={mine ? "Your reports" : "Report a problem"}
      className={mine ? `rd-big ${narrow && selected ? "rd-in-report" : ""}` : undefined}
      subtitle={mine ? undefined : "Say what you were doing and what went wrong. You can follow it and add to it afterwards."}
      footer={mine ? undefined : (
        <>
          {inWebPage && <a className="btn ghost tk-page-link" href="./report" target="_blank" rel="noreferrer">report page <Icon name="arrowUpRight" size={13} /></a>}
          <button className="btn" onClick={hide}>cancel</button>
          <button className="btn primary" disabled={!canSend} onClick={() => void send()}
            title={mustSignIn ? "Sign in with Discord first" : cookie ? "Take the cookie out first" : "Send (Ctrl+Enter)"}>
            <Icon name="send" size={14} /> {sending ? "sending…" : "send report"}
          </button>
        </>
      )}>
      {tabs}
      <DiscordRow />
      {!mine ? (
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
        <TicketInbox className="rd-inbox" tickets={tickets} unread={freshIds} loaded={loaded} error={error}
          selected={selected} onSelect={setSelected} onNew={() => setTab("new")} />
      )}
    </Modal>
  );
}
