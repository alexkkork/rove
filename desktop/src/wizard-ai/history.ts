// Rove AI's past chats, kept in this device's localStorage per person (their
// Discord sign-in; see memory.ts currentUserId):
// a small index (title, times) and one entry per chat with what the page
// shows (items) and what Claude saw (messages), so a chat can be reopened and
// continued. The newest MAX_CHATS are kept; long tool results are shortened
// when saved so the whole history stays well inside the browser's storage.
import { create } from "zustand";
import type { Uid } from "./memory";
import type { Item, Msg } from "./agent";

export const MAX_CHATS = 30;
export type ChatMeta = { id: string; title: string; created: number; updated: number; steps: number };
type ChatBody = { v: 1; items: Item[]; messages: Msg[] };

const indexKey = (uid: Uid) => `rove:ai-chats:${uid}`;
const bodyKey = (uid: Uid, id: string) => `rove:ai-chat:${uid}:${id}`;
const CHAT_ID = /^c[a-z0-9]{6,24}$/;
/** Per saved chat; a chat over this is shortened harder. */
const CHAT_BUDGET = 350_000;

/** Bumped on every change so lists re-render. */
export const useHistory = create<{ version: number }>(() => ({ version: 0 }));
const bump = () => useHistory.setState((s) => ({ version: s.version + 1 }));

export const newChatId = () => `c${Date.now().toString(36)}${Math.random().toString(36).slice(2, 6)}`;

export function listChats(uid: Uid | null): ChatMeta[] {
  if (uid == null) return [];
  try {
    const raw = JSON.parse(localStorage.getItem(indexKey(uid)) ?? "[]");
    if (!Array.isArray(raw)) return [];
    return raw
      .filter((c) => c && typeof c.id === "string" && CHAT_ID.test(c.id) && typeof c.title === "string")
      .map((c) => ({ id: c.id, title: c.title, created: Number(c.created) || 0, updated: Number(c.updated) || 0, steps: Number(c.steps) || 0 }))
      .sort((a, b) => b.updated - a.updated);
  } catch {
    return [];
  }
}

const shorten = (text: string, max: number) => (text.length > max ? `${text.slice(0, max)}\n… (${text.length - max} more characters, trimmed when this chat was saved)` : text);

/** A copy that fits the budget: tool results first, then tool inputs (scripts) are shortened. */
function compact(items: Item[], messages: Msg[], max: number): ChatBody {
  const its = items.map((i) => (i.kind === "tool" && typeof i.result === "string" ? { ...i, result: shorten(i.result, max) } : i));
  const msgs = messages.map((m): Msg => {
    if (typeof m.content === "string") return m;
    return {
      ...m,
      content: m.content.map((b) => {
        if (b.type === "tool_result" && typeof b.content === "string") return { ...b, content: shorten(b.content, max) };
        return b;
      }),
    };
  });
  return { v: 1, items: its, messages: msgs };
}

function titleOf(items: Item[]): string {
  const first = items.find((i) => i.kind === "user");
  const text = first && "text" in first ? first.text.replace(/\s+/g, " ").trim() : "";
  return text ? (text.length > 80 ? `${text.slice(0, 79)}…` : text) : "Untitled chat";
}

function writeIndex(uid: Uid, list: ChatMeta[]) {
  localStorage.setItem(indexKey(uid), JSON.stringify(list));
}

/** Drops the oldest chats beyond keep (never the one named). */
function prune(uid: Uid, list: ChatMeta[], keep: number, except: string): ChatMeta[] {
  const sorted = [...list].sort((a, b) => b.updated - a.updated);
  const kept: ChatMeta[] = [];
  for (const c of sorted) {
    if (kept.length < keep || c.id === except) kept.push(c);
    else {
      try { localStorage.removeItem(bodyKey(uid, c.id)); } catch { /* storage unavailable */ }
    }
  }
  return kept;
}

/** Saves a chat (creating or updating it). Returns false when storage refused it even after making room. */
export function saveChat(uid: Uid | null, id: string, items: Item[], messages: Msg[]): boolean {
  if (uid == null || !CHAT_ID.test(id) || !items.some((i) => i.kind === "user")) return false;
  let body = JSON.stringify(compact(items, messages, 6000));
  for (const max of [2000, 600, 200]) {
    if (body.length <= CHAT_BUDGET) break;
    body = JSON.stringify(compact(items, messages, max));
  }
  const now = Date.now();
  let list = listChats(uid);
  const old = list.find((c) => c.id === id);
  const meta: ChatMeta = { id, title: titleOf(items), created: old?.created ?? now, updated: now, steps: items.filter((i) => i.kind === "tool").length };
  list = prune(uid, [meta, ...list.filter((c) => c.id !== id)], MAX_CHATS, id);
  // Out of room: drop the oldest chats one by one and try again.
  for (;;) {
    try {
      localStorage.setItem(bodyKey(uid, id), body);
      writeIndex(uid, list);
      bump();
      return true;
    } catch {
      if (list.length <= 1) {
        bump();
        return false;
      }
      list = prune(uid, list, list.length - 1, id);
      try { writeIndex(uid, list); } catch { /* still full */ }
    }
  }
}

/** A saved chat, made safe to continue: unfinished steps are marked stopped and the conversation ends on a whole turn. */
export function loadChat(uid: Uid | null, id: string): { items: Item[]; messages: Msg[] } | null {
  if (uid == null || !CHAT_ID.test(id)) return null;
  let body: ChatBody;
  try {
    body = JSON.parse(localStorage.getItem(bodyKey(uid, id)) ?? "null");
  } catch {
    return null;
  }
  if (!body || !Array.isArray(body.items) || !Array.isArray(body.messages)) return null;
  const items = body.items
    .filter((i) => i && typeof i.kind === "string")
    .map((i): Item => (i.kind === "tool" && ["running", "waiting", "approval"].includes(i.status) ? { ...i, status: "denied", result: i.result ?? "Stopped when the chat was closed." } : i));
  const messages = body.messages.filter((m) => m && (m.role === "user" || m.role === "assistant") && (typeof m.content === "string" || Array.isArray(m.content)));
  const last = messages.at(-1);
  if (last?.role === "assistant" && Array.isArray(last.content)) {
    const open = last.content.filter((b) => b.type === "tool_use");
    if (open.length) {
      messages.push({ role: "user", content: open.map((b) => ({ type: "tool_result", tool_use_id: b.id, content: "The chat was closed before this step ran.", is_error: true })) });
      messages.push({ role: "assistant", content: [{ type: "text", text: "(stopped)" }] });
    }
  } else if (last?.role === "user") {
    messages.push({ role: "assistant", content: [{ type: "text", text: "(stopped)" }] });
  }
  return { items, messages };
}

export function deleteChat(uid: Uid | null, id: string) {
  if (uid == null) return;
  try {
    localStorage.removeItem(bodyKey(uid, id));
    writeIndex(uid, listChats(uid).filter((c) => c.id !== id));
  } catch { /* storage unavailable */ }
  bump();
}

/** Moves the chats kept under one id (an old Roblox account) to another (the Discord sign-in);
 *  the newest MAX_CHATS of both are kept. */
export function adoptChats(from: Uid, to: Uid) {
  const theirs = listChats(from);
  if (!theirs.length) return;
  const mine = listChats(to);
  const have = new Set(mine.map((c) => c.id));
  const list = [...mine];
  for (const c of theirs) {
    if (have.has(c.id)) continue;
    const body = localStorage.getItem(bodyKey(from, c.id));
    if (!body) continue;
    localStorage.setItem(bodyKey(to, c.id), body);
    list.push(c);
  }
  writeIndex(to, prune(to, list, MAX_CHATS, ""));
  for (const c of theirs) localStorage.removeItem(bodyKey(from, c.id));
  localStorage.removeItem(indexKey(from));
  bump();
}
