// Load tests: types, the backend bridge, share links and the printable page.
// The backend (src-tauri/src/loadtest.rs, shared with rove-web) runs the
// bots and checks with Roblox that the creator account can edit the game.
import { invoke } from "@tauri-apps/api/core";
import { call, inApp } from "./ipc";

export type BehaviourKind = "idle" | "wander" | "chatty" | "stress" | "custom";
export type Behaviour =
  | { kind: "idle" }
  | { kind: "wander"; radius: number; jump_chance: number }
  | { kind: "chatty"; every_seconds: number; wander: boolean }
  | { kind: "stress"; remotes: RemoteCall[]; per_second: number }
  | { kind: "custom"; source: string };
export interface RemoteCall { path: string; args: string }
export type Ramp = { kind: "all" } | { kind: "linear"; seconds: number } | { kind: "steps"; every_seconds: number; add: number };

export interface LtConfig {
  place_id: number;
  creator_account: string;
  accounts: string[];
  bots: number;
  minutes: number;
  behaviour: Behaviour;
  ramp: Ramp;
  server: "same" | "any";
  job_id?: string | null;
  server_clock?: string | null;
  join_gap_ms?: number;
}

export interface Caps { max_bots: number; max_minutes: number; min_join_gap_ms: number; note: string | null }
export interface Check { label: string; ok: boolean }
export interface Grant {
  place_id: number; universe_id: number; root_place_id: number; name: string; creator_type: string; creator_id: number;
  creator_name: string; role: string; role_text: string; user_id: number; user_name: string; private: boolean; checks: Check[]; checked_at: number;
}
export type Verify = { ok: true; grant: Grant } | { ok: false; message: string; checks: Check[] };
export interface EditableGame {
  universe_id: number; place_id: number; name: string; creator_type: string; creator_name: string; role: string; private: boolean; updated: string; icon: string | null;
}

export interface Sample {
  t: number; connected: number; joining: number; failed: number; ended: number;
  players: number | null; servers: number; ping_avg: number | null; ping_p95: number | null; ping_max: number | null;
  in_pps: number | null; out_pps: number | null; in_kbps: number | null; out_kbps: number | null;
  remotes_in: number | null; remotes_out: number | null; physics_in: number | null; fired: number; chat: number; errors: number;
  teleports: number; clock_hz: number | null; clock_rate: number | null; invoke_ms: number | null;
}
export type BotState = "joining" | "connected" | "failed" | "ended" | "left";
export interface BotRow {
  slot: number; account?: string; label: string; client: number; state: BotState; launched_at: number; connected_at: number | null;
  ended_at: number | null; reason: string | null; code: string | null; server: string | null; ping_ms: number | null; ping_avg: number | null;
  ping_max: number | null; in_pps: number | null; out_pps: number | null; in_kbps: number | null; out_kbps: number | null;
  remotes_out: number | null; remotes_in: number | null; in_packets: number | null; out_packets: number | null; players: number | null;
  fired: number; fired_failed: number; chat: number; sampled: boolean; script: boolean;
}
export interface RemoteStat { path: string; kinds: string[]; spied_in: number; spied_out: number; fired: number; failed: number; peak_per_s: number }
export interface ErrorGroup { text: string; level: string; count: number; bots: number[]; first_s: number }
export interface Failure { code: string; label: string; count: number; bots?: number[] }
export interface LtEvent { t: number; kind: string; bot: number | null; text: string }
export interface Counts { launched: number; joining: number; connected: number; failed: number; ended: number; left: number; ever_connected: number }
export interface GameInfo {
  place_id: number; universe_id: number; name: string; creator: string; creator_type: string; role: string; role_text: string;
  verified_as: string; verified_at: number; private: boolean; checks: Check[];
}
export interface Totals { chat: number; teleports: number; kicks: number; fired: number; fired_failed: number; errors?: number; warnings?: number }

export interface RunStatus {
  id: string; phase: "starting" | "running" | "stopping" | "done"; game: GameInfo; config: LtConfigView; started_at: number; ended_at: number | null;
  end: string | null; elapsed_ms: number; duration_ms: number; target: number; counts: Counts; server_job: string | null; bots: BotRow[];
  timeline_from: number; timeline: Sample[]; timeline_len: number; remotes: RemoteStat[]; errors: ErrorGroup[]; failures: Failure[];
  events: LtEvent[]; totals: Totals; notes: string[];
}
export interface LtConfigView {
  bots: number; minutes: number; behaviour: Behaviour | { kind: "custom"; source_lines: number; source_bytes: number }; ramp: Ramp;
  server: "same" | "any"; job_id: string | null; server_clock: string | null; join_gap_ms: number; accounts: number; excluded: string[];
}
export interface Report {
  kind: "rove-load-test"; version: 1; id: string; game: GameInfo; config: LtConfigView; started_at: number; ended_at: number; end: string;
  verdict: "held" | "strained" | "failed"; summary: string[]; counts: Counts; peaks: Record<string, number | null>; totals: Totals;
  failures: Failure[]; timeline: Sample[]; remotes: RemoteStat[]; errors: ErrorGroup[]; events: LtEvent[]; bots: BotRow[]; notes: string[];
}
export interface ReportItem { id: string; game: { name: string; place_id: number }; started_at: number; ended_at: number; verdict: string; bots: number; joined: number; behaviour: string }
export interface StatusReply { run: RunStatus | null; reports: ReportItem[]; caps: Caps }

/** Every load test command. The desktop app has them as one command. */
export function lt<T>(cmd: string, args: Record<string, unknown> = {}): Promise<T> {
  if (inApp) return invoke<T>("loadtest", { cmd, args });
  return call<T>(cmd, args);
}

/** The ramp's target bot count at `t` seconds (mirrors ramp_target in loadtest.rs). */
export function rampAt(ramp: Ramp, bots: number, t: number): number {
  const ms = t * 1000;
  if (ramp.kind === "all" || (ramp.kind === "linear" && ramp.seconds === 0)) return bots;
  if (ramp.kind === "linear") return Math.min(bots, Math.max(1, Math.ceil((bots * ms) / (ramp.seconds * 1000))));
  return Math.min(bots, ramp.add * (Math.floor(ms / (Math.max(1, ramp.every_seconds) * 1000)) + 1));
}

/** When the last bot is due: the ramp, or the join rate if that's slower. */
export function fullAt(ramp: Ramp, bots: number, gapMs: number): number {
  const byRate = ((bots - 1) * gapMs) / 1000;
  const byRamp = ramp.kind === "linear" ? ramp.seconds : ramp.kind === "steps" ? Math.ceil(bots / ramp.add - 1) * ramp.every_seconds : 0;
  return Math.max(byRate, byRamp);
}

export const BEHAVIOURS: { kind: BehaviourKind; label: string; hint: string }[] = [
  { kind: "idle", label: "idle", hint: "Join and stand still: the cost of a player just being there." },
  { kind: "wander", label: "wander", hint: "Walk to random spots and jump now and then, like players exploring." },
  { kind: "chatty", label: "chatty", hint: "Say a short line from a safe built-in list every so often." },
  { kind: "stress", label: "stress remotes", hint: "Call your game's own remotes at a set rate, with arguments you give or record." },
  { kind: "custom", label: "custom Luau", hint: "Your own script in every bot. LOADTEST.bot and LOADTEST.bots say which bot it is." },
];

export const VERDICT_TEXT: Record<string, string> = {
  held: "The server held up",
  strained: "The server strained",
  failed: "The test failed",
};

// ---------- share links ----------

function toB64url(bytes: Uint8Array): string {
  let s = "";
  for (let i = 0; i < bytes.length; i += 0x8000) s += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return btoa(s).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function fromB64url(text: string): Uint8Array {
  const s = atob(text.replace(/-/g, "+").replace(/_/g, "/"));
  const out = new Uint8Array(s.length);
  for (let i = 0; i < s.length; i++) out[i] = s.charCodeAt(i);
  return out;
}

async function pipe(bytes: Uint8Array, stream: CompressionStream | DecompressionStream): Promise<Uint8Array> {
  const body = new Blob([bytes as BlobPart]).stream().pipeThrough(stream);
  return new Uint8Array(await new Response(body).arrayBuffer());
}

/** A report for a link: without account ids, the per-bot list trimmed. */
function shareable(r: Report): Report {
  return { ...r, bots: r.bots.map(({ account: _a, ...b }) => b as BotRow), events: r.events.slice(-200) };
}

/** A link that opens this report in Rove. The report rides in the part of
 *  the address after #, which browsers never send to a server. */
export async function shareLink(r: Report): Promise<string> {
  const packed = await pipe(new TextEncoder().encode(JSON.stringify(shareable(r))), new CompressionStream("deflate-raw"));
  const base = typeof location !== "undefined" && location.protocol.startsWith("http") ? `${location.origin}${location.pathname}` : "https://play.rove.wtf/";
  return `${base}#loadtest-report=${toB64url(packed)}`;
}

export async function readShareLink(hash: string): Promise<Report | null> {
  const m = /loadtest-report=([A-Za-z0-9_-]+)/.exec(hash);
  if (!m) return null;
  try {
    const raw = await pipe(fromB64url(m[1]), new DecompressionStream("deflate-raw"));
    const r = JSON.parse(new TextDecoder().decode(raw));
    return r?.kind === "rove-load-test" ? (r as Report) : null;
  } catch {
    return null;
  }
}

export function download(name: string, text: string, type: string) {
  const url = URL.createObjectURL(new Blob([text], { type }));
  const a = document.createElement("a");
  a.href = url;
  a.download = name;
  a.click();
  setTimeout(() => URL.revokeObjectURL(url), 4000);
}

export function reportName(r: Report, ext: string) {
  const slug = r.game.name.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "").slice(0, 40) || "game";
  const day = new Date(r.started_at).toISOString().slice(0, 16).replace(/[:T]/g, "-");
  return `rove-load-test-${slug}-${day}.${ext}`;
}

// ---------- the printable page ----------

const esc = (s: unknown) => String(s ?? "").replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]!);
const n1 = (v: number | null | undefined, unit = "") => (v == null ? "—" : `${Math.round(v * 10) / 10}${unit}`);

function svgLine(samples: Sample[], keys: { key: keyof Sample; color: string; label: string }[], unit: string, width = 680, height = 150): string {
  const pts = samples.filter((s) => keys.some((k) => s[k.key] != null));
  if (pts.length < 2) return `<p class="none">Not enough samples for a chart.</p>`;
  const tMax = Math.max(...pts.map((s) => s.t), 1);
  let vMax = 0;
  for (const s of pts) for (const k of keys) vMax = Math.max(vMax, Number(s[k.key] ?? 0));
  vMax = vMax <= 0 ? 1 : vMax * 1.1;
  const padL = 44, padB = 20, w = width - padL - 8, h = height - padB - 8;
  const x = (t: number) => padL + (t / tMax) * w;
  const y = (v: number) => 8 + h - (v / vMax) * h;
  const grid = [0, 0.5, 1].map((f) => `<line x1="${padL}" x2="${padL + w}" y1="${y(vMax * f)}" y2="${y(vMax * f)}" stroke="#ddd"/><text x="${padL - 6}" y="${y(vMax * f) + 4}" text-anchor="end">${Math.round(vMax * f)}${unit}</text>`).join("");
  const axis = [0, 0.5, 1].map((f) => `<text x="${x(tMax * f)}" y="${height - 4}" text-anchor="${f === 0 ? "start" : f === 1 ? "end" : "middle"}">${Math.round((tMax * f) / 60 * 10) / 10} min</text>`).join("");
  const lines = keys.map((k) => {
    const d = pts.filter((s) => s[k.key] != null).map((s, i) => `${i ? "L" : "M"}${x(s.t).toFixed(1)},${y(Number(s[k.key])).toFixed(1)}`).join("");
    return `<path d="${d}" fill="none" stroke="${k.color}" stroke-width="1.6"/>`;
  }).join("");
  const legend = keys.map((k) => `<span><i style="background:${k.color}"></i>${esc(k.label)}</span>`).join("");
  return `<div class="legend">${legend}</div><svg viewBox="0 0 ${width} ${height}" width="100%">${grid}${axis}${lines}</svg>`;
}

/** A standalone page with the whole report, made to print. */
export function printablePage(r: Report): string {
  const p = r.peaks;
  const when = new Date(r.started_at).toLocaleString();
  const mins = ((r.ended_at - r.started_at) / 60000).toFixed(1);
  const behaviour = r.config.behaviour.kind;
  const rows = (list: string[][]) => list.map((c) => `<tr>${c.map((x) => `<td>${x}</td>`).join("")}</tr>`).join("");
  return `<!doctype html><html><head><meta charset="utf-8"><title>Load test: ${esc(r.game.name)}</title>
<style>
body{font:13px/1.5 -apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif;color:#1a1a19;max-width:760px;margin:32px auto;padding:0 24px}
h1{font-size:26px;letter-spacing:-.03em;margin:0 0 4px}h2{font-size:15px;margin:26px 0 8px;border-bottom:1px solid #e5e2dc;padding-bottom:4px}
.sub{color:#6f6c66}.verdict{display:inline-block;margin:12px 0 6px;padding:4px 12px;border-radius:999px;font-weight:600;background:#fff1de;color:#a35a00}
.verdict.held{background:#e4f8ec;color:#147a3d}.verdict.failed{background:#ffe5e2;color:#b3261e}
ul{padding-left:18px;margin:6px 0}table{border-collapse:collapse;width:100%;font-size:12px}td,th{text-align:left;padding:4px 8px 4px 0;border-bottom:1px solid #eee;vertical-align:top}
th{font-weight:600;color:#6f6c66}.grid{display:grid;grid-template-columns:repeat(4,1fr);gap:10px}.grid div{border:1px solid #e5e2dc;border-radius:10px;padding:8px 10px}
.grid b{display:block;font-size:18px}.grid span{color:#6f6c66;font-size:11px}svg text{font-size:10px;fill:#6f6c66}.legend span{margin-right:14px;font-size:11px;color:#555}
.legend i{display:inline-block;width:8px;height:8px;border-radius:2px;margin-right:5px}.none{color:#999}code{font:11px ui-monospace,Menlo,monospace}
.checks li.no{color:#b3261e}@media print{body{margin:0}h2{break-after:avoid}}
</style></head><body>
<h1>Load test: ${esc(r.game.name)}</h1>
<div class="sub">Place ${r.game.place_id} · ${esc(when)} · ${mins} min · ${r.config.bots} bots (${esc(behaviour)}) · Rove</div>
<div class="verdict ${esc(r.verdict)}">${esc(VERDICT_TEXT[r.verdict] ?? r.verdict)}</div>
<ul>${r.summary.map((l) => `<li>${esc(l)}</li>`).join("")}</ul>
<div class="grid">
<div><span>bots in at once</span><b>${n1(p.connected)}</b></div><div><span>players seen</span><b>${n1(p.players)}</b></div>
<div><span>ping p95, worst</span><b>${n1(p.ping_p95, " ms")}</b></div><div><span>joins failed</span><b>${r.counts.failed}</b></div>
<div><span>packets in, peak</span><b>${n1(p.in_pps, "/s")}</b></div><div><span>packets out, peak</span><b>${n1(p.out_pps, "/s")}</b></div>
<div><span>remote calls out, peak</span><b>${n1(p.remotes_out ?? p.fired, "/s")}</b></div><div><span>errors</span><b>${r.totals.errors ?? 0}</b></div>
</div>
<h2>Timeline</h2>
${svgLine(r.timeline, [{ key: "connected", color: "#ff9d2e", label: "bots in game" }, { key: "players", color: "#3c8f84", label: "players" }], "")}
${svgLine(r.timeline, [{ key: "ping_avg", color: "#ff9d2e", label: "ping, average" }, { key: "ping_p95", color: "#b3261e", label: "ping, 95th percentile" }], " ms")}
${svgLine(r.timeline, [{ key: "in_pps", color: "#3c8f84", label: "packets in /s" }, { key: "out_pps", color: "#ff9d2e", label: "packets out /s" }], "")}
<h2>Failures</h2>
${r.failures.length ? `<table><tr><th>reason</th><th>count</th><th>bots</th></tr>${rows(r.failures.map((f) => [esc(f.label), String(f.count), esc((f.bots ?? []).join(", "))]))}</table>` : `<p class="none">None.</p>`}
<h2>Top remotes</h2>
${r.remotes.length ? `<table><tr><th>remote</th><th>seen out</th><th>seen in</th><th>fired by bots</th><th>peak /s</th></tr>${rows(r.remotes.slice(0, 20).map((x) => [`<code>${esc(x.path)}</code>`, String(x.spied_out), String(x.spied_in), String(x.fired), n1(x.peak_per_s)]))}</table>` : `<p class="none">No remote calls were seen.</p>`}
<h2>Errors from the bots' consoles</h2>
${r.errors.length ? `<table><tr><th>message</th><th>count</th><th>bots</th></tr>${rows(r.errors.slice(0, 30).map((e) => [`<code>${esc(e.text)}</code>`, String(e.count), String(e.bots.length)]))}</table>` : `<p class="none">None.</p>`}
<h2>Events</h2>
${r.events.length ? `<table>${rows(r.events.slice(-60).map((e) => [`${Math.floor(e.t / 60)}:${String(e.t % 60).padStart(2, "0")}`, esc(e.text)]))}</table>` : `<p class="none">None.</p>`}
<h2>Who was allowed</h2>
<p>${esc(r.game.verified_as)}: ${esc(r.game.role_text)}. Roblox confirmed before any bot joined:</p>
<ul class="checks">${r.game.checks.map((c) => `<li class="${c.ok ? "" : "no"}">${esc(c.label)}</li>`).join("")}</ul>
${r.notes.length ? `<h2>Notes</h2><ul>${r.notes.map((n) => `<li>${esc(n)}</li>`).join("")}</ul>` : ""}
</body></html>`;
}
