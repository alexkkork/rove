// Settings → API keys: make, see and revoke personal keys for Rove's API
// (docs.rove.wtf/rove-api). Keys belong to the Discord account signed in here and
// act on the Rove session it links, the same as the Discord bot.

import { AnimatePresence, motion } from "motion/react";
import { useCallback, useEffect, useState } from "react";
import { ago, clock } from "../lib/format";
import { apiBase, createKey, keyAudit, listKeys, quickStart, revokeKey, type ApiKey, type AuditEntry, type KeyList, type Scope } from "../lib/apikeys";
import { useDiscord } from "../lib/discord";
import { useStore } from "../lib/store";
import { Check, Modal } from "./Controls";
import { Icon } from "./Icon";
import "../styles/apikeys.css";

const DOCS = "https://docs.rove.wtf/rove-api";
const SCOPES: { id: Scope; label: string; note: string }[] = [
  { id: "read", label: "read", note: "See clients, their output and status, and get events" },
  { id: "control", label: "control", note: "Launch, rejoin and stop clients" },
  { id: "execute", label: "execute", note: "Run Luau in your clients" },
  { id: "accounts", label: "accounts", note: "List your accounts (names only, never sign-ins)" },
];

export function ApiKeys() {
  const discord = useDiscord();
  const toast = useStore((s) => s.toast);
  const [list, setList] = useState<KeyList | null>(null);
  const [error, setError] = useState("");
  const [making, setMaking] = useState(false);
  const [made, setMade] = useState<{ key: string; name: string } | null>(null);
  const [revoking, setRevoking] = useState<ApiKey | null>(null);
  const [activity, setActivity] = useState<ApiKey | null>(null);

  const load = useCallback(async () => {
    if (!discord.token) return;
    try {
      setList(await listKeys());
      setError("");
    } catch (e) {
      setError((e as Error).message);
    }
  }, [discord.token]);

  const loadDiscord = discord.load;
  useEffect(() => {
    void loadDiscord();
  }, [loadDiscord]);
  useEffect(() => {
    void load();
  }, [load]);

  const max = list?.max ?? 5;
  const keys = list?.keys ?? [];
  return (
    <section className="card set-group apikeys">
      <div className="set-group-head">
        <h3>API keys</h3>
        <p>Control your Rove from your own code and bots: start and stop clients, run Luau, read output and get events. A key acts on the Rove session your Discord account is signed in to, like the Discord bot.</p>
      </div>
      {!discord.token ? (
        <div className="set-row">
          <div className="grow">
            <div className="set-title">Sign in with Discord</div>
            <div className="set-desc">{discord.enabled ? "API keys belong to your Discord account, so they keep working whichever browser you use Rove in." : "Discord sign-in isn't set up on this server, so API keys aren't available here."}</div>
          </div>
          <div className="set-control">
            <button className="btn sm discord" disabled={!discord.enabled} onClick={() => void discord.signIn()}>
              <Icon name="discord" size={14} /> sign in
            </button>
          </div>
        </div>
      ) : (
        <>
          {error && <div className="set-row apikeys-error"><Icon name="x" size={14} /> {error}</div>}
          {list && !list.linked && (
            <div className="set-row apikeys-note">
              <Icon name="link" size={14} />
              <span>No Rove session is linked to {discord.user?.name ?? "your Discord account"} right now. Keys work once this tab has reconnected; reload if it doesn't.</span>
            </div>
          )}
          <AnimatePresence initial={false}>
            {keys.map((k) => (
              <motion.div key={k.id} className="set-row apikey" layout initial={{ opacity: 0, y: -4 }} animate={{ opacity: 1, y: 0 }} exit={{ opacity: 0, height: 0, paddingTop: 0, paddingBottom: 0 }}>
                <span className="apikey-icon"><Icon name="key" size={15} /></span>
                <div className="grow">
                  <div className="set-title">{k.name} <span className="mono faint apikey-hint">{k.hint}</span></div>
                  <div className="apikey-meta">
                    {k.scopes.map((s) => <span key={s} className="apikey-scope">{s}</span>)}
                    <span className="faint">made {ago(k.created)}</span>
                    <span className="faint">{k.last_used ? <>used {ago(k.last_used.at)} · <span className="mono">{k.last_used.endpoint}</span></> : "never used"}</span>
                  </div>
                </div>
                <div className="set-control apikey-actions">
                  <button className="btn sm" onClick={() => setActivity(k)}><Icon name="activity" size={14} /> activity</button>
                  <button className="btn sm danger" onClick={() => setRevoking(k)}><Icon name="trash" size={14} /> revoke</button>
                </div>
              </motion.div>
            ))}
          </AnimatePresence>
          {list && keys.length === 0 && (
            <div className="set-row apikeys-empty">
              <span className="faint">No keys yet. Make one, then try <span className="mono">GET /api/v1/clients</span>.</span>
            </div>
          )}
          <div className="set-row apikeys-foot">
            <div className="grow set-desc">
              {keys.length} of {max} keys · <a href={DOCS} target="_blank" rel="noopener noreferrer">API docs <Icon name="external" size={11} /></a>
            </div>
            <div className="set-control">
              <button className="btn sm primary" disabled={!list || keys.length >= max} onClick={() => setMaking(true)}>
                <Icon name="plus" size={14} /> new key
              </button>
            </div>
          </div>
        </>
      )}

      <NewKey open={making} onClose={() => setMaking(false)} onMade={(key, name, next) => { setList(next); setMaking(false); setMade({ key, name }); }} />

      <Modal open={!!made} onClose={() => setMade(null)} width={600} title="Your new key"
        subtitle="Copy it now. Rove keeps only a fingerprint of it, so it can't be shown again."
        footer={<button className="btn primary" onClick={() => setMade(null)}>done</button>}>
        {made && (
          <div className="apikey-made">
            <div className="apikey-secret">
              <code className="mono">{made.key}</code>
              <button className="btn sm" onClick={async () => { await navigator.clipboard.writeText(made.key); toast("ok", "Key copied"); }}>
                <Icon name="copy" size={14} /> copy
              </button>
            </div>
            <p className="faint">Keep it like a password: anyone with it can do what its scopes allow with your Rove. Use it from your own server or bot, never in a web page. If it leaks, revoke it here.</p>
            <div className="field">
              <span>Try it</span>
              <pre className="apikey-snippet mono">{quickStart(made.key)}</pre>
            </div>
          </div>
        )}
      </Modal>

      <Modal open={!!revoking} onClose={() => setRevoking(null)} width={460} title={`Revoke “${revoking?.name ?? ""}”?`}
        subtitle="Anything using this key stops working at once. This can't be undone."
        footer={
          <>
            <button className="btn" onClick={() => setRevoking(null)}>cancel</button>
            <button className="btn danger" onClick={async () => {
              const k = revoking;
              setRevoking(null);
              if (!k) return;
              try {
                setList(await revokeKey(k.id));
                toast("ok", "Key revoked", k.name);
              } catch (e) {
                toast("error", "Couldn't revoke it", (e as Error).message);
              }
            }}><Icon name="trash" size={14} /> revoke</button>
          </>
        }>
        <span />
      </Modal>

      <Activity apiKey={activity} onClose={() => setActivity(null)} />
    </section>
  );
}

function NewKey({ open, onClose, onMade }: { open: boolean; onClose: () => void; onMade: (key: string, name: string, list: KeyList) => void }) {
  const [name, setName] = useState("");
  const [scopes, setScopes] = useState<Scope[]>(["read"]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  useEffect(() => {
    if (open) { setName(""); setScopes(["read"]); setError(""); }
  }, [open]);
  const toggle = (s: Scope) => setScopes((now) => (now.includes(s) ? now.filter((x) => x !== s) : [...now, s]));
  const valid = name.trim().length > 0 && name.trim().length <= 40 && scopes.length > 0;
  const make = async () => {
    if (!valid || busy) return;
    setBusy(true);
    setError("");
    try {
      const r = await createKey(name.trim(), scopes);
      onMade(r.key, r.created.name, r);
    } catch (e) {
      setError((e as Error).message);
    } finally {
      setBusy(false);
    }
  };
  return (
    <Modal open={open} onClose={onClose} width={520} title="New API key" subtitle="Give it only the scopes it needs. You can have up to five."
      footer={
        <>
          <button className="btn" onClick={onClose}>cancel</button>
          <button className="btn primary" disabled={!valid || busy} onClick={() => void make()}><Icon name="key" size={14} /> {busy ? "making…" : "make key"}</button>
        </>
      }>
      <div className="apikey-form">
        <label className="field">
          <span>Name</span>
          <input className="input" value={name} maxLength={40} placeholder="my Discord bot" autoFocus onChange={(e) => setName(e.target.value)}
            onKeyDown={(e) => e.key === "Enter" && void make()} />
        </label>
        <div className="field">
          <span>Scopes</span>
          <div className="apikey-scopes">
            {SCOPES.map((s) => (
              <button type="button" key={s.id} className={`apikey-scope-row ${scopes.includes(s.id) ? "on" : ""}`} onClick={() => toggle(s.id)}>
                <Check on={scopes.includes(s.id)} label={s.label} />
                <span className="mono">{s.label}</span>
                <small>{s.note}</small>
              </button>
            ))}
          </div>
        </div>
        {error && <p className="apikeys-error-text">{error}</p>}
      </div>
    </Modal>
  );
}

function Activity({ apiKey, onClose }: { apiKey: ApiKey | null; onClose: () => void }) {
  const [entries, setEntries] = useState<AuditEntry[] | null>(null);
  const [days, setDays] = useState(7);
  useEffect(() => {
    setEntries(null);
    if (!apiKey) return;
    keyAudit(apiKey.id).then((r) => { setEntries(r.entries); setDays(r.days); }).catch(() => setEntries([]));
  }, [apiKey]);
  return (
    <Modal open={!!apiKey} onClose={onClose} width={560} title={`Activity of “${apiKey?.name ?? ""}”`}
      subtitle={`Every request this key made in the last ${days} days: when, what and whether it worked. Never what was sent.`}
      footer={<button className="btn" onClick={onClose}>close</button>}>
      <div className="apikey-audit">
        {entries === null && <p className="faint">Loading…</p>}
        {entries?.length === 0 && <p className="faint">No requests yet. Try one against {apiBase()}/api/v1/status.</p>}
        {entries?.map((e, i) => (
          <div key={i} className="apikey-audit-row">
            <span className={`dot ${e.ok ? "live" : "bad"}`} />
            <span className="mono">{e.e}</span>
            <span className={`mono ${e.ok ? "faint" : "apikey-bad"}`}>{e.s}</span>
            <span className="faint">{clock(e.t)}</span>
          </div>
        ))}
      </div>
    </Modal>
  );
}
