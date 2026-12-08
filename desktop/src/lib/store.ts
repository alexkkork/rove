import { noteError, useReport } from "./report";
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
  logs: LogLine[];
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
  logs: [],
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
    // While the window is hidden (minimised, another tab) client updates and
    // output are held and applied in one go when it shows again: nobody sees
    // the re-renders, and the host keeps sending twice a second.
    let heard: Instance[] = [];
    let heldInstances: Instance[] | null = null;
    let heldLogs: LogLine[] = [];
    const applyInstances = (list: Instance[]) => set((s) => {
      const alive = new Set(list.filter((i) => !i.ended_at).map((i) => i.id));
      const targets = s.targets.filter((id) => list.some((i) => i.id === id));
      // New clients become execution targets automatically.
      for (const inst of list) if (alive.has(inst.id) && !s.instances.some((o) => o.id === inst.id)) targets.push(inst.id);
      return { instances: list, targets };
    });
    const applyLogs = (lines: LogLine[]) => set((s) => {
      // Keep the last ~2000 lines; trim in chunks so most batches are a plain append.
      const logs = s.logs.length + lines.length > 2500 ? [...s.logs.slice(-2000), ...lines].slice(-2500) : [...s.logs, ...lines];
      return { logs };
    });
    document.addEventListener("visibilitychange", () => {
      if (document.hidden) return;
      if (heldInstances) applyInstances(heldInstances);
      if (heldLogs.length) applyLogs(heldLogs);
      heldInstances = null;
      heldLogs = [];
    });
    await on<Instance[]>("rove://instances", (list) => {
      if (soundsReady) clientSounds(heard, list);
      heard = list;
      // With nothing running the host still checks in every 2 s.
      if (!list.length && !get().instances.length && !heldInstances) return;
      if (document.hidden) heldInstances = list;
      else applyInstances(list);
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
    await on<LogLine[]>("rove://logs", (lines) => {
      for (const line of lines) if (line.level === "error") noteError("client", `client ${line.instance}: ${line.text}`);
      if (!document.hidden) return applyLogs(lines);
      heldLogs.push(...lines);
      if (heldLogs.length > 2500) heldLogs = heldLogs.slice(-2000);
    });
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
    heard = instances;
    set({ info, settings, instances, logs, targets: instances.filter((i) => !i.ended_at).map((i) => i.id) });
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
    if (get().settings?.execution.clear_on_run) set({ logs: [] });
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
  clearLogs: () => set({ logs: [] }),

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
  root.dataset.accent = settings.appearance.accent === "lavender" ? "" : settings.appearance.accent;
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
if (typeof window !== "undefined") (window as unknown as { __roveStore: () => unknown }).__roveStore = () => useStore.getState();
