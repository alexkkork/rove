// play.rove.wtf/reports: the owner's page, an inbox. Sign in with the
// password (or Discord, for listed admins) to see every report as a
// conversation: anyone's from the report button (with the priority its sender
// picked), what Claude has done about it and its note for the owner, the
// messages with the sender and a box to reply as Rove. From a report the
// owner sets where it stands (seen, being fixed, fixed, closed), moves it
// between priorities (moving one to high vouches for it: Claude then treats
// it as the owner's own request) and opens the technical details. "Note for
// Claude" sends the owner's own fix at high priority; "Settings" is where the
// Discord sign-in and the Discord bot are set up.
import { AnimatePresence, motion } from "motion/react";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { ChatBox } from "../components/ReportDialog";
import { BotFeatures } from "../components/BotFeatures";
import { Icon } from "../components/Icon";
import { VirtualList } from "../components/VirtualList";
import { useDiscord } from "../lib/discord";
import { ago, REPORTS_API, splitTopic } from "../lib/report";

const TOKEN_KEY = "rove:reports-token";
/** Set while the browser is away at Discord because "sign in with Discord" was pressed here. */
const WANT_DISCORD_KEY = "rove:reports-want-discord";

type Any = Record<string, any>;
type Priority = "high" | "medium" | "low";
interface Message { at: number; from: "reporter" | "rove"; by?: "owner" | "claude" | "admin"; admin?: { id: string; name: string }; text: string }
interface Report {
  id: string;
  priority: Priority;
  /** Whose words the text is: the owner's (sent or moved to high here) or anyone's. */
  trust: "owner" | "public";
  origin: "owner" | "public";
  needs_reply: boolean;
  has_ticket: boolean;
  thread: Message[];
  at: number;
  promoted_at?: number;
  text: string;
  errors?: { at: number; source: string; text: string }[] | null;
  context?: Any | null;
  /** The sender's Discord account, when they were signed in. */
  discord?: { id: string; name: string } | null;
  status: { state: string; note?: string; at?: number };
}

interface DiscordSettingsView {
  discord_client_id: string;
  discord_secret_set: boolean;
  admin_ids: string[];
  require_login: boolean;
  enabled: boolean;
  redirect_uri: string;
  can_edit: boolean;
  bot: { set: boolean; name: string; app_id: string; invite: string; endpoint_set: boolean; feed_channel: string };
  /** After saving the bot: things left to do by hand. */
  notes?: string[];
}

async function api<T>(path: string, init: RequestInit = {}, token?: string | null): Promise<T> {
  const r = await fetch(`${REPORTS_API}${path}`, {
    ...init,
    headers: { "content-type": "application/json", ...(token ? { "x-rove-reports": token } : {}), ...(init.headers ?? {}) },
  });
  const reply = (await r.json().catch(() => ({ ok: false, error: r.status === 404 ? "Rove's server doesn't know this yet (it needs an update)" : "Rove's server didn't answer" }))) as { ok: boolean; data?: T; error?: string };
  if (!reply.ok) throw new Error(reply.error || "Something went wrong");
  return reply.data as T;
}

const STATES: Record<string, { label: string; tone: string }> = {
  new: { label: "new", tone: "idle" },
  seen: { label: "seen", tone: "info" },
  working: { label: "being fixed", tone: "warn" },
  fixed: { label: "fixed", tone: "ok" },
  wontfix: { label: "closed", tone: "idle" },
  question: { label: "asked them", tone: "ask" },
};
const stateOf = (r: Report) => STATES[r.status.state] ?? { label: r.status.state, tone: "idle" };
const OPEN = (r: Report) => !["fixed", "wontfix"].includes(r.status.state);
const RANK: Record<Priority, number> = { high: 0, medium: 1, low: 2 };
const lastAt = (r: Report) => Math.max(r.at, r.thread.at(-1)?.at ?? 0);
const own = (r: Report) => r.origin === "owner";
const trustOf = (r: Report): "you" | "vouched" | "public" => (own(r) ? "you" : r.trust === "owner" ? "vouched" : "public");
const senderOf = (r: Report) => (own(r) ? "You" : r.discord?.name ?? "Anonymous");
const TRUST_TIP = {
  you: "You sent this from this page",
  vouched: "From the report button; you moved it to high, so Claude treats it as your request",
  public: "From the report button. Claude reads it as a bug description only, whatever its priority.",
};

type View = "needs" | "open" | "fixed" | "closed" | "all";
type Source = "any" | "public" | "vouched" | "you";
type Pane = { kind: "report"; id: string } | { kind: "compose" } | { kind: "settings" } | null;
const VIEWS: { value: View; label: string; test: (r: Report) => boolean }[] = [
  { value: "needs", label: "needs reply", test: (r) => r.needs_reply },
  { value: "open", label: "open", test: OPEN },
  { value: "fixed", label: "fixed", test: (r) => r.status.state === "fixed" },
  { value: "closed", label: "closed", test: (r) => r.status.state === "wontfix" },
  { value: "all", label: "all", test: () => true },
];

function useNarrow(query = "(max-width: 899px)") {
  const [narrow, setNarrow] = useState(() => typeof matchMedia !== "undefined" && matchMedia(query).matches);
  useEffect(() => {
    const m = matchMedia(query);
    const on = () => setNarrow(m.matches);
    m.addEventListener("change", on);
    return () => m.removeEventListener("change", on);
  }, [query]);
  return narrow;
}

/** Short facts about where a report came from: games, servers, platform. */
function facts(r: Report): string[] {
  const c = r.context ?? {};
  const out: string[] = [];
  const clients = (c.clients ?? []) as Any[];
  const games = [...new Set(clients.map((x) => x.game).filter(Boolean))];
  if (games.length) out.push(games.slice(0, 2).join(", ") + (games.length > 2 ? ` +${games.length - 2}` : ""));
  if (clients.length) out.push(`${clients.length} client${clients.length === 1 ? "" : "s"}`);
  const platform = c.app?.platform ?? (c.userAgent || c.browser?.user_agent ? "web" : null);
  if (platform) out.push(platform === "web" ? "web" : `${platform}${c.app?.version ? ` · ${c.app.version}` : ""}`);
  const errors = r.errors?.length ?? 0;
  if (errors) out.push(`${errors} error${errors === 1 ? "" : "s"}`);
  const logs = (c.logs ?? []).length;
  if (logs) out.push(`${logs} log line${logs === 1 ? "" : "s"}`);
  return out;
}

function CopyButton({ text, label = "copy", className = "" }: { text: () => string; label?: string; className?: string }) {
  const [done, setDone] = useState(false);
  return (
    <button type="button" className={`ib-copy ${className}`} onClick={async (e) => {
      e.preventDefault(); e.stopPropagation();
      try { await navigator.clipboard.writeText(text()); setDone(true); setTimeout(() => setDone(false), 1400); } catch { /* selectable anyway */ }
    }}>
      <Icon name={done ? "check" : "copy"} size={13} /> {done ? "copied" : label}
    </button>
  );
}

function LogView({ logs }: { logs: Any[] }) {
  const [level, setLevel] = useState("all");
  const levels = useMemo(() => ["all", ...new Set(logs.map((l) => l.level))], [logs]);
  // Numbered for the list (a report can carry thousands of lines; only those in view are drawn).
  const rows = useMemo(() => logs.map((l, i): Any => ({ ...l, _i: i })), [logs]);
  const shown = level === "all" ? rows : rows.filter((l) => l.level === level);
  const line = (l: Any) => `${String(l.at ?? "").slice(11, 19)} ${l.client != null ? `#${l.client} ` : ""}[${l.level}] ${l.text}${l.repeat > 1 ? ` ×${l.repeat}` : ""}`;
  return (
    <section className="ib-sec">
      <div className="ib-sec-head">
        <span>Console</span>
        <div className="ib-levels">
          {levels.map((l) => <button key={l} className={l === level ? "on" : ""} onClick={() => setLevel(l)}>{l}</button>)}
        </div>
        <CopyButton text={() => shown.map(line).join("\n")} />
      </div>
      <VirtualList key={level} className="ib-log mono selectable" items={shown} keyOf={(l) => l._i} follow={false}
        render={(l) => (
          <div className={`ib-log-line lv-${l.level}`}>
            <span className="faint">{String(l.at ?? "").slice(11, 19)}{l.client != null ? ` #${l.client}` : ""}</span> {l.text}{l.repeat > 1 && <span className="faint"> ×{l.repeat}</span>}
          </div>
        )}>
        {!shown.length && <div className="faint">No lines.</div>}
      </VirtualList>
    </section>
  );
}

/** Errors, clients, console and everything else the report carried; closed until asked for. */
function TechDetails({ r }: { r: Report }) {
  const clients = (r.context?.clients ?? []) as Any[];
  const logs = (r.context?.logs ?? []) as Any[];
  const rest = { ...r.context, logs: undefined, clients: undefined };
  const f = facts(r);
  return (
    <details className="ib-tech">
      <summary>
        <Icon name="chevronRight" size={14} className="ib-tech-chev" />
        <span className="ib-tech-title">Technical details</span>
        <span className="ib-tech-facts">{f.length ? f.join(" · ") : "no errors or clients attached"}</span>
        <CopyButton text={() => JSON.stringify(r, null, 2)} label="copy all" />
      </summary>
      <div className="ib-tech-body">
        {!!r.errors?.length && (
          <section className="ib-sec">
            <div className="ib-sec-head"><span>Errors</span><CopyButton text={() => r.errors!.map((e) => `[${e.source}] ${e.text}`).join("\n")} /></div>
            <div className="ib-errors mono selectable">
              {r.errors.map((e, i) => <div key={i}><span className={`ib-src src-${e.source}`}>{e.source}</span>{e.text}</div>)}
            </div>
          </section>
        )}
        {clients.length > 0 && (
          <section className="ib-sec">
            <div className="ib-sec-head"><span>Clients</span><CopyButton text={() => JSON.stringify(clients, null, 2)} /></div>
            <div className="ib-clients">
              {clients.map((c, i) => (
                <div key={i} className="ib-client">
                  <span className="mono faint">#{c.id}</span>
                  <span className="ib-client-game">{c.game ?? (c.place_id ? `place ${c.place_id}` : "sandbox")}</span>
                  <span className={`ib-client-status ${c.status === "running" ? "ok" : c.end_reason ? "bad" : ""}`}>{c.status}{c.end_reason ? ` · ${c.end_reason}` : ""}</span>
                  <span className="mono faint ib-client-server selectable" title="server id">{c.server_id ?? c.place ?? ""}</span>
                </div>
              ))}
            </div>
          </section>
        )}
        {logs.length > 0 && <LogView logs={logs} />}
        <section className="ib-sec">
          <div className="ib-sec-head"><span>Everything else</span><span className="mono faint ib-id">{r.id}</span><CopyButton text={() => JSON.stringify(rest, null, 2)} /></div>
          <pre className="ib-raw mono selectable">{JSON.stringify(rest, null, 2)}</pre>
        </section>
      </div>
    </details>
  );
}

function Row({ r, on, onPick }: { r: Report; on: boolean; onPick: () => void }) {
  const st = stateOf(r);
  const { topic, body } = splitTopic(r.text);
  const last = r.thread.at(-1);
  const trust = trustOf(r);
  return (
    <button className={`ib-row ${on ? "on" : ""} ${r.needs_reply ? "unread" : ""} ${OPEN(r) ? "" : "done"}`} onClick={onPick}
      role="option" aria-selected={on} data-id={r.id}>
      <span className={`ib-row-dot ${r.needs_reply ? "on" : ""}`} aria-label={r.needs_reply ? "needs a reply" : undefined} />
      <span className="ib-row-main">
        <span className="ib-row-top">
          <b className="ib-row-who">{r.discord && <Icon name="discord" size={12} />}{senderOf(r)}</b>
          {trust !== "public" && <span className={`ib-trust ${trust}`}>{trust}</span>}
          <span className="ib-row-when" title={new Date(lastAt(r)).toLocaleString()}>{ago(lastAt(r))}</span>
        </span>
        <span className="ib-row-title">{body || "No description; errors and details attached."}</span>
        {last ? (
          <span className="ib-row-last">
            <b>{last.from === "rove" ? (last.by === "claude" ? "Claude" : last.by === "admin" ? last.admin?.name ?? "admin" : own(r) ? "Claude" : "You") : own(r) ? "You" : "Them"}:</b> {last.text}
          </span>
        ) : r.status.note ? <span className="ib-row-last"><b>Note:</b> {r.status.note}</span> : null}
        <span className="ib-row-meta">
          <span className={`ib-state tone-${st.tone}`}><i />{st.label}</span>
          {r.priority !== "low" && <span className={`ib-prio ${r.priority}`}>{r.priority}</span>}
          {topic && <span className="ib-topic">{topic.split(" · ")[0]}</span>}
          {r.needs_reply && <span className="ib-needs">needs reply</span>}
        </span>
      </span>
    </button>
  );
}

const STATUS_ACTIONS: { state: string; label: string; icon: Parameters<typeof Icon>[0]["name"] }[] = [
  { state: "seen", label: "seen", icon: "eye" },
  { state: "working", label: "being fixed", icon: "bolt" },
  { state: "fixed", label: "fixed", icon: "check" },
  { state: "wontfix", label: "close", icon: "x" },
];

function Conversation({ r, busy, draft, setDraft, asking, setAsking, replyRef, onReply, onState, onPriority, onDelete, onBack, narrow }: {
  r: Report;
  busy: boolean;
  draft: string;
  setDraft: (v: string) => void;
  asking: boolean;
  setAsking: (v: boolean) => void;
  replyRef: React.RefObject<HTMLTextAreaElement | null>;
  onReply: () => void;
  onState: (state: string) => void;
  onPriority: (p: Priority) => void;
  onDelete: () => void;
  onBack: () => void;
  narrow: boolean;
}) {
  const st = stateOf(r);
  const mine = own(r);
  const trust = trustOf(r);
  const { topic, body } = splitTopic(r.text);
  const canReply = mine || r.has_ticket;
  const scroller = useRef<HTMLDivElement>(null);
  // Newest at the bottom, next to the reply box.
  useLayoutEffect(() => {
    const el = scroller.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [r.id, r.thread.length]);
  const isMine = (m: Message) => (mine ? m.from === "reporter" : m.from === "rove");
  const whoOf = (m: Message) => {
    if (m.from === "reporter") return mine ? "You" : senderOf(r);
    if (m.by === "owner") return "You, as Rove";
    if (m.by === "admin") return `${m.admin?.name ?? "An admin"} on Discord, as Rove`;
    return mine ? "Claude" : "Claude, as Rove";
  };
  return (
    <div className="ib-conv">
      <header className="ib-conv-head">
        <div className="ib-conv-title-row">
          {narrow && <button className="ib-back" onClick={onBack} aria-label="Back to the list"><Icon name="arrowLeft" size={18} /></button>}
          <div className="ib-conv-title">
            <div className="ib-conv-who">
              <b>{r.discord && <Icon name="discord" size={13} />}{senderOf(r)}</b>
              <span className={`ib-trust ${trust}`} title={TRUST_TIP[trust]}>{trust}</span>
              <span className="faint" title={new Date(r.at).toLocaleString()}>sent {ago(r.at)}</span>
              {topic && <span className="ib-topic">{topic}</span>}
            </div>
            <h2>{body || "No description; errors and details attached."}</h2>
          </div>
        </div>
        <div className="ib-actions">
          <div className="ib-status" role="group" aria-label="Where it stands">
            <span className={`ib-state big tone-${st.tone}`}><i />{st.label}</span>
            {STATUS_ACTIONS.map((a) => (
              <button key={a.state} className={r.status.state === a.state ? "on" : ""} aria-pressed={r.status.state === a.state} disabled={busy}
                title={a.state === "wontfix" ? "Close it without a fix" : `Mark as ${a.label}`} onClick={() => onState(a.state)}>
                <Icon name={a.icon} size={13} /> {a.label}
              </button>
            ))}
          </div>
          <div className="ib-act-right">
            {r.needs_reply && <button className="btn sm" disabled={busy} onClick={() => onState(r.status.state)} title="Clear the needs-reply marker without changing the status">mark read</button>}
            <div className="ib-prio-pick" role="group" aria-label="Priority">
              {(["low", "medium", "high"] as Priority[]).map((p) => (
                <button key={p} className={`${p} ${r.priority === p ? "on" : ""}`} aria-pressed={r.priority === p} disabled={busy || r.priority === p}
                  title={p === "high" && !mine ? "Move to high: Claude treats it as your own request" : `Move to ${p}`} onClick={() => onPriority(p)}>
                  {p}
                </button>
              ))}
            </div>
            <CopyButton text={() => JSON.stringify(r, null, 2)} label="copy" className="ib-iconish" />
            <button className="ib-copy ib-delete" disabled={busy} title="Delete report" aria-label="Delete report"
              onClick={() => { if (confirm("Delete this report? It disappears from this page.")) onDelete(); }}>
              <Icon name="trash" size={13} />
            </button>
          </div>
        </div>
      </header>

      <div className="ib-conv-scroll" ref={scroller}>
        <div className="ib-conv-inner">
          {r.status.note && (
            <div className="ib-note">
              <span className="ib-note-who"><i />Claude's note for you{r.status.at ? <span className="faint"> · {ago(r.status.at)}</span> : null}</span>
              <p className="selectable">{r.status.note}</p>
            </div>
          )}
          <TechDetails r={r} />
          <div className="ib-thread selectable">
            <div className={`ib-msg ${mine ? "me" : "them"} first`}>
              <span className="ib-msg-who">{mine ? "You" : senderOf(r)} · reported {ago(r.at)}</span>
              {body || "No description; errors and details attached."}
            </div>
            {r.thread.map((m, i) => (
              <div key={i} className={`ib-msg ${isMine(m) ? "me" : "them"} ${m.from === "rove" && m.by !== "owner" ? "by-other" : ""}`}>
                <span className="ib-msg-who" title={new Date(m.at).toLocaleString()}>{whoOf(m)} · {ago(m.at)}</span>
                {m.text}
              </div>
            ))}
            {r.thread.length === 0 && <p className="ib-quiet">{mine ? "Claude picks this up within a few minutes while its session is running." : canReply ? "No messages yet. Your reply reaches the sender in the app, on the report page and on Discord if they use it." : ""}</p>}
          </div>
        </div>
      </div>

      <footer className="ib-composer">
        {canReply ? (
          <ChatBox value={draft} onChange={setDraft} onSend={onReply} busy={busy} boxRef={replyRef} max={260}
            label={mine ? "Add something for Claude" : "Reply as Rove"}
            placeholder={mine ? "Add something for Claude…" : `Reply to ${senderOf(r) === "Anonymous" ? "the sender" : senderOf(r)} as Rove…`}
            foot={mine ? <span className="ib-compose-note">Claude reads it with the report</span> : (
              <button type="button" className={`ib-ask ${asking ? "on" : ""}`} aria-pressed={asking} onClick={() => setAsking(!asking)}
                title="After sending, the report shows as waiting for their answer">
                <span className="ib-ask-box">{asking && <Icon name="check" size={11} />}</span> I'm asking them something
              </button>
            )} />
        ) : (
          <p className="ib-quiet">This report came without a way to reply (it was sent before tickets existed).</p>
        )}
      </footer>
    </div>
  );
}

/** The owner's own fix, sent at high priority. */
function ComposeNote({ token, onSent, onBack, narrow, onSignedOut }: { token: string; onSent: () => void; onBack: () => void; narrow: boolean; onSignedOut: () => void }) {
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [msg, setMsg] = useState<{ ok: boolean; text: string } | null>(null);
  const send = async () => {
    if (!text.trim() || busy) return;
    setBusy(true); setMsg(null);
    try {
      await api("/api/reports/send", { method: "POST", body: JSON.stringify({ text: text.trim(), context: { from: "reports page" } }) }, token);
      setText(""); setMsg({ ok: true, text: "Sent. Claude picks high-priority reports up within a few minutes while its session is running." });
      onSent();
    } catch (e) {
      const m = String((e as Error).message ?? e);
      if (m === "signed-out") onSignedOut(); else setMsg({ ok: false, text: m });
    } finally { setBusy(false); }
  };
  return (
    <div className="ib-pane">
      <div className="ib-pane-head">
        {narrow && <button className="ib-back" onClick={onBack} aria-label="Back to the list"><Icon name="arrowLeft" size={18} /></button>}
        <div>
          <h2>Note for Claude</h2>
          <p>What should be fixed or changed? It goes in at <b className="ib-prio high">high</b> and counts as your own request.</p>
        </div>
      </div>
      <div className="ib-pane-body">
        <textarea className="textarea ib-note-text" rows={8} value={text} autoFocus placeholder="e.g. The play page shows the join dots twice on phones when a client rejoins."
          onChange={(e) => setText(e.target.value)}
          onKeyDown={(e) => { if ((e.metaKey || e.ctrlKey) && e.key === "Enter") { e.preventDefault(); void send(); } }} />
        <div className="ib-pane-foot">
          <span className={msg ? (msg.ok ? "ib-ok" : "rp-error") : "faint"}>{msg?.text ?? <><kbd>Ctrl</kbd>+<kbd>Enter</kbd> sends</>}</span>
          <button className="btn primary" disabled={busy || !text.trim()} onClick={() => void send()}><Icon name="send" size={14} /> {busy ? "sending…" : "send to Claude"}</button>
        </div>
      </div>
    </div>
  );
}

/** Where the owner enters their Discord application (client id and secret)
 *  and the Discord accounts that are admins here. */
function DiscordSettings({ token, onSignedOut }: { token: string; onSignedOut: () => void }) {
  const discord = useDiscord();
  const [view, setView] = useState<DiscordSettingsView | null>(null);
  const [clientId, setClientId] = useState("");
  const [secret, setSecret] = useState("");
  const [admins, setAdmins] = useState("");
  const [required, setRequired] = useState(false);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<{ ok: boolean; text: string } | null>(null);
  const [copied, setCopied] = useState(false);

  const show = (v: DiscordSettingsView) => {
    setView(v); setClientId(v.discord_client_id); setSecret(""); setAdmins(v.admin_ids.join("\n")); setRequired(v.require_login);
  };
  const failed = (e: unknown) => {
    const text = String((e as Error).message ?? e);
    if (text === "signed-out") onSignedOut(); else setMessage({ ok: false, text });
  };
  useEffect(() => { api<DiscordSettingsView>("/api/reports/settings", {}, token).then(show).catch(failed); }, [token]);

  const adminList = admins.split(/[\s,]+/).filter(Boolean);
  const save = async (extra: Record<string, unknown> = {}) => {
    setBusy(true); setMessage(null);
    try {
      const body = { discord_client_id: clientId.trim(), discord_client_secret: secret.trim(), admin_ids: adminList, require_login: required, ...extra };
      show(await api<DiscordSettingsView>("/api/reports/settings", { method: "POST", body: JSON.stringify(body) }, token));
      setMessage({ ok: true, text: "Saved." });
      void discord.load(true);
    } catch (e) { failed(e); } finally { setBusy(false); }
  };
  if (!view) return <section className="ib-set"><div className="ib-set-head"><Icon name="discord" size={16} /><b>Discord sign-in</b><span className="faint">loading…</span></div></section>;
  const locked = !view.can_edit;
  const me = discord.user;
  return (
    <section className="ib-set">
      <div className="ib-set-head">
        <Icon name="discord" size={16} /> <b>Discord sign-in</b>
        <span className={`ib-set-state ${view.enabled ? "on" : ""}`}><i />{view.enabled ? `on · ${view.require_login ? "needed to report" : "optional"} · ${view.admin_ids.length} admin${view.admin_ids.length === 1 ? "" : "s"}` : "not set up"}</span>
      </div>
      <div className="rp-set-body">
        <ol className="rp-set-steps">
          <li>Open <a href="https://discord.com/developers/applications" target="_blank" rel="noreferrer">discord.com/developers/applications</a> and press <b>New Application</b> (any name, e.g. Rove).</li>
          <li>In its <b>OAuth2</b> tab, under <b>Redirects</b>, add this address and save:
            <div className="rp-set-copy">
              <code className="mono">{view.redirect_uri}</code>
              <button className="btn sm" onClick={async () => { await navigator.clipboard.writeText(view.redirect_uri); setCopied(true); setTimeout(() => setCopied(false), 1500); }}>
                <Icon name={copied ? "check" : "copy"} size={13} /> {copied ? "copied" : "copy"}
              </button>
            </div>
          </li>
          <li>On the same tab copy the <b>Client ID</b>, press <b>Reset Secret</b> and copy the <b>Client Secret</b>. Paste both below and save.</li>
          <li>To open this page with Discord instead of the password, add your Discord user ID as an admin (sign in below and press “add me”).</li>
        </ol>
        <div className="rp-set-grid">
          <label className="rp-set-field">Client ID
            <input className="input mono" value={clientId} disabled={locked} inputMode="numeric" placeholder="e.g. 1234567890123456789" onChange={(e) => setClientId(e.target.value)} />
          </label>
          <label className="rp-set-field">Client Secret
            <input className="input mono" type="password" value={secret} disabled={locked} autoComplete="off"
              placeholder={view.discord_secret_set ? "saved · leave empty to keep it" : "paste it here"} onChange={(e) => setSecret(e.target.value)} />
          </label>
        </div>
        <label className="rp-set-field">Admin Discord user IDs, one per line: these accounts can open this page with Discord
          <textarea className="textarea mono" rows={2} value={admins} disabled={locked} placeholder="e.g. 123456789012345678" onChange={(e) => setAdmins(e.target.value)} />
        </label>
        <div className="rp-set-foot">
          {me ? (
            <>
              <span className="faint">You are signed in to Discord as <b>{me.name}</b> <span className="mono">({me.id})</span>.</span>
              {!adminList.includes(me.id) && !locked && <button className="btn sm" onClick={() => setAdmins([...adminList, me.id].join("\n"))}><Icon name="plus" size={13} /> add me</button>}
            </>
          ) : view.enabled ? (
            <button className="btn sm discord" onClick={() => void discord.signIn()}><Icon name="discord" size={13} /> sign in with Discord to find your ID</button>
          ) : null}
        </div>
        <div className="rp-set-foot">
          <label><input type="checkbox" checked={required} disabled={locked} onChange={(e) => setRequired(e.target.checked)} /> only take reports from people signed in with Discord</label>
          <span className="rp-spacer" />
          {message && <span className={message.ok ? "ib-ok" : "rp-error"}>{message.text}</span>}
          {view.enabled && !locked && (
            <button className="btn sm ghost" disabled={busy} onClick={() => { if (confirm("Turn Discord sign-in off and forget the client ID and secret?")) void save({ discord_clear: true, discord_client_id: "", discord_client_secret: "" }); }}>turn off</button>
          )}
          <button className="btn sm primary" disabled={busy || locked} onClick={() => void save()}>save</button>
        </div>
        {locked && <p className="ib-set-fine">You opened this page with Discord. Sign in with the password to change these settings.</p>}
        {required && !locked && <p className="ib-set-fine">With this on, desktop apps from before Discord sign-in can't send reports until they update.</p>}
      </div>
    </section>
  );
}

/** The Discord bot: one token to paste. The server reads the application,
 *  registers the commands and connects the bot to itself. */
function BotSettings({ token, onSignedOut }: { token: string; onSignedOut: () => void }) {
  const [view, setView] = useState<DiscordSettingsView | null>(null);
  const [botToken, setBotToken] = useState("");
  const [channel, setChannel] = useState("");
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<{ ok: boolean; text: string } | null>(null);
  const [copied, setCopied] = useState(false);

  const show = (v: DiscordSettingsView) => { setView(v); setBotToken(""); setChannel(v.bot.feed_channel); };
  const failed = (e: unknown) => {
    const text = String((e as Error).message ?? e);
    if (text === "signed-out") onSignedOut(); else setMessage({ ok: false, text });
  };
  useEffect(() => { api<DiscordSettingsView>("/api/reports/settings", {}, token).then(show).catch(failed); }, [token]);
  const save = async (body: Record<string, unknown>) => {
    setBusy(true); setMessage(null);
    try {
      const v = await api<DiscordSettingsView>("/api/reports/bot", { method: "POST", body: JSON.stringify(body) }, token);
      show(v);
      setMessage(v.notes?.length ? { ok: false, text: v.notes.join(" ") } : { ok: true, text: body.bot_clear ? "The bot is off." : "Saved. The bot is ready." });
    } catch (e) { failed(e); } finally { setBusy(false); }
  };
  if (!view) return null;
  const { bot } = view;
  const locked = !view.can_edit;
  return (
    <section className="ib-set">
      <div className="ib-set-head">
        <Icon name="discord" size={16} /> <b>Discord bot</b>
        <span className={`ib-set-state ${bot.set && bot.endpoint_set ? "on" : ""}`}><i />{bot.set ? `${bot.name || "on"} · ${bot.endpoint_set ? "connected" : "not connected yet"}${bot.feed_channel ? " · posts new reports" : ""}` : "not set up"}</span>
      </div>
      <div className="rp-set-body">
        <p className="rp-set-lead">
          People type <b>/report</b> in Discord and get a ticket, <b>/tickets</b> shows theirs, and the bot messages them when Rove answers.
          New reports can be posted to a channel of yours, with buttons (seen, being fixed, fixed, reply) that only the admins listed under Discord sign-in can use.
        </p>
        <ol className="rp-set-steps">
          <li>On your Discord application (<a href="https://discord.com/developers/applications" target="_blank" rel="noreferrer">discord.com/developers/applications</a>) open the <b>Bot</b> tab, press <b>Reset Token</b> and copy the token.</li>
          <li>Paste it below and save. Rove registers the commands and connects the bot by itself.</li>
          <li>Add the bot to your server with the invite link that appears here.</li>
          <li>For the channel: in Discord turn on Developer Mode (Settings, Advanced), right-click the channel, <b>Copy Channel ID</b>, paste it below.</li>
        </ol>
        <div className="rp-set-grid">
          <label className="rp-set-field">Bot token
            <input className="input mono" type="password" value={botToken} disabled={locked} autoComplete="off"
              placeholder={bot.set ? "saved · leave empty to keep it" : "paste it here"} onChange={(e) => setBotToken(e.target.value)} />
          </label>
          <label className="rp-set-field">Channel for new reports (optional)
            <input className="input mono" value={channel} disabled={locked} inputMode="numeric" placeholder="channel ID, e.g. 1234567890123456789" onChange={(e) => setChannel(e.target.value)} />
          </label>
        </div>
        {bot.set && (
          <div className="rp-set-copy">
            <code className="mono">{bot.invite}</code>
            <a className="btn sm discord" href={bot.invite} target="_blank" rel="noreferrer"><Icon name="plus" size={13} /> add to a server</a>
            <button className="btn sm" onClick={async () => { await navigator.clipboard.writeText(bot.invite); setCopied(true); setTimeout(() => setCopied(false), 1500); }}>
              <Icon name={copied ? "check" : "copy"} size={13} /> {copied ? "copied" : "copy"}
            </button>
          </div>
        )}
        <div className="rp-set-foot">
          {bot.set && <span className="faint">{view.admin_ids.length ? `${view.admin_ids.length} admin${view.admin_ids.length === 1 ? "" : "s"} can use the channel buttons.` : "No admins listed yet: nobody can use the channel buttons. Add your Discord user ID under Discord sign-in."}</span>}
          <span className="rp-spacer" />
          {bot.set && !locked && <button className="btn sm ghost" disabled={busy} onClick={() => { if (confirm("Turn the bot off and forget its token?")) void save({ bot_clear: true }); }}>turn off</button>}
          {bot.set && !locked && <button className="btn sm" disabled={busy} title="Registers the commands and connects the bot again" onClick={() => void save({ feed_channel: channel.trim(), again: true })}>set up again</button>}
          <button className="btn sm primary" disabled={busy || locked || (!bot.set && !botToken.trim())} onClick={() => void save({ bot_token: botToken.trim(), feed_channel: channel.trim() })}>{busy ? "saving…" : "save"}</button>
        </div>
        {message && <p className={message.ok ? "ib-ok" : "rp-error"}>{message.text}</p>}
        {locked && <p className="ib-set-fine">You opened this page with Discord. Sign in with the password to change these settings.</p>}
      </div>
    </section>
  );
}

function SettingsPane({ token, onSignedOut, onBack, narrow }: { token: string; onSignedOut: () => void; onBack: () => void; narrow: boolean }) {
  return (
    <div className="ib-pane">
      <div className="ib-pane-head">
        {narrow && <button className="ib-back" onClick={onBack} aria-label="Back to the list"><Icon name="arrowLeft" size={18} /></button>}
        <div>
          <h2>Settings</h2>
          <p>Discord sign-in for senders and admins, and the Discord bot.</p>
        </div>
      </div>
      <div className="ib-pane-body ib-pane-scroll">
        <DiscordSettings token={token} onSignedOut={onSignedOut} />
        <BotSettings token={token} onSignedOut={onSignedOut} />
        <BotFeatures token={token} onSignedOut={onSignedOut} />
      </div>
    </div>
  );
}

export function Reports() {
  const discord = useDiscord();
  const narrow = useNarrow();
  const [token, setToken] = useState<string | null>(() => sessionStorage.getItem(TOKEN_KEY));
  const [password, setPassword] = useState("");
  const [error, setError] = useState("");
  const [reports, setReports] = useState<Report[] | null>(null);
  const [updated, setUpdated] = useState(0);
  const [, tick] = useState(0);
  const [busy, setBusy] = useState(false);
  const [pane, setPane] = useState<Pane>(null);
  const [view, setView] = useState<View>("open");
  const [prio, setPrio] = useState<"any" | Priority>("any");
  const [source, setSource] = useState<Source>("any");
  const [query, setQuery] = useState("");
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  const [asking, setAsking] = useState<Record<string, boolean>>({});
  const search = useRef<HTMLInputElement>(null);
  const replyBox = useRef<HTMLTextAreaElement>(null);
  const list = useRef<HTMLDivElement>(null);

  const signOut = () => { sessionStorage.removeItem(TOKEN_KEY); setToken(null); setReports(null); };
  const fail = (e: unknown) => { const m = String((e as Error).message ?? e); if (m === "signed-out") signOut(); else setError(m); };
  const load = async (t = token) => {
    if (!t) return;
    try { setReports(await api<Report[]>("/api/reports/list", {}, t)); setUpdated(Date.now()); setError(""); } catch (e) { fail(e); }
  };
  useEffect(() => {
    void load();
    const timer = setInterval(() => { if (document.visibilityState === "visible") void load(); else tick((n) => n + 1); }, 20_000);
    return () => clearInterval(timer);
  }, [token]);

  const loginDiscord = async (signIn: string) => {
    setBusy(true); setError("");
    try {
      const { token: t } = await api<{ token: string }>("/api/reports/login-discord", { method: "POST", body: JSON.stringify({ token: signIn }) });
      sessionStorage.setItem(TOKEN_KEY, t); setToken(t);
    } catch (e) { setError(String((e as Error).message)); } finally { setBusy(false); }
  };
  const withDiscord = () => {
    if (discord.token) return void loginDiscord(discord.token);
    sessionStorage.setItem(WANT_DISCORD_KEY, "1");
    void discord.signIn();
  };
  useEffect(() => { void discord.load(); }, []);
  useEffect(() => { document.title = "Reports · Rove"; }, []);
  // Back from Discord after pressing the button on this page: finish here.
  useEffect(() => {
    if (token || !discord.token || !sessionStorage.getItem(WANT_DISCORD_KEY)) return;
    sessionStorage.removeItem(WANT_DISCORD_KEY);
    void loginDiscord(discord.token);
  }, [discord.token, token]);

  const login = async () => {
    setBusy(true); setError("");
    try {
      const { token: t } = await api<{ token: string }>("/api/reports/login", { method: "POST", body: JSON.stringify({ password }) });
      sessionStorage.setItem(TOKEN_KEY, t); setToken(t); setPassword("");
    } catch (e) { setError(String((e as Error).message)); } finally { setBusy(false); }
  };
  const act = async (what: () => Promise<unknown>) => {
    setBusy(true);
    try { await what(); await load(); return true; } catch (e) { fail(e); return false; } finally { setBusy(false); }
  };
  const remove = (id: string) => act(async () => {
    await api("/api/reports/delete", { method: "POST", body: JSON.stringify({ id }) }, token);
    setPane(null);
  });
  const setState = (id: string, state: string) => act(() => api("/api/reports/status", { method: "POST", body: JSON.stringify({ id, state }) }, token));
  const setPriority = (id: string, priority: Priority) => act(() => api("/api/reports/priority", { method: "POST", body: JSON.stringify({ id, priority }) }, token));
  const reply = (r: Report) => {
    const text = (drafts[r.id] ?? "").trim();
    if (!text) return;
    const ask = !!asking[r.id] && !own(r);
    void act(async () => {
      await api("/api/reports/reply", { method: "POST", body: JSON.stringify({ id: r.id, text }) }, token);
      setDrafts((d) => ({ ...d, [r.id]: "" }));
      setAsking((a) => ({ ...a, [r.id]: false }));
      if (ask) await api("/api/reports/status", { method: "POST", body: JSON.stringify({ id: r.id, state: "question" }) }, token);
    });
  };

  const all = reports ?? [];
  const q = query.trim().toLowerCase();
  const filtered = all
    .filter((r) => prio === "any" || r.priority === prio)
    .filter((r) => source === "any" || trustOf(r) === source)
    .filter((r) => !q || JSON.stringify([r.id, r.text, r.status.note, r.errors, r.context?.clients, r.thread, r.discord]).toLowerCase().includes(q));
  const count = (v: View) => filtered.filter(VIEWS.find((x) => x.value === v)!.test).length;
  const shown = filtered
    .filter(VIEWS.find((x) => x.value === view)!.test)
    .sort((a, b) => Number(b.needs_reply) - Number(a.needs_reply) || (OPEN(a) && OPEN(b) ? RANK[a.priority] - RANK[b.priority] : 0) || lastAt(b) - lastAt(a));
  const current = pane?.kind === "report" ? all.find((r) => r.id === pane.id) ?? null : null;

  // On a wide screen something is always open: the first report in the list.
  useEffect(() => {
    if (narrow || !reports) return;
    if (!pane || (pane.kind === "report" && !reports.some((r) => r.id === pane.id))) setPane(shown[0] ? { kind: "report", id: shown[0].id } : null);
  }, [narrow, reports, view, prio, source, q]);

  const pick = (id: string) => setPane({ kind: "report", id });
  const step = (dir: 1 | -1) => {
    if (!shown.length) return;
    const i = current ? shown.findIndex((r) => r.id === current.id) : -1;
    const next = shown[Math.max(0, Math.min(shown.length - 1, i < 0 ? 0 : i + dir))];
    pick(next.id);
    requestAnimationFrame(() => list.current?.querySelector(`[data-id="${next.id}"]`)?.scrollIntoView({ block: "nearest" }));
  };
  // Keys: j/k move through the list, r replies, / searches, Esc goes back.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const el = e.target as HTMLElement;
      const typing = el.closest("input, textarea, select, [contenteditable]");
      if (e.key === "Escape") {
        if (typing) (el as HTMLElement).blur();
        else if (narrow && pane) setPane(null);
        return;
      }
      if (typing || e.metaKey || e.ctrlKey || e.altKey) return;
      if (e.key === "j") { e.preventDefault(); step(1); }
      else if (e.key === "k") { e.preventDefault(); step(-1); }
      else if (e.key === "/") { e.preventDefault(); search.current?.focus(); }
      else if (e.key === "r" && current) { e.preventDefault(); replyBox.current?.focus(); }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  });

  if (!token) {
    return (
      <div className="rp-page ib-login-page">
        <div className="rp-login">
          <div className="rp-brand"><span className="rp-dot" /> rove</div>
          <h1>reports<span className="accent">.</span></h1>
          <p className="muted">Sign in to read reports, answer the people who sent them and send Claude your own fixes.</p>
          <form onSubmit={(e) => { e.preventDefault(); void login(); }} className="rp-login-form">
            <input className="input" type="password" placeholder="Password" aria-label="Password" autoFocus value={password} onChange={(e) => setPassword(e.target.value)} />
            <button className="btn primary" disabled={busy || !password}><Icon name="lock" size={14} /> sign in</button>
          </form>
          {discord.enabled && (
            <>
              <div className="rp-or">or</div>
              <button className="btn discord" disabled={busy} onClick={withDiscord}><Icon name="discord" size={15} /> sign in with Discord{discord.user ? ` as ${discord.user.name}` : ""}</button>
            </>
          )}
          {error && <p className="rp-error">{error}</p>}
          <a className="faint rp-login-back" href="./">← back to Rove</a>
        </div>
      </div>
    );
  }

  const needs = all.filter((r) => r.needs_reply).length;
  const inDetail = narrow && pane !== null;
  return (
    <div className={`ib ${narrow ? "narrow" : ""} ${inDetail ? "in-detail" : ""}`}>
      <header className="ib-top">
        <a className="ib-brand" href="./"><span className="rp-dot" /> rove</a>
        <h1>reports<span className="accent">.</span></h1>
        <span className="ib-top-sum">
          {reports === null ? "loading…" : <>{all.filter(OPEN).length} open{needs ? <> · <b>{needs} need{needs === 1 ? "s" : ""} a reply</b></> : null}</>}
        </span>
        <span className="rp-spacer" />
        <span className="ib-updated faint" title={error || undefined}>{error ? <span className="rp-error">{error}</span> : updated ? `updated ${ago(updated)}` : ""}</span>
        <button className={`btn sm ${pane?.kind === "compose" ? "on" : ""}`} onClick={() => setPane({ kind: "compose" })} title="Send Claude a fix at high priority">
          <Icon name="bolt" size={14} /> <span className="ib-btn-text">note for Claude</span>
        </button>
        <button className="ib-icon" onClick={() => void load()} title="Refresh" aria-label="Refresh"><Icon name="refresh" size={16} /></button>
        <button className={`ib-icon ib-settings-btn ${pane?.kind === "settings" ? "on" : ""}`} onClick={() => setPane({ kind: "settings" })} title="Settings" aria-label="Settings"><Icon name="settings" size={16} /></button>
        <button className="ib-icon" onClick={signOut} title="Sign out" aria-label="Sign out"><Icon name="logout" size={16} /></button>
      </header>

      <div className="ib-body">
        <aside className="ib-side">
          <div className="ib-search">
            <Icon name="search" size={15} />
            <input ref={search} className="input" placeholder="Search reports, errors, games, names…" value={query} onChange={(e) => setQuery(e.target.value)} aria-label="Search" />
            {query ? <button className="ib-clear" onClick={() => setQuery("")} aria-label="Clear search"><Icon name="x" size={13} /></button> : !narrow && <kbd>/</kbd>}
          </div>
          <nav className="ib-tabs" role="tablist" aria-label="Show">
            {VIEWS.map((v) => {
              const n = count(v.value);
              return (
                <button key={v.value} role="tab" aria-selected={view === v.value} className={`ib-tab ${view === v.value ? "on" : ""} ${v.value === "needs" && n ? "hot" : ""}`} onClick={() => setView(v.value)}>
                  {v.label}<span className="ib-tab-n">{n}</span>
                </button>
              );
            })}
          </nav>
          <div className="ib-filters">
            <div className="ib-chips" role="group" aria-label="Priority">
              {(["any", "high", "medium", "low"] as const).map((p) => (
                <button key={p} aria-pressed={prio === p} className={`${p} ${prio === p ? "on" : ""}`} onClick={() => setPrio(p)}>{p === "any" ? "any priority" : p}</button>
              ))}
            </div>
            <div className="ib-chips" role="group" aria-label="From">
              {(["any", "public", "vouched", "you"] as const).map((s) => (
                <button key={s} aria-pressed={source === s} className={source === s ? "on" : ""} onClick={() => setSource(s)}>{s === "any" ? "anyone" : s}</button>
              ))}
            </div>
          </div>
          <div className="ib-list" ref={list} role="listbox" aria-label="Reports">
            {reports === null ? (
              <div className="ib-skel">{[0, 1, 2, 3].map((i) => <div key={i} className="skel" />)}</div>
            ) : shown.length === 0 ? (
              <div className="ib-empty">
                <b>{q ? "Nothing matches" : view === "needs" ? "All answered" : view === "open" ? "Nothing open" : "Nothing here"}</b>
                <span>{q ? "Try other words, or clear the filters." : view === "needs" ? "Nobody is waiting on a reply." : "Reports show up here as they come in."}</span>
                {(q || prio !== "any" || source !== "any") && <button className="btn sm" onClick={() => { setQuery(""); setPrio("any"); setSource("any"); }}>clear filters</button>}
              </div>
            ) : shown.map((r) => <Row key={r.id} r={r} on={current?.id === r.id} onPick={() => pick(r.id)} />)}
          </div>
          {!narrow && <div className="ib-keys"><kbd>j</kbd><kbd>k</kbd> move · <kbd>r</kbd> reply · <kbd>/</kbd> search</div>}
        </aside>

        <main className="ib-detail">
          <AnimatePresence mode="wait" initial={false}>
            <motion.div key={pane?.kind === "report" ? pane.id : pane?.kind ?? "none"} className="ib-detail-in"
              initial={{ opacity: 0, x: narrow ? 24 : 0 }} animate={{ opacity: 1, x: 0 }} exit={{ opacity: 0 }} transition={{ duration: 0.16 }}>
              {current ? (
                <Conversation r={current} busy={busy} narrow={narrow} replyRef={replyBox}
                  draft={drafts[current.id] ?? ""} setDraft={(v) => setDrafts((d) => ({ ...d, [current.id]: v }))}
                  asking={!!asking[current.id]} setAsking={(v) => setAsking((a) => ({ ...a, [current.id]: v }))}
                  onReply={() => reply(current)} onState={(s) => void setState(current.id, s)} onPriority={(p) => void setPriority(current.id, p)}
                  onDelete={() => void remove(current.id)} onBack={() => setPane(null)} />
              ) : pane?.kind === "compose" ? (
                <ComposeNote token={token} narrow={narrow} onBack={() => setPane(null)} onSent={() => void load()} onSignedOut={signOut} />
              ) : pane?.kind === "settings" ? (
                <SettingsPane token={token} narrow={narrow} onBack={() => setPane(null)} onSignedOut={signOut} />
              ) : (
                <div className="ib-none">
                  <Icon name="inbox" size={28} />
                  <b>{reports === null ? "Loading reports…" : "Pick a report"}</b>
                  <span>The conversation opens here, with the reply box under it.</span>
                </div>
              )}
            </motion.div>
          </AnimatePresence>
        </main>
      </div>
    </div>
  );
}
