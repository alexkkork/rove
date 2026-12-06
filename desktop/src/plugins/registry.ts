// Installed plugins, kept in this browser (or the desktop app's webview).
// Plugin frames have opaque origins and can never read this storage; only
// Rove's own code reads it. Each plugin's own data (rove.storage) is kept
// under its own key, removed with the plugin.
import { create } from "zustand";
import { addedPermissions, fetchText, fingerprint, parseManifest, resolveSources, type Manifest } from "./manifest";

export type PluginOrigin = { kind: "url"; url: string } | { kind: "file"; name: string } | { kind: "builtin" };

export interface InstalledPlugin {
  manifest: Manifest;
  origin: PluginOrigin;
  enabled: boolean;
  /** Approved permissions still in force (a subset of manifest.permissions). */
  granted: string[];
  hash: string;
  installedAt: number;
  updatedAt: number;
  /** Rove AI skills the user allowed after being asked the first time. */
  approvedSkills: string[];
  /** Set when Rove stopped the plugin (e.g. its frame navigated away). */
  stopped?: string;
}

export interface Activity { at: number; plugin: string; text: string }

/** What an install or update would do, for the review screen. */
export interface Pending {
  manifest: Manifest;
  origin: PluginOrigin;
  hash: string;
  /** The installed copy this would replace. */
  existing?: InstalledPlugin;
  /** Permissions the new version asks for that the installed one didn't. */
  added: string[];
}

const KEY = "rove:plugins";
const DATA = (id: string) => `rove:plugin-data:${id}`;
export const MAX_PLUGINS = 30;
export const STORAGE_QUOTA = 256 * 1024;

function load(): InstalledPlugin[] {
  try {
    const raw = JSON.parse(localStorage.getItem(KEY) ?? "[]");
    if (!Array.isArray(raw)) return [];
    const out: InstalledPlugin[] = [];
    for (const p of raw) {
      // Re-checked on every start: a tampered entry is dropped, not trusted.
      try {
        const manifest = parseManifest(p.manifest);
        const granted = Array.isArray(p.granted) ? p.granted.filter((g: unknown) => typeof g === "string" && manifest.permissions.includes(g)) : [];
        out.push({
          manifest, origin: p.origin ?? { kind: "file", name: "unknown" }, enabled: p.enabled !== false, granted, hash: String(p.hash ?? ""),
          installedAt: Number(p.installedAt) || Date.now(), updatedAt: Number(p.updatedAt) || Date.now(),
          approvedSkills: Array.isArray(p.approvedSkills) ? p.approvedSkills.filter((s: unknown) => typeof s === "string") : [],
          stopped: typeof p.stopped === "string" ? p.stopped : undefined,
        });
      } catch { /* skip */ }
    }
    return out;
  } catch {
    return [];
  }
}

function save(list: InstalledPlugin[]) {
  try { localStorage.setItem(KEY, JSON.stringify(list)); } catch { /* storage full or blocked */ }
}

interface State {
  plugins: InstalledPlugin[];
  /** The plugin page open in the "plugin" view. */
  open: string | null;
  /** The install or update waiting for the user's review. */
  pending: Pending | null;
  /** What plugins did lately (ran code, rejoined clients...), newest first. */
  activity: Activity[];
  review: (p: Pending | null) => void;
  install: (p: Pending) => void;
  remove: (id: string) => void;
  setEnabled: (id: string, on: boolean) => void;
  setGranted: (id: string, permission: string, on: boolean) => void;
  approveSkill: (id: string, skill: string) => void;
  stop: (id: string, why: string) => void;
  note: (id: string, text: string) => void;
  openPage: (id: string | null) => void;
}

export const usePlugins = create<State>((set, get) => ({
  plugins: load(),
  open: null,
  pending: null,
  activity: [],
  review: (pending) => set({ pending }),
  install: (p) => {
    const now = Date.now();
    const list = get().plugins;
    const old = list.find((x) => x.manifest.id === p.manifest.id);
    if (old && !sameOrigin(old.origin, p.origin)) throw new Error(`A different plugin called ${p.manifest.id} is installed. Remove it first.`);
    if (!old && list.length >= MAX_PLUGINS) throw new Error(`At most ${MAX_PLUGINS} plugins can be installed`);
    // Kept: what the user had granted before and the new version still asks
    // for, plus the new permissions they approved on this screen. Anything
    // they had revoked stays revoked.
    const granted = old
      ? [...old.granted.filter((g) => p.manifest.permissions.includes(g)), ...addedPermissions(old.manifest.permissions, p.manifest.permissions)]
      : [...p.manifest.permissions];
    const next: InstalledPlugin = {
      manifest: p.manifest, origin: p.origin, enabled: old?.enabled ?? true, granted, hash: p.hash,
      installedAt: old?.installedAt ?? now, updatedAt: now,
      approvedSkills: (old?.approvedSkills ?? []).filter((s) => p.manifest.skills?.some((k) => k.name === s)),
    };
    const plugins = old ? list.map((x) => (x.manifest.id === p.manifest.id ? next : x)) : [...list, next];
    save(plugins);
    set({ plugins, pending: null });
  },
  remove: (id) => {
    const plugins = get().plugins.filter((x) => x.manifest.id !== id);
    save(plugins);
    try { localStorage.removeItem(DATA(id)); } catch { /* ignore */ }
    set({ plugins, open: get().open === id ? null : get().open });
  },
  setEnabled: (id, on) => update(set, get, id, (p) => ({ ...p, enabled: on, stopped: on ? undefined : p.stopped })),
  setGranted: (id, permission, on) => update(set, get, id, (p) => {
    if (!p.manifest.permissions.includes(permission)) return p;
    const granted = on ? [...new Set([...p.granted, permission])] : p.granted.filter((g) => g !== permission);
    return { ...p, granted, approvedSkills: permission === "ai" && !on ? [] : p.approvedSkills };
  }),
  approveSkill: (id, skill) => update(set, get, id, (p) => ({ ...p, approvedSkills: [...new Set([...p.approvedSkills, skill])] })),
  stop: (id, why) => update(set, get, id, (p) => ({ ...p, enabled: false, stopped: why })),
  note: (id, text) => set((s) => ({ activity: [{ at: Date.now(), plugin: id, text }, ...s.activity].slice(0, 200) })),
  openPage: (open) => set({ open }),
}));

function update(set: (s: Partial<State>) => void, get: () => State, id: string, fn: (p: InstalledPlugin) => InstalledPlugin) {
  const plugins = get().plugins.map((p) => (p.manifest.id === id ? fn(p) : p));
  save(plugins);
  set({ plugins });
}

export function sameOrigin(a: PluginOrigin, b: PluginOrigin): boolean {
  if (a.kind === "builtin" || b.kind === "builtin") return a.kind === b.kind;
  // A file install can be updated from a link and the other way round; a
  // link install only from the same link.
  if (a.kind === "url" && b.kind === "url") return a.url === b.url;
  return true;
}

export function getPlugin(id: string): InstalledPlugin | undefined {
  return usePlugins.getState().plugins.find((p) => p.manifest.id === id);
}

/** A permission is usable only while the plugin is enabled and the grant stands. */
export function allowed(id: string, permission: string): boolean {
  const p = getPlugin(id);
  return !!p && p.enabled && p.granted.includes(permission);
}

// ---------- reviewing an install ----------

/** Reads a plugin file (text) into a pending install. */
export async function prepare(text: string, origin: PluginOrigin, base: string | null): Promise<Pending> {
  let raw: unknown;
  try { raw = JSON.parse(text); } catch { throw new Error("That file isn't valid JSON"); }
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) throw new Error("A plugin file is a JSON object");
  const manifest = parseManifest(await resolveSources(raw as Record<string, unknown>, base));
  const existing = getPlugin(manifest.id);
  if (existing && !sameOrigin(existing.origin, origin)) throw new Error(`A different plugin called ${manifest.id} is already installed (${originText(existing.origin)}). Remove it first if you want this one.`);
  return { manifest, origin, hash: await fingerprint(manifest), existing, added: existing ? addedPermissions(existing.manifest.permissions, manifest.permissions) : [] };
}

export async function prepareUrl(url: string): Promise<Pending> {
  const u = new URL(url, location.href).href;
  return prepare(await fetchText(u), { kind: "url", url: u }, u);
}

export function originText(o: PluginOrigin): string {
  if (o.kind === "builtin") return "built into Rove";
  if (o.kind === "file") return /\.json$/i.test(o.name) ? `from the file ${o.name}` : `from ${o.name}`;
  try { const u = new URL(o.url); return `from ${u.host}${u.pathname}`; } catch { return o.url; }
}

// ---------- per-plugin storage (rove.storage) ----------

/** A null-prototype map, so keys like "__proto__" are plain keys. */
function readData(id: string): Record<string, unknown> {
  const d = Object.create(null) as Record<string, unknown>;
  try {
    const v = JSON.parse(localStorage.getItem(DATA(id)) ?? "{}");
    if (v && typeof v === "object" && !Array.isArray(v)) Object.assign(d, v);
  } catch { /* start empty */ }
  return d;
}

export const pluginData = {
  get(id: string, key: string): unknown {
    const d = readData(id);
    return Object.hasOwn(d, key) ? d[key] : null;
  },
  keys(id: string): string[] {
    return Object.keys(readData(id));
  },
  set(id: string, key: string, value: unknown) {
    const d = readData(id);
    if (value === undefined || value === null) delete d[key];
    else d[key] = value;
    const text = JSON.stringify(d);
    if (text.length > STORAGE_QUOTA) throw new Error(`Plugin storage is full (${Math.round(STORAGE_QUOTA / 1024)} KB per plugin)`);
    localStorage.setItem(DATA(id), text);
  },
  size(id: string): number {
    return (localStorage.getItem(DATA(id)) ?? "").length;
  },
};
