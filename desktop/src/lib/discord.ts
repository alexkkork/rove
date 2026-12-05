// Discord sign-in for reports. Optional unless the owner turned "required"
// on: signed in, a person's reports carry their Discord name and follow them
// to any device. What is kept here is a token Rove's server signed (their
// Discord id and name), never anything of Discord's own.
import { create } from "zustand";

const API = (import.meta.env.VITE_ROVE_API as string | undefined)?.replace(/\/$/, "") ?? "";
const inDesktopApp = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
const SAVED_KEY = "rove:discord";
const NONCE_KEY = "rove:discord-nonce";
const JUST_KEY = "rove:discord-just";

/** True once, right after this tab came back from Discord signed in. */
export function justSignedIn(): boolean {
  try {
    const just = sessionStorage.getItem(JUST_KEY) === "1";
    sessionStorage.removeItem(JUST_KEY);
    return just;
  } catch {
    return false;
  }
}

export interface DiscordUser { id: string; name: string; avatar: string }
interface Saved { token: string; user: DiscordUser }

function saved(): Saved | null {
  try {
    const value = JSON.parse(localStorage.getItem(SAVED_KEY) ?? "null") as Saved | null;
    return value && typeof value.token === "string" && typeof value.user?.id === "string" ? value : null;
  } catch {
    return null;
  }
}

function save(value: Saved | null) {
  try {
    if (value) localStorage.setItem(SAVED_KEY, JSON.stringify(value));
    else localStorage.removeItem(SAVED_KEY);
  } catch {
    // Private windows: the sign-in then lasts only for this visit.
  }
}

/** The signed-in person's token, or "" when signed out. Sent along with
 *  reports and ticket calls. */
export function discordToken(): string {
  return useDiscord.getState().token;
}

function random(length: number, alphabet = "0123456789abcdef"): string {
  const bytes = crypto.getRandomValues(new Uint8Array(length));
  return [...bytes].map((b) => alphabet[b % alphabet.length]).join("");
}

async function post<T>(path: string, body: Record<string, unknown>): Promise<T> {
  if (inDesktopApp) {
    const { call } = await import("./ipc");
    return call<T>("discord_call", { path, body });
  }
  const r = await fetch(`${API}${path}`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
  const reply = (await r.json().catch(() => ({ ok: false, error: "Rove's server didn't answer" }))) as { ok: boolean; data?: T; error?: string };
  if (!reply.ok) throw new Error(reply.error || "Something went wrong");
  return reply.data as T;
}

let loadedAt = 0;
let waiting: ReturnType<typeof setInterval> | null = null;

export const useDiscord = create<{
  /** The owner set Discord sign-in up. */
  enabled: boolean;
  /** Reports are only taken from signed-in people. */
  required: boolean;
  /** The link that adds Rove's Discord bot, when the owner set one up. */
  bot: string;
  loaded: boolean;
  token: string;
  user: DiscordUser | null;
  /** Desktop app: the code to compare with the browser page while waiting. */
  code: string;
  error: string;
  load: (force?: boolean) => Promise<void>;
  signIn: () => Promise<void>;
  cancel: () => void;
  signOut: () => void;
}>((set, get) => ({
  enabled: false,
  required: false,
  bot: "",
  loaded: false,
  token: saved()?.token ?? "",
  user: saved()?.user ?? null,
  code: "",
  error: "",
  load: async (force = false) => {
    if (!force && Date.now() - loadedAt < 5 * 60_000) return;
    loadedAt = Date.now();
    try {
      const config = await post<{ enabled: boolean; required: boolean; bot?: string | null }>("/api/discord/config", {});
      set({ enabled: config.enabled, required: config.required, bot: typeof config.bot === "string" && config.bot.startsWith("https://discord.com/") ? config.bot : "", loaded: true });
      const { token } = get();
      if (token) {
        try {
          const user = await post<DiscordUser>("/api/discord/me", { token });
          save({ token, user });
          set({ user });
        } catch (e) {
          // Only a clear "no" signs out; a network hiccup keeps the sign-in.
          if (String((e as Error).message) === "signed-out") get().signOut();
        }
      }
    } catch {
      loadedAt = 0;
      set({ loaded: true });
    }
  },
  signIn: async () => {
    set({ error: "" });
    if (!inDesktopApp) {
      // The page makes up a value, keeps it for this tab, and takes a
      // sign-in back only together with it (see finishDiscord).
      const nonce = random(32);
      sessionStorage.setItem(NONCE_KEY, nonce);
      location.assign(`${API}/api/discord/start?return=${encodeURIComponent(location.origin + location.pathname)}&n=${nonce}`);
      return;
    }
    // Desktop app: the browser signs in at Discord and shows this code; the
    // app waits until the person confirms it there.
    const poll = random(32);
    const code = random(4, "ABCDEFGHJKLMNPQRSTUVWXYZ23456789");
    try {
      const { call } = await import("./ipc");
      await call("discord_open", { poll, code });
    } catch (e) {
      set({ error: String((e as Error).message ?? e) });
      return;
    }
    get().cancel();
    set({ code });
    const started = Date.now();
    waiting = setInterval(async () => {
      if (Date.now() - started > 10 * 60_000) return get().cancel();
      try {
        const reply = await post<{ pending?: boolean; token?: string; user?: DiscordUser }>("/api/discord/poll", { poll });
        if (reply.token && reply.user) {
          get().cancel();
          save({ token: reply.token, user: reply.user });
          set({ token: reply.token, user: reply.user });
          signedIn();
        }
      } catch {
        // Try again on the next tick.
      }
    }, 2500);
  },
  cancel: () => {
    if (waiting) clearInterval(waiting);
    waiting = null;
    set({ code: "" });
  },
  signOut: () => {
    linkBot(false, get().token);
    save(null);
    set({ token: "", user: null });
    signedIn();
  },
}));

/** Rove on the web: Rove's Discord bot may control this session for the
 *  signed-in account (see webLinkDiscord). */
function linkBot(on: boolean, token: string) {
  if (inDesktopApp || import.meta.env.VITE_ROVE_WEB !== "1" || !token) return;
  void import("./web").then((web) => web.webLinkDiscord(on, token)).catch(() => undefined);
}

/** The bot's "Link your account" button opens `/?link=discord`: sign in
 *  with Discord (which links this session), or, already signed in, link now. */
export function linkFromBot(): void {
  if (typeof window === "undefined") return;
  const params = new URLSearchParams(location.search);
  if (params.get("link") !== "discord") return;
  params.delete("link");
  const rest = params.toString();
  history.replaceState(null, "", location.pathname + (rest ? `?${rest}` : "") + location.hash);
  const { token, signIn } = useDiscord.getState();
  if (token) {
    linkBot(true, token);
    try { sessionStorage.setItem(JUST_KEY, "1"); } catch { /* no toast then */ }
  } else {
    void signIn();
  }
}

const listeners = new Set<() => void>();
/** Runs `fn` whenever someone signs in or out (their reports list changes). */
export function onDiscordChange(fn: () => void) {
  listeners.add(fn);
}
function signedIn() {
  listeners.forEach((fn) => fn());
}

/** On page load, back from Discord: `#discord=<token>&n=<value>`. The token
 *  is taken only with the value this tab made up before leaving, so a link
 *  somebody else prepared can't sign a person in as them. */
export function finishDiscord(): void {
  if (typeof window === "undefined" || !location.hash.includes("discord=")) return;
  const params = new URLSearchParams(location.hash.slice(1));
  const token = params.get("discord") ?? "";
  const nonce = params.get("n") ?? "";
  history.replaceState(null, "", location.pathname + location.search);
  let expected = "";
  try {
    expected = sessionStorage.getItem(NONCE_KEY) ?? "";
    sessionStorage.removeItem(NONCE_KEY);
  } catch {
    return;
  }
  if (!token || !expected || nonce !== expected) return;
  void post<DiscordUser>("/api/discord/me", { token })
    .then((user) => {
      save({ token, user });
      try { sessionStorage.setItem(JUST_KEY, "1"); } catch { /* no welcome toast then */ }
      useDiscord.setState({ token, user });
      linkBot(true, token);
      signedIn();
    })
    .catch(() => undefined);
}
