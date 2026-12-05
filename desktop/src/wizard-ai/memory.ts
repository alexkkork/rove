// Rove AI's memory: short notes about the user that it keeps across chats
// (their main account, favourite games, settings they like, anything they
// asked it to remember). They are stored in this device's localStorage, one
// list per Roblox user id, and go nowhere except inside Rove AI's own
// requests to rove.wtf, as a separate `memory` field the server shows Claude
// as user-written notes.
import { create } from "zustand";
import { useDiscord } from "../lib/discord";
import { looksLikeCookie } from "../lib/report";
import { useStore } from "../lib/store";

export const MAX_FACTS = 40;
export const MAX_FACT_CHARS = 200;
export type Fact = { id: string; text: string; at: number };

const ID = /^m\d{1,6}$/;
const key = (uid: Uid) => `rove:ai-memory:${uid}`;

/** Who Rove AI works for: a Roblox user id, or "d" plus a Discord id. */
export type Uid = number | string;

/** The first signed-in Roblox account (the one rove.wtf knows), else the Discord sign-in. */
export function currentUserId(): Uid | null {
  const s = useStore.getState();
  const roblox = s.accounts.find((a) => a.status !== "expired")?.user_id ?? s.accounts[0]?.user_id ?? null;
  if (roblox) return roblox;
  const discord = useDiscord.getState().user?.id;
  return discord ? `d${discord}` : null;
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
      if (uid == null) throw new Error("Memory needs a Roblox account in Rove or a Discord sign-in.");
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
