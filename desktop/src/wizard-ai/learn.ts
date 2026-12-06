// Rove AI's learned lessons, the app side. Rove AI writes short lessons after
// tasks (the `learn` tool) and reads the relevant ones back in later chats.
// That is learned notes, not model training: the lessons live on rove.wtf per
// Discord account (lib/rove-ai-learn.mjs there), so they follow the person to
// every device and to the Discord bot, and the person can read, edit, turn off
// or delete each one in the Learned tab. Lessons several people learned
// independently become community notes that help everyone; the owner reviews
// those on rove.wtf/admin1.
//
// This file: the learn tool's runner (with the server's ticket that proves the
// call came from Rove AI), the games in play sent with each question, which
// lessons each answer used, thumbs up/down, and the Learned tab's data.
import { create } from "zustand";
import { discordToken, useDiscord } from "../lib/discord";
import { inApp, inWeb } from "../lib/ipc";
import { live, useStore } from "../lib/store";
import { currentUserId, type Uid } from "./memory";

const API = "https://rove.wtf/api/rove";
/** The plain browser preview has no rove.wtf session: it shows sample lessons. */
const preview = !inApp && !inWeb;

export type Lesson = {
  id: string; text: string; scope: "general" | "game"; placeId: number | null; game: string | null; tags: string[]; kind: "how-to" | "pitfall";
  uses: number; wins: number; losses: number; off: boolean; retired: boolean; source: "ai" | "user"; updated: string | null; lastUsed: string | null;
};
export type CommunityLesson = {
  id: string; text: string; scope: "general" | "game"; placeId: number | null; game: string | null; tags: string[]; people: number;
  wins: number; losses: number; retired: boolean; pinned: boolean; muted: boolean;
};

async function call<T = any>(body: Record<string, unknown>): Promise<T> {
  const discord = discordToken();
  if (!discord) throw new Error("Learning needs you signed in with Discord.");
  const r = await fetch(`${API}?action=lessons`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ discord, ...body }) });
  const j = await r.json().catch(() => ({}));
  if (!r.ok) throw new Error(j.error || `Rove AI's lessons failed (${r.status}).`);
  return j as T;
}

// ---------- with each question ----------

/** The games the user's clients are in, so the server can pick the lessons for them. */
export function gamesInPlay(): { placeId: number; name?: string }[] {
  const seen = new Set<number>();
  const out: { placeId: number; name?: string }[] = [];
  for (const i of useStore.getState().instances) {
    if (!live(i) || i.sandbox || !i.place_id || seen.has(i.place_id)) continue;
    seen.add(i.place_id);
    out.push({ placeId: i.place_id, ...(i.game_name ? { name: i.game_name.slice(0, 80) } : {}) });
    if (out.length >= 8) break;
  }
  return out;
}

// ---------- the learn tool ----------

/** Names of the user's own Roblox accounts: the server replaces them before a lesson can be shared. */
function ownNames(): string[] {
  const names = new Set<string>();
  for (const a of useStore.getState().accounts) {
    if (a.name) names.add(a.name);
    if (a.display_name) names.add(a.display_name);
  }
  for (const i of useStore.getState().instances) {
    if (i.user_name) names.add(i.user_name);
    if (i.display_name) names.add(i.display_name);
  }
  return [...names].slice(0, 60);
}

export function describeLearn(input: any): string {
  const n = Array.isArray(input?.lessons) ? input.lessons.length : 0;
  if (n === 1) return `Learn “${String(input.lessons[0]?.text ?? "").slice(0, 70)}”`;
  if (n > 1) return `Learn ${n} lessons from this task`;
  return "Note which lessons helped";
}

/** Runs the learn tool: the input goes back exactly as Rove AI wrote it, with the server's ticket for it. */
export async function runLearn(input: any, ticket: string | undefined): Promise<string> {
  if (preview) return "Learned (preview: nothing was saved).";
  const r = await call<{ message: string }>({ op: "learn", input, ...(ticket ? { ticket } : {}), names: ownNames() });
  void useLearned.getState().refresh();
  return r.message;
}

// ---------- which lessons each answer used, and thumbs ----------

const usedKey = (uid: Uid) => `rove:ai-lessons-used:${uid}`;
const ratedKey = (uid: Uid) => `rove:ai-rated:${uid}`;
const readMap = (key: string): Record<string, any> => {
  try { const v = JSON.parse(localStorage.getItem(key) ?? "{}"); return v && typeof v === "object" ? v : {}; } catch { return {}; }
};
const writeMap = (key: string, map: Record<string, any>, max = 300) => {
  const keys = Object.keys(map);
  for (const k of keys.slice(0, Math.max(0, keys.length - max))) delete map[k];
  try { localStorage.setItem(key, JSON.stringify(map)); } catch { /* storage full: thumbs still count on the server */ }
};
export const answerKey = (chatId: string, turn: number) => `${chatId}#${turn}`;

/** Remembers the lessons the server showed Rove AI for one answer (every step adds to it). */
export function noteUsed(chatId: string | null, turn: number, ids: unknown) {
  const uid = currentUserId();
  if (!chatId || uid == null || !Array.isArray(ids) || !ids.length) return;
  const map = readMap(usedKey(uid));
  const k = answerKey(chatId, turn);
  map[k] = [...new Set([...(map[k] ?? []), ...ids.filter((x) => typeof x === "string")])].slice(0, 40);
  writeMap(usedKey(uid), map);
}

export type Vote = "up" | "down" | null;
type RatingState = { version: number; rate: (chatId: string, turn: number, vote: Vote) => Promise<void> };
export const useRatings = create<RatingState>((set) => ({
  version: 0,
  rate: async (chatId, turn, vote) => {
    const uid = currentUserId();
    if (uid == null) return;
    const k = answerKey(chatId, turn);
    const rated = readMap(ratedKey(uid));
    const before = rated[k] ?? null;
    if (vote) rated[k] = vote; else delete rated[k];
    writeMap(ratedKey(uid), rated, 500);
    set((s) => ({ version: s.version + 1 }));
    if (preview || !discordToken()) return;
    try {
      await call({ op: "feedback", key: k, good: vote === "up" ? true : vote === "down" ? false : null, ids: readMap(usedKey(uid))[k] ?? [] });
    } catch {
      // Put the old vote back so the buttons say what the server has.
      const again = readMap(ratedKey(uid));
      if (before) again[k] = before; else delete again[k];
      writeMap(ratedKey(uid), again, 500);
      set((s) => ({ version: s.version + 1 }));
    }
  },
}));
export function voteFor(chatId: string | null, turn: number): Vote {
  const uid = currentUserId();
  if (!chatId || uid == null) return null;
  return readMap(ratedKey(uid))[answerKey(chatId, turn)] ?? null;
}

// ---------- the Learned tab ----------

type LearnedState = {
  loaded: boolean; loading: boolean; error: string | null;
  learn: boolean; shared: boolean; lessons: Lesson[]; community: CommunityLesson[];
  refresh: () => Promise<void>;
  setLearn: (on: boolean) => Promise<void>;
  edit: (id: string, text: string) => Promise<void>;
  toggle: (id: string, off: boolean) => Promise<void>;
  remove: (id: string) => Promise<void>;
  clear: () => Promise<void>;
};

const SAMPLE: { lessons: Lesson[]; community: CommunityLesson[] } = {
  lessons: [
    { id: "L7kq2xa", text: "In weird strict dad, press MenuPlay, then walk into Chapter 1 Gate; the round starts after a teleport into place 14787381917", scope: "game", placeId: 14214145574, game: "weird strict dad", tags: ["menu", "teleport"], kind: "how-to", uses: 6, wins: 3, losses: 0, off: false, retired: false, source: "ai", updated: new Date(Date.now() - 2 * 86400_000).toISOString(), lastUsed: new Date(Date.now() - 3600_000).toISOString() },
    { id: "L3mfp0z", text: "click_gui by name fails on this game's shop; read_gui and click the button by its element id instead", scope: "game", placeId: 14214145574, game: "weird strict dad", tags: ["gui"], kind: "pitfall", uses: 2, wins: 1, losses: 0, off: false, retired: false, source: "ai", updated: new Date(Date.now() - 86400_000).toISOString(), lastUsed: null },
    { id: "L9cc1ra", text: "join_server needs a job id from list_servers, not a place id; search the game first when only the name is known", scope: "general", placeId: null, game: null, tags: ["servers"], kind: "how-to", uses: 11, wins: 4, losses: 1, off: false, retired: false, source: "ai", updated: new Date(Date.now() - 6 * 86400_000).toISOString(), lastUsed: new Date(Date.now() - 7200_000).toISOString() },
    { id: "L0zt8wd", text: "Sandbox clients have no Roblox connection, so HttpService calls in a test there always fail", scope: "general", placeId: null, game: null, tags: ["sandbox"], kind: "pitfall", uses: 3, wins: 0, losses: 3, off: false, retired: true, source: "ai", updated: new Date(Date.now() - 12 * 86400_000).toISOString(), lastUsed: null },
  ],
  community: [
    { id: "Sx81kqa", text: "In Doors, the elevator leaves 30 seconds after the first player joins; queue early", scope: "game", placeId: 6516141723, game: "Doors", tags: ["elevator"], people: 4, wins: 3, losses: 0, retired: false, pinned: false, muted: false },
    { id: "Sp20mzz", text: "wait_for_client after a teleport can report the lobby place for a few seconds; check list_clients again", scope: "general", placeId: null, game: null, tags: ["teleport"], people: 3, wins: 5, losses: 1, retired: false, pinned: true, muted: false },
  ],
};

export const useLearned = create<LearnedState>((set, get) => {
  const run = async (body: Record<string, unknown>) => {
    if (preview) return;
    await call(body);
  };
  return {
    loaded: false, loading: false, error: null, learn: true, shared: true, lessons: [], community: [],
    refresh: async () => {
      if (preview) { set({ loaded: true, ...SAMPLE }); return; }
      if (!useDiscord.getState().user) { set({ loaded: true, lessons: [], community: [], error: null }); return; }
      set({ loading: true });
      try {
        const r = await call<{ learn: boolean; shared: boolean; lessons: Lesson[]; community: CommunityLesson[] }>({ op: "list" });
        set({ loaded: true, loading: false, error: null, learn: r.learn, shared: r.shared, lessons: r.lessons ?? [], community: r.community ?? [] });
      } catch (e) {
        set({ loaded: true, loading: false, error: e instanceof Error ? e.message : String(e) });
      }
    },
    setLearn: async (on) => {
      const before = get().learn;
      set({ learn: on });
      try { await run({ op: "settings", learn: on }); } catch (e) { set({ learn: before, error: e instanceof Error ? e.message : String(e) }); }
    },
    edit: async (id, text) => {
      await run({ op: "edit", id, text });
      set((s) => ({ lessons: s.lessons.map((l) => (l.id === id ? { ...l, text: text.trim(), source: "user" } : l)) }));
    },
    toggle: async (id, off) => {
      if (id.startsWith("S")) {
        set((s) => ({ community: s.community.map((l) => (l.id === id ? { ...l, muted: off } : l)) }));
        try { await run({ op: "toggle", id, off }); } catch (e) { set((s) => ({ community: s.community.map((l) => (l.id === id ? { ...l, muted: !off } : l)), error: String((e as Error).message ?? e) })); }
        return;
      }
      set((s) => ({ lessons: s.lessons.map((l) => (l.id === id ? { ...l, off, ...(off ? {} : { retired: false }) } : l)) }));
      try { await run({ op: "toggle", id, off }); } catch (e) { void get().refresh(); set({ error: String((e as Error).message ?? e) }); }
    },
    remove: async (id) => {
      set((s) => ({ lessons: s.lessons.filter((l) => l.id !== id) }));
      try { await run({ op: "delete", id }); } catch (e) { void get().refresh(); set({ error: String((e as Error).message ?? e) }); }
    },
    clear: async () => {
      set({ lessons: [] });
      try { await run({ op: "clear" }); } catch (e) { void get().refresh(); set({ error: String((e as Error).message ?? e) }); }
    },
  };
});

/** Thumbs show for a Discord sign-in (the votes go to rove.wtf) and in the browser preview. */
export function canRate(): boolean {
  return preview || !!discordToken();
}
