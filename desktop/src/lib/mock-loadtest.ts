// Design preview of load tests (plain browser only): editable games, the
// ownership refusal, and a run that plays out ten times faster than real.
import type { Account } from "./types";
import type { BotRow, Caps, EditableGame, ErrorGroup, Grant, LtConfig, LtEvent, Report, RemoteStat, RunStatus, Sample } from "./loadtest";

const SPEED = 10;
const caps: Caps = { max_bots: 100, max_minutes: 30, min_join_gap_ms: 1500, note: null };
const GAMES: EditableGame[] = [
  { universe_id: 10774313622, place_id: 126163313347522, name: "Tower Rush", creator_type: "User", creator_name: "orbitfox", role: "owner", private: false, updated: "2026-12-04T18:20:00Z", icon: null },
  { universe_id: 10764394835, place_id: 75490614161601, name: "Tower Rush (staging)", creator_type: "User", creator_name: "orbitfox", role: "owner", private: true, updated: "2026-12-05T09:02:00Z", icon: null },
  { universe_id: 9811230051, place_id: 95120334871002, name: "Obby Factory", creator_type: "Group", creator_name: "Lantern Studio", role: "group", private: false, updated: "2026-11-28T12:40:00Z", icon: null },
];

function grantFor(g: EditableGame, user: string): Grant {
  return {
    place_id: g.place_id, universe_id: g.universe_id, root_place_id: g.place_id, name: g.name, creator_type: g.creator_type, creator_id: 1,
    creator_name: g.creator_name, role: g.role, role_text: g.role === "group" ? `You manage ${g.creator_name}'s experiences` : "You made this experience",
    user_id: 1000000, user_name: user, private: g.private, checked_at: Date.now(),
    checks: [
      { label: `Signed in as ${user} (user 1000000)`, ok: true },
      { label: `Place ${g.place_id} belongs to experience ${g.universe_id}`, ok: true },
      { label: `“${g.name}” was made by ${g.creator_type === "Group" ? `the group ${g.creator_name}` : g.creator_name}`, ok: true },
      { label: "Roblox: may manage yes", ok: true },
      { label: "Roblox: may edit in Team Create yes", ok: true },
    ],
  };
}

interface Sim {
  status: RunStatus;
  cfg: LtConfig;
  t0: number;
  labels: string[];
  stopped: boolean;
}
let sim: Sim | null = null;
const reports: Report[] = [];

const rand = (seed: number) => {
  const x = Math.sin(seed * 12.9898) * 43758.5453;
  return x - Math.floor(x);
};

function rampT(s: Sim, n: number): number {
  // When the ramp first wants n bots (seconds).
  const r = s.cfg.ramp, bots = s.cfg.bots;
  if (r.kind === "all") return 0;
  if (r.kind === "linear") return n <= 1 ? 0 : ((n - 1) * r.seconds) / bots;
  return Math.floor((n - 1) / r.add) * r.every_seconds;
}

/** Run-time model: bot k launches when the ramp and the join rate allow; bot 4 hits a captcha and is replaced. */
function launchT(s: Sim, k: number): number {
  const gap = (s.cfg.join_gap_ms ?? 2500) / 1000;
  return Math.max((k - 1) * gap, rampT(s, k > 4 ? k - 1 : k));
}
const joinT = (s: Sim, k: number) => launchT(s, k) + 7 + rand(k) * 5;
const inGameAt = (s: Sim, tt: number) => {
  let c = 0;
  for (let k = 1; k <= s.cfg.bots + 1; k++) if (k !== 4 && joinT(s, k) <= tt) c++;
  return c;
};

function step(s: Sim) {
  const st = s.status;
  if (st.phase === "done") return;
  const now = Date.now();
  const elapsed = Math.min((now - s.t0) * SPEED, st.duration_ms);
  st.elapsed_ms = elapsed;
  const t = elapsed / 1000;
  st.target = Math.min(s.cfg.bots, 1 + [...Array(s.cfg.bots).keys()].filter((i) => rampT(s, i + 1) <= t && i > 0).length);
  const ms = (rt: number) => s.t0 + (rt * 1000) / SPEED;
  for (let k = st.bots.length + 1; k <= s.cfg.bots + 1 && launchT(s, k) <= t; k++) {
    st.bots.push({
      slot: k, account: `acc${k}`, label: s.labels[(k - 1) % s.labels.length], client: 40 + k, state: "joining", launched_at: ms(launchT(s, k)), connected_at: null, ended_at: null,
      reason: null, code: null, server: null, ping_ms: null, ping_avg: null, ping_max: null, in_pps: null, out_pps: null, in_kbps: null, out_kbps: null,
      remotes_out: null, remotes_in: null, in_packets: null, out_packets: null, players: null, fired: 0, fired_failed: 0, chat: 0, sampled: k <= 3, script: false,
    });
  }
  const live = inGameAt(s, t);
  for (const b of st.bots) {
    const k = b.slot;
    if (b.state === "joining" && k === 4 && t >= launchT(s, 4) + 9) {
      b.state = "failed"; b.code = "captcha"; b.reason = "Join failed: account_challenge_required"; b.ended_at = ms(launchT(s, 4) + 9);
      st.events.unshift({ t: Math.round(launchT(s, 4) + 9), kind: "failed", bot: 4, text: "Bot 4 couldn't join: Join failed: account_challenge_required" });
    } else if (b.state === "joining" && k !== 4 && t >= joinT(s, k)) {
      b.state = "connected"; b.connected_at = ms(joinT(s, k)); b.server = "8f2c61d0-4e7a-4b51-9d3e-1c5aa7e0b2f4"; b.script = true;
      st.events.unshift({ t: Math.round(joinT(s, k)), kind: "joined", bot: k, text: `Bot ${k} joined in ${(joinT(s, k) - launchT(s, k)).toFixed(1)} s` });
    }
    if (b.state === "connected") {
      const load = live / Math.max(1, s.cfg.bots);
      const tt = Math.floor(t / 5);
      b.ping_ms = Math.round((58 + load * load * 140 + rand(b.slot + tt) * 18) * 10) / 10;
      b.ping_avg = Math.round((b.ping_ms * 0.85) * 10) / 10;
      b.ping_max = Math.max(b.ping_max ?? 0, b.ping_ms);
      b.in_pps = Math.round((38 + live * 2.6 + rand(b.slot * 3 + tt) * 6) * 10) / 10;
      b.out_pps = Math.round((21 + rand(b.slot * 5 + tt) * 4) * 10) / 10;
      b.in_kbps = Math.round(b.in_pps * 3.1 * 10) / 10;
      b.out_kbps = Math.round(b.out_pps * 0.9 * 10) / 10;
      b.remotes_out = s.cfg.behaviour.kind === "stress" ? s.cfg.behaviour.per_second : 0.2;
      b.remotes_in = Math.round((1.4 + live * 0.08) * 10) / 10;
      b.players = live + 2;
      b.fired = s.cfg.behaviour.kind === "stress" ? Math.round((t - joinT(s, k)) * s.cfg.behaviour.per_second) : 0;
    }
  }
  st.events.sort((x, y) => y.t - x.t);
  // A sample every 5 s of run time.
  while (st.timeline.length * 5 <= t) {
    const tt = st.timeline.length * 5;
    const c = inGameAt(s, tt);
    const load = c / Math.max(1, s.cfg.bots);
    const sample: Sample = {
      t: tt, connected: c, joining: [...Array(s.cfg.bots + 1).keys()].filter((i) => launchT(s, i + 1) <= tt && (i + 1 === 4 ? tt < launchT(s, 4) + 9 : tt < joinT(s, i + 1))).length, failed: tt >= launchT(s, 4) + 9 ? 1 : 0, ended: 0,
      players: c ? c + 2 : null, servers: c ? 1 : 0, ping_avg: c ? Math.round(60 + load * load * 90 + rand(tt) * 6) : null,
      ping_p95: c ? Math.round(72 + load * load * 160 + rand(tt + 1) * 10) : null, ping_max: c ? Math.round(90 + load * load * 210) : null,
      in_pps: c ? Math.round(c * (40 + c * 2.4)) : null, out_pps: c ? Math.round(c * 22) : null, in_kbps: c ? Math.round(c * (40 + c * 2.4) * 3.1) : null,
      out_kbps: c ? Math.round(c * 20) : null, remotes_in: c ? Math.round(c * (1.4 + c * 0.08) * 10) / 10 : null,
      remotes_out: c ? Math.round(c * (s.cfg.behaviour.kind === "stress" ? s.cfg.behaviour.per_second : 0.2) * 10) / 10 : null,
      physics_in: c ? Math.round(30 + c * 6) : null, fired: s.cfg.behaviour.kind === "stress" ? c * s.cfg.behaviour.per_second : 0,
      chat: s.cfg.behaviour.kind === "chatty" ? Math.round(c / 6) : 0, errors: tt > 60 && c > 8 ? Math.round(rand(tt) * 3) : 0, teleports: 0,
      clock_hz: s.cfg.server_clock ? Math.round((60 - load * load * 22) * 10) / 10 : null, clock_rate: s.cfg.server_clock ? 1 : null,
      invoke_ms: s.cfg.behaviour.kind === "stress" ? Math.round(40 + load * load * 260) : null,
    };
    st.timeline.push(sample);
  }
  st.timeline_len = st.timeline.length;
  const ti = Math.floor(t);
  const remotes: RemoteStat[] = [
    { path: "ReplicatedStorage.Remotes.UpdateHUD", kinds: ["OnClientEvent"], spied_in: 12 * ti, spied_out: 0, fired: 0, failed: 0, peak_per_s: 3.2 },
    { path: "ReplicatedStorage.Remotes.Ping", kinds: ["FireServer"], spied_in: 0, spied_out: 3 * ti, fired: 0, failed: 0, peak_per_s: 1 },
    { path: "ReplicatedStorage.Combat.Hit", kinds: ["FireServer", "fired by bots"], spied_in: 0, spied_out: 2 * ti, fired: s.cfg.behaviour.kind === "stress" ? 4 * live * ti : 0, failed: 0, peak_per_s: s.cfg.behaviour.kind === "stress" ? live * 2 : 0.4 },
    { path: "ReplicatedStorage.Shop.GetPrices", kinds: ["InvokeServer"], spied_in: 0, spied_out: Math.floor(ti / 10), fired: 0, failed: 0, peak_per_s: 0.2 },
  ];
  st.remotes = remotes;
  const errors: ErrorGroup[] = t > 60 ? [
    { text: "ReplicatedStorage.Combat.Hit: Hit is not a valid member of Folder \"Combat\"", level: "error", count: Math.floor(ti / 9), bots: [2, 5, 7, 9], first_s: 61 },
    { text: "Infinite yield possible on 'Players.LocalPlayer.PlayerGui:WaitForChild(\"Loading\")'", level: "warn", count: Math.max(1, live - 1), bots: [1, 2, 3], first_s: 14 },
  ] : [];
  st.errors = errors;
  st.failures = st.bots.some((b) => b.code === "captcha") ? [{ code: "captcha", label: "Roblox asked the account for a captcha", count: 1 }] : [];
  st.counts = {
    launched: st.bots.length, joining: st.bots.filter((b) => b.state === "joining").length, connected: live, failed: st.bots.filter((b) => b.state === "failed").length,
    ended: 0, left: st.bots.filter((b) => b.state === "left").length, ever_connected: st.bots.filter((b) => b.connected_at).length,
  };
  st.totals = { chat: s.cfg.behaviour.kind === "chatty" ? Math.floor(ti / 4) : 0, teleports: 0, kicks: 0, fired: st.bots.reduce((n, b) => n + b.fired, 0), fired_failed: 0 };
  st.events = st.events.slice(0, 60);
  if (elapsed >= st.duration_ms || s.stopped) finish(s);
}

function finish(s: Sim) {
  const st = s.status;
  st.phase = "done";
  st.ended_at = st.started_at + st.elapsed_ms;
  st.end = s.stopped ? "Stopped early." : "Ran for the full time.";
  for (const b of st.bots) if (b.state === "connected" || b.state === "joining") { b.state = "left"; b.ended_at = st.ended_at; }
  const tl = st.timeline;
  const max = (k: keyof Sample) => tl.reduce<number | null>((m, x) => (x[k] == null ? m : Math.max(m ?? 0, Number(x[k]))), null);
  const peakC = max("connected") ?? 0;
  const p95 = max("ping_p95");
  reports.unshift({
    kind: "rove-load-test", version: 1, id: st.id, game: st.game, config: st.config, started_at: st.started_at, ended_at: st.ended_at, end: st.end,
    verdict: (p95 ?? 0) > 200 ? "strained" : "held",
    summary: [
      `${st.counts.ever_connected} of ${s.cfg.bots} bots joined; at most ${peakC} were in the game at once.`,
      "1 join failed (mostly: roblox asked the account for a captcha).",
      `The server reported up to ${(max("players") ?? 0).toFixed(0)} players.`,
      `Ping (95th percentile) went from about ${tl.find((x) => x.ping_p95 != null)?.ping_p95 ?? 0} ms with few bots to ${p95 ?? 0} ms at its worst.`,
      st.errors.length ? `Bots' consoles printed ${st.errors[0].count} errors (1 different).` : "Bots' consoles printed no errors.",
      st.end,
    ],
    counts: { ...st.counts, connected: 0, left: st.counts.ever_connected },
    peaks: { connected: peakC, players: max("players"), ping_p95: p95, ping_max: max("ping_max"), in_pps: max("in_pps"), out_pps: max("out_pps"), remotes_out: max("remotes_out"), remotes_in: max("remotes_in"), fired: max("fired"), invoke_ms: max("invoke_ms"), clock_hz: max("clock_hz") },
    totals: { ...st.totals, errors: st.errors.filter((e) => e.level === "error").reduce((n, e) => n + e.count, 0), warnings: 3 },
    failures: st.failures.map((f) => ({ ...f, bots: [4] })), timeline: tl, remotes: st.remotes, errors: st.errors, events: [...st.events].reverse(), bots: st.bots, notes: st.notes,
  });
}

export async function mockLoadTest(cmd: string, a: Record<string, any>, accounts: Account[]): Promise<unknown> {
  if (sim) step(sim);
  switch (cmd) {
    case "loadtest_caps":
      return caps;
    case "loadtest_games": {
      const acc = accounts.find((x) => x.id === a.account_id);
      await new Promise((r) => setTimeout(r, 500));
      return { user_id: acc?.user_id ?? 0, user_name: acc?.name ?? "", games: GAMES };
    }
    case "loadtest_verify": {
      await new Promise((r) => setTimeout(r, 400));
      const acc = accounts.find((x) => x.id === a.account_id);
      const g = GAMES.find((x) => x.place_id === Number(a.place_id));
      if (g) return { ok: true, grant: grantFor(g, acc?.name ?? "you") };
      return {
        ok: false,
        message: `${acc?.name ?? "This account"} can't edit “Murder Mystery 2” (made by Nikilis (user 1848960)). Load tests only run on experiences your account can edit: your own, your group's (with permission to manage its experiences) or ones you collaborate on in Team Create.`,
        checks: [
          { label: `Signed in as ${acc?.name ?? "you"} (user ${acc?.user_id ?? 0})`, ok: true },
          { label: `Place ${a.place_id} belongs to experience 66654135`, ok: true },
          { label: "“Murder Mystery 2” was made by Nikilis (user 1848960)", ok: true },
          { label: "Roblox: may manage no", ok: false },
          { label: "Roblox: may edit in Team Create no", ok: false },
        ],
      };
    }
    case "loadtest_start": {
      const cfg = a.config as LtConfig;
      const g = GAMES.find((x) => x.place_id === cfg.place_id);
      if (!g) throw "Roblox didn't confirm that you can edit this experience. Nothing was started.";
      if (sim && sim.status.phase !== "done") throw "A load test is already running; stop it first";
      const creator = accounts.find((x) => x.id === cfg.creator_account);
      const grant = grantFor(g, creator?.name ?? "you");
      const labels = cfg.accounts.map((id) => { const x = accounts.find((y) => y.id === id); return x ? x.alias || x.display_name : id; });
      const status: RunStatus = {
        id: Math.random().toString(16).slice(2, 14), phase: "running",
        game: { place_id: g.place_id, universe_id: g.universe_id, name: g.name, creator: g.creator_name, creator_type: g.creator_type, role: grant.role, role_text: grant.role_text, verified_as: grant.user_name, verified_at: Date.now(), private: g.private, checks: grant.checks },
        config: { bots: cfg.bots, minutes: cfg.minutes, behaviour: cfg.behaviour, ramp: cfg.ramp, server: cfg.server, job_id: cfg.job_id ?? null, server_clock: cfg.server_clock ?? null, join_gap_ms: cfg.join_gap_ms ?? 2500, accounts: cfg.accounts.length, excluded: [] },
        started_at: Date.now(), ended_at: null, end: null, elapsed_ms: 0, duration_ms: cfg.minutes * 60000, target: 1,
        counts: { launched: 0, joining: 0, connected: 0, failed: 0, ended: 0, left: 0, ever_connected: 0 }, server_job: null, bots: [],
        timeline_from: 0, timeline: [], timeline_len: 0, remotes: [], errors: [], failures: [], events: [] as LtEvent[],
        totals: { chat: 0, teleports: 0, kicks: 0, fired: 0, fired_failed: 0 }, notes: [],
      };
      const offset = Number(new URLSearchParams(location.search).get("ltskip") ?? 0) * 1000;
      sim = { status, cfg, t0: Date.now() - offset / SPEED, labels, stopped: false };
      status.started_at = Date.now() - offset;
      step(sim);
      return status;
    }
    case "loadtest_stop":
      if (sim && sim.status.phase !== "done") { sim.stopped = true; step(sim); return { stopped: true }; }
      return { stopped: false };
    case "loadtest_status": {
      const since = Number(a.since ?? 0);
      const run = sim ? { ...sim.status, bots: sim.status.bots.map((b) => ({ ...b })), timeline_from: Math.min(since, sim.status.timeline.length), timeline: sim.status.timeline.slice(since) } : null;
      return { run, reports: reports.map((r) => ({ id: r.id, game: { name: r.game.name, place_id: r.game.place_id }, started_at: r.started_at, ended_at: r.ended_at, verdict: r.verdict, bots: r.config.bots, joined: r.counts.ever_connected, behaviour: r.config.behaviour.kind })), caps };
    }
    case "loadtest_report": {
      const r = reports.find((x) => x.id === a.id);
      if (!r) throw "That report is gone (Rove keeps the last 10)";
      return r;
    }
    case "loadtest_reports":
      return [];
  }
  throw `Unknown command ${cmd}`;
}

export type { BotRow };
