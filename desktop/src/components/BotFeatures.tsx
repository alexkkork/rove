// The reports page's "Rove bot" section: what the Discord bot does once a
// token is saved (under "Discord bot"), its invite links, whether it is
// listening for mentions and DMs, and a switch per feature. Kept apart from
// pages/Reports.tsx; mount it right after <BotSettings />:
//   <BotFeatures token={token} onSignedOut={signOut} />
import { useEffect, useState } from "react";
import { Icon } from "./Icon";
import { REPORTS_API } from "../lib/report";

interface BotView {
  bot: {
    set: boolean;
    name: string;
    invite: string;
    user_install?: string;
    endpoint_set: boolean;
    features?: Record<string, boolean>;
    feature_names?: { key: string; label: string }[];
    gateway?: string;
    linked?: number;
    schedules?: number;
  };
}

async function api<T>(path: string, token: string, body?: unknown): Promise<T> {
  const r = await fetch(`${REPORTS_API}${path}`, {
    method: body === undefined ? "GET" : "POST",
    headers: { "content-type": "application/json", "x-rove-reports": token },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const reply = (await r.json().catch(() => ({ ok: false, error: "Rove's server didn't answer" }))) as { ok: boolean; data?: T; error?: string };
  if (!reply.ok) throw new Error(reply.error || "Something went wrong");
  return reply.data as T;
}

const LISTENING: Record<string, string> = {
  ready: "listening for mentions and DMs",
  connecting: "connecting to Discord…",
  reconnecting: "reconnecting to Discord…",
  standby: "another copy of Rove's server is listening",
  "token refused": "Discord refused the token: paste a new one above",
  off: "not connected",
};

function Copy({ text }: { text: string }) {
  const [done, setDone] = useState(false);
  return (
    <button className="btn sm" onClick={async () => { await navigator.clipboard.writeText(text); setDone(true); setTimeout(() => setDone(false), 1500); }}>
      <Icon name={done ? "check" : "copy"} size={13} /> {done ? "copied" : "copy"}
    </button>
  );
}

export function BotFeatures({ token, onSignedOut }: { token: string; onSignedOut: () => void }) {
  const [view, setView] = useState<BotView | null>(null);
  const [busy, setBusy] = useState("");
  const [error, setError] = useState("");
  const failed = (e: unknown) => {
    const text = String((e as Error).message ?? e);
    if (text === "signed-out") onSignedOut(); else setError(text);
  };
  const load = () => api<BotView>("/api/reports/settings", token).then(setView).catch(failed);
  useEffect(() => { void load(); const t = setInterval(load, 20_000); return () => clearInterval(t); }, [token]);
  if (!view?.bot.set) return null;
  const { bot } = view;
  const features = bot.features ?? {};
  const flip = async (key: string) => {
    setBusy(key); setError("");
    try {
      const next = await api<Record<string, boolean>>("/api/reports/bot/features", token, { name: key, on: !features[key] });
      setView({ ...view, bot: { ...bot, features: next } });
    } catch (e) { failed(e); } finally { setBusy(""); }
  };
  const listening = LISTENING[bot.gateway ?? "off"] ?? String(bot.gateway);
  return (
    <details className="rp-settings">
      <summary>
        <Icon name="discord" size={16} /> Rove bot: Rove AI and control
        <span className="rp-set-state">{listening} · {bot.linked ?? 0} linked</span>
      </summary>
      <div className="rp-set-body">
        <p className="rp-set-lead">
          Besides reports, the bot runs <b>Rove AI</b> (<b>/ask</b>, a mention or a DM) and lets people control <b>their own</b> clients from Discord:
          <b> /clients</b>, <b>/join</b>, <b>/run</b>, <b>/chat</b>, <b>/alerts</b>, <b>/schedule</b>, <b>/settings</b>, <b>/help</b>; server admins get <b>/setup</b>, and the admins listed under Discord sign-in get <b>/admin</b>.
          A Discord account reaches only the Rove session it linked by signing in with Discord on the web app.
        </p>
        <div className="rp-set-copy">
          <code className="mono">{bot.invite}</code>
          <a className="btn sm discord" href={bot.invite} target="_blank" rel="noreferrer"><Icon name="plus" size={13} /> add to a server</a>
          <Copy text={bot.invite} />
        </div>
        <p className="faint" style={{ margin: 0, fontSize: 12.5 }}>
          The invite asks for: view channels, send messages (and in threads), embed links, attach files, read message history. Nothing that manages a server.
        </p>
        {bot.user_install && (
          <div className="rp-set-copy">
            <code className="mono">{bot.user_install}</code>
            <a className="btn sm" href={bot.user_install} target="_blank" rel="noreferrer">add to my account</a>
            <Copy text={bot.user_install} />
          </div>
        )}
        <div className="ts-toggles" style={{ display: "grid" }}>
          {(bot.feature_names ?? []).map((f) => (
            <label key={f.key}>
              <span>{f.label}</span>
              <button className="switch" role="switch" aria-checked={!!features[f.key]} disabled={busy === f.key} onClick={() => void flip(f.key)}><i /></button>
            </label>
          ))}
        </div>
        <div className="rp-set-foot">
          <span className="faint">{bot.schedules ?? 0} scheduled task{bot.schedules === 1 ? "" : "s"} · {bot.endpoint_set ? "commands connected" : "commands not connected yet: press set up again above"}</span>
        </div>
        {error && <p className="rp-error" style={{ margin: 0, fontSize: 12.5 }}>{error}</p>}
      </div>
    </details>
  );
}
