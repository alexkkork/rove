// The HWID Rove's clients report to websites (the Rove-Fingerprint header of
// `request`, from the Unified Naming Convention). The profile on Rove's side
// is the source of truth; this browser also keeps a copy in every place it
// can (a cookie for all of rove.wtf, localStorage, sessionStorage, IndexedDB
// and Cache Storage), so a lost profile or cleared cookie doesn't change it.
// Whichever copy survives restores the others.

const COOKIE = "rove_hwid";
const KEY = "rove:hwid";
const DB = "rove-keep";
const CACHE = "rove-keep";
const CACHE_URL = "/__rove_keep/hwid";

export const HWID_PATTERN = /^[A-Za-z0-9_-]{1,128}$/;
export const validHwid = (value: unknown): value is string => typeof value === "string" && HWID_PATTERN.test(value);

function cookieDomain(): string {
  const host = location.hostname;
  return host === "rove.wtf" || host.endsWith(".rove.wtf") ? "; Domain=rove.wtf" : "";
}

function fromCookie(): string | null {
  const m = document.cookie.match(/(?:^|;\s*)rove_hwid=([A-Za-z0-9_-]{1,128})/);
  return m?.[1] ?? null;
}

function fromStorage(storage: () => Storage): string | null {
  try {
    const v = storage().getItem(KEY);
    return validHwid(v) ? v : null;
  } catch {
    return null;
  }
}

function idb<T>(mode: IDBTransactionMode, run: (store: IDBObjectStore) => IDBRequest<T>): Promise<T | null> {
  return new Promise((resolve) => {
    try {
      const open = indexedDB.open(DB, 1);
      open.onupgradeneeded = () => open.result.createObjectStore("kv");
      open.onerror = () => resolve(null);
      open.onsuccess = () => {
        try {
          const tx = open.result.transaction("kv", mode);
          const req = run(tx.objectStore("kv"));
          req.onsuccess = () => resolve(req.result ?? null);
          req.onerror = () => resolve(null);
          tx.oncomplete = () => open.result.close();
        } catch {
          resolve(null);
        }
      };
    } catch {
      resolve(null);
    }
  });
}

async function fromCache(): Promise<string | null> {
  try {
    const res = await (await caches.open(CACHE)).match(CACHE_URL);
    const v = res ? await res.text() : null;
    return validHwid(v) ? v : null;
  } catch {
    return null;
  }
}

/** The HWID this browser kept, from the first place that still has it. */
export async function readKeptHwid(): Promise<string | null> {
  const quick = fromCookie() ?? fromStorage(() => localStorage) ?? fromStorage(() => sessionStorage);
  if (quick) return quick;
  const stored = await idb<string>("readonly", (s) => s.get("hwid") as IDBRequest<string>);
  if (validHwid(stored)) return stored;
  return fromCache();
}

let lastKept: string | null = null;

/** Saves `hwid` in every place this browser offers. */
export function keepHwid(hwid: string | null | undefined) {
  if (!validHwid(hwid) || hwid === lastKept) return;
  lastKept = hwid;
  try {
    document.cookie = `${COOKIE}=${hwid}; Path=/; Max-Age=${60 * 60 * 24 * 400}; SameSite=Lax; Secure${cookieDomain()}`;
  } catch { /* cookies blocked */ }
  for (const storage of [() => localStorage, () => sessionStorage]) {
    try { storage().setItem(KEY, hwid); } catch { /* storage blocked */ }
  }
  void idb("readwrite", (s) => s.put(hwid, "hwid"));
  void (async () => {
    try { await (await caches.open(CACHE)).put(CACHE_URL, new Response(hwid)); } catch { /* no Cache Storage */ }
  })();
}
