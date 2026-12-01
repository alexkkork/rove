// play.rove.wtf/reports: the owner's page. Sign in with the password to send
// high-priority fixes and to see every report (anyone's, low priority, too)
// with what Claude has done about it.
import { useEffect, useState } from "react";
import { Icon } from "../components/Icon";
import { REPORTS_API } from "../lib/report";

const TOKEN_KEY = "rove:reports-token";

interface Report {
  id: string;
  priority: "high" | "low";
  at: number;
  text: string;
  errors?: { at: number; source: string; text: string }[] | null;
  context?: Record<string, unknown> | null;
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

const when = (at: number) => new Date(at).toLocaleString();
const STATE_LABEL: Record<string, string> = { new: "waiting", seen: "seen", working: "working on it", fixed: "fixed", wontfix: "won't fix", question: "needs your answer" };

export function Reports() {
  const [token, setToken] = useState<string | null>(() => sessionStorage.getItem(TOKEN_KEY));
  const [password, setPassword] = useState("");
  const [error, setError] = useState("");
  const [reports, setReports] = useState<Report[] | null>(null);
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [sent, setSent] = useState("");
  const [open, setOpen] = useState<string | null>(null);

  const signOut = () => { sessionStorage.removeItem(TOKEN_KEY); setToken(null); setReports(null); };
  const load = async (t = token) => {
    if (!t) return;
    try { setReports(await api<Report[]>("/api/reports/list", {}, t)); }
    catch (e) { if (String((e as Error).message) === "signed-out") signOut(); else setError(String((e as Error).message)); }
  };
  useEffect(() => { void load(); const timer = setInterval(() => void load(), 30_000); return () => clearInterval(timer); }, [token]);

  const login = async () => {
    setBusy(true); setError("");
    try {
      const { token: t } = await api<{ token: string }>("/api/reports/login", { method: "POST", body: JSON.stringify({ password }) });
      sessionStorage.setItem(TOKEN_KEY, t); setToken(t); setPassword("");
    } catch (e) { setError(String((e as Error).message)); }
    finally { setBusy(false); }
  };
  const send = async () => {
    setBusy(true); setError(""); setSent("");
    try {
      await api("/api/reports/send", { method: "POST", body: JSON.stringify({ text: text.trim(), context: { from: "reports page" } }) }, token);
      setText(""); setSent("Sent at high priority. Claude picks these up within a few minutes while its session is running.");
      void load();
    } catch (e) { setError(String((e as Error).message)); if (String((e as Error).message) === "signed-out") signOut(); }
    finally { setBusy(false); }
  };

  if (!token) {
    return (
      <div className="reports-page">
        <div className="reports-card">
          <h1 className="page-title">reports<span className="accent">.</span></h1>
          <p className="muted">Sign in to send fixes at high priority and to see every report.</p>
          <form onSubmit={(e) => { e.preventDefault(); void login(); }} className="field">
            <span>Password</span>
            <input className="input" type="password" autoFocus value={password} onChange={(e) => setPassword(e.target.value)} />
            <button className="btn primary" disabled={busy || !password} style={{ justifySelf: "start" }}><Icon name="lock" size={14} /> sign in</button>
          </form>
          {error && <p className="reports-error">{error}</p>}
          <a className="faint" href="/" style={{ fontSize: 13 }}>back to Rove</a>
        </div>
      </div>
    );
  }

  const high = reports?.filter((r) => r.priority === "high") ?? [];
  const low = reports?.filter((r) => r.priority === "low") ?? [];
  const list = (items: Report[]) => items.map((r) => (
    <div key={r.id} className={`report-row ${open === r.id ? "open" : ""}`} onClick={() => setOpen(open === r.id ? null : r.id)}>
      <div className="row" style={{ justifyContent: "space-between", gap: 12 }}>
        <span className={`pill ${r.status.state === "fixed" ? "ok" : r.status.state === "new" ? "" : "acc"}`}>{STATE_LABEL[r.status.state] ?? r.status.state}</span>
        <span className="faint mono" style={{ fontSize: 11.5 }}>{when(r.at)}</span>
      </div>
      <div className="report-text">{r.text || <span className="faint">(errors only)</span>}</div>
      {r.status.note && <div className="report-note"><Icon name="sparkles" size={12} /> {r.status.note}</div>}
      {open === r.id && (
        <div className="report-detail mono">
          {(r.errors ?? []).map((e, i) => <div key={i}><span className="faint">{e.source}</span> {e.text}</div>)}
          {r.context && <pre>{JSON.stringify(r.context, null, 2)}</pre>}
        </div>
      )}
    </div>
  ));

  return (
    <div className="reports-page">
      <div className="reports-wide">
        <div className="row" style={{ justifyContent: "space-between" }}>
          <h1 className="page-title">reports<span className="accent">.</span></h1>
          <div className="row" style={{ gap: 8 }}>
            <button className="btn sm" onClick={() => void load()}><Icon name="refresh" size={14} /> refresh</button>
            <button className="btn sm ghost" onClick={signOut}><Icon name="logout" size={14} /> sign out</button>
          </div>
        </div>
        <div className="reports-card">
          <h3>Send to Claude: high priority</h3>
          <p className="muted" style={{ marginTop: 0 }}>Fixed right away, ahead of everything else.</p>
          <textarea className="textarea" rows={5} value={text} onChange={(e) => setText(e.target.value)} placeholder="What should be fixed or changed?" />
          <button className="btn primary" disabled={busy || !text.trim()} onClick={send} style={{ justifySelf: "start" }}><Icon name="bolt" size={14} /> send now</button>
          {sent && <p className="muted">{sent}</p>}
          {error && <p className="reports-error">{error}</p>}
        </div>
        <h3>High priority <span className="faint">({high.length})</span></h3>
        {reports === null ? <p className="faint">Loading…</p> : high.length ? list(high) : <p className="faint">None yet.</p>}
        <h3>From the report button <span className="faint">({low.length})</span></h3>
        {reports === null ? null : low.length ? list(low) : <p className="faint">None yet.</p>}
      </div>
    </div>
  );
}
