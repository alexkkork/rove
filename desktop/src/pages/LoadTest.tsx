// Load test: bots (the creator's own alts) join the creator's own game and
// behave like players, and Rove reports how the server held up. Roblox has
// to confirm the creator account can edit the game before any bot joins.
import { useEffect, useRef, useState } from "react";
import { Empty, Range, Segmented, Switch } from "../components/Controls";
import { MatrixPill } from "../components/DotMatrix";
import { Icon } from "../components/Icon";
import { LoadChart, fmtClock, type LineSeries } from "../components/LoadChart";
import { ago, compact, shortJob } from "../lib/format";
import { call, errorText, inApp, inWeb } from "../lib/ipc";
import {
  BEHAVIOURS, VERDICT_TEXT, download, fullAt, lt, printablePage, rampAt, readShareLink, reportName, shareLink,
  type Behaviour, type BehaviourKind, type BotRow, type BotState, type Caps, type EditableGame, type ErrorGroup, type Failure, type LtConfig,
  type LtEvent, type Ramp, type RemoteCall, type RemoteStat, type Report, type ReportItem, type RunStatus, type Sample, type StatusReply, type Verify,
} from "../lib/loadtest";
import { live, useStore } from "../lib/store";
import type { Account, NetSpy, NetStats } from "../lib/types";
import "../styles/loadtest.css";

type View = { kind: "setup" } | { kind: "report"; report: Report; shared?: boolean };

// The form survives page switches.
let draft: Draft | null = null;
let lastView: View = { kind: "setup" };

interface Draft {
  creator: string;
  placeId: number | null;
  placeText: string;
  verified: Verify | null;
  games: EditableGame[] | null;
  accounts: string[];
  bots: number;
  minutes: number;
  gapS: number;
  server: "same" | "any";
  jobId: string;
  clock: string;
  kind: BehaviourKind;
  radius: number;
  jump: number;
  chatEvery: number;
  chatWander: boolean;
  remotes: RemoteCall[];
  rate: number;
  source: string;
  ramp: Ramp["kind"];
  rampSeconds: number;
  stepEvery: number;
  stepAdd: number;
}

const accLabel = (a: Account) => a.alias || a.display_name || a.name;
const usable = (a: Account) => a.status !== "expired";
const num = (v: number | null | undefined, digits = 0) => (v == null ? "—" : digits ? v.toFixed(digits) : String(Math.round(v)));

const CUSTOM_EXAMPLE = `-- Runs in every bot. LOADTEST.bot is this bot's number, LOADTEST.bots how many there are.
local Players = game:GetService("Players")
local me = Players.LocalPlayer
while true do
\ttask.wait(5)
\tlocal char = me.Character
\tlocal hum = char and char:FindFirstChildOfClass("Humanoid")
\tif hum then
\t\thum.Jump = true
\tend
end
`;

export function LoadTest() {
  const [reply, setReply] = useState<StatusReply | null>(null);
  const [timeline, setTimeline] = useState<{ id: string; points: Sample[] }>({ id: "", points: [] });
  const [view, setViewState] = useState<View>(lastView);
  const [error, setError] = useState<string | null>(null);
  const setView = (v: View) => { lastView = v; setViewState(v); };
  const run = reply?.run ?? null;
  const active = !!run && run.phase !== "done";
  const tlRef = useRef(timeline);
  tlRef.current = timeline;

  // A shared report in the address (#loadtest-report=...).
  useEffect(() => {
    const read = () => {
      if (!location.hash.includes("loadtest-report=")) return;
      void readShareLink(location.hash).then((r) => {
        history.replaceState(null, "", location.pathname + location.search);
        if (r) setView({ kind: "report", report: r, shared: true });
        else setError("That report link is damaged or incomplete.");
      });
    };
    read();
    addEventListener("hashchange", read);
    return () => removeEventListener("hashchange", read);
  }, []); // eslint-disable-line react-hooks/exhaustive-deps

  useEffect(() => {
    let stop = false;
    let timer = 0;
    let lastRun: RunStatus | null = null;
    const pull = async () => {
      try {
        const cur = tlRef.current;
        const r = await lt<StatusReply>("loadtest_status", { since: cur.points.length });
        if (stop) return;
        lastRun = r.run;
        setReply(r);
        if (r.run) {
          const id = r.run.id;
          // Another run than the one we hold: start over (the next poll asks from 0).
          setTimeline((prev) => prev.id === id ? { id, points: [...prev.points.slice(0, r.run!.timeline_from), ...r.run!.timeline] }
            : { id, points: r.run!.timeline_from === 0 ? r.run!.timeline : [] });
        }
        setError(null);
      } catch (e) {
        if (!stop) setError(errorText(e));
      }
      // Every second while a test runs; now and then otherwise (a test started from the API shows up).
      const running = !!lastRun && lastRun.phase !== "done";
      if (!stop) timer = window.setTimeout(pull, document.visibilityState === "hidden" ? 8000 : running ? 1000 : 6000);
    };
    void pull();
    return () => { stop = true; clearTimeout(timer); };
  }, []); // eslint-disable-line react-hooks/exhaustive-deps

  // A run that just finished: open its report.
  const finished = useRef<string | null>(null);
  useEffect(() => {
    if (!run) return;
    if (run.phase !== "done") { finished.current = run.id; return; }
    if (finished.current === run.id) {
      finished.current = null;
      void lt<Report>("loadtest_report", { id: run.id }).then((report) => setView({ kind: "report", report })).catch(() => {});
    }
  }, [run?.id, run?.phase]); // eslint-disable-line react-hooks/exhaustive-deps

  const runTimeline = run && timeline.id === run.id ? timeline.points : [];

  return (
    <div className="page lt-page">
      <div className="page-head">
        <div>
          <h1 className="page-title">load test<span className="accent">.</span></h1>
          <div className="page-sub">Bots join your own game and play like players, and Rove reports how the server held up. Only for experiences your account can edit.</div>
        </div>
        {view.kind === "report" && !active && (
          <button className="btn sm" onClick={() => setView({ kind: "setup" })}><Icon name="plus" size={14} /> new test</button>
        )}
      </div>
      {error && <div className="lt-error">{error}</div>}
      {!reply ? (
        <div className="card lt-loading"><MatrixPill pattern="thinking" label="Loading" /></div>
      ) : active && run ? (
        <Dashboard run={run} timeline={runTimeline} />
      ) : view.kind === "report" ? (
        <ReportView report={view.report} shared={view.shared} />
      ) : (
        <Setup caps={reply.caps} reports={reply.reports} openReport={(report) => setView({ kind: "report", report })} />
      )}
    </div>
  );
}

// ---------- setup ----------

function Setup({ caps, reports, openReport }: { caps: Caps; reports: ReportItem[]; openReport: (r: Report) => void }) {
  const accounts = useStore((s) => s.accounts);
  const instances = useStore((s) => s.instances);
  const toast = useStore((s) => s.toast);
  const go = useStore((s) => s.go);
  const valid = accounts.filter(usable);
  const [d, setD] = useState<Draft>(() => draft ?? {
    creator: valid[0]?.id ?? "", placeId: null, placeText: "", verified: null, games: null, accounts: valid.slice(1).map((a) => a.id),
    bots: Math.min(5, Math.max(1, valid.length - 1)), minutes: 10, gapS: 2.5, server: "same", jobId: "", clock: "",
    kind: "wander", radius: 40, jump: 0.3, chatEvery: 45, chatWander: false, remotes: [], rate: 1, source: CUSTOM_EXAMPLE,
    ramp: "linear", rampSeconds: 60, stepEvery: 30, stepAdd: 5,
  });
  const set = (patch: Partial<Draft>) => setD((prev) => { const next = { ...prev, ...patch }; draft = next; return next; });
  const [busy, setBusy] = useState<"" | "games" | "verify" | "start" | "record">("");
  const [startError, setStartError] = useState<string | null>(null);
  const [advanced, setAdvanced] = useState(false);
  const [groupFilter, setGroupFilter] = useState<string | null>(null);

  // Accounts arrive after the page: pick a creator (and every other account as a bot) once they do.
  useEffect(() => {
    if (valid.length && !valid.some((a) => a.id === d.creator)) {
      const first = valid[0];
      set({ creator: first.id, verified: null, games: null, accounts: d.accounts.length ? d.accounts : valid.filter((a) => a.id !== first.id).map((a) => a.id) });
    }
  }, [valid.map((a) => a.id).join(",")]); // eslint-disable-line react-hooks/exhaustive-deps
  const creator = accounts.find((a) => a.id === d.creator);
  const pool = valid.filter((a) => a.id !== d.creator && a.user_id !== creator?.user_id);
  const picked = d.accounts.filter((id) => pool.some((a) => a.id === id));
  const maxBots = Math.max(1, Math.min(caps.max_bots, picked.length || 1));
  const bots = Math.min(d.bots, maxBots);
  const groups = [...new Set(pool.map((a) => a.group).filter(Boolean))];
  const shown = groupFilter ? pool.filter((a) => a.group === groupFilter) : pool;
  const grant = d.verified?.ok ? d.verified.grant : null;
  const ramp: Ramp = d.ramp === "all" ? { kind: "all" } : d.ramp === "linear" ? { kind: "linear", seconds: d.rampSeconds } : { kind: "steps", every_seconds: d.stepEvery, add: d.stepAdd };
  const behaviour: Behaviour = d.kind === "wander" ? { kind: "wander", radius: d.radius, jump_chance: d.jump }
    : d.kind === "chatty" ? { kind: "chatty", every_seconds: d.chatEvery, wander: d.chatWander }
    : d.kind === "stress" ? { kind: "stress", remotes: d.remotes, per_second: d.rate }
    : d.kind === "custom" ? { kind: "custom", source: d.source } : { kind: "idle" };
  const full = fullAt(ramp, bots, d.gapS * 1000);
  const inGame = instances.filter((i) => live(i) && !i.sandbox && i.luau_ready);

  const findGames = async () => {
    if (!d.creator) return;
    setBusy("games");
    try {
      const r = await lt<{ games: EditableGame[] }>("loadtest_games", { account_id: d.creator });
      set({ games: r.games });
    } catch (e) {
      toast("error", "Couldn't list your games", errorText(e));
    } finally {
      setBusy("");
    }
  };
  const verify = async (placeId: number) => {
    if (!d.creator || !placeId) return;
    set({ placeId, verified: null });
    setBusy("verify");
    try {
      const v = await lt<Verify>("loadtest_verify", { account_id: d.creator, place_id: placeId });
      set({ verified: v });
    } catch (e) {
      set({ verified: { ok: false, message: errorText(e), checks: [] } });
    } finally {
      setBusy("");
    }
  };
  const start = async () => {
    if (!grant) return;
    const config: LtConfig = {
      place_id: grant.place_id, creator_account: d.creator, accounts: picked, bots, minutes: d.minutes, behaviour, ramp,
      server: d.server, job_id: d.jobId.trim() || null, server_clock: d.clock.trim() || null, join_gap_ms: Math.round(d.gapS * 1000),
    };
    setBusy("start");
    setStartError(null);
    try {
      await lt("loadtest_start", { config });
    } catch (e) {
      setStartError(errorText(e));
    } finally {
      setBusy("");
    }
  };
  const record = async (instance: number) => {
    setBusy("record");
    try {
      const stats = await call<NetStats>("net_stats", { instance });
      if (!stats.spy) await call("net_set", { instance, spy: true });
      await new Promise((r) => setTimeout(r, 10_000));
      const spy = await call<NetSpy>("net_spy", { instance, after: 0, limit: 2000 });
      if (!stats.spy) await call("net_set", { instance, spy: false });
      const seen = new Map<string, RemoteCall>();
      for (const c of spy.calls) {
        if (c.dir !== "out" || (c.kind !== "FireServer" && c.kind !== "InvokeServer") || seen.has(c.path)) continue;
        seen.set(c.path, { path: c.path, args: c.args.join(", ") });
      }
      const merged = [...d.remotes];
      for (const r of seen.values()) if (!merged.some((m) => m.path === r.path) && merged.length < 20) merged.push(r);
      set({ remotes: merged });
      toast(seen.size ? "ok" : "info", seen.size ? `Recorded ${seen.size} remote${seen.size === 1 ? "" : "s"}` : "No remote calls in 10 s", seen.size ? "Check the arguments before you start." : "Play a little in that client (or run a script that fires them), then record again.");
    } catch (e) {
      toast("error", "Couldn't record remotes", errorText(e));
    } finally {
      setBusy("");
    }
  };

  const problems: string[] = [];
  if (!grant) problems.push("Pick an experience Roblox confirms you can edit");
  if (!picked.length) problems.push("Pick the accounts the bots use");
  if (d.kind === "stress" && !d.remotes.some((r) => r.path.trim())) problems.push("Add at least one remote");
  if (d.kind === "custom" && !d.source.trim()) problems.push("Write the custom script");

  if (!accounts.length) {
    return (
      <div className="card" style={{ padding: 50 }}>
        <Empty icon="users" title="Add your accounts first" action={<button className="btn primary" onClick={() => go("accounts")}>add accounts</button>}>
          A load test needs your creator account (the one that can edit the game) and some alts for the bots.
        </Empty>
      </div>
    );
  }

  return (
    <div className="lt-setup">
      <div className="lt-steps">
        <section className="card lt-card">
          <StepHead n={1} title="experience" sub="Roblox checks that the creator account can edit it. That account never plays." />
          <div className="lt-row-wrap">
            <label className="field lt-grow">
              <span>creator account</span>
              <select className="select" value={d.creator} onChange={(e) => set({ creator: e.target.value, verified: null, games: null, accounts: d.accounts.filter((id) => id !== e.target.value) })}>
                {valid.map((a) => <option key={a.id} value={a.id}>{accLabel(a)} · @{a.name}</option>)}
              </select>
            </label>
            <button className="btn" disabled={!d.creator || busy === "games"} onClick={findGames}>
              {busy === "games" ? "looking…" : "find my games"}
            </button>
          </div>
          {d.games && (
            d.games.length === 0 ? (
              <div className="lt-note">Roblox lists no experiences this account or its groups let it manage. A Team Create collaborator can still enter the place ID below.</div>
            ) : (
              <div className="lt-games">
                {d.games.map((g) => (
                  <button key={g.universe_id} className={`lt-game ${d.placeId === g.place_id ? "on" : ""}`} onClick={() => { set({ placeText: String(g.place_id) }); void verify(g.place_id); }}>
                    {g.icon ? <img src={g.icon} alt="" /> : <span className="lt-game-icon"><Icon name="play" size={14} /></span>}
                    <span className="lt-game-text">
                      <b className="ellipsis">{g.name}</b>
                      <small className="faint">{g.creator_type === "Group" ? g.creator_name : "yours"} · {g.role}{g.private ? " · private" : ""}</small>
                    </span>
                  </button>
                ))}
              </div>
            )
          )}
          <form className="lt-row-wrap" onSubmit={(e) => { e.preventDefault(); const id = Number(d.placeText.replace(/\D/g, "")); if (id) void verify(id); }}>
            <label className="field lt-grow">
              <span>or a place ID</span>
              <input className="input mono" inputMode="numeric" placeholder="e.g. 126163313347522" value={d.placeText} onChange={(e) => set({ placeText: e.target.value })} />
            </label>
            <button className="btn" type="submit" disabled={!d.placeText.trim() || busy === "verify"}>{busy === "verify" ? "checking…" : "check"}</button>
          </form>
          {busy === "verify" && <div className="lt-verify"><MatrixPill pattern="shield" label="Asking Roblox" /></div>}
          {d.verified && busy !== "verify" && <VerifyBox v={d.verified} />}
        </section>

        <section className="card lt-card">
          <StepHead n={2} title="bots" sub="Your own alts, one session each. If one fails to join, the next account takes its place." />
          <div className="lt-acc-head">
            <span className="muted">{picked.length} of {pool.length} accounts picked</span>
            <div className="row" style={{ gap: 6, flexWrap: "wrap" }}>
              {groups.length > 0 && (
                <>
                  <button className={`chip ${groupFilter == null ? "on" : ""}`} onClick={() => setGroupFilter(null)}>every group</button>
                  {groups.map((g) => <button key={g} className={`chip ${groupFilter === g ? "on" : ""}`} onClick={() => setGroupFilter(g)}>{g}</button>)}
                </>
              )}
              <button className="btn sm ghost" onClick={() => set({ accounts: [...new Set([...picked, ...shown.map((a) => a.id)])] })}>all</button>
              <button className="btn sm ghost" onClick={() => set({ accounts: picked.filter((id) => !shown.some((a) => a.id === id)) })}>none</button>
            </div>
          </div>
          <div className="lt-accs">
            {shown.length === 0 && <div className="faint" style={{ padding: 8 }}>No other signed-in accounts. Add alts on the accounts page.</div>}
            {shown.map((a) => {
              const on = picked.includes(a.id);
              return (
                <button key={a.id} className={`chip lt-acc ${on ? "on" : ""}`} onClick={() => set({ accounts: on ? picked.filter((x) => x !== a.id) : [...picked, a.id] })}>
                  {on && <Icon name="check" size={12} />} {accLabel(a)}
                </button>
              );
            })}
          </div>
          <div className="lt-sliders">
            <Slider label="bots" value={bots} min={1} max={maxBots} onChange={(v) => set({ bots: v })} show={`${bots}`} />
            <Slider label="duration" value={d.minutes} min={1} max={caps.max_minutes} onChange={(v) => set({ minutes: v })} show={`${d.minutes} min`} />
            <Slider label="one join every" value={d.gapS} min={Math.max(1.5, caps.min_join_gap_ms / 1000)} max={10} step={0.5} onChange={(v) => set({ gapS: v })} show={`${d.gapS} s`} />
          </div>
          {caps.note && <div className="lt-note"><Icon name="shield" size={13} /> {caps.note}</div>}
          <div className="lt-row-wrap" style={{ alignItems: "center" }}>
            <span className="label">servers</span>
            <Segmented<"same" | "any"> value={d.server} onChange={(v) => set({ server: v })} options={[{ value: "same", label: "pack one server" }, { value: "any", label: "wherever Roblox puts them" }]} />
          </div>
        </section>

        <section className="card lt-card">
          <StepHead n={3} title="behaviour" sub={BEHAVIOURS.find((b) => b.kind === d.kind)?.hint ?? ""} />
          <div className="lt-seg-scroll">
            <Segmented<BehaviourKind> value={d.kind} onChange={(v) => set({ kind: v })} options={BEHAVIOURS.map((b) => ({ value: b.kind, label: b.label }))} />
          </div>
          {d.kind === "wander" && (
            <div className="lt-sliders">
              <Slider label="radius" value={d.radius} min={10} max={200} step={5} onChange={(v) => set({ radius: v })} show={`${d.radius} studs`} />
              <Slider label="jumps" value={d.jump} min={0} max={1} step={0.05} onChange={(v) => set({ jump: v })} show={`${Math.round(d.jump * 100)}%`} />
            </div>
          )}
          {d.kind === "chatty" && (
            <>
              <div className="lt-sliders">
                <Slider label="every" value={d.chatEvery} min={15} max={300} step={5} onChange={(v) => set({ chatEvery: v })} show={`~${d.chatEvery} s`} />
              </div>
              <label className="lt-switch"><Switch on={d.chatWander} onChange={(v) => set({ chatWander: v })} /> <span>also walk around</span></label>
              <div className="lt-note">Lines come from a fixed list of short, harmless ones (“hi”, “gg”, “nice game”, “where do i go”…). Your game's chat filter still applies.</div>
            </>
          )}
          {d.kind === "stress" && (
            <>
              <div className="lt-remotes">
                {d.remotes.length === 0 && <div className="faint">No remotes yet. Record them from a client that's playing your game, or add their paths.</div>}
                {d.remotes.map((r, i) => (
                  <div key={i} className="lt-remote">
                    <input className="input mono" placeholder="ReplicatedStorage.Remotes.Buy" value={r.path} onChange={(e) => set({ remotes: d.remotes.map((x, j) => (j === i ? { ...x, path: e.target.value } : x)) })} />
                    <input className="input mono" placeholder={'arguments, as Luau: 1, "Sword"'} value={r.args} onChange={(e) => set({ remotes: d.remotes.map((x, j) => (j === i ? { ...x, args: e.target.value } : x)) })} />
                    <button className="iconbtn" title="Remove" onClick={() => set({ remotes: d.remotes.filter((_, j) => j !== i) })}><Icon name="x" size={14} /></button>
                  </div>
                ))}
              </div>
              <div className="lt-row-wrap" style={{ alignItems: "center" }}>
                <button className="btn sm" disabled={d.remotes.length >= 20} onClick={() => set({ remotes: [...d.remotes, { path: "", args: "" }] })}><Icon name="plus" size={13} /> remote</button>
                {inGame.length > 0 && (
                  <select className="select lt-record" value="" disabled={busy === "record"} onChange={(e) => e.target.value && void record(Number(e.target.value))}>
                    <option value="">{busy === "record" ? "recording for 10 s…" : "record from a client…"}</option>
                    {inGame.map((i) => <option key={i.id} value={i.id}>{i.display_name ?? i.label} · {i.game_name ?? `place ${i.place_id}`}</option>)}
                  </select>
                )}
              </div>
              <div className="lt-sliders">
                <Slider label="calls per bot" value={d.rate} min={0.1} max={10} step={0.1} onChange={(v) => set({ rate: Math.round(v * 10) / 10 })} show={`${d.rate}/s`} />
              </div>
              <div className="lt-note">{bots} bots × {d.rate}/s = about {compact(Math.round(bots * d.rate * 10) / 10)} calls a second to your server. RemoteFunctions wait for replies (at most 4 at once per bot), and their reply time is charted.</div>
            </>
          )}
          {d.kind === "custom" && (
            <textarea className="textarea mono lt-source" spellCheck={false} value={d.source} onChange={(e) => set({ source: e.target.value })} />
          )}
        </section>

        <section className="card lt-card">
          <StepHead n={4} title="ramp-up" sub="How fast the bots arrive. Joins never come faster than one every 1.5 s." />
          <Segmented<Ramp["kind"]> value={d.ramp} onChange={(v) => set({ ramp: v })} options={[{ value: "linear", label: "steady" }, { value: "steps", label: "in steps" }, { value: "all", label: "all at once" }]} />
          <div className="lt-sliders">
            {d.ramp === "linear" && <Slider label="over" value={d.rampSeconds} min={10} max={Math.min(600, d.minutes * 60)} step={10} onChange={(v) => set({ rampSeconds: v })} show={`${d.rampSeconds} s`} />}
            {d.ramp === "steps" && (
              <>
                <Slider label="add" value={Math.min(d.stepAdd, bots)} min={1} max={Math.max(1, bots)} onChange={(v) => set({ stepAdd: v })} show={`${Math.min(d.stepAdd, bots)} bots`} />
                <Slider label="every" value={d.stepEvery} min={10} max={300} step={10} onChange={(v) => set({ stepEvery: v })} show={`${d.stepEvery} s`} />
              </>
            )}
          </div>
          <RampPreview ramp={ramp} bots={bots} gapS={d.gapS} minutes={d.minutes} />
          <button className="link-btn lt-adv" onClick={() => setAdvanced(!advanced)}>{advanced ? "hide" : "show"} advanced</button>
          {advanced && (
            <div className="lt-adv-body">
              <label className="field">
                <span>server clock (optional): a value your server updates, like ReplicatedStorage.ServerTick or Workspace@Tick</span>
                <input className="input mono" value={d.clock} placeholder="ReplicatedStorage.ServerTick" onChange={(e) => set({ clock: e.target.value })} />
              </label>
              <div className="faint lt-small">Roblox doesn't send clients the server's frame rate. If your game replicates its own tick, Rove charts how often it arrives: the server's real rate under load.</div>
              <label className="field">
                <span>server ID (optional): every bot joins this server</span>
                <input className="input mono" value={d.jobId} placeholder="8-4-4-4-12" onChange={(e) => set({ jobId: e.target.value })} />
              </label>
            </div>
          )}
        </section>
      </div>

      <aside className="lt-side">
        <div className="card lt-card lt-summary">
          <span className="label">the test</span>
          {grant ? (
            <div className="lt-sum-game">
              <b>{grant.name}</b>
              <small className="faint">place {grant.place_id} · {grant.role_text}</small>
            </div>
          ) : (
            <div className="faint">No experience picked yet.</div>
          )}
          <ul className="lt-sum">
            <li><b>{bots}</b> bot{bots === 1 ? "" : "s"} for <b>{d.minutes}</b> min, {BEHAVIOURS.find((b) => b.kind === d.kind)?.label}</li>
            <li>all in by about <b>{fmtClock(full)}</b>, one join every {d.gapS} s</li>
            <li>{d.server === "same" ? "packed into one server" : "wherever Roblox puts them"}</li>
            <li>bots: {picked.length ? `${picked.length} account${picked.length === 1 ? "" : "s"}, used in turn` : "none picked"}</li>
          </ul>
          {startError && <div className="lt-refuse small">{startError}</div>}
          {problems.length > 0 && <div className="faint lt-small">{problems[0]}.</div>}
          <button className="btn primary lg lt-start" disabled={problems.length > 0 || busy === "start"} onClick={start}>
            {busy === "start" ? "starting…" : <><Icon name="bolt" size={15} /> start load test</>}
          </button>
          <div className="lt-fine">Bots join only games Roblox says your account can edit, never with the creator account, at most {caps.max_bots} bots and {caps.max_minutes} minutes.{inWeb && !inApp ? " Bots count toward your clients here." : ""}</div>
        </div>
        {reports.length > 0 && (
          <div className="card lt-card">
            <span className="label">recent reports</span>
            <div className="lt-reports">
              {reports.map((r) => (
                <button key={r.id} className="lt-report-item" onClick={() => void lt<Report>("loadtest_report", { id: r.id }).then(openReport).catch((e) => toast("error", "Couldn't open the report", errorText(e)))}>
                  <span className={`lt-verdict-dot ${r.verdict}`} />
                  <span className="lt-grow" style={{ minWidth: 0 }}>
                    <b className="ellipsis" style={{ display: "block" }}>{r.game.name}</b>
                    <small className="faint">{r.joined}/{r.bots} bots · {r.behaviour} · {ago(r.started_at)}</small>
                  </span>
                  <Icon name="external" size={13} />
                </button>
              ))}
            </div>
          </div>
        )}
      </aside>
    </div>
  );
}

function StepHead({ n, title, sub }: { n: number; title: string; sub: string }) {
  return (
    <div className="lt-step-head">
      <span className="lt-step-n mono">{n}</span>
      <div>
        <h3>{title}</h3>
        <div className="faint lt-small">{sub}</div>
      </div>
    </div>
  );
}

function Slider({ label, value, min, max, step = 1, onChange, show }: { label: string; value: number; min: number; max: number; step?: number; onChange: (v: number) => void; show: string }) {
  return (
    <label className="lt-slider">
      <span className="lt-slider-top"><span className="muted">{label}</span><b className="num">{show}</b></span>
      <Range value={Math.min(max, Math.max(min, value))} min={min} max={Math.max(max, min + step)} step={step} onChange={onChange} />
    </label>
  );
}

function VerifyBox({ v }: { v: Verify }) {
  return (
    <div className={`lt-verify-box ${v.ok ? "ok" : "no"}`}>
      <div className="lt-verify-top">
        <Icon name={v.ok ? "shield" : "lock"} size={15} />
        <b>{v.ok ? `Roblox confirmed: ${v.grant.role_text.toLowerCase()}` : "Not allowed"}</b>
      </div>
      {!v.ok && <p>{v.message}</p>}
      {v.ok && <p className="muted">{v.grant.name} · place {v.grant.place_id}{v.grant.private ? " · private: only accounts with access can join" : ""}</p>}
      {(v.ok ? v.grant.checks : v.checks).length > 0 && (
        <ul className="lt-checks">
          {(v.ok ? v.grant.checks : v.checks).map((c, i) => (
            <li key={i} className={c.ok ? "ok" : "no"}><Icon name={c.ok ? "check" : "x"} size={11} /> {c.label}</li>
          ))}
        </ul>
      )}
    </div>
  );
}

function RampPreview({ ramp, bots, gapS, minutes }: { ramp: Ramp; bots: number; gapS: number; minutes: number }) {
  const end = Math.min(minutes * 60, Math.max(30, fullAt(ramp, bots, gapS * 1000) * 1.4));
  const points: [number, number][] = [];
  for (let i = 0; i <= 60; i++) {
    const t = (end * i) / 60;
    points.push([t, Math.min(rampAt(ramp, bots, t), Math.floor(t / gapS) + 1)]);
  }
  return (
    <div className="lt-ramp">
      <LoadChart height={110} series={[{ label: "bots wanted", color: "var(--accent)", points }]} xMax={end} />
    </div>
  );
}

// ---------- the live dashboard ----------

const STATE_TEXT: Record<BotState, string> = { joining: "joining", connected: "in game", failed: "failed", ended: "left", left: "done" };

function Dashboard({ run, timeline }: { run: RunStatus; timeline: Sample[] }) {
  const toast = useStore((s) => s.toast);
  const [stopping, setStopping] = useState(false);
  const [tab, setTab] = useState<"bots" | "remotes" | "errors" | "events">("bots");
  const last = timeline[timeline.length - 1];
  const remaining = Math.max(0, run.duration_ms - run.elapsed_ms);
  const pct = Math.min(100, (run.elapsed_ms / run.duration_ms) * 100);
  const stop = async () => {
    setStopping(true);
    try {
      await lt("loadtest_stop");
    } catch (e) {
      toast("error", "Couldn't stop the test", errorText(e));
      setStopping(false);
    }
  };
  const pings = run.bots.filter((b) => b.state === "connected" && b.ping_ms != null).map((b) => b.ping_ms!);
  const pingNow = pings.length ? pings.reduce((a, b) => a + b, 0) / pings.length : null;
  return (
    <div className="lt-dash">
      <div className="card lt-card lt-live-head">
        <div className="lt-live-title">
          <MatrixPill pattern={run.phase === "stopping" ? "off" : "people"} tone={run.phase === "stopping" ? "dim" : "accent"} label={run.phase === "stopping" ? "stopping" : run.phase === "starting" ? "starting" : "running"} />
          <div style={{ minWidth: 0 }}>
            <b className="ellipsis lt-game-name">{run.game.name}</b>
            <small className="faint">place {run.game.place_id} · {run.config.behaviour.kind} · {run.config.server === "same" ? "one server" : "any server"}{run.server_job ? ` · server ${shortJob(run.server_job)}` : ""}</small>
          </div>
        </div>
        <div className="lt-progress">
          <div className="lt-progress-bar"><i style={{ width: `${pct}%` }} /></div>
          <span className="mono faint">{fmtClock(run.elapsed_ms / 1000)} / {fmtClock(run.duration_ms / 1000)} · {fmtClock(remaining / 1000)} left</span>
        </div>
        <button className="btn danger" disabled={stopping || run.phase === "stopping"} onClick={stop}><Icon name="stop" size={13} /> {stopping || run.phase === "stopping" ? "stopping…" : "stop"}</button>
      </div>

      <div className="lt-reads">
        <Read label="bots in game" value={`${run.counts.connected}`} sub={`of ${run.config.bots} · target ${run.target}`} tone="accent" />
        <Read label="joining" value={`${run.counts.joining}`} sub={`${run.counts.launched} launched`} />
        <Read label="failed" value={`${run.counts.failed}`} sub={run.failures[0] ? run.failures[0].label : "none"} tone={run.counts.failed ? "bad" : undefined} />
        <Read label="players" value={num(last?.players)} sub={last?.servers ? `${last.servers} server${last.servers === 1 ? "" : "s"}` : "—"} />
        <Read label="ping" value={pingNow != null ? `${Math.round(pingNow)}` : "—"} unit="ms" sub={last?.ping_p95 != null ? `p95 ${Math.round(last.ping_p95)} ms` : ""} />
        <Read label="packets" value={last?.in_pps != null ? compact(last.in_pps) : "—"} unit="/s in" sub={last?.out_pps != null ? `${compact(last.out_pps)}/s out` : ""} />
        <Read label="remote calls" value={last?.remotes_out != null ? num(last.remotes_out, 1) : num(last?.fired, 1)} unit="/s out" sub={last?.remotes_in != null ? `${num(last.remotes_in, 1)}/s in` : ""} />
        <Read label="errors" value={`${run.errors.filter((e) => e.level === "error").reduce((n, e) => n + e.count, 0)}`} sub={`${run.errors.length} kinds`} tone={run.errors.some((e) => e.level === "error") ? "bad" : undefined} />
      </div>

      <Charts timeline={timeline} xMax={run.duration_ms / 1000} target={run} />
      <ServerSignals timeline={timeline} totals={run.totals} />

      <div className="card lt-card lt-tabs-card">
        <div className="lt-tabs">
          <Segmented<typeof tab> value={tab} onChange={setTab} options={[
            { value: "bots", label: `bots ${run.bots.length}` },
            { value: "remotes", label: `remotes ${run.remotes.length}` },
            { value: "errors", label: `errors ${run.errors.length}` },
            { value: "events", label: "events" },
          ]} />
        </div>
        {tab === "bots" && <BotTable bots={run.bots} />}
        {tab === "remotes" && <RemoteTable remotes={run.remotes} />}
        {tab === "errors" && <ErrorList errors={run.errors} failures={run.failures} />}
        {tab === "events" && <EventList events={run.events} />}
      </div>
      {run.notes.length > 0 && <div className="lt-notes">{run.notes.map((n) => <div key={n}><Icon name="dot" size={10} /> {n}</div>)}</div>}
    </div>
  );
}

function Read({ label, value, unit, sub, tone }: { label: string; value: string; unit?: string; sub?: string; tone?: "accent" | "bad" }) {
  return (
    <div className={`card lt-read ${tone ?? ""}`}>
      <span className="label">{label}</span>
      <b className="num">{value}{unit && <small>{unit}</small>}</b>
      {sub && <small className="faint ellipsis">{sub}</small>}
    </div>
  );
}

const series = (timeline: Sample[], key: keyof Sample, label: string, color: string, dashed?: boolean): LineSeries => ({
  label, color, dashed, points: timeline.map((s) => [s.t, (s[key] as number | null) ?? null]),
});

function Charts({ timeline, xMax, target }: { timeline: Sample[]; xMax: number; target?: RunStatus }) {
  const ramp = target ? (() => {
    const r = target.config.ramp;
    const gap = (target.config.join_gap_ms ?? 2500) / 1000;
    const points: [number, number][] = [];
    for (let i = 0; i <= 80; i++) {
      const t = (xMax * i) / 80;
      points.push([t, Math.min(rampAt(r, target.config.bots, t), Math.floor(t / gap) + 1)]);
    }
    return { label: "target", color: "#6f6c66", points } as LineSeries;
  })() : undefined;
  const hasNet = timeline.some((s) => s.in_pps != null);
  const hasRemotes = timeline.some((s) => s.remotes_out != null || s.fired > 0);
  const anyIn = timeline.some((s) => s.connected > 0);
  const noNet = anyIn ? "This Rove worker has no network inspector." : "No bot is in the game yet.";
  return (
    <div className="lt-charts">
      <ChartCard title="bots and players" legend={[["bots in game", "var(--accent)"], ["players", "var(--teal)"], ...(ramp ? [["target", "#6f6c66"] as [string, string]] : [])]}>
        <LoadChart xMax={xMax} step={ramp} series={[series(timeline, "connected", "bots in game", "#ff9d2e"), series(timeline, "players", "players", "#7fd6c8")]} />
      </ChartCard>
      <ChartCard title="ping" legend={[["average", "var(--accent)"], ["95th percentile", "var(--red)"]]}>
        <LoadChart xMax={xMax} unit=" ms" series={[series(timeline, "ping_avg", "average", "#ff9d2e"), series(timeline, "ping_p95", "95th percentile", "#ff5f52")]} />
      </ChartCard>
      <ChartCard title="packets a second" legend={[["in", "var(--teal)"], ["out", "var(--accent)"]]} empty={!hasNet ? noNet : undefined}>
        <LoadChart xMax={xMax} series={[series(timeline, "in_pps", "in", "#7fd6c8"), series(timeline, "out_pps", "out", "#ff9d2e")]} />
      </ChartCard>
      <ChartCard title="remote calls a second" legend={[["out", "var(--accent)"], ["in", "var(--teal)"], ["fired by bots", "var(--amber)"]]} empty={!hasRemotes && !hasNet ? (anyIn ? "No remote traffic measured yet." : "No bot is in the game yet.") : undefined}>
        <LoadChart xMax={xMax} series={[series(timeline, "remotes_out", "out", "#ff9d2e"), series(timeline, "remotes_in", "in", "#7fd6c8"), series(timeline, "fired", "fired by bots", "#ffc24a", true)]} />
      </ChartCard>
    </div>
  );
}

function ChartCard({ title, legend, children, empty }: { title: string; legend: [string, string][]; children: React.ReactNode; empty?: string }) {
  return (
    <div className="card lt-card lt-chart-card">
      <div className="lt-chart-head">
        <span className="label">{title}</span>
        <div className="legend">{legend.map(([l, c]) => <span key={l}><i style={{ background: c }} />{l}</span>)}</div>
      </div>
      {empty ? <div className="lt-chart-empty faint">{empty}</div> : children}
    </div>
  );
}

function ServerSignals({ timeline, totals }: { timeline: Sample[]; totals: { kicks: number; teleports: number; chat: number } }) {
  const last = [...timeline].reverse();
  const pick = (k: keyof Sample) => last.find((s) => s[k] != null)?.[k] as number | undefined;
  const clock = pick("clock_hz");
  const invoke = pick("invoke_ms");
  const physics = pick("physics_in");
  return (
    <div className="card lt-card lt-signals">
      <span className="label">what the bots see of the server</span>
      <div className="lt-signal-grid">
        <Signal label="server clock" value={clock != null ? `${clock} /s` : "—"} hint={clock != null ? "updates of your server's tick" : "name one under advanced to see it"} />
        <Signal label="RemoteFunction replies" value={invoke != null ? `${invoke} ms` : "—"} hint={invoke != null ? "average this window" : "only with stress remotes"} />
        <Signal label="physics updates" value={physics != null ? `${physics} /s` : "—"} hint="other players' movement, per bot" />
        <Signal label="kicks" value={`${totals.kicks}`} hint="the game ended a bot's session" bad={totals.kicks > 0} />
        <Signal label="teleports" value={`${totals.teleports}`} hint="the game moved a bot elsewhere" />
        <Signal label="chat lines" value={`${totals.chat}`} hint="sent by chatty bots" />
      </div>
    </div>
  );
}

function Signal({ label, value, hint, bad }: { label: string; value: string; hint: string; bad?: boolean }) {
  return (
    <div className="lt-signal">
      <span className="muted">{label}</span>
      <b className={`num ${bad ? "lt-bad" : ""}`}>{value}</b>
      <small className="faint">{hint}</small>
    </div>
  );
}

function BotTable({ bots }: { bots: BotRow[] }) {
  if (!bots.length) return <div className="lt-empty faint">The first bot is on its way.</div>;
  return (
    <div className="lt-table lt-bots">
      <div className="lt-thead"><span>#</span><span>account</span><span>state</span><span>ping</span><span>in /s</span><span>out /s</span><span>remotes /s</span><span>players</span><span>note</span></div>
      {bots.map((b) => (
        <div key={b.slot} className={`lt-trow s-${b.state}`}>
          <span className="mono faint">{b.slot}</span>
          <span className="ellipsis">{b.label}</span>
          <span><i className={`lt-state ${b.state}`} />{STATE_TEXT[b.state]}</span>
          <span className="num" data-k="ping">{b.ping_ms != null ? `${Math.round(b.ping_ms)} ms` : "—"}</span>
          <span className="num" data-k="in">{num(b.in_pps)}</span>
          <span className="num" data-k="out">{num(b.out_pps)}</span>
          <span className="num" data-k="remotes">{b.remotes_out != null ? num(b.remotes_out, 1) : "—"}</span>
          <span className="num" data-k="players">{num(b.players)}</span>
          <span className="ellipsis faint lt-reason" title={b.reason ?? ""}>{b.reason ?? (b.server ? `server ${shortJob(b.server)}` : "")}</span>
        </div>
      ))}
    </div>
  );
}

function RemoteTable({ remotes }: { remotes: RemoteStat[] }) {
  if (!remotes.length) return <div className="lt-empty faint">No remote calls seen yet. The remote spy runs on up to three bots.</div>;
  const max = Math.max(...remotes.map((r) => r.spied_in + r.spied_out + r.fired), 1);
  return (
    <div className="lt-table lt-remote-table">
      <div className="lt-thead"><span>remote</span><span>out</span><span>in</span><span>fired by bots</span><span>peak /s</span></div>
      {remotes.map((r) => (
        <div key={r.path} className="lt-trow">
          <span className="lt-remote-path">
            <i className="lt-bar" style={{ width: `${((r.spied_in + r.spied_out + r.fired) / max) * 100}%` }} />
            <span className="mono ellipsis">{r.path}</span>
            <small className="faint">{r.kinds.join(" · ")}{r.failed ? ` · ${r.failed} failed` : ""}</small>
          </span>
          <span className="num">{compact(r.spied_out)}</span>
          <span className="num">{compact(r.spied_in)}</span>
          <span className="num">{compact(r.fired)}</span>
          <span className="num">{num(r.peak_per_s, 1)}</span>
        </div>
      ))}
    </div>
  );
}

function ErrorList({ errors, failures }: { errors: ErrorGroup[]; failures: Failure[] }) {
  return (
    <div className="lt-errors">
      {failures.length > 0 && (
        <div className="lt-fails">
          {failures.map((f) => (
            <span key={f.code} className="lt-fail"><b className="num">{f.count}</b> {f.label}</span>
          ))}
        </div>
      )}
      {errors.length === 0 ? (
        <div className="lt-empty faint">The bots' consoles have printed no errors.</div>
      ) : errors.map((e, i) => (
        <div key={i} className={`lt-err ${e.level}`}>
          <span className="lt-err-n num">{e.count}×</span>
          <span className="mono lt-err-text selectable">{e.text}</span>
          <small className="faint">{e.bots.length} bot{e.bots.length === 1 ? "" : "s"} · first at {fmtClock(e.first_s)}</small>
        </div>
      ))}
    </div>
  );
}

function EventList({ events }: { events: LtEvent[] }) {
  if (!events.length) return <div className="lt-empty faint">Nothing yet.</div>;
  return (
    <div className="lt-events">
      {events.map((e, i) => (
        <div key={i} className={`lt-event ${e.kind}`}>
          <span className="mono faint">{fmtClock(e.t)}</span>
          <span>{e.text}</span>
        </div>
      ))}
    </div>
  );
}

// ---------- the report ----------

function ReportView({ report: r, shared }: { report: Report; shared?: boolean }) {
  const toast = useStore((s) => s.toast);
  const [tab, setTab] = useState<"bots" | "remotes" | "errors" | "events">("errors");
  const p = r.peaks;
  const mins = (r.ended_at - r.started_at) / 60000;
  const copyLink = async () => {
    try {
      const link = await shareLink(r);
      await navigator.clipboard.writeText(link);
      toast("ok", "Link copied", "The report is inside the link itself; it isn't stored on a server.");
    } catch (e) {
      toast("error", "Couldn't make a link", errorText(e));
    }
  };
  const printable = () => {
    const html = printablePage(r);
    const w = window.open("", "_blank");
    if (w) {
      w.document.write(html);
      w.document.close();
      setTimeout(() => w.print(), 400);
    } else {
      download(reportName(r, "html"), html, "text/html");
    }
  };
  const xMax = Math.max(10, ...r.timeline.map((s) => s.t));
  return (
    <div className="lt-report">
      <div className={`card lt-card lt-verdict ${r.verdict}`}>
        <div className="lt-verdict-top">
          <MatrixPill pattern={r.verdict === "held" ? "joined" : r.verdict === "failed" ? "error" : "server"} tone={r.verdict === "held" ? "ok" : r.verdict === "failed" ? "bad" : "warn"} label={VERDICT_TEXT[r.verdict] ?? r.verdict} />
          <div className="lt-report-actions">
            <button className="btn sm" onClick={copyLink}><Icon name="link" size={13} /> copy link</button>
            <button className="btn sm" onClick={() => download(reportName(r, "json"), JSON.stringify(r, null, 2), "application/json")}><Icon name="file" size={13} /> JSON</button>
            <button className="btn sm" onClick={printable}><Icon name="external" size={13} /> printable</button>
          </div>
        </div>
        <h2 className="lt-report-title">{r.game.name}</h2>
        <div className="faint lt-small">place {r.game.place_id} · {new Date(r.started_at).toLocaleString()} · {mins.toFixed(1)} min · {r.config.bots} bots, {r.config.behaviour.kind}{shared ? " · opened from a link" : ""}</div>
        <ul className="lt-summary-lines">{r.summary.map((l, i) => <li key={i}>{l}</li>)}</ul>
      </div>
      <div className="lt-reads">
        <Read label="bots in at once" value={num(p.connected)} sub={`${r.counts.ever_connected} of ${r.config.bots} joined`} tone="accent" />
        <Read label="players seen" value={num(p.players)} sub={p.players_at != null ? `at ${fmtClock(p.players_at)}` : ""} />
        <Read label="ping p95, worst" value={num(p.ping_p95)} unit="ms" sub={p.ping_p95_at != null ? `at ${fmtClock(p.ping_p95_at)}` : ""} />
        <Read label="joins failed" value={`${r.counts.failed}`} sub={r.failures[0]?.label ?? "none"} tone={r.counts.failed ? "bad" : undefined} />
        <Read label="packets in, peak" value={p.in_pps != null ? compact(p.in_pps) : "—"} unit="/s" sub={p.out_pps != null ? `${compact(p.out_pps)}/s out` : ""} />
        <Read label="remote calls, peak" value={num(p.remotes_out ?? p.fired, 1)} unit="/s" sub={p.invoke_ms != null ? `replies up to ${num(p.invoke_ms)} ms` : ""} />
        <Read label="kicks" value={`${r.totals.kicks}`} sub={`${r.totals.teleports} teleports`} tone={r.totals.kicks ? "bad" : undefined} />
        <Read label="errors" value={`${r.totals.errors ?? 0}`} sub={`${r.errors.length} kinds`} tone={(r.totals.errors ?? 0) > 0 ? "bad" : undefined} />
      </div>
      <Charts timeline={r.timeline} xMax={xMax} />
      <div className="card lt-card lt-tabs-card">
        <div className="lt-tabs">
          <Segmented<typeof tab> value={tab} onChange={setTab} options={[
            { value: "errors", label: `failures and errors` },
            { value: "remotes", label: `top remotes` },
            { value: "events", label: "timeline" },
            { value: "bots", label: `bots ${r.bots.length}` },
          ]} />
        </div>
        {tab === "bots" && <BotTable bots={r.bots} />}
        {tab === "remotes" && <RemoteTable remotes={r.remotes} />}
        {tab === "errors" && <ErrorList errors={r.errors} failures={r.failures} />}
        {tab === "events" && <EventList events={[...r.events].reverse()} />}
      </div>
      <div className="card lt-card lt-allowed">
        <span className="label">who was allowed</span>
        <p className="muted">{r.game.verified_as}: {r.game.role_text}. Roblox confirmed this before any bot joined.</p>
        <ul className="lt-checks">{r.game.checks.map((c, i) => <li key={i} className={c.ok ? "ok" : "no"}><Icon name={c.ok ? "check" : "x"} size={11} /> {c.label}</li>)}</ul>
        {r.config.excluded.length > 0 && <p className="faint lt-small">Left out: {r.config.excluded.join("; ")}</p>}
        {r.notes.map((n) => <p key={n} className="faint lt-small">{n}</p>)}
      </div>
    </div>
  );
}

