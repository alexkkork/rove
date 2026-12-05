// play.rove.wtf/report: the bug report page. Anyone can send a report here
// without opening the app, optionally signed in with Discord, and follow it
// on the same page: its status, Rove's replies, a box to add more.
import { AnimatePresence, motion } from "motion/react";
import { useEffect, useRef, useState } from "react";
import { Cursor } from "../components/Cursor";
import { DiagnosticsCard, draftFromDiagnostics, trimForReport, type Diagnostics } from "../components/Diagnostics";
import { Icon } from "../components/Icon";
import { TicketInbox, TicketRow, Urgency } from "../components/ReportDialog";
import { Toasts } from "../components/Toasts";
import { useDiscord } from "../lib/discord";
import { useMedia } from "../lib/hooks";
import { buildReportContext, looksLikeCookie, sendReport, useTickets, TICKET_OPEN, type Priority } from "../lib/report";

type Kind = "join" | "script" | "crash" | "account" | "site" | "idea";

const KINDS: { value: Kind; label: string; icon: Parameters<typeof Icon>[0]["name"]; ask: string; example: string; game: boolean }[] = [
  { value: "join", label: "joining a game", icon: "play", game: true, ask: "What happened when you joined?",
    example: "e.g. I started 3 clients in Blox Fruits. They all said connected, then stopped after about a minute with “client ended”." },
  { value: "script", label: "a script", icon: "code", game: true, ask: "What did the script do, and what should it have done?",
    example: "e.g. this script works in another executor, but in Rove it stops with: attempt to call a nil value (line 41). Paste the error line if you have it." },
  { value: "crash", label: "crash or freeze", icon: "bolt", game: true, ask: "What were you doing when it stopped?",
    example: "e.g. the page froze when I opened the Files tab while two clients were running." },
  { value: "account", label: "accounts", icon: "users", game: false, ask: "What went wrong with the account?",
    example: "e.g. adding my account says it can't sign in, but the same account works in the Roblox app." },
  { value: "site", label: "the site or app", icon: "home", game: false, ask: "What looks or works wrong?",
    example: "e.g. the run button on the docs examples does nothing on my phone." },
  { value: "idea", label: "an idea", icon: "sparkles", game: false, ask: "What would make Rove better for you?",
    example: "e.g. it would help if I could start the same script in every client with one click." },
];

const rise = (i: number) => ({
  initial: { opacity: 0, y: 14 },
  animate: { opacity: 1, y: 0 },
  transition: { duration: 0.5, delay: 0.05 + i * 0.06, ease: [0.16, 1, 0.3, 1] as [number, number, number, number] },
});

/** The Discord account, or the choice to use one. Never in the way. */
function DiscordChoice() {
  const { enabled, required, user, error, signIn, signOut } = useDiscord();
  const [broken, setBroken] = useState(false);
  if (!enabled && !user) return null;
  if (user) {
    const avatar = user.avatar && !broken ? `https://cdn.discordapp.com/avatars/${user.id}/${user.avatar}.png?size=64` : null;
    return (
      <div className="bug-discord in">
        <span className="bug-avatar">
          {avatar ? <img src={avatar} alt="" onError={() => setBroken(true)} /> : (user.name[0] ?? "?").toUpperCase()}
        </span>
        <div>
          <b>{user.name}</b>
          <span>Your reports and Rove's replies follow this Discord account to any device.</span>
        </div>
        <button className="btn sm ghost" onClick={signOut}>sign out</button>
      </div>
    );
  }
  return (
    <div className={`bug-discord ${required ? "need" : ""}`}>
      <span className="bug-avatar anon"><Icon name="discord" size={18} /></span>
      <div>
        <b>{required ? "Sign in with Discord to send" : "Sign in with Discord, if you like"}</b>
        <span>{error || (required
          ? "Reports are only taken from signed-in people right now. Rove only sees your Discord name."
          : "Then your reports show up on every device you sign in on. Without it they stay in this browser. Rove only sees your Discord name.")}</span>
      </div>
      <button className="btn sm discord" onClick={() => void signIn()}>sign in</button>
    </div>
  );
}

export function Report() {
  const discord = useDiscord();
  const { tickets, unread, loaded, error: listError, refresh, markSeen } = useTickets();
  const [kind, setKind] = useState<Kind>("join");
  const [game, setGame] = useState("");
  const [text, setText] = useState("");
  const [priority, setPriority] = useState<Priority>("low");
  const [sending, setSending] = useState(false);
  const [error, setError] = useState("");
  const [sent, setSent] = useState<string | null>(null);
  const [selected, setSelected] = useState<string | null>(null);
  const [fresh, setFresh] = useState<string[]>([]);
  const [tab, setTabState] = useState<"new" | "mine">(() => (location.hash === "#mine" ? "mine" : "new"));
  const [visitedMine, setVisitedMine] = useState(tab === "mine");
  const narrow = useMedia("(max-width: 899px)");
  const page = useRef<HTMLDivElement>(null);
  const setTab = (t: "new" | "mine", id?: string) => {
    setTabState(t);
    if (t === "mine") setVisitedMine(true);
    if (id !== undefined) setSelected(id);
    history.replaceState(null, "", t === "mine" ? "#mine" : location.pathname + location.search);
    page.current?.scrollTo({ top: 0 });
  };
  const [diag, setDiag] = useState<Diagnostics | null>(null);
  const loadDiag = (d: Diagnostics) => {
    setDiag(d);
    const draft = draftFromDiagnostics(d);
    if (draft.kind) setKind(draft.kind);
    if (draft.urgent && priority === "low") setPriority("medium");
    if (!text.trim()) setText(draft.text);
    setTimeout(() => { const el = box.current; if (el) { el.focus(); el.setSelectionRange(el.value.length, el.value.length); } }, 50);
  };
  const box = useRef<HTMLTextAreaElement>(null);
  const about = KINDS.find((k) => k.value === kind)!;

  useEffect(() => {
    document.title = "Report a bug · Rove";
    void discord.load();
    void refresh();
    const timer = setInterval(() => document.visibilityState === "visible" && void refresh(), 20_000);
    return () => clearInterval(timer);
  }, []);
  // Signing in or out changes which reports are yours.
  useEffect(() => { void refresh(); }, [discord.token]);
  useEffect(() => {
    if (!unread.length) return;
    setFresh((ids) => [...new Set([...ids, ...unread])]);
    if (tab === "mine") setVisitedMine(true); else setVisitedMine(false);
    markSeen();
  }, [unread]);

  const cookie = looksLikeCookie(text);
  const mustSignIn = discord.enabled && discord.required && !discord.user;
  const ready = text.trim().length >= 10 && !cookie && !mustSignIn;
  const send = async () => {
    setSending(true); setError("");
    try {
      const head = `[${about.label}${about.game && game.trim() ? ` · ${game.trim()}` : ""}]`;
      const id = await sendReport(`${head} ${text.trim()}`, [], { ...buildReportContext(), from: "report page", kind, game: about.game ? game.trim() : "", ...(diag ? { diagnostics: trimForReport(diag) } : {}) }, priority);
      setSent(id); setSelected(id); setText(""); setGame(""); setPriority("low"); setDiag(null);
      void refresh();
    } catch (e) {
      setError(String((e as Error).message ?? e));
    } finally {
      setSending(false);
    }
  };
  const open = tickets.filter(TICKET_OPEN).length;
  const newReply = fresh.length > 0 && !visitedMine;
  const inReport = tab === "mine" && narrow && !!selected;
  // The form's side shows the latest few; the "your reports" tab has them all.
  const recent = [...tickets].sort((a, b) => Number(fresh.includes(b.id)) - Number(fresh.includes(a.id)) || Math.max(b.at, b.thread.at(-1)?.at ?? 0) - Math.max(a.at, a.thread.at(-1)?.at ?? 0)).slice(0, 4);

  return (
    <div className={`rp-page bug-page ${tab === "mine" ? "on-mine" : ""} ${inReport ? "in-report" : ""}`} ref={page}>
      <div className="bug-wrap">
        <motion.header className="bug-top" {...rise(0)}>
          <a className="rp-brand" href="./"><span className="rp-dot" /> rove</a>
          <nav className="bug-tabs" role="tablist" aria-label="Report page">
            <button role="tab" aria-selected={tab === "new"} className={`bug-tab ${tab === "new" ? "on" : ""}`} onClick={() => setTab("new")}>report a bug</button>
            <button role="tab" aria-selected={tab === "mine"} className={`bug-tab ${tab === "mine" ? "on" : ""}`} onClick={() => setTab("mine")}>
              your reports{tickets.length ? <span className="tk-count">{open || tickets.length}</span> : null}{newReply && <i className="tk-dot" />}
            </button>
          </nav>
          <a className="btn sm ghost bug-open" href="./">open Rove <Icon name="arrowRight" size={13} /></a>
        </motion.header>

        {tab === "mine" ? (
          <section className="bug-inbox">
            <TicketInbox tickets={tickets} unread={fresh} loaded={loaded} error={listError} selected={selected} onSelect={setSelected}
              onNew={() => setTab("new")} />
          </section>
        ) : (
        <div className="bug-grid">
          <section className="bug-main">
            {newReply && (
              <button className="bug-unread" onClick={() => setTab("mine", fresh[0])}>
                <i className="tk-dot" /> Rove replied to your report <Icon name="arrowRight" size={13} />
              </button>
            )}
            <motion.div {...rise(1)}>
              <h1>report a bug<span className="accent">.</span></h1>
              <p className="bug-lead">Say what broke. It becomes a ticket you can follow right here: where it stands, replies from Rove, and a box to add more.</p>
            </motion.div>

            <AnimatePresence mode="wait" initial={false}>
              {sent ? (
                <motion.div key="sent" className="bug-sent" initial={{ opacity: 0, scale: 0.97 }} animate={{ opacity: 1, scale: 1 }} exit={{ opacity: 0 }}
                  transition={{ type: "spring", stiffness: 380, damping: 30 }}>
                  <motion.span className="bug-tick" initial={{ scale: 0, rotate: -40 }} animate={{ scale: 1, rotate: 0 }} transition={{ type: "spring", stiffness: 300, damping: 16, delay: 0.1 }}>
                    <Icon name="check" size={26} />
                  </motion.span>
                  <h2>Sent. Thanks.</h2>
                  <p>Your ticket is <b className="mono">#{sent.slice(-8)}</b>. Replies show up on this page{discord.user ? ", on any device where you sign in with Discord" : ", in this browser"}.</p>
                  <div className="bug-sent-actions">
                    <button className="btn" onClick={() => { setSent(null); setTimeout(() => box.current?.focus(), 250); }}><Icon name="plus" size={14} /> report something else</button>
                    <button className="btn primary" onClick={() => setTab("mine", sent)}>follow it <Icon name="arrowRight" size={14} /></button>
                  </div>
                </motion.div>
              ) : (
                <motion.div key="form" className="bug-form" initial={{ opacity: 0 }} animate={{ opacity: 1 }} exit={{ opacity: 0 }}>
                  <motion.div {...rise(2)}><DiagnosticsCard value={diag} onLoad={loadDiag} onClear={() => setDiag(null)} /></motion.div>
                  <motion.div className="bug-field" {...rise(2)}>
                    <span className="bug-step">1</span>
                    <div>
                      <label>What is it about?</label>
                      <div className="bug-kinds" role="radiogroup" aria-label="What is it about?">
                        {KINDS.map((k) => (
                          <button key={k.value} role="radio" aria-checked={kind === k.value} className={kind === k.value ? "on" : ""} onClick={() => setKind(k.value)}>
                            <Icon name={k.icon} size={14} /> {k.label}
                          </button>
                        ))}
                      </div>
                    </div>
                  </motion.div>

                  <motion.div className="bug-field" {...rise(3)}>
                    <span className="bug-step">2</span>
                    <div>
                      <label htmlFor="bug-text">{about.ask}</label>
                      {about.game && (
                        <input className="input" value={game} maxLength={120} placeholder="Which game? A name or a link (optional)" onChange={(e) => setGame(e.target.value)} />
                      )}
                      <textarea id="bug-text" ref={box} className="textarea" rows={7} value={text} maxLength={30000} placeholder={about.example} autoFocus
                        onChange={(e) => setText(e.target.value)}
                        onKeyDown={(e) => { if ((e.metaKey || e.ctrlKey) && e.key === "Enter") { e.preventDefault(); if (ready && !sending) void send(); } }} />
                      {cookie ? (
                        <p className="bug-warn"><Icon name="shield" size={14} /> That looks like a Roblox sign-in cookie. Take it out before sending: anyone who has it can use your account.</p>
                      ) : (
                        <p className="bug-tip">What you did, what you expected, what happened. Never paste a cookie or password.</p>
                      )}
                    </div>
                  </motion.div>

                  <motion.div className="bug-field" {...rise(4)}>
                    <span className="bug-step">3</span>
                    <div>
                      <label>How urgent is it? <span className="bug-label-note">You can change it later.</span></label>
                      <Urgency value={priority} onChange={setPriority} />
                    </div>
                  </motion.div>

                  <motion.div {...rise(5)}><DiscordChoice /></motion.div>

                  <motion.div className="bug-send" {...rise(6)}>
                    <span className="faint">Sent with it: your browser and screen size{diag ? ", your computer's details" : ""}{discord.user ? ", your Discord name" : ""}. Nothing else. <span className="bug-keys"><kbd>Ctrl</kbd>+<kbd>Enter</kbd> sends.</span></span>
                    <button className="btn primary lg" disabled={!ready || sending} onClick={() => void send()}
                      title={mustSignIn ? "Sign in with Discord first" : text.trim().length < 10 ? "Write a little more first" : undefined}>
                      <Icon name="send" size={15} /> {sending ? "sending…" : "send report"}
                    </button>
                  </motion.div>
                  {error && <p className="rp-error">{error}</p>}
                </motion.div>
              )}
            </AnimatePresence>
          </section>

          <motion.aside className="bug-side" id="mine" {...rise(3)}>
            <div className="bug-side-head">
              <span>your reports</span>
              {tickets.length > 0 && <span className="bug-side-count">{open} open · {tickets.length - open} closed</span>}
            </div>
            {tickets.length === 0 ? (
              <div className="bug-how">
                {!loaded ? <span className="faint">Loading…</span> : listError ? <span className="faint">Couldn't load your reports: {listError}</span> : (
                  <>
                    <p>Nothing here yet. After you send one:</p>
                    <ol>
                      <li><b>It's a ticket.</b> It shows up under “your reports” with a status: waiting, seen, being fixed, fixed.</li>
                      <li><b>Rove answers here.</b> A question, or what was fixed. Reply in the same place.</li>
                      <li><b>You stay in charge.</b> Add details or change how urgent it is any time.</li>
                    </ol>
                  </>
                )}
              </div>
            ) : (
              <>
                <div className="bug-list ib-list">
                  {recent.map((t) => <TicketRow key={t.id} t={t} on={false} unread={fresh.includes(t.id) && !visitedMine} onPick={() => setTab("mine", t.id)} />)}
                  {listError && <span className="faint" style={{ fontSize: 12 }}>Couldn't refresh just now: {listError}</span>}
                </div>
                <button className="btn sm bug-all" onClick={() => setTab("mine")}>all your reports <Icon name="arrowRight" size={13} /></button>
              </>
            )}
            {discord.bot && (
              <a className="bug-bot" href={discord.bot} target="_blank" rel="noreferrer">
                <span className="bug-avatar anon"><Icon name="discord" size={18} /></span>
                <span><b>Also on Discord</b>Add Rove's bot and type <code className="mono">/report</code>. It messages you when there's an answer.</span>
                <Icon name="arrowUpRight" size={14} />
              </a>
            )}
          </motion.aside>
        </div>
        )}
      </div>
      <Toasts />
      {typeof matchMedia !== "undefined" && matchMedia("(pointer: fine)").matches && <Cursor />}
    </div>
  );
}
