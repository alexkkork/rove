// Play page extras: an account's friends (join the one in a game) and making
// or reusing a private server for the selected game.
import { AnimatePresence, motion } from "motion/react";
import { useCallback, useEffect, useState } from "react";
import { Avatar, Check } from "../components/Controls";
import { Icon } from "../components/Icon";
import { call, errorText } from "../lib/ipc";
import { accountLabel } from "../lib/store";
import type { Account, Friend, FriendsPage, GameDetails, PrivateServerInfo, PrivateServerLink } from "../lib/types";

function AccountSelect({ accounts, value, onChange, label }: { accounts: Account[]; value: string; onChange: (id: string) => void; label: string }) {
  return (
    <label className="px-owner">
      <span className="label">{label}</span>
      <select className="select" value={value} onChange={(e) => onChange(e.target.value)}>
        {accounts.map((a) => <option key={a.id} value={a.id}>{accountLabel(a)}</option>)}
      </select>
    </label>
  );
}

export function friendLine(f: Friend): string {
  const where = f.game || "a game";
  switch (f.status) {
    case "joinable": return `In ${where}`;
    case "game": return `In ${where}. Roblox hides their server (their privacy settings, or a private server).`;
    case "hidden": return "In a game. Their privacy settings hide which one.";
    case "online": return "Online, not in a game.";
    case "studio": return "In Roblox Studio.";
    default: return "Offline.";
  }
}

export function FriendsPanel({ accounts, defaultId, onJoin, onClose }: {
  accounts: Account[];
  defaultId: string | undefined;
  onJoin: (f: Friend) => void;
  onClose: () => void;
}) {
  const [owner, setOwner] = useState(() => (defaultId && accounts.some((a) => a.id === defaultId) ? defaultId : accounts[0]?.id ?? ""));
  const [page, setPage] = useState<FriendsPage | null>(null);
  const [list, setList] = useState<Friend[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(async (offset: number) => {
    if (!owner) return;
    setLoading(true);
    setError(null);
    try {
      const p = await call<FriendsPage>("friends_list", { accountId: owner, offset });
      setPage(p);
      setList((prev) => (offset === 0 ? p.friends : [...prev, ...p.friends]));
    } catch (e) {
      setError(errorText(e) === "signed-out" ? "This account's sign-in has expired." : errorText(e));
      if (offset === 0) { setPage(null); setList([]); }
    } finally {
      setLoading(false);
    }
  }, [owner]);

  useEffect(() => { void load(0); }, [load]);
  const who = accounts.find((a) => a.id === owner);

  return (
    <motion.div className="card px-panel" initial={{ opacity: 0, y: 8 }} animate={{ opacity: 1, y: 0 }} exit={{ opacity: 0, y: 8 }}>
      <div className="px-head">
        {accounts.length > 1
          ? <AccountSelect accounts={accounts} value={owner} onChange={setOwner} label="friends of" />
          : <span className="label">friends{who ? ` of ${accountLabel(who)}` : ""}</span>}
        <span className="row" style={{ gap: 6 }}>
          {page && <span className="faint mono" style={{ fontSize: 11 }}>{page.in_game} in game · {page.online} online · {page.total} total</span>}
          <button className="iconbtn" title="Refresh" onClick={() => void load(0)} disabled={loading}><Icon name="refresh" size={14} /></button>
          <button className="iconbtn" title="Close" onClick={onClose}><Icon name="x" size={14} /></button>
        </span>
      </div>
      {accounts.length === 0 && <div className="faint px-note">Add an account to see its friends.</div>}
      {error && <div className="px-note bad">{error}</div>}
      {!error && page && page.total === 0 && (
        <div className="faint px-note">{who ? accountLabel(who) : "This account"} has no friends on Roblox yet.</div>
      )}
      {!page && loading && <div className="faint px-note">Loading friends…</div>}
      {list.length > 0 && (
        <div className="px-list">
          {list.map((f, i) => {
            const canJoin = f.status === "joinable";
            const canOpen = canJoin || (f.status === "game" && !!f.presence?.place_id);
            return (
              <motion.button key={f.user_id} className={`px-friend ${canOpen ? "" : "off"}`} disabled={!canOpen} onClick={() => onJoin(f)}
                initial={{ opacity: 0, y: 6 }} animate={{ opacity: 1, y: 0 }} transition={{ delay: Math.min(i % 50, 12) * 0.02 }}
                title={canJoin ? "Join their server" : canOpen ? "Open their game (their server is hidden)" : undefined}>
                <Avatar src={f.avatar} name={f.display_name || f.name || String(f.user_id)} size={30} />
                <span className="grow" style={{ minWidth: 0 }}>
                  <span className="px-name ellipsis">{f.display_name || f.name} {f.name && <span className="faint mono">@{f.name}</span>}</span>
                  <span className="px-where">{friendLine(f)}</span>
                </span>
                {canJoin && <span className="px-join">join <Icon name="arrowRight" size={12} /></span>}
                <span className={`dot ${["joinable", "game", "hidden"].includes(f.status) ? "live" : f.status === "online" ? "busy" : f.status === "studio" ? "warm" : ""}`} />
              </motion.button>
            );
          })}
        </div>
      )}
      {page?.next != null && (
        <button className="btn sm" style={{ justifySelf: "center" }} disabled={loading} onClick={() => void load(page.next!)}>
          {loading ? "loading…" : `show more (${page.total - list.length} left)`}
        </button>
      )}
    </motion.div>
  );
}

export function PrivateServerPanel({ game, accounts, defaultId, onLink, onClose }: {
  game: GameDetails;
  accounts: Account[];
  defaultId: string | undefined;
  onLink: (link: PrivateServerLink, owner: Account) => void;
  onClose: () => void;
}) {
  const [owner, setOwner] = useState(() => (defaultId && accounts.some((a) => a.id === defaultId) ? defaultId : accounts[0]?.id ?? ""));
  const [info, setInfo] = useState<PrivateServerInfo | null>(null);
  const [loading, setLoading] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [confirmed, setConfirmed] = useState(false);
  const [name, setName] = useState("rove");
  const who = accounts.find((a) => a.id === owner);

  const load = useCallback(async () => {
    if (!owner) return;
    setLoading(true);
    setError(null);
    setConfirmed(false);
    try {
      setInfo(await call<PrivateServerInfo>("private_server_info", { accountId: owner, universeId: game.universe_id }));
    } catch (e) {
      setInfo(null);
      setError(errorText(e) === "signed-out" ? "This account's sign-in has expired." : errorText(e));
    } finally {
      setLoading(false);
    }
  }, [owner, game.universe_id]);
  useEffect(() => { void load(); }, [load]);

  const use = async (serverId: number) => {
    if (!who) return;
    setBusy(true);
    setError(null);
    try {
      onLink(await call<PrivateServerLink>("private_server_link", { accountId: owner, serverId }), who);
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  };
  const create = async () => {
    if (!info || !who) return;
    if (info.price > 0 && !confirmed) return;
    setBusy(true);
    setError(null);
    try {
      // expectedPrice is the price shown above: Roblox refuses if it changed.
      onLink(await call<PrivateServerLink>("private_server_create", { accountId: owner, universeId: game.universe_id, name, expectedPrice: info.price }), who);
    } catch (e) {
      setError(errorText(e));
      void load();
    } finally {
      setBusy(false);
    }
  };

  const paid = !!info && info.price > 0;
  const canMake = !!info && info.available && info.owned.length < info.limit;
  const short = paid && info!.robux != null && info!.robux < info!.price;

  return (
    <motion.div className="card px-panel" initial={{ opacity: 0, y: 8 }} animate={{ opacity: 1, y: 0 }} exit={{ opacity: 0, y: 8 }}>
      <div className="px-head">
        {accounts.length > 1
          ? <AccountSelect accounts={accounts} value={owner} onChange={setOwner} label="owner" />
          : <span className="label">private server{who ? ` · ${accountLabel(who)}` : ""}</span>}
        <span className="row" style={{ gap: 6 }}>
          {info && info.available && (
            <span className="faint mono" style={{ fontSize: 11 }}>{info.price === 0 ? "free" : `R$ ${info.price} / month`}</span>
          )}
          <button className="iconbtn" title="Close" onClick={onClose}><Icon name="x" size={14} /></button>
        </span>
      </div>
      {accounts.length === 0 && <div className="faint px-note">Add an account to own a private server.</div>}
      {loading && !info && <div className="faint px-note">Checking {game.name}…</div>}
      {error && <div className="px-note bad">{error}</div>}
      {info && !info.available && (
        <div className="px-note">{game.name} doesn't allow private servers.</div>
      )}
      {info && info.owned.length > 0 && (
        <div className="px-list">
          {info.owned.map((s) => (
            <div key={s.id} className="px-friend">
              <span className="game-icon"><Icon name="lock" size={14} /></span>
              <span className="grow" style={{ minWidth: 0 }}>
                <span className="px-name ellipsis">{s.name || "Private server"}</span>
                <span className="px-where mono">{s.playing}/{s.max_players || game.max_players} playing · owned by {who ? accountLabel(who) : "this account"}</span>
              </span>
              <button className="btn sm" disabled={busy} onClick={() => void use(s.id)}>use</button>
            </div>
          ))}
        </div>
      )}
      {info && info.available && !canMake && (
        <div className="faint px-note">This account has as many private servers here as Roblox allows. Use the one above.</div>
      )}
      {info && canMake && (
        <div className="px-make">
          <div className="row" style={{ gap: 8 }}>
            <input className="input" value={name} maxLength={50} onChange={(e) => setName(e.target.value)} placeholder="server name" spellCheck={false} style={{ flex: 1 }} />
            <button className={`btn sm ${paid ? "" : "primary"}`} disabled={busy || (paid && (!confirmed || short))} onClick={() => void create()}>
              <Icon name="lock" size={13} /> {busy ? "working…" : paid ? `buy for R$ ${info.price}` : "create free server"}
            </button>
          </div>
          {paid ? (
            <>
              <div className="px-note warn">
                Costs <b>R$ {info.price}</b> from {who ? accountLabel(who) : "this account"} now, then every month: paid private servers renew monthly until you cancel them on Roblox.
                {info.robux != null && <> Balance <b className="mono">R$ {info.robux}</b>.</>}
                {short && <> Not enough Robux.</>}
              </div>
              <button className="px-confirm" onClick={() => setConfirmed(!confirmed)} disabled={short}>
                <Check on={confirmed} /> I want to spend R$ {info.price} a month on this
              </button>
            </>
          ) : (
            <div className="faint px-note">Free in {game.name}. Roblox doesn't charge for it.</div>
          )}
        </div>
      )}
      <AnimatePresence>
        {info && (info.owned.length > 0 || canMake) && (
          <motion.div className="faint" style={{ fontSize: 12 }} initial={{ opacity: 0 }} animate={{ opacity: 1 }}>
            Rove gets the server's share link and every selected account joins with it.
          </motion.div>
        )}
      </AnimatePresence>
    </motion.div>
  );
}
