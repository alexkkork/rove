// Saved versions of scripts, kept on this device in IndexedDB: every save
// keeps a version, up to the last 50 per script. Autosaves while typing
// fold into one version per couple of minutes so they don't push real
// saves out; a version identical to the newest isn't kept twice.

export type VersionKind = "save" | "auto" | "run" | "restore" | "format";

export interface Version {
  key?: number;
  script: string;
  at: number;
  kind: VersionKind;
  source: string;
}

export const MAX_VERSIONS = 50;
/** Autosaves within this long of the newest autosave replace it. */
export const AUTO_WINDOW = 2 * 60_000;

/** What saving `next` does to a script's versions (oldest first): which to replace, which to drop. */
export function plan(existing: Version[], next: Version): { skip: boolean; replace: number | null; drop: number[] } {
  const newest = existing[existing.length - 1];
  if (newest && newest.source === next.source) return { skip: true, replace: null, drop: [] };
  const replace = newest && next.kind === "auto" && newest.kind === "auto" && next.at - newest.at < AUTO_WINDOW && newest.key != null ? newest.key : null;
  const count = existing.length + (replace == null ? 1 : 0);
  const drop = existing.slice(0, Math.max(0, count - MAX_VERSIONS)).map((v) => v.key!).filter((k) => k != null);
  return { skip: false, replace, drop };
}

export interface VersionStore {
  list(script: string): Promise<Version[]>;
  put(v: Version): Promise<number>;
  remove(keys: number[]): Promise<void>;
}

/** An in-memory store, for tests and when IndexedDB isn't available. */
export function memoryStore(): VersionStore {
  const rows = new Map<number, Version>();
  let next = 1;
  return {
    async list(script) {
      return [...rows.values()].filter((v) => v.script === script).sort((a, b) => a.at - b.at || a.key! - b.key!);
    },
    async put(v) {
      const key = v.key ?? next++;
      rows.set(key, { ...v, key });
      return key;
    },
    async remove(keys) {
      for (const k of keys) rows.delete(k);
    },
  };
}

function idbStore(): VersionStore {
  const open = new Promise<IDBDatabase>((resolve, reject) => {
    const req = indexedDB.open("rove-editor", 1);
    req.onupgradeneeded = () => {
      const store = req.result.createObjectStore("versions", { keyPath: "key", autoIncrement: true });
      store.createIndex("script", "script");
    };
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error);
  });
  const tx = async <T>(mode: IDBTransactionMode, f: (s: IDBObjectStore) => IDBRequest<T> | void): Promise<T> => {
    const db = await open;
    return new Promise<T>((resolve, reject) => {
      const t = db.transaction("versions", mode);
      const req = f(t.objectStore("versions"));
      t.oncomplete = () => resolve(req ? req.result : (undefined as T));
      t.onerror = () => reject(t.error);
    });
  };
  return {
    async list(script) {
      const rows = await tx<Version[]>("readonly", (s) => s.index("script").getAll(script));
      return rows.sort((a, b) => a.at - b.at || a.key! - b.key!);
    },
    put: (v) => tx<IDBValidKey>("readwrite", (s) => s.put(v)).then((k) => k as number),
    async remove(keys) {
      if (keys.length) await tx("readwrite", (s) => { for (const k of keys) s.delete(k); });
    },
  };
}

let store: VersionStore | null = null;
const getStore = () => (store ??= typeof indexedDB !== "undefined" ? idbStore() : memoryStore());

/** For tests: use another store. */
export function setVersionStore(s: VersionStore) {
  store = s;
}

const listeners = new Set<(script: string) => void>();
export function onVersions(f: (script: string) => void): () => void {
  listeners.add(f);
  return () => listeners.delete(f);
}

// One write at a time per script, so plans see each other's results.
const queues = new Map<string, Promise<unknown>>();

/** Keeps a version of a script (or folds an autosave into the newest one). */
export function keepVersion(script: string, source: string, kind: VersionKind, at = Date.now()): Promise<void> {
  const run = async () => {
    const s = getStore();
    const existing = await s.list(script);
    const next: Version = { script, at, kind, source };
    const p = plan(existing, next);
    if (p.skip) return;
    await s.put(p.replace != null ? { ...next, key: p.replace } : next);
    await s.remove(p.drop);
    for (const l of listeners) l(script);
  };
  const job = (queues.get(script) ?? Promise.resolve()).then(run, run).catch(() => {});
  queues.set(script, job);
  return job;
}

/** A script's versions, newest first. */
export async function versions(script: string): Promise<Version[]> {
  await queues.get(script);
  return (await getStore().list(script)).reverse();
}

/** Lines added and removed going from a to b (a multiset count, cheap enough for long scripts). */
export function lineDelta(a: string, b: string): { added: number; removed: number } {
  const counts = new Map<string, number>();
  for (const l of a.split("\n")) counts.set(l, (counts.get(l) ?? 0) + 1);
  let added = 0;
  for (const l of b.split("\n")) {
    const n = counts.get(l);
    if (n) counts.set(l, n - 1);
    else added++;
  }
  let removed = 0;
  for (const n of counts.values()) removed += n;
  return { added, removed };
}
