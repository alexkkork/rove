// play.rove.wtf/reports: the owner's page. Sign in with the password to send
// high-priority fixes and see every report as a ticket: anyone's from the
// report button (with the priority its sender picked), what Claude has done
// about it, the conversation with the sender, and a box to reply or to move
// it between priorities. Moving one to high here vouches for it: Claude then
// treats it as the owner's own request. "Discord sign-in" at the bottom is
// where the owner enters their Discord application and lists the Discord
// accounts that may open this page without the password.
import { AnimatePresence, motion } from "motion/react";
import { useEffect, useMemo, useRef, useState } from "react";
import { Segmented } from "../components/Controls";
import { Icon } from "../components/Icon";
import { useDiscord } from "../lib/discord";
import { REPORTS_API } from "../lib/report";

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
  const reply = (await r.json().catch(() => ({ ok: false, error: "Rove's server didn't answer" }))) as { ok: boolean; data?: T; error?: string };
  if (!reply.ok) throw new Error(reply.error || "Something went wrong");
  return reply.data as T;
}

const STATES: Record<string, { label: string; tone: string }> = {
  new: { label: "waiting", tone: "idle" },
  seen: { label: "seen", tone: "info" },
  working: { label: "working on it", tone: "warn" },
  fixed: { label: "fixed", tone: "ok" },
  wontfix: { label: "won't fix", tone: "idle" },
  question: { label: "needs your answer", tone: "ask" },
};
const OPEN = (r: Report) => !["fixed", "wontfix"].includes(r.status.state);

function ago(at: number): string {
  const s = Math.max(0, Math.round((Date.now() - at) / 1000));
  if (s < 60) return "just now";
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  if (s < 86400) return `${Math.floor(s / 3600)} h ago`;
  return new Date(at).toLocaleDateString(undefined, { month: "short", day: "numeric" });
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
  if (platform) out.push(platform === "web" ? "web" : `desktop · ${platform}`);
  const errors = r.errors?.length ?? 0;
  if (errors) out.push(`${errors} error${errors === 1 ? "" : "s"}`);
  const logs = (c.logs ?? []).length;
  if (logs) out.push(`${logs} log lines`);
  return out;
}

function LogView({ logs }: { logs: Any[] }) {
  const [level, setLevel] = useState("all");
  const levels = useMemo(() => ["all", ...new Set(logs.map((l) => l.level))], [logs]);
  const shown = level === "all" ? logs : logs.filter((l) => l.level === level);
  return (
    <div className="rp-section">
      <div className="rp-section-head">
        <span>Console</span>
        <div className="rp-chips">
          {levels.map((l) => (
            <button key={l} className={`rp-chip ${l === level ? "on" : ""}`} onClick={(e) => { e.stopPropagation(); setLevel(l); }}>{l}</button>
          ))}
        </div>
      </div>
      <div className="rp-log mono" onClick={(e) => e.stopPropagation()}>
        {shown.map((l, i) => (
          <div key={i} className={`rp-log-line lv-${l.level}`}>
            <span className="faint">{String(l.at ?? "").slice(11, 19)} {l.client != null ? `#${l.client}` : ""}</span> {l.text}
          </div>
        ))}
        {!shown.length && <div className="faint">No lines.</div>}
      </div>
    </div>
  );
}

const RANK: Record<Priority, number> = { high: 0, medium: 1, low: 2 };

function ReportCard({ r, open, onToggle, onPriority, onDelete, onReply, busy }: { r: Report; open: boolean; onToggle: () => void; onPriority: (p: Priority) => void; onDelete: () => void; onReply: (text: string) => Promise<boolean>; busy: boolean }) {
  const st = STATES[r.status.state] ?? { label: r.status.state, tone: "idle" };
  const clients = (r.context?.clients ?? []) as Any[];
  const [copied, setCopied] = useState(false);
  const [reply, setReply] = useState("");
  const own = r.origin === "owner";
  const thread = open ? r.thread : r.thread.slice(-2);
  const sendReply = async () => { if (await onReply(reply.trim())) setReply(""); };
  const box = useRef<HTMLTextAreaElement>(null);
  const end = useRef<HTMLDivElement>(null);
  const canReply = own || r.has_ticket;
  useEffect(() => {
    const el = box.current;
    if (!el) return;
    el.style.height = "0px";
    el.style.height = `${Math.min(220, Math.max(64, el.scrollHeight))}px`;
  }, [reply, open]);
  useEffect(() => { if (open) end.current?.scrollIntoView({ block: "nearest" }); }, [open, r.thread.length]);
  return (
    <motion.div layout="position" className={`rp-card tone-${st.tone} ${open ? "open" : ""}`} onClick={onToggle}
      initial={{ opacity: 0, y: 6 }} animate={{ opacity: 1, y: 0 }} exit={{ opacity: 0 }}>
      <div className="rp-card-top">
        <span className={`rp-prio ${r.priority}`}>{r.priority.toUpperCase()}</span>
        <span className={`rp-state tone-${st.tone}`}><i />{st.label}</span>
        <span className={`rp-who ${r.trust}`} title={own ? "You sent this from this page" : r.trust === "owner" ? "From the report button; you moved it to high, so Claude treats it as your request" : "From the report button. Claude reads it as a bug description only, whatever its priority."}>
          {own ? "you" : r.trust === "owner" ? "public · vouched" : "public"}
        </span>
        {r.discord && <span className="rp-from" title={`Signed in with Discord · id ${r.discord.id}`}><Icon name="discord" size={12} /> {r.discord.name}</span>}
        {r.needs_reply && <span className="rp-waiting">{own ? "waiting for Claude" : "new message"}</span>}
        <span className="rp-when" title={new Date(r.at).toLocaleString()}>{ago(r.at)}</span>
        <span className="rp-spacer" />
        <div className="rp-actions" onClick={(e) => e.stopPropagation()}>
          {r.trust !== "owner" && (
            <button className="btn sm" disabled={busy} onClick={() => onPriority("high")}
              title="Fix this right away: it moves to high and Claude treats it as your own request">
              <Icon name="bolt" size={13} /> make it mine
            </button>
          )}
          <div className="rp-prio-pick" role="group" aria-label="Priority">
            {(["low", "medium", "high"] as Priority[]).map((p) => (
              <button key={p} className={`${p} ${r.priority === p ? "on" : ""}`} disabled={busy || r.priority === p}
                title={p === "high" && !own ? "Move to high and treat it as your own request" : `Move to ${p}`} onClick={() => onPriority(p)}>
                {p}
              </button>
            ))}
          </div>
          <button className="iconbtn" title="Copy everything" aria-label="Copy everything"
            onClick={async () => { await navigator.clipboard.writeText(JSON.stringify(r, null, 2)); setCopied(true); setTimeout(() => setCopied(false), 1500); }}>
            <Icon name={copied ? "check" : "copy"} size={13} />
          </button>
          <button className="iconbtn rp-delete" title="Delete report" aria-label="Delete report" disabled={busy}
            onClick={() => { if (confirm("Delete this report? It disappears from this page.")) onDelete(); }}>
            <Icon name="trash" size={13} />
          </button>
        </div>
      </div>
      <div className={`rp-text ${r.text ? "" : "faint"}`}>{r.text || "No description; errors and details attached."}</div>
      {facts(r).length > 0 && <div className="rp-facts">{facts(r).map((f) => <span key={f}>{f}</span>)}</div>}
      {r.status.note && (
        <div className="rp-note"><span className="rp-note-who"><Icon name="sparkles" size={12} /> Claude · note for you</span>{r.status.note}</div>
      )}
      {thread.length > 0 && (
        <div className="rp-thread" onClick={(e) => e.stopPropagation()}>
          {!open && r.thread.length > thread.length && <span className="faint" style={{ fontSize: 12 }}>{r.thread.length - thread.length} earlier message{r.thread.length - thread.length === 1 ? "" : "s"}</span>}
          {thread.map((m, i) => (
            <div key={i} className={`tk-msg ${m.from === "rove" ? "rove" : "sender"}`}>
              <span className="tk-who">{m.from === "rove" ? (m.by === "owner" ? "you, as Rove" : m.by === "admin" ? `${m.admin?.name ?? "an admin"} on Discord, as Rove` : "Claude, as Rove") : m.by === "owner" ? "you" : "sender"} · {ago(m.at)}</span>
              {m.text}
            </div>
          ))}
        </div>
      )}
      <div ref={end} />
      {!open && canReply && (
        <button className="rp-reply-cue" onClick={(e) => { e.stopPropagation(); onToggle(); setTimeout(() => box.current?.focus(), 250); }}>
          <Icon name="edit" size={13} /> {own ? "add something for Claude" : r.needs_reply ? "reply to the sender" : "write to the sender"}
        </button>
      )}
      {open && canReply && (
        <div className="rp-reply" onClick={(e) => e.stopPropagation()}>
          <div className="rp-reply-head">
            <b>{own ? "Add something for Claude" : "Reply as Rove"}</b>
            <span className="faint">{own ? "Claude reads it with the report" : "the sender sees it in the app, signed Rove"}</span>
          </div>
          <textarea ref={box} className="textarea" value={reply} onChange={(e) => setReply(e.target.value)}
            placeholder={own ? "Add something for Claude…" : "Write your reply…"}
            onKeyDown={(e) => { if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) { e.preventDefault(); if (reply.trim() && !busy) void sendReply(); } }} />
          <div className="rp-reply-foot">
            <span className="faint">Enter to send · Shift+Enter for a new line</span>
            <button className="btn primary" disabled={busy || !reply.trim()} onClick={() => void sendReply()}><Icon name="upload" size={14} /> {own ? "add" : "send reply"}</button>
          </div>
        </div>
      )}
      {open && !canReply && <div className="faint rp-noreply">This report came without a way to reply (sent before tickets existed).</div>}
      <AnimatePresence initial={false}>
        {open && (
          <motion.div className="rp-detail" initial={{ opacity: 0, height: 0 }} animate={{ opacity: 1, height: "auto" }} exit={{ opacity: 0, height: 0 }}>
            {!!r.errors?.length && (
              <div className="rp-section">
                <div className="rp-section-head"><span>Errors</span></div>
                <div className="rp-errors mono">
                  {r.errors.map((e, i) => <div key={i}><span className={`rp-src src-${e.source}`}>{e.source}</span>{e.text}</div>)}
                </div>
              </div>
            )}
            {clients.length > 0 && (
              <div className="rp-section">
                <div className="rp-section-head"><span>Clients</span></div>
                <div className="rp-table">
                  {clients.map((c, i) => (
                    <div key={i} className="rp-row">
                      <span className="mono">#{c.id}</span>
                      <span>{c.game ?? (c.place_id ? `place ${c.place_id}` : "sandbox")}</span>
                      <span className="mono faint" title="server id">{c.server_id ?? c.place ?? ""}</span>
                      <span className="faint">{c.status}{c.end_reason ? ` · ${c.end_reason}` : ""}</span>
                    </div>
                  ))}
                </div>
              </div>
            )}
            {!!r.context?.logs?.length && <LogView logs={r.context.logs} />}
            <details className="rp-raw" onClick={(e) => e.stopPropagation()}>
              <summary>Everything else ({r.id})</summary>
              <pre className="mono">{JSON.stringify({ ...r.context, logs: undefined, clients: undefined }, null, 2)}</pre>
            </details>
          </motion.div>
        )}
      </AnimatePresence>
    </motion.div>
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
  if (!view) return null;
  const locked = !view.can_edit;
  const me = discord.user;
  return (
    <details className="rp-settings">
      <summary>
        <Icon name="discord" size={16} /> Discord sign-in
        <span className="rp-set-state">{view.enabled ? `on · ${view.require_login ? "needed to report" : "optional"} · ${view.admin_ids.length} admin${view.admin_ids.length === 1 ? "" : "s"}` : "not set up"}</span>
      </summary>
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
        <label className="rp-set-field">Admin Discord user IDs (one per line): these accounts can open this page with Discord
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
          {message && <span className={message.ok ? "faint" : "rp-error"}>{message.text}</span>}
          {view.enabled && !locked && (
            <button className="btn sm ghost" disabled={busy} onClick={() => { if (confirm("Turn Discord sign-in off and forget the client ID and secret?")) void save({ discord_clear: true, discord_client_id: "", discord_client_secret: "" }); }}>turn off</button>
          )}
          <button className="btn sm primary" disabled={busy || locked} onClick={() => void save()}>save</button>
        </div>
        {locked && <p className="faint" style={{ margin: 0, fontSize: 12.5 }}>You opened this page with Discord. Sign in with the password to change these settings.</p>}
        {required && !locked && <p className="faint" style={{ margin: 0, fontSize: 12.5 }}>With this on, desktop apps from before Discord sign-in can't send reports until they update.</p>}
      </div>
    </details>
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
    <details className="rp-settings">
      <summary>
        <Icon name="discord" size={16} /> Discord bot
        <span className="rp-set-state">{bot.set ? `${bot.name || "on"} · ${bot.endpoint_set ? "connected" : "not connected yet"}${bot.feed_channel ? " · posts new reports" : ""}` : "not set up"}</span>
      </summary>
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
        {message && <p className={message.ok ? "faint" : "rp-error"} style={{ margin: 0, fontSize: 12.5 }}>{message.text}</p>}
        {locked && <p className="faint" style={{ margin: 0, fontSize: 12.5 }}>You opened this page with Discord. Sign in with the password to change these settings.</p>}
      </div>
    </details>
  );
}

export function Reports() {
  const discord = useDiscord();
  const [token, setToken] = useState<string | null>(() => sessionStorage.getItem(TOKEN_KEY));
  const [password, setPassword] = useState("");
  const [error, setError] = useState("");
  const [reports, setReports] = useState<Report[] | null>(null);
  const [updated, setUpdated] = useState(0);
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [sent, setSent] = useState("");
  const [open, setOpen] = useState<string | null>(null);
  const [view, setView] = useState<"open" | "all" | "done">("open");
  const [prio, setPrio] = useState<"any" | Priority>("any");
  const [query, setQuery] = useState("");

  const signOut = () => { sessionStorage.removeItem(TOKEN_KEY); setToken(null); setReports(null); };
  const fail = (e: unknown) => { const m = String((e as Error).message ?? e); if (m === "signed-out") signOut(); else setError(m); };
  const load = async (t = token) => {
    if (!t) return;
    try { setReports(await api<Report[]>("/api/reports/list", {}, t)); setUpdated(Date.now()); setError(""); } catch (e) { fail(e); }
  };
  useEffect(() => { void load(); const timer = setInterval(() => void load(), 20_000); return () => clearInterval(timer); }, [token]);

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
  const send = async () => {
    setBusy(true); setError(""); setSent("");
    try {
      await api("/api/reports/send", { method: "POST", body: JSON.stringify({ text: text.trim(), context: { from: "reports page" } }) }, token);
      setText(""); setSent("Sent. Claude picks high-priority reports up within a few minutes while its session is running.");
      void load();
    } catch (e) { fail(e); } finally { setBusy(false); }
  };
  const remove = async (id: string) => {
    setBusy(true);
    try {
      await api("/api/reports/delete", { method: "POST", body: JSON.stringify({ id }) }, token);
      setReports((list) => list?.filter((r) => r.id !== id) ?? list);
      if (open === id) setOpen(null);
    } catch (e) { fail(e); } finally { setBusy(false); }
  };
  const sendReply = async (id: string, text: string): Promise<boolean> => {
    setBusy(true);
    try { await api("/api/reports/reply", { method: "POST", body: JSON.stringify({ id, text }) }, token); await load(); return true; } catch (e) { fail(e); return false; } finally { setBusy(false); }
  };
  const setPriority = async (id: string, priority: Priority) => {
    setBusy(true);
    try { await api("/api/reports/priority", { method: "POST", body: JSON.stringify({ id, priority }) }, token); await load(); } catch (e) { fail(e); } finally { setBusy(false); }
  };

  if (!token) {
    return (
      <div className="rp-page">
        <div className="rp-login">
          <div className="rp-brand"><span className="rp-dot" /> rove</div>
          <h1>reports<span className="accent">.</span></h1>
          <p className="muted">Sign in to send fixes at high priority, see every report, reply to senders and move reports up.</p>
          <form onSubmit={(e) => { e.preventDefault(); void login(); }} className="field">
            <input className="input" type="password" placeholder="Password" autoFocus value={password} onChange={(e) => setPassword(e.target.value)} />
            <button className="btn primary" disabled={busy || !password}><Icon name="lock" size={14} /> sign in</button>
          </form>
          {discord.enabled && (
            <>
              <div className="rp-or">or</div>
              <button className="btn discord" disabled={busy} onClick={withDiscord}><Icon name="discord" size={15} /> sign in with Discord{discord.user ? ` as ${discord.user.name}` : ""}</button>
            </>
          )}
          {error && <p className="rp-error">{error}</p>}
          <a className="faint" href="./" style={{ fontSize: 13 }}>← back to Rove</a>
        </div>
      </div>
    );
  }

  const all = reports ?? [];
  const openAt = (p: Priority) => all.filter((r) => r.priority === p && OPEN(r)).length;
  const counts = { high: openAt("high"), medium: openAt("medium"), low: openAt("low"), done: all.filter((r) => !OPEN(r)).length, waiting: all.filter((r) => r.needs_reply).length };
  const q = query.trim().toLowerCase();
  const shown = all
    .filter((r) => (view === "open" ? OPEN(r) : view === "done" ? !OPEN(r) : true))
    .filter((r) => prio === "any" || r.priority === prio)
    .filter((r) => !q || JSON.stringify([r.text, r.status.note, r.errors, r.context?.clients, r.thread, r.discord]).toLowerCase().includes(q))
    .sort((a, b) => Number(b.needs_reply) - Number(a.needs_reply) || RANK[a.priority] - RANK[b.priority] || b.at - a.at);

  return (
    <div className="rp-page">
      <div className="rp-wrap">
        <header className="rp-head">
          <div>
            <div className="rp-brand"><span className="rp-dot" /> rove</div>
            <h1>reports<span className="accent">.</span></h1>
          </div>
          <div className="rp-head-actions">
            <span className="faint" style={{ fontSize: 12 }}>{updated ? `updated ${ago(updated)}` : "loading…"}</span>
            <button className="btn sm" onClick={() => void load()}><Icon name="refresh" size={14} /> refresh</button>
            <button className="btn sm ghost" onClick={signOut}><Icon name="logout" size={14} /> sign out</button>
          </div>
        </header>

        <div className="rp-stats">
          <div className="rp-stat high"><b>{counts.high}</b><span>high priority open</span></div>
          <div className="rp-stat medium"><b>{counts.medium}</b><span>medium open</span></div>
          <div className="rp-stat"><b>{counts.low}</b><span>low open</span></div>
          <div className="rp-stat ok"><b>{counts.done}</b><span>fixed or closed{counts.waiting ? ` · ${counts.waiting} new message${counts.waiting === 1 ? "" : "s"}` : ""}</span></div>
        </div>

        <section className="rp-compose">
          <div className="rp-compose-head"><Icon name="bolt" size={15} /> Send to Claude <span className="rp-prio high">HIGH</span></div>
          <textarea className="textarea" rows={4} value={text} onChange={(e) => setText(e.target.value)} placeholder="What should be fixed or changed? It's picked up within a few minutes."
            onKeyDown={(e) => { if ((e.metaKey || e.ctrlKey) && e.key === "Enter" && text.trim()) void send(); }} />
          <div className="rp-compose-foot">
            <span className="faint">{sent || "Ctrl/Cmd + Enter to send"}</span>
            <button className="btn primary" disabled={busy || !text.trim()} onClick={send}><Icon name="upload" size={14} /> send now</button>
          </div>
          {error && <p className="rp-error">{error}</p>}
        </section>

        <div className="rp-filters">
          <Segmented<"open" | "all" | "done"> value={view} onChange={setView}
            options={[{ value: "open", label: `open ${counts.high + counts.medium + counts.low}` }, { value: "done", label: "done" }, { value: "all", label: "all" }]} />
          <Segmented<"any" | Priority> value={prio} onChange={setPrio}
            options={[{ value: "any", label: "any priority" }, { value: "high", label: "high" }, { value: "medium", label: "medium" }, { value: "low", label: "low" }]} />
          <input className="input rp-search" placeholder="Search text, errors, games, Discord names…" value={query} onChange={(e) => setQuery(e.target.value)} />
        </div>

        <div className="rp-list">
          {reports === null ? <div className="rp-empty">Loading reports…</div>
            : shown.length === 0 ? <div className="rp-empty">{view === "open" ? "Nothing open. 🎉" : "No reports match."}</div>
            : (
              <AnimatePresence initial={false}>
                {shown.map((r) => (
                  <ReportCard key={r.id} r={r} open={open === r.id} busy={busy} onToggle={() => setOpen(open === r.id ? null : r.id)}
                    onPriority={(p) => void setPriority(r.id, p)} onDelete={() => void remove(r.id)} onReply={(text) => sendReply(r.id, text)} />
                ))}
              </AnimatePresence>
            )}
        </div>

        <DiscordSettings token={token} onSignedOut={signOut} />
        <BotSettings token={token} onSignedOut={signOut} />
      </div>
    </div>
  );
}
