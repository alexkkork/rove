// Rove on the web: the same commands and events as the desktop app, served by
// rove-web on the Rove cloud server instead of Tauri.
//
// Every visitor has a private server session. Their Roblox cookies are kept
// here, in this browser's storage, and on the server only in memory; the
// server erases a session (and stops its clients) after ten idle minutes, and
// this file re-sends the saved cookies when the visitor comes back.

import { keepHwid, readKeptHwid } from "./hwid";

const BUILT_API = (import.meta.env.VITE_ROVE_API as string | undefined)?.replace(/\/$/, "") ?? "";
/** Rove's server. A page can point the app at another one at run time
 *  (rovesource.vercel.app/play sets `window.__ROVE_API__` to its private,
 *  signed-in server and refreshes it as its pass renews). */
function api(): string {
  const runtime = (globalThis as { __ROVE_API__?: unknown }).__ROVE_API__;
  return typeof runtime === "string" && runtime ? runtime.replace(/\/$/, "") : BUILT_API;
}
const SESSION_KEY = "rove:web:session";
const COOKIES_KEY = "rove:web:cookies";
const SETTINGS_KEY = "rove:web:settings";
const PROFILE_COOKIE = "rove_profile";
const PROFILE_KEY = "rove:web:profile";

/** The secret key of this browser's saved profile (settings, scripts, games,
 *  account labels). Kept in a cookie on this site, with a storage backup. */
function profileKey(): string | null {
  const m = document.cookie.match(/(?:^|;\s*)rove_profile=([a-f0-9]{64})/);
  return m?.[1] ?? load<string | null>(PROFILE_KEY, null);
}
function saveProfileKey(key: string) {
  document.cookie = `${PROFILE_COOKIE}=${key}; Path=/; Max-Age=${60 * 60 * 24 * 400}; SameSite=Lax; Secure`;
  store(PROFILE_KEY, key);
}

type Reply = { ok: boolean; data?: unknown; error?: string };

function load<T>(key: string, fallback: T): T {
  try {
    const raw = localStorage.getItem(key);
    return raw ? (JSON.parse(raw) as T) : fallback;
  } catch {
    return fallback;
  }
}
function store(key: string, value: unknown) {
  try {
    if (value == null) localStorage.removeItem(key);
    else localStorage.setItem(key, JSON.stringify(value));
  } catch {
    /* storage unavailable: the session still works until the tab closes */
  }
}

/** Saved sign-ins, keyed by Roblox user id. */
function savedCookies(): Record<string, string> {
  return load<Record<string, string>>(COOKIES_KEY, {});
}

let session: string | null = load<string | null>(SESSION_KEY, null);
/** Owner mode (a private rove-web with ROVE_WEB_OWNER_VAULT, e.g.
 *  rovesource /play): accounts live in the server's vault, not here. */
let owner = false;
export function webOwner(): boolean {
  return owner;
}
let starting: Promise<string> | null = null;

async function post(path: string, body: unknown, sid?: string): Promise<Response> {
  return fetch(`${api()}${path}`, {
    method: "POST",
    headers: { "content-type": "application/json", ...(sid ? { "x-rove-session": sid } : {}) },
    body: JSON.stringify(body ?? {}),
  });
}

/** The Discord sign-in this browser keeps (lib/discord.ts), if any. */
function discordSignIn(): string {
  const saved = load<{ token?: unknown } | null>("rove:discord", null);
  return typeof saved?.token === "string" ? saved.token : "";
}

/** Lets Rove's Discord bot control this session for the Discord account
 *  signed in here (only that account, and only this session). Called when a
 *  session starts and when the person signs in or out of Discord. */
export async function webLinkDiscord(on = true, token = discordSignIn()): Promise<void> {
  const sid = session;
  if (!sid || !token) return;
  try {
    await post("/api/rpc/discord_link", { token, on }, sid);
  } catch {
    /* the bot just can't reach this session until the next try */
  }
}

/** A fresh server session, with this browser's saved accounts put back. */
async function startSession(): Promise<string> {
  starting ??= (async () => {
    // The browser's kept HWID only matters for a profile that has none yet.
    const r = await post("/api/session", { profile: profileKey(), hwid: await readKeptHwid() });
    const reply = (await r.json().catch(() => ({ ok: false, error: "Rove's server didn't answer" }))) as Reply;
    if (!reply.ok) throw new Error(reply.error || "Could not start Rove");
    const { session: sid, profile, hwid, owner: isOwner } = reply.data as { session: string; profile: string; hwid?: string | null; owner?: boolean };
    owner = !!isOwner;
    keepHwid(hwid);
    session = sid;
    store(SESSION_KEY, sid);
    if (profile) saveProfileKey(profile);
    store(SETTINGS_KEY, null); // older builds kept settings here; the profile has them now
    const cookies = Object.values(savedCookies());
    if (owner) {
      // The server keeps everything: hand this browser's saved sign-ins to
      // the owner vault once, then forget them here.
      if (cookies.length) {
        const text = Object.entries(savedCookies()).map(([id, c]) => `${id}:${c}`).join("\n") + "\n";
        const job = `migrate${Date.now()}`;
        const r = await fetch(`${api()}/api/vault/import?job=${job}&offset=0&total=${text.length}&last=1`, {
          method: "POST", headers: { "content-type": "application/octet-stream", "x-rove-session": sid }, body: text,
        }).catch(() => null);
        const back = (await r?.json().catch(() => null)) as Reply | null;
        if (back?.ok) store(COOKIES_KEY, null);
      }
      void webLinkDiscord();
      return sid;
    }
    if (cookies.length) {
      const res = await post("/api/rpc/accounts_add", { cookies, group: null }, sid);
      const back = (await res.json().catch(() => null)) as Reply | null;
      // Forget sign-ins Roblox no longer accepts.
      if (back?.ok && Array.isArray(back.data)) {
        const keep: Record<string, string> = {};
        (back.data as { index: number; ok: boolean; user_id?: number }[]).forEach((row) => {
          if (row.ok && row.user_id) keep[String(row.user_id)] = cookies[row.index];
        });
        store(COOKIES_KEY, keep);
      }
    }
    void webLinkDiscord();
    return sid;
  })().finally(() => {
    starting = null;
  });
  return starting;
}

async function ensureSession(): Promise<string> {
  return session ?? startSession();
}

// Public Roblox lookups are kept in this browser for a day, so repeat
// searches never leave the device.
const CACHE_KEY = "rove:web:cache";
const CACHE_TTL: Record<string, number> = { games_search: 86_400_000, game_details: 86_400_000 };
type CacheRow = { at: number; data: unknown };
let cacheMem: Record<string, CacheRow> | null = null;
function cacheGet(key: string, ttl: number): unknown | undefined {
  cacheMem ??= load<Record<string, CacheRow>>(CACHE_KEY, {});
  const row = cacheMem[key];
  return row && Date.now() - row.at < ttl ? row.data : undefined;
}
function cachePut(key: string, data: unknown) {
  cacheMem ??= load<Record<string, CacheRow>>(CACHE_KEY, {});
  cacheMem[key] = { at: Date.now(), data };
  const keys = Object.keys(cacheMem);
  if (keys.length > 150) {
    keys.sort((a, b) => cacheMem![a].at - cacheMem![b].at).slice(0, keys.length - 150).forEach((k) => delete cacheMem![k]);
  }
  store(CACHE_KEY, cacheMem);
}

export async function webCall<T>(cmd: string, args: Record<string, unknown>, retried = false): Promise<T> {
  const ttl = CACHE_TTL[cmd];
  const cacheKey = ttl ? `${cmd}:${JSON.stringify(args).toLowerCase()}` : "";
  if (ttl) {
    const hit = cacheGet(cacheKey, ttl);
    if (hit !== undefined) return hit as T;
  }
  const sid = await ensureSession();
  const r = await post(`/api/rpc/${cmd}`, args, sid);
  const reply = (await r.json().catch(() => ({ ok: false, error: "Rove's server didn't answer" }))) as Reply;
  if (r.status === 401 && !retried) {
    // The server erased this session (the tab was away too long): start a
    // new one with the saved accounts, then repeat the call.
    session = null;
    await startSession();
    return webCall<T>(cmd, args, true);
  }
  if (!reply.ok && !retried && typeof reply.error === "string" && /^Unknown command\b/.test(reply.error) && await nothingRunning(sid)) {
    // This session began before a server update and is still on the older copy of Rove's
    // server. With no client running, nothing is lost by starting a new session, which the
    // updated server takes; the saved accounts come along.
    session = null;
    await startSession();
    return webCall<T>(cmd, args, true);
  }
  if (!reply.ok) throw reply.error || "Something went wrong";
  if (ttl) cachePut(cacheKey, reply.data);
  remember(cmd, args, reply.data);
  return reply.data as T;
}

/** True when the session has no client still running (ended ones don't count). */
async function nothingRunning(sid: string): Promise<boolean> {
  try {
    const r = await post("/api/rpc/instances_list", {}, sid);
    const reply = (await r.json()) as Reply;
    return reply.ok && Array.isArray(reply.data) && (reply.data as { ended_at?: number | null }[]).every((i) => i.ended_at != null);
  } catch {
    return false;
  }
}

/** Keep the browser's copy of sign-ins in step with the account list. */
function remember(cmd: string, args: Record<string, unknown>, data: unknown) {
  if (cmd === "app_info") owner = !!(data as { web?: { owner?: boolean } } | null)?.web?.owner;
  if (owner) return;
  if (cmd === "accounts_add" && Array.isArray(data)) {
    const cookies = (args.cookies as string[]) ?? [];
    const saved = savedCookies();
    for (const row of data as { index: number; ok: boolean; user_id?: number }[]) {
      if (row.ok && row.user_id && cookies[row.index]) saved[String(row.user_id)] = cookies[row.index].trim();
    }
    store(COOKIES_KEY, saved);
  } else if (cmd === "accounts_remove" && Array.isArray(data)) {
    const left = new Set((data as { user_id: number }[]).map((a) => String(a.user_id)));
    const saved = savedCookies();
    for (const id of Object.keys(saved)) if (!left.has(id)) delete saved[id];
    store(COOKIES_KEY, saved);
  }
}

// ---------- events ----------

type Listener = (payload: unknown) => void;
const listeners = new Map<string, Set<Listener>>();
let socket: WebSocket | null = null;
let backoff = 800;
let connectedBefore = false;

function connect() {
  if (socket || !api()) return;
  const ws = new WebSocket(api().replace(/^http/, "ws") + "/api/events");
  socket = ws;
  ws.onopen = async () => {
    try {
      ws.send(JSON.stringify({ session: await ensureSession() }));
      backoff = 800;
      // Events sent while the socket was down are gone: let listeners catch up.
      if (connectedBefore) listeners.get("rove://reconnected")?.forEach((cb) => cb(null));
      connectedBefore = true;
    } catch {
      ws.close();
    }
  };
  ws.onmessage = async (e) => {
    let msg: { event: string; payload?: unknown };
    try {
      msg = JSON.parse(e.data as string);
    } catch {
      return;
    }
    if (msg.event === "rove://session-expired") {
      // Start over cleanly: new session, saved accounts restored, fresh UI.
      session = null;
      store(SESSION_KEY, null);
      try {
        await startSession();
      } catch {
        /* reload shows the error */
      }
      location.reload();
      return;
    }
    listeners.get(msg.event)?.forEach((cb) => cb(msg.payload));
  };
  ws.onclose = () => {
    socket = null;
    const wait = backoff;
    backoff = Math.min(backoff * 1.7, 10000);
    setTimeout(connect, wait);
  };
}

export function webOn(event: string, cb: Listener): () => void {
  let set = listeners.get(event);
  if (!set) listeners.set(event, (set = new Set()));
  set.add(cb);
  connect();
  return () => set!.delete(cb);
}

/** Sign out of Rove on the web: forget this browser's accounts and session. */
export async function webForget() {
  try {
    if (session) await post("/api/rpc/instances_stop_all", {}, session);
  } catch {
    /* best effort */
  }
  store(COOKIES_KEY, null);
  store(SESSION_KEY, null);
  store(SETTINGS_KEY, null);
  store(PROFILE_KEY, null);
  document.cookie = `${PROFILE_COOKIE}=; Path=/; Max-Age=0; SameSite=Lax; Secure`;
  session = null;
}
// ---------- workspace files (raw bytes, not JSON) ----------

async function fileRequest(path: string, init: (sid: string) => RequestInit, retried = false): Promise<Response> {
  const sid = await ensureSession();
  const r = await fetch(`${api()}${path}`, init(sid));
  if (r.status === 401 && !retried) {
    session = null;
    await startSession();
    return fileRequest(path, init, true);
  }
  return r;
}

/** A workspace file's bytes, for saving to this computer. */
export async function webDownload(path: string): Promise<Blob> {
  const r = await fileRequest(`/api/files/download?path=${encodeURIComponent(path)}`, (sid) => ({ headers: { "x-rove-session": sid } }));
  if (!r.ok) {
    const reply = (await r.json().catch(() => null)) as Reply | null;
    throw reply?.error || "Could not download that file";
  }
  return r.blob();
}

/** Put a file from this computer into the workspace. */
export async function webUpload(path: string, file: Blob): Promise<void> {
  const r = await fileRequest(`/api/files/upload?path=${encodeURIComponent(path)}`, (sid) => ({
    method: "POST",
    headers: { "content-type": "application/octet-stream", "x-rove-session": sid },
    body: file,
  }));
  const reply = (await r.json().catch(() => null)) as Reply | null;
  if (!r.ok || !reply?.ok) throw reply?.error || (r.status === 413 ? "Files can be up to 100 MB" : "Could not upload that file");
}

// ---------- owner vault: file import and export ----------

/** Sends one piece of an account file to the owner vault. */
export async function webVaultImportChunk(q: { job: string; offset: number; total: number; last: boolean; group: string }, body: Blob): Promise<Record<string, unknown>> {
  const qs = `job=${encodeURIComponent(q.job)}&offset=${q.offset}&total=${q.total}&last=${q.last ? 1 : 0}&group=${encodeURIComponent(q.group)}`;
  const r = await fileRequest(`/api/vault/import?${qs}`, (sid) => ({
    method: "POST",
    headers: { "content-type": "application/octet-stream", "x-rove-session": sid },
    body,
  }));
  const reply = (await r.json().catch(() => null)) as Reply | null;
  if (!reply?.ok) throw reply?.error || `Upload failed (HTTP ${r.status})`;
  return reply.data as Record<string, unknown>;
}

/** A link that downloads every account in the owner vault (streamed). */
export async function webVaultExportUrl(): Promise<string> {
  const sid = await ensureSession();
  return `${api()}/api/vault/export?session=${encodeURIComponent(sid)}`;
}
