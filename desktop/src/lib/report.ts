// Problem reports (Rove on the web). The app keeps the last errors it saw
// (page errors, error toasts, client error lines) so a report can include
// them; reports go to rove-web, where the Claude on rove-build picks them up.
import { create } from "zustand";

export const REPORTS_API = (import.meta.env.VITE_ROVE_API as string | undefined)?.replace(/\/$/, "") ?? "";

export interface SeenError {
  at: number;
  source: "page" | "toast" | "client";
  text: string;
}

const MAX_ERRORS = 40;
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

/** The report dialog: open from anywhere, optionally with an error filled in. */
export const useReport = create<{ open: boolean; prefill: string; show: (prefill?: string) => void; hide: () => void }>((set) => ({
  open: false,
  prefill: "",
  show: (prefill = "") => set({ open: true, prefill }),
  hide: () => set({ open: false, prefill: "" }),
}));

export async function sendReport(text: string, errors: SeenError[], context: Record<string, unknown>): Promise<string> {
  if ("__TAURI_INTERNALS__" in window) {
    // The desktop app sends it from Rust (lib.rs report_send).
    const { call } = await import("./ipc");
    const data = await call<{ id: string }>("report_send", { text, errors, context });
    return data.id;
  }
  const r = await fetch(`${REPORTS_API}/api/report`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ text, errors, context }),
  });
  const reply = (await r.json().catch(() => ({ ok: false, error: "Rove's server didn't answer" }))) as { ok: boolean; data?: { id: string }; error?: string };
  if (!reply.ok) throw new Error(reply.error || "The report wasn't sent");
  return reply.data!.id;
}

/** Everything the app knows that could help fix a problem: clients (game,
 *  server id, account, timings, why they ended), every client's console log,
 *  settings, the app, the browser. Sign-in cookies are never in the app's
 *  state, so they can't end up here. Trimmed to fit the 1 MB report limit,
 *  dropping the oldest log lines first. */
export function buildReportContext(): Record<string, unknown> {
  // Imported lazily: the store imports this module.
  const s = (window as unknown as { __roveStore?: () => Record<string, any> }).__roveStore?.() ?? {};
  const instances = (s.instances ?? []) as Record<string, any>[];
  const accounts = (s.accounts ?? []) as Record<string, any>[];
  const logs = ((s.logs ?? []) as { instance: number; ts: number; level: string; text: string }[]).map((l) => ({
    client: l.instance,
    at: new Date(l.ts).toISOString(),
    level: l.level,
    text: l.text.length > 2000 ? `${l.text.slice(0, 2000)}…` : l.text,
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
      log_lines: logs.filter((l) => l.client === i.id).length,
    };
  });
  const context: Record<string, unknown> = {
    sent_at: new Date().toISOString(),
    page: s.page,
    url: location.href,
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
