// Problem reports (Rove on the web). The app keeps the last errors it saw
// (page errors, error toasts, client error lines) so a report can include
// them; reports go to rove-web, where the Claude on rove-build picks them up.
import { create } from "zustand";
import { discordToken, onDiscordChange, useDiscord } from "./discord";

export const REPORTS_API = (import.meta.env.VITE_ROVE_API as string | undefined)?.replace(/\/$/, "") ?? "";

export interface SeenError {
  at: number;
  source: "page" | "toast" | "client";
  text: string;
}

const MAX_ERRORS = 80;
const seen: SeenError[] = [];

export function noteError(source: SeenError["source"], text: string) {
  const clean = text.slice(0, 2000);
  // The same message repeating (a client erroring every frame) counts once.
  if (seen.some((e) => e.text === clean && Date.now() - e.at < 60_000)) return;
  seen.push({ at: Date.now(), source, text: clean });
  if (seen.length > MAX_ERRORS) seen.splice(0, seen.length - MAX_ERRORS);
}

export function recentErrors(): SeenError[] {
  return [...seen].reverse();
}

if (typeof window !== "undefined") {
  window.addEventListener("error", (e) => noteError("page", `${e.message}${e.filename ? ` (${e.filename.split("/").pop()}:${e.lineno})` : ""}`));
  window.addEventListener("unhandledrejection", (e) => noteError("page", `unhandled: ${String((e.reason as Error)?.message ?? e.reason)}`));
}

/** A Roblox sign-in cookie pasted into a report by mistake. Reports are read
 *  by people: one of these must never be in them. */
export function looksLikeCookie(text: string): boolean {
  return /_\|WARNING:-DO-NOT-SHARE-THIS|\.ROBLOSECURITY\s*[=:]/i.test(text);
}

/** Reports from play.rove.wtf/report start with what they are about, e.g.
 *  "[joining a game · Blox Fruits] …": that part is shown as a label. */
export function splitTopic(text: string): { topic: string; body: string } {
  const m = /^\[([^\]\n]{1,160})\]\s*/.exec(text);
  return m ? { topic: m[1], body: text.slice(m[0].length) } : { topic: "", body: text };
}

/** "just now", "5 min ago", "3 h ago", then a date. */
export function ago(at: number): string {
  const s = Math.max(0, Math.round((Date.now() - at) / 1000));
  if (s < 60) return "just now";
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  if (s < 86400) return `${Math.floor(s / 3600)} h ago`;
  if (s < 7 * 86400) return `${Math.floor(s / 86400)} d ago`;
  return new Date(at).toLocaleDateString(undefined, { month: "short", day: "numeric" });
}

export type Priority = "low" | "medium" | "high";
export interface TicketMessage { at: number; from: "you" | "rove"; text: string }
/** One of this browser's own reports, as Rove's server shows it to its sender. */
export interface Ticket {
  id: string;
  at: number;
  priority: Priority;
  text: string;
  state: string;
  state_at?: number;
  thread: TicketMessage[];
  gone?: boolean;
}

/** The report dialog: open from anywhere, on a new report (optionally with an
 *  error filled in) or on the sender's own reports. */
export const useReport = create<{
  open: boolean;
  prefill: string;
  tab: "new" | "mine";
  focus: string | null;
  show: (prefill?: string) => void;
  showMine: (focus?: string | null) => void;
  setTab: (tab: "new" | "mine") => void;
  hide: () => void;
}>((set) => ({
  open: false,
  prefill: "",
  tab: "new",
  focus: null,
  show: (prefill = "") => set({ open: true, prefill, tab: "new", focus: null }),
  showMine: (focus = null) => set({ open: true, prefill: "", tab: "mine", focus }),
  setTab: (tab) => set({ tab }),
  hide: () => set({ open: false, prefill: "", focus: null }),
}));

const inDesktopApp = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

/** One call to Rove's reports server: from Rust in the desktop app (the
 *  webview's CSP and the server's browser-origin list don't apply there),
 *  with fetch on the web. */
async function reportsCall<T>(command: string, path: string, body: Record<string, unknown>): Promise<T> {
  if (inDesktopApp) {
    const { call } = await import("./ipc");
    return call<T>(command, body);
  }
  const r = await fetch(`${REPORTS_API}${path}`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
  const reply = (await r.json().catch(() => ({ ok: false, error: "Rove's server didn't answer" }))) as { ok: boolean; data?: T; error?: string };
  if (!reply.ok) throw new Error(reply.error || "Something went wrong");
  return reply.data as T;
}

// The reports this browser sent: id + the key only it holds. `seen` is the
// newest reply or status change the person has looked at. Reports the
// signed-in Discord account sent elsewhere are kept with an empty key: the
// server lets that account in.
interface Held { id: string; key: string; at: number; seen: number }
const HELD_KEY = "rove:tickets";
const MAX_HELD = 40;

function held(): Held[] {
  try {
    const list = JSON.parse(localStorage.getItem(HELD_KEY) ?? "[]") as Held[];
    return Array.isArray(list) ? list.filter((h) => h && typeof h.id === "string" && typeof h.key === "string") : [];
  } catch {
    return [];
  }
}

function saveHeld(list: Held[]) {
  try {
    localStorage.setItem(HELD_KEY, JSON.stringify(list.slice(-MAX_HELD)));
  } catch {
    // Private windows: tickets then last only for this visit.
  }
}

/** When Rove last did something on a ticket: a reply or a status change. */
function roveActivity(t: Ticket): number {
  const replies = t.thread.filter((m) => m.from === "rove").map((m) => m.at);
  return Math.max(t.state !== "new" ? (t.state_at ?? 0) : 0, ...replies, 0);
}

export const TICKET_OPEN = (t: Ticket) => !["fixed", "wontfix"].includes(t.state);

export const useTickets = create<{
  tickets: Ticket[];
  /** Ticket ids with a reply or status change not looked at yet. */
  unread: string[];
  loaded: boolean;
  error: string;
  refresh: (quiet?: boolean) => Promise<void>;
  markSeen: () => void;
  put: (t: Ticket) => void;
}>((set, get) => ({
  tickets: [],
  unread: [],
  loaded: false,
  error: "",
  refresh: async (quiet = false) => {
    let mine = held();
    const discord = discordToken();
    if (!mine.length && !discord) return set({ tickets: [], unread: [], loaded: true, error: "" });
    try {
      const rows = await reportsCall<Ticket[]>("tickets_get", "/api/tickets", { tickets: mine.map(({ id, key }) => ({ id, key })), discord });
      const gone = new Set(rows.filter((t) => t.gone).map((t) => t.id));
      const tickets = rows.filter((t) => !t.gone).sort((a, b) => b.at - a.at);
      // Reports this account sent from another device join the list.
      const known = new Set(mine.map((h) => h.id));
      const elsewhere = tickets.filter((t) => !known.has(t.id)).map((t) => ({ id: t.id, key: "", at: t.at, seen: 0 }));
      if (gone.size || elsewhere.length) {
        mine = [...mine.filter((h) => !gone.has(h.id)), ...elsewhere].sort((a, b) => a.at - b.at);
        saveHeld(mine);
      }
      const before = new Set(get().unread);
      const unread = tickets.filter((t) => roveActivity(t) > (mine.find((h) => h.id === t.id)?.seen ?? 0)).map((t) => t.id);
      set({ tickets, unread, loaded: true, error: "" });
      // Say so once when something new arrives while the dialog is closed.
      const fresh = unread.filter((id) => !before.has(id));
      if (quiet && fresh.length && !useReport.getState().open) {
        const t = tickets.find((x) => x.id === fresh[0])!;
        const last = [...t.thread].reverse().find((m) => m.from === "rove");
        const store = (window as unknown as { __roveStore?: () => Record<string, any> }).__roveStore?.();
        store?.toast?.("ok", t.state === "fixed" ? "Your report was fixed" : "Rove replied to your report", last?.text.slice(0, 140) ?? t.text.slice(0, 140), {
          label: "open",
          run: () => useReport.getState().showMine(t.id),
        });
      }
    } catch (e) {
      set({ loaded: true, error: String((e as Error).message ?? e) });
    }
  },
  markSeen: () => {
    const now = Date.now();
    saveHeld(held().map((h) => ({ ...h, seen: now })));
    set({ unread: [] });
  },
  put: (t) => set((s) => ({ tickets: s.tickets.some((x) => x.id === t.id) ? s.tickets.map((x) => (x.id === t.id ? t : x)) : [t, ...s.tickets] })),
}));

let polling = false;
/** Checks this browser's open reports for replies: once now, then every
 *  minute while the page is visible and there is something to wait for. */
export function watchTickets() {
  if (polling || typeof window === "undefined") return;
  polling = true;
  const check = () => {
    if (document.visibilityState !== "visible" || (!held().length && !discordToken())) return;
    const { tickets, loaded } = useTickets.getState();
    // Closed tickets are checked far less often: someone may still write back.
    if (loaded && tickets.length && !tickets.some(TICKET_OPEN) && Math.random() > 0.1) return;
    void useTickets.getState().refresh(true);
  };
  setTimeout(check, 3000);
  setTimeout(() => void useDiscord.getState().load(), 1500);
  onDiscordChange(() => void useTickets.getState().refresh());
  setInterval(check, 60_000);
  document.addEventListener("visibilitychange", () => document.visibilityState === "visible" && check());
}

/** Sends a report and keeps its ticket. */
export async function sendReport(text: string, errors: SeenError[], context: Record<string, unknown>, priority: Priority = "low"): Promise<string> {
  const data = await reportsCall<{ id: string; key?: string | null; at?: number }>("report_send", "/api/report", { text, errors, context, priority, discord: discordToken() });
  if (data.key) {
    const at = data.at ?? Date.now();
    saveHeld([...held(), { id: data.id, key: data.key, at, seen: at }]);
    useTickets.getState().put({ id: data.id, at, priority, text, state: "new", thread: [] });
  }
  return data.id;
}

function keyOf(id: string): string {
  return held().find((h) => h.id === id)?.key ?? "";
}

export async function ticketMessage(id: string, text: string): Promise<void> {
  useTickets.getState().put(await reportsCall<Ticket>("ticket_message", "/api/ticket/message", { id, key: keyOf(id), text, discord: discordToken() }));
}

export async function ticketPriority(id: string, priority: Priority): Promise<void> {
  useTickets.getState().put(await reportsCall<Ticket>("ticket_priority", "/api/ticket/priority", { id, key: keyOf(id), priority, discord: discordToken() }));
}

/** Everything the app knows that could help fix a problem: clients (game,
 *  server id, account, timings, why they ended), every client's console log,
 *  settings, the app, the browser. Sign-in cookies are never in the app's
 *  state, so they can't end up here. Trimmed to fit the 1 MB report limit,
 *  dropping the oldest log lines first. */
export function buildReportContext(): Record<string, unknown> {
  const now = Date.now();
  const mb = (b: number | null | undefined) => Math.round((b ?? 0) / 1048576);
  // Count how many times each value appears, e.g. clients per phase/end-reason.
  const tally = (xs: (string | null | undefined)[]): Record<string, number> => {
    const out: Record<string, number> = {};
    for (const x of xs) if (x) out[x] = (out[x] ?? 0) + 1;
    return out;
  };
  // Imported lazily: the store imports this module.
  const s = (window as unknown as { __roveStore?: () => Record<string, any> }).__roveStore?.() ?? {};
  const instances = (s.instances ?? []) as Record<string, any>[];
  const accounts = (s.accounts ?? []) as Record<string, any>[];
  const logs = ((s.logs ?? []) as { instance: number; ts: number; level: string; text: string; repeat?: number }[]).map((l) => ({
    client: l.instance,
    at: new Date(l.ts).toISOString(),
    level: l.level,
    text: l.text.length > 2000 ? `${l.text.slice(0, 2000)}…` : l.text,
    ...((l.repeat ?? 1) > 1 ? { repeat: l.repeat } : {}),
  }));
  const clients = instances.map((i) => {
    const account = accounts.find((a) => a.id === i.account_id);
    return {
      id: i.id,
      label: i.label,
      sandbox: i.sandbox,
      account: account ? { user_id: account.user_id, name: account.name ?? account.user_name ?? null, display_name: account.display_name ?? null } : null,
      user: { id: i.user_id, name: i.user_name, display_name: i.display_name },
      game: i.game_name,
      place_id: i.place_id,
      server_id: i.job_id,
      private_server: i.private,
      phase: i.phase,
      status: i.status,
      luau_ready: i.luau_ready,
      started_at: i.started_at ? new Date(i.started_at).toISOString() : null,
      connected_at: i.connected_at ? new Date(i.connected_at).toISOString() : null,
      ended_at: i.ended_at ? new Date(i.ended_at).toISOString() : null,
      end_reason: i.end_reason,
      failed: i.failed,
      rejoin_at: i.rejoin_at ? new Date(i.rejoin_at).toISOString() : null,
      restarts: i.generation,
      memory_mb: Math.round((i.rss ?? 0) / 1048576),
      peak_memory_mb: Math.round((i.peak ?? 0) / 1048576),
      cpu: i.cpu,
      ping_ms: i.rtt_ms,
      running_scripts: i.active_jobs,
      pending: i.pending ?? 0,
      log_lines: logs.filter((l) => l.client === i.id).length,
      // Timings make a failure legible: how long the join took, how long the
      // client lived, and — for a failure — how fast it died (a sub-second
      // connection-failed points at transport/build rejection, not a timeout).
      connect_ms: i.connected_at && i.started_at ? i.connected_at - i.started_at : null,
      alive_ms: i.started_at ? (i.ended_at ?? now) - i.started_at : null,
      fail_after_ms: i.failed && i.ended_at && i.started_at ? i.ended_at - i.started_at : null,
      last_log_at: (() => {
        const mine = logs.filter((l) => l.client === i.id);
        return mine.length ? mine[mine.length - 1].at : null;
      })(),
      // RAM trajectory (MB) across the samples the app kept — a climb or spike
      // is visible even when the single rss/peak numbers look fine.
      memory_trend: Array.isArray(i.ram) && i.ram.length
        ? { first_mb: mb(i.ram[0]), peak_mb: mb(Math.max(...i.ram)), last_mb: mb(i.ram[i.ram.length - 1]), samples: i.ram.length }
        : null,
    };
  });
  const context: Record<string, unknown> = {
    schema: 2,
    sent_at: new Date().toISOString(),
    // One-glance triage: how many clients, how many live/connected/failed, and
    // the spread across phases, end-reasons and statuses.
    summary: {
      clients: clients.length,
      live: clients.filter((c) => !c.ended_at).length,
      connected: clients.filter((c) => c.connected_at).length,
      failed: clients.filter((c) => c.failed).length,
      by_phase: tally(clients.map((c) => c.phase)),
      by_end_reason: tally(clients.map((c) => c.end_reason)),
      by_status: tally(clients.map((c) => c.status)),
      recent_errors: (recentErrors() ?? []).length,
    },
    page: s.page,
    url: location.href,
    referrer: document.referrer || null,
    page_visible: document.visibilityState === "visible",
    app: s.info ?? null,
    browser: {
      user_agent: navigator.userAgent,
      language: navigator.language,
      time_zone: Intl.DateTimeFormat().resolvedOptions().timeZone,
      screen: `${screen.width}x${screen.height} @${devicePixelRatio}x`,
      window: `${innerWidth}x${innerHeight}`,
      online: navigator.onLine,
      memory_mb: (performance as unknown as { memory?: { usedJSHeapSize: number } }).memory
        ? Math.round((performance as unknown as { memory: { usedJSHeapSize: number } }).memory.usedJSHeapSize / 1048576)
        : null,
      device_memory_gb: (navigator as unknown as { deviceMemory?: number }).deviceMemory ?? null,
      cpu_cores: navigator.hardwareConcurrency ?? null,
      // Network Information API (Chromium): link quality when the browser exposes it.
      network: (() => {
        const c = (navigator as unknown as { connection?: { effectiveType?: string; downlink?: number; rtt?: number; saveData?: boolean } }).connection;
        return c ? { effective_type: c.effectiveType ?? null, downlink_mbps: c.downlink ?? null, rtt_ms: c.rtt ?? null, save_data: c.saveData ?? null } : null;
      })(),
    },
    settings: s.settings ?? null,
    clients,
    accounts: accounts.map((a) => ({ user_id: a.user_id, name: a.name ?? a.user_name ?? null, display_name: a.display_name ?? null, group: a.group ?? null })),
    launch_batch: s.batch ?? null,
    scripts: ((s.scripts ?? []) as Record<string, any>[]).map((x) => ({ name: x.name, autoexec: x.autoexec })),
    clipboard_copies: (s.clips ?? []).length,
    logs,
  };
  // Fit the server's limit: drop the oldest log lines first.
  while (JSON.stringify(context).length > 900_000 && logs.length) logs.splice(0, Math.max(1, Math.floor(logs.length / 10)));
  context.logs_trimmed = logs.length < ((s.logs ?? []) as unknown[]).length;
  return context;
}
