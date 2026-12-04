// play.rove.wtf/reports: the owner's page. Sign in with the password to send
// high-priority fixes and see every report as a ticket: anyone's from the
// report button (with the priority its sender picked), what Claude has done
// about it, the conversation with the sender, and a box to reply or to move
// it between priorities. Moving one to high here vouches for it: Claude then
// treats it as the owner's own request.
import { AnimatePresence, motion } from "motion/react";
import { useEffect, useMemo, useState } from "react";
import { Segmented } from "../components/Controls";
import { Icon } from "../components/Icon";
import { REPORTS_API } from "../lib/report";

const TOKEN_KEY = "rove:reports-token";

type Any = Record<string, any>;
type Priority = "high" | "medium" | "low";
interface Message { at: number; from: "reporter" | "rove"; by?: "owner" | "claude"; text: string }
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
  status: { state: string; note?: string; at?: number };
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
  return (
    <motion.div layout="position" className={`rp-card tone-${st.tone} ${open ? "open" : ""}`} onClick={onToggle}
      initial={{ opacity: 0, y: 6 }} animate={{ opacity: 1, y: 0 }} exit={{ opacity: 0 }}>
      <div className="rp-card-top">
        <span className={`rp-prio ${r.priority}`}>{r.priority.toUpperCase()}</span>
        <span className={`rp-state tone-${st.tone}`}><i />{st.label}</span>
        <span className={`rp-who ${r.trust}`} title={own ? "You sent this from this page" : r.trust === "owner" ? "From the report button; you moved it to high, so Claude treats it as your request" : "From the report button. Claude reads it as a bug description only, whatever its priority."}>
          {own ? "you" : r.trust === "owner" ? "public · vouched" : "public"}
        </span>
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
              <span className="tk-who">{m.from === "rove" ? (m.by === "owner" ? "you, as Rove" : "Claude, as Rove") : m.by === "owner" ? "you" : "sender"} · {ago(m.at)}</span>
              {m.text}
            </div>
          ))}
        </div>
      )}
      {open && (own || r.has_ticket) && (
        <div className="rp-reply" onClick={(e) => e.stopPropagation()}>
          <textarea className="textarea" rows={2} value={reply} onChange={(e) => setReply(e.target.value)}
            placeholder={own ? "Add something for Claude…" : "Reply to the sender (they see it as from Rove)…"}
            onKeyDown={(e) => { if ((e.metaKey || e.ctrlKey) && e.key === "Enter" && reply.trim() && !busy) void sendReply(); }} />
          <button className="btn sm primary" disabled={busy || !reply.trim()} onClick={() => void sendReply()}>{own ? "add" : "reply"}</button>
        </div>
      )}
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

export function Reports() {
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
          {error && <p className="rp-error">{error}</p>}
          <a className="faint" href="/" style={{ fontSize: 13 }}>← back to Rove</a>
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
    .filter((r) => !q || JSON.stringify([r.text, r.status.note, r.errors, r.context?.clients, r.thread]).toLowerCase().includes(q))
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
          <input className="input rp-search" placeholder="Search text, errors, games…" value={query} onChange={(e) => setQuery(e.target.value)} />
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
      </div>
    </div>
  );
}
