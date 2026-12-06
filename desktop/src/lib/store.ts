import { noteError, useReport } from "./report";
import { logStore } from "./logs";
import { keepHwid } from "./hwid";
import { create } from "zustand";
import { tourEmit } from "../tour/bus";
import { call, errorText, inApp, inWeb, on } from "./ipc";
import { playSfx, setEffectsEnabled } from "./sound";
import type {
  Account, AppInfo, Batch, GameDetails, GameRef, Instance, LaunchRequest, LogLine, Page, Presence, ScriptMeta, Settings,
} from "./types";

export interface Toast {
  id: number;
  kind: "ok" | "error" | "info";
  title: string;
  body?: string;
  /** A button on the toast; clicking it runs `run` and closes the toast. */
  action?: { label: string; run: () => void };
}

/** Something a script copied with setclipboard. */
export interface Clip {
  at: number;
  client: number;
  text: string;
}
const CLIPS_KEY = "rove:clipboard-history";
const MAX_CLIPS = 100;
function loadClips(): Clip[] {
  try {
    const saved = JSON.parse(localStorage.getItem(CLIPS_KEY) ?? "[]");
    return Array.isArray(saved) ? saved.slice(0, MAX_CLIPS) : [];
  } catch {
    return [];
  }
}
function saveClips(clips: Clip[]) {
  try { localStorage.setItem(CLIPS_KEY, JSON.stringify(clips)); } catch { /* storage full or blocked */ }
}

interface State {
  page: Page;
  info: AppInfo | null;
  settings: Settings | null;
  accounts: Account[];
  avatars: Record<string, string>;
  presence: Record<string, Presence>;
  instances: Instance[];
  totals: number[];
  batch: Batch | null;
  saved: { favorites: GameRef[]; recents: GameRef[] };
  game: GameDetails | null;
  scripts: ScriptMeta[];
  targets: number[];
  toasts: Toast[];
  palette: boolean;
  consoleFilter: number | null;
  setConsoleFilter: (id: number | null) => void;
  go: (page: Page) => void;
  toast: (kind: Toast["kind"], title: string, body?: string, action?: Toast["action"]) => void;
  /** What scripts copied, newest first; kept in this browser. */
  clips: Clip[];
  clearClips: () => void;
  dismiss: (id: number) => void;
  init: () => Promise<void>;
  saveSettings: (patch: Partial<{ [K in keyof Settings]: Partial<Settings[K]> }>) => Promise<void>;
  refreshAccounts: () => Promise<void>;
  refreshAccountInfo: () => Promise<void>;
  setAccounts: (list: Account[]) => void;
  refreshSaved: () => Promise<void>;
  openGame: (placeId: number) => Promise<GameDetails | null>;
  setGame: (game: GameDetails | null) => void;
  launch: (request: LaunchRequest) => Promise<boolean>;
  stop: (ids: number[]) => Promise<void>;
  stopAll: () => Promise<void>;
  clearEnded: () => Promise<void>;
  setTargets: (ids: number[]) => void;
  toggleTarget: (id: number) => void;
  execute: (source: string, ids?: number[]) => Promise<void>;
  clearLogs: () => void;
  refreshScripts: () => Promise<void>;
  setPalette: (open: boolean) => void;
}

let toastId = 1;

/** Client error lines go to the problem report's recent errors: a few
 *  different ones a second, not every line of an error flood (noteError
 *  also drops a message it saw in the last minute). */
const NOTE_PER_SECOND = 5;
let noteBudget = NOTE_PER_SECOND;
let noteAt = 0;
function noteClientErrors(lines: LogLine[]) {
  const now = Date.now();
  noteBudget = Math.min(NOTE_PER_SECOND, noteBudget + ((now - noteAt) / 1000) * NOTE_PER_SECOND);
  noteAt = now;
  let previous = "";
  for (const line of lines) {
    if (noteBudget < 1) break;
    if (line.level !== "error" || line.text === previous) continue;
    previous = line.text;
    noteError("client", `client ${line.instance}: ${line.text}`);
    noteBudget--;
  }
}

/** Lines the event socket missed, from the server's recent history. */
let catching: Promise<void> | null = null;
let caughtAt = 0;
function catchUp(lost: boolean) {
  if (catching || Date.now() - caughtAt < 2000) return catching;
  caughtAt = Date.now();
  catching = call<LogLine[]>("logs_get", { limit: 2000 })
    // Rebuilt from the server's lines plus newer ones here, so a hole in
    // the middle is filled too (and repeat counts are the server's).
    .then((lines) => logStore.merge(lines, true))
    .catch(() => { if (lost) logStore.note("… some output didn't reach this page (the connection fell behind)"); })
    .finally(() => { catching = null; });
  return catching;
}
let started = false;
let soundsReady = false;

/** A chime when a client joins, a tone when one fails, a whoosh when one leaves. */
function clientSounds(prev: Instance[], next: Instance[]) {
  for (const inst of next) {
    const before = prev.find((p) => p.id === inst.id);
    if (inst.luau_ready && !inst.ended_at && !before?.luau_ready) playSfx("join");
    else if (before && inst.ended_at && !before.ended_at) playSfx(inst.failed ? "fail" : "leave");
  }
}

export const useStore = create<State>((set, get) => ({
  page: "home",
  info: null,
  settings: null,
  accounts: [],
  avatars: {},
  presence: {},
  instances: [],
  totals: [],
  batch: null,
  saved: { favorites: [], recents: [] },
  game: null,
  scripts: [],
  targets: [],
  toasts: [],
  palette: false,
  consoleFilter: null,
  setConsoleFilter: (consoleFilter) => set({ consoleFilter }),

  go: (page) => set({ page, palette: false }),

  clips: loadClips(),
  clearClips: () => {
    saveClips([]);
    set({ clips: [] });
  },

  toast: (kind, title, body, action) => {
    const id = toastId++;
    if (kind === "error") {
      noteError("toast", body ? `${title}: ${body}` : title);
      // On the web every error offers to report it.
      if (!action && (inWeb || inApp)) action = { label: "report", run: () => useReport.getState().show(body ? `${title}: ${body}` : title) };
    }
    set((s) => ({ toasts: [...s.toasts.slice(-3), { id, kind, title, body, action }] }));
    setTimeout(() => get().dismiss(id), action ? 20000 : kind === "error" ? 7000 : 4200);
  },
  dismiss: (id) => set((s) => ({ toasts: s.toasts.filter((t) => t.id !== id) })),

  init: async () => {
    if (started) return;
    started = true;
    await on<Instance[]>("rove://instances", (list) => {
      if (soundsReady) clientSounds(get().instances, list);
      const total = list.filter((i) => !i.ended_at).reduce((sum, i) => sum + i.rss, 0);
      set((s) => {
        const alive = new Set(list.filter((i) => !i.ended_at).map((i) => i.id));
        const targets = s.targets.filter((id) => list.some((i) => i.id === id));
        // New clients become execution targets automatically.
        for (const inst of list) if (alive.has(inst.id) && !s.instances.some((o) => o.id === inst.id)) targets.push(inst.id);
        return { instances: list, totals: [...s.totals.slice(-299), total], targets };
      });
    });
    // A script's setclipboard (Rove on the web: clients run on the server,
    // so this browser does the copying).
    await on<{ id: number; text: string }>("rove://clipboard", ({ id, text }) => {
      const clips = [{ at: Date.now(), client: id, text }, ...get().clips].slice(0, MAX_CLIPS);
      saveClips(clips);
      set({ clips });
      const preview = text.length > 90 ? `${text.slice(0, 90)}…` : text;
      const client = `client ${id}`;
      // The desktop app's clients copy to the system clipboard themselves.
      if (inApp) return;
      navigator.clipboard.writeText(text).then(
        () => get().toast("ok", "Copied to your clipboard", `${client}: ${preview}`),
        // Browsers only allow copying right after a click: ask for one.
        () => get().toast("info", "A script copied text", `${client}: ${preview}`, {
          label: "copy",
          run: () => {
            navigator.clipboard.writeText(text).then(
              () => get().toast("ok", "Copied to your clipboard"),
              () => get().toast("error", "Your browser blocked the copy"),
            );
          },
        }),
      );
    });
    // Output lives in lib/logs.ts, outside this state: a flood of lines
    // costs no state copies and re-renders the console a few times a second.
    await on<LogLine[]>("rove://logs", (lines) => {
      logStore.ingest(lines);
      noteClientErrors(lines);
    });
    // The server dropped events this browser was too slow to take (rove-web),
    // or the event socket reconnected: fetch what was missed.
    await on<{ events: number }>("rove://logs-gap", () => void catchUp(true));
    await on<null>("rove://reconnected", () => void catchUp(false));
    await on<Batch>("rove://batch", (batch) => {
      set({ batch });
      if (batch.done) {
        setTimeout(() => {
          if (get().batch?.id === batch.id) set({ batch: null });
        }, 2600);
        if (batch.failed) get().toast("error", `${batch.failed} of ${batch.total} launches failed`, "Open the client's log for the reason.");
        if (batch.cancelled) get().toast("info", `Launch stopped after ${batch.launched} of ${batch.total}`, "Clients already launched keep running.");
      }
    });
    const [info, settings, instances, logs] = await Promise.all([
      call<AppInfo>("app_info"),
      call<Settings>("settings_get"),
      call<Instance[]>("instances_list"),
      call<LogLine[]>("logs_get", { limit: 1500 }),
    ]);
    logStore.merge(logs, true);
    set({ info, settings, instances, targets: instances.filter((i) => !i.ended_at).map((i) => i.id) });
    soundsReady = true;
    applyAppearance(settings);
    keepHwid(settings.identity?.hwid);
    void get().refreshAccounts();
    void get().refreshSaved();
    void get().refreshScripts();
    if (info.vault_error) get().toast("error", "The account vault is locked", info.vault_error);
  },

  saveSettings: async (patch) => {
    try {
      const settings = await call<Settings>("settings_set", { patch });
      set({ settings });
      applyAppearance(settings);
    keepHwid(settings.identity?.hwid);
    } catch (e) {
      get().toast("error", "Settings were not saved", errorText(e));
    }
  },

  refreshAccounts: async () => {
    try {
      const accounts = await call<Account[]>("accounts_list");
      set({ accounts });
      void get().refreshAccountInfo();
    } catch {
      /* the vault error is already shown */
    }
  },
  refreshAccountInfo: async () => {
    try {
      const info = await call<{ avatars: Record<string, string>; presence: Record<string, Presence> }>("accounts_info");
      set((s) => ({ avatars: { ...s.avatars, ...info.avatars }, presence: info.presence }));
    } catch {
      /* offline: keep initials */
    }
  },
  setAccounts: (accounts) => set({ accounts }),

  refreshSaved: async () => {
    try {
      set({ saved: await call("games_saved") });
    } catch {
      /* ignore */
    }
  },
  openGame: async (placeId) => {
    try {
      const game = await call<GameDetails>("game_details", { placeId });
      set({ game });
      return game;
    } catch (e) {
      get().toast("error", "Could not load that game", errorText(e));
      return null;
    }
  },
  setGame: (game) => set({ game }),

  launch: async (request) => {
    try {
      await call<string>("launch", { request });
      void get().refreshSaved();
      return true;
    } catch (e) {
      get().toast("error", "Launch failed", errorText(e));
      tourEmit({ type: "launch-error", message: errorText(e) });
      return false;
    }
  },
  stop: async (ids) => {
    await call("instances_stop", { ids });
  },
  stopAll: async () => {
    await call("instances_stop_all");
    get().toast("info", "Leaving every game", "Clients close within a few seconds.");
  },
  clearEnded: async () => {
    const ids = get().instances.filter((i) => i.ended_at && !i.rejoin_at).map((i) => i.id);
    await call("instances_clear", { ids });
    set((s) => ({ instances: s.instances.filter((i) => !ids.includes(i.id)) }));
  },

  setTargets: (targets) => set({ targets }),
  toggleTarget: (id) => set((s) => ({ targets: s.targets.includes(id) ? s.targets.filter((t) => t !== id) : [...s.targets, id] })),

  execute: async (source, ids) => {
    const targets = (ids ?? get().targets).filter((id) => get().instances.some((i) => i.id === id && !i.ended_at));
    if (!targets.length) {
      get().toast("info", "No clients selected", "Launch a client or tick one in the list.");
      tourEmit({ type: "no-targets" });
      return;
    }
    if (get().settings?.execution.clear_on_run) logStore.clear();
    try {
      const results = await call<{ id: number; state: string }[]>("execute", { ids: targets, source });
      const queued = results.filter((r) => r.state === "queued").length;
      const failed = results.filter((r) => !["sent", "queued"].includes(r.state)).length;
      tourEmit({ type: "execute-sent", queued, failed });
      if (results.length > failed) playSfx("cast");
      if (queued) get().toast("info", `Queued for ${queued} loading client${queued > 1 ? "s" : ""}`, "It runs as soon as Luau is ready.");
      if (failed) get().toast("error", `${failed} client${failed > 1 ? "s" : ""} could not run it`);
    } catch (e) {
      get().toast("error", "Nothing was executed", errorText(e));
      tourEmit({ type: "execute-error", message: errorText(e) });
    }
  },
  clearLogs: () => logStore.clear(),

  refreshScripts: async () => {
    try {
      set({ scripts: await call("scripts_list") });
    } catch {
      /* ignore */
    }
  },
  setPalette: (palette) => set({ palette }),
}));

export function applyAppearance(settings: Settings) {
  const root = document.documentElement;
  // Amber is the stylesheet's own accent; the others override it. "lavender"
  // was the default before the amber redesign and is what most saved settings
  // still hold, so it means the default too.
  const accent = settings.appearance.accent;
  root.dataset.accent = accent === "amber" || accent === "lavender" ? "" : accent;
  root.dataset.motion = settings.appearance.reduced_motion ? "reduced" : "";
  root.dataset.grain = settings.appearance.grain ? "on" : "";
  setEffectsEnabled(settings.appearance.sounds !== false);
}

export function accountLabel(a: Account | undefined | null): string {
  if (!a) return "unknown";
  return a.alias || a.display_name || a.name || (a.user_id ? `user ${a.user_id}` : `account ${a.id}`);
}

export const live = (i: Instance) => !i.ended_at;

// For report context (lib/report.ts can't import the store: it's imported by it).
if (typeof window !== "undefined") (window as unknown as { __roveStore: () => unknown }).__roveStore = () => ({ ...useStore.getState(), logs: logStore.snapshot() });
