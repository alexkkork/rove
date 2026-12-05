// Rove AI's memory: short notes about the user that it keeps across chats
// (their main account, favourite games, settings they like, anything they
// asked it to remember). They are stored in this device's localStorage, one
// list per person: their Discord sign-in (so chats and notes follow them
// whichever Roblox account they use), or a Roblox user id only where
// Discord sign-in isn't set up. They go nowhere except inside Rove AI's own
// requests to rove.wtf, as a separate `memory` field the server shows Claude
// as user-written notes.
import { create } from "zustand";
import { useDiscord } from "../lib/discord";
import { looksLikeCookie } from "../lib/report";
import { useStore } from "../lib/store";
import { adoptChats } from "./history";

export const MAX_FACTS = 40;
export const MAX_FACT_CHARS = 200;
export type Fact = { id: string; text: string; at: number };

const ID = /^m\d{1,6}$/;
const key = (uid: Uid) => `rove:ai-memory:${uid}`;

/** Who Rove AI works for: "d" plus a Discord id, or (only without Discord sign-in) a Roblox user id. */
export type Uid = number | string;

/** Rove AI belongs to the Discord sign-in, never to a Roblox account's cookie: the same chats
 *  and notes whichever Roblox accounts are in Rove. Only where this server has no Discord
 *  sign-in at all does it fall back to the first Roblox account. */
export function currentUserId(): Uid | null {
  const discord = useDiscord.getState();
  if (discord.user?.id) {
    const uid = `d${discord.user.id}`;
    adoptRobloxHistory(uid);
    return uid;
  }
  if (discord.enabled) return null;
  const s = useStore.getState();
  return s.accounts.find((a) => a.status !== "expired")?.user_id ?? s.accounts[0]?.user_id ?? null;
}

/** Chats and notes this device kept under a Roblox account before Rove AI moved to Discord
 *  are moved over once, so nothing is lost. */
function adoptRobloxHistory(uid: string) {
  try {
    const done = `rove:ai-adopted:${uid}`;
    if (localStorage.getItem(done)) return;
    const ids = new Set<string>();
    for (let i = 0; i < localStorage.length; i++) {
      const m = /^rove:ai-(?:chats|memory):(\d+)$/.exec(localStorage.key(i) ?? "");
      if (m) ids.add(m[1]);
    }
    for (const rid of ids) {
      adoptChats(rid, uid);
      const mine = load(uid);
      const theirs = load(Number(rid));
      const seen = new Set(mine.map((f) => f.text.toLowerCase()));
      let next = 1 + Math.max(0, ...mine.map((f) => Number(f.id.slice(1))));
      for (const f of theirs) {
        if (mine.length >= MAX_FACTS || seen.has(f.text.toLowerCase())) continue;
        mine.push({ id: `m${next++}`, text: f.text, at: f.at });
        seen.add(f.text.toLowerCase());
      }
      if (mine.length) save(uid, mine);
    }
    localStorage.setItem(done, String(Date.now()));
  } catch {
    // storage full or unavailable: try again next time
  }
}

/** One line of plain text, at most MAX_FACT_CHARS characters. */
export function cleanFact(text: string): string {
  const flat = text.replace(/[\u0000-\u001f\u007f]+/g, " ").replace(/\s+/g, " ").trim();
  const chars = Array.from(flat);
  return chars.length > MAX_FACT_CHARS ? chars.slice(0, MAX_FACT_CHARS).join("").trimEnd() : flat;
}

/** Things memory must never hold: sign-in cookies, private server links, passwords. */
export function secretIn(text: string): string | null {
  if (looksLikeCookie(text) || /_\|WARNING:-DO-NOT-SHARE-THIS|roblosecurity|\b[0-9A-F]{200,}\b/i.test(text)) return "a Roblox sign-in cookie";
  if (/privateServerLinkCode|share\?code=|[?&]code=[0-9a-f]{20,}/i.test(text)) return "a private server link";
  if (/\bpass(word|wd)?\s*(is|:|=)/i.test(text)) return "a password";
  return null;
}

function load(uid: Uid | null): Fact[] {
  if (uid == null) return [];
  try {
    const raw = JSON.parse(localStorage.getItem(key(uid)) ?? "[]");
    if (!Array.isArray(raw)) return [];
    const seen = new Set<string>();
    const out: Fact[] = [];
    for (const f of raw) {
      if (!f || typeof f.text !== "string" || typeof f.id !== "string" || !ID.test(f.id) || seen.has(f.id)) continue;
      const text = cleanFact(f.text);
      if (!text) continue;
      seen.add(f.id);
      out.push({ id: f.id, text, at: Number(f.at) || 0 });
    }
    return out.slice(-MAX_FACTS);
  } catch {
    return [];
  }
}

function save(uid: Uid, facts: Fact[]) {
  try {
    if (facts.length) localStorage.setItem(key(uid), JSON.stringify(facts));
    else localStorage.removeItem(key(uid));
  } catch {
    throw new Error("This device's storage is full, so the note couldn't be saved.");
  }
}

type MemoryState = {
  uid: Uid | null;
  facts: Fact[];
  /** Reads the notes of the current user (call when the accounts may have changed). */
  sync: () => Fact[];
  add: (text: string) => { fact: Fact; existed: boolean };
  remove: (id: string) => Fact | null;
  clear: () => void;
};

export const useMemory = create<MemoryState>((set, get) => {
  const current = () => {
    const uid = currentUserId();
    if (uid !== get().uid) set({ uid, facts: load(uid) });
    return { uid, facts: get().facts };
  };
  return {
    uid: null,
    facts: [],
    sync: () => {
      const uid = currentUserId();
      const facts = load(uid);
      set({ uid, facts });
      return facts;
    },
    add: (raw) => {
      const { uid } = current();
      if (uid == null) throw new Error("Memory needs you signed in with Discord.");
      const facts = load(uid);
      const text = cleanFact(raw);
      if (Array.from(text).length < 3) throw new Error("That note is empty.");
      const secret = secretIn(text);
      if (secret) throw new Error(`That looks like ${secret}. Rove AI never remembers those.`);
      const same = facts.find((f) => f.text.toLowerCase() === text.toLowerCase());
      if (same) return { fact: same, existed: true };
      if (facts.length >= MAX_FACTS) throw new Error(`Memory is full (${MAX_FACTS} notes). Forget one first: ${facts.slice(0, 5).map((f) => `${f.id} “${f.text.slice(0, 40)}”`).join(", ")}…`);
      const next = 1 + Math.max(0, ...facts.map((f) => Number(f.id.slice(1))));
      const fact = { id: `m${next}`, text, at: Date.now() };
      const list = [...facts, fact];
      save(uid, list);
      set({ uid, facts: list });
      return { fact, existed: false };
    },
    remove: (id) => {
      const { uid } = current();
      if (uid == null) return null;
      const facts = load(uid);
      const gone = facts.find((f) => f.id === id) ?? null;
      if (!gone) return null;
      const list = facts.filter((f) => f.id !== id);
      save(uid, list);
      set({ uid, facts: list });
      return gone;
    },
    clear: () => {
      const { uid } = current();
      if (uid == null) return;
      save(uid, []);
      set({ uid, facts: [] });
    },
  };
});

/** The notes as the ask request carries them. */
export function memoryForRequest(): { id: string; text: string }[] {
  return useMemory.getState().sync().map(({ id, text }) => ({ id, text }));
}
