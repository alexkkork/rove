// The wizard's agent loop. Claude (through rove.wtf) picks the next step;
// the actions themselves run here, in the app, after the permission mode
// says they may.
import { create } from "zustand";
import { discordToken } from "../lib/discord";
import { inApp, inWeb } from "../lib/ipc";
import { useStore } from "../lib/store";
import { deleteChat as dropChat, loadChat, newChatId, saveChat } from "./history";
import { describeLearn, gamesInPlay, noteUsed, runLearn } from "./learn";
import { currentUserId, memoryForRequest } from "./memory";
import { describe, runTool, toolError, type Risk, type ToolInfo } from "./tools";
import { approvePluginTool, isPluginTool, pluginToolApproved, pluginToolLabel, pluginToolsField, runPluginTool } from "../plugins/skills";

export const API = "https://rove.wtf/api/rove";
/** Steps in one answer before Rove AI pauses (a safety net for runaway loops, not a task limit). */
const MAX_STEPS = 1000;
export type Mode = "ask" | "auto" | "bypass";
export const MODES: { id: Mode; label: string; hint: string }[] = [
  { id: "ask", label: "Ask first", hint: "Every action waits for your OK. Looking things up runs freely." },
  { id: "auto", label: "Auto-approve", hint: "Normal actions run on their own. Risky ones (leave all, removing things) still ask." },
  { id: "bypass", label: "Bypass permissions", hint: "Everything runs without asking, including risky actions." },
];

export type Block = { type: string; [k: string]: any };
export type Msg = { role: "user" | "assistant"; content: string | Block[] };
export type Item =
  | { id: number; kind: "user"; text: string }
  | { id: number; kind: "text"; text: string }
  | { id: number; kind: "tool"; name: string; label: string; input: any; risk: Risk; status: "waiting" | "approval" | "running" | "done" | "failed" | "denied"; result?: string; started?: number; ended?: number; forced?: boolean }
  | { id: number; kind: "error"; text: string }
  | { id: number; kind: "note"; text: string };

type NewItem = Item extends infer T ? (T extends Item ? Omit<T, "id"> : never) : never;

type State = {
  open: boolean;
  mode: Mode;
  tools: ToolInfo[];
  enabled: boolean | null;
  perHour: number;
  items: Item[];
  busy: boolean;
  noticeSeen: boolean;
  /** The saved chat this conversation belongs to (null until the first question). */
  chatId: string | null;
  setOpen: (open: boolean) => void;
  setMode: (mode: Mode) => void;
  loadConfig: () => Promise<void>;
  send: (text: string) => Promise<void>;
  stop: () => void;
  reset: () => void;
  /** Reopens a saved chat to read or continue it. */
  openChat: (id: string) => boolean;
  /** Deletes a saved chat; deleting the open one starts a new chat. */
  deleteChat: (id: string) => void;
  decide: (id: number, ok: boolean) => void;
  ackNotice: () => void;
};

const read = (key: string, fallback: string) => {
  try { return localStorage.getItem(key) ?? fallback; } catch { return fallback; }
};
const write = (key: string, value: string) => {
  try { localStorage.setItem(key, value); } catch { /* storage unavailable */ }
};

let nextId = 1;
let messages: Msg[] = [];
/** Bumped when the conversation is replaced, so a run still finishing can't write into the next one. */
let generation = 0;
let abort: AbortController | null = null;
const approvals = new Map<number, (ok: boolean) => void>();
const registered = new Set<string>();

/** Tell rove.wtf which Roblox accounts use Rove (shown on the admin page). */
export async function registerAccounts() {
  // The real app and Rove on the web report accounts; the plain browser
  // preview uses sample data.
  if (!inApp && !inWeb) return;
  for (const a of useStore.getState().accounts) {
    const key = `${a.user_id}:${a.name}`;
    if (!a.user_id || registered.has(key)) continue;
    registered.add(key);
    try {
      await fetch(`${API}?action=account`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ userId: a.user_id, name: a.name }) });
    } catch {
      registered.delete(key);
    }
  }
}

/** Skills that ask every time, even when permissions are bypassed: firing a game's remote can spend currency or flag the account. */
const ALWAYS_ASK = new Set(["fire_remote"]);
/** Skills that never ask: learn only writes Rove AI's own notes, and the Learned tab's switch decides whether it may. */
const NEVER_ASK = new Set(["learn"]);

function needsApproval(mode: Mode, risk: Risk, name?: string) {
  if (name && ALWAYS_ASK.has(name)) return true;
  if (name && NEVER_ASK.has(name)) return false;
  if (risk === "read") return false;
  if (mode === "bypass") return false;
  if (mode === "auto") return risk === "danger";
  return true;
}

export const useWizard = create<State>((set, get) => {
  const push = (item: NewItem) => {
    const full = { ...item, id: nextId++ } as Item;
    set((s) => ({ items: [...s.items, full] }));
    return full.id;
  };
  const patch = (id: number, change: Partial<Item>) =>
    set((s) => ({ items: s.items.map((i) => (i.id === id ? ({ ...i, ...change } as Item) : i)) }));
  /** Saves the conversation to this device's chat history. */
  const persist = () => {
    const { items, chatId } = get();
    if (!items.some((i) => i.kind === "user")) return;
    const id = chatId ?? newChatId();
    if (!chatId) set({ chatId: id });
    saveChat(currentUserId(), id, items, messages);
  };

  async function step(signal: AbortSignal): Promise<{ content: Block[]; stop_reason: string; stop_details?: any; lessons?: string[]; learn_tickets?: Record<string, string> } | { error: string }> {
    const userId = currentUserId();
    if (!userId) return { error: "Sign in with Discord to use Rove AI." };
    // Remembered notes travel only here, as their own field; rove.wtf shows them to Claude as the user's notes.
    const memory = memoryForRequest();
    // The games the clients are in, so rove.wtf can add the lessons learned about them.
    const games = gamesInPlay();
    let r: Response;
    try {
      r = await fetch(`${API}?action=ask`, { method: "POST", signal, headers: { "content-type": "application/json" }, body: JSON.stringify({ ...(typeof userId === "number" ? { userId } : { discord: discordToken() }), messages, ...(memory.length ? { memory } : {}), ...(games.length ? { games } : {}), ...pluginToolsField() }) });
    } catch (e) {
      if (signal.aborted) return { error: "Stopped." };
      return { error: "Couldn't reach rove.wtf. Check your connection and try again." };
    }
    const body = await r.json().catch(() => ({}));
    if (!r.ok) return { error: body.error || `The wizard failed (${r.status}).` };
    return body;
  }

  return {
    open: false,
    mode: (["ask", "auto", "bypass"].includes(read("rove:wizard-mode", "auto")) ? read("rove:wizard-mode", "auto") : "auto") as Mode,
    tools: [],
    enabled: null,
    perHour: 30,
    items: [],
    busy: false,
    noticeSeen: read("rove:wizard-notice", "") === "1",
    chatId: null,

    setOpen: (open) => {
      set({ open });
      if (open) {
        void get().loadConfig();
        void registerAccounts();
      }
    },
    setMode: (mode) => {
      write("rove:wizard-mode", mode);
      set({ mode });
      // Switching to a looser mode settles anything already waiting.
      for (const item of get().items) {
        if (item.kind === "tool" && item.status === "approval" && !item.forced && !needsApproval(mode, item.risk, item.name)) get().decide(item.id, true);
      }
    },
    ackNotice: () => {
      write("rove:wizard-notice", "1");
      set({ noticeSeen: true });
    },
    loadConfig: async () => {
      try {
        const r = await fetch(`${API}?action=config`);
        const j = await r.json();
        set({ tools: j.tools ?? [], enabled: !!j.enabled, perHour: j.perUserHourly ?? 30 });
      } catch {
        set({ enabled: null });
      }
    },
    reset: () => {
      get().stop();
      persist();
      generation++;
      messages = [];
      set({ items: [], chatId: null, busy: false });
    },
    openChat: (id) => {
      const chat = loadChat(currentUserId(), id);
      if (!chat) return false;
      get().stop();
      persist();
      generation++;
      messages = chat.messages;
      // Reopened items get negative ids: they show at once (no typing animation) and never clash with new ones.
      const items = chat.items.map((it, i) => ({ ...it, id: -(chat.items.length - i) }) as Item);
      set({ items, chatId: id, busy: false });
      return true;
    },
    deleteChat: (id) => {
      if (get().chatId === id) {
        get().stop();
        generation++;
        messages = [];
        set({ items: [], chatId: null, busy: false });
      }
      dropChat(currentUserId(), id);
    },
    stop: () => {
      abort?.abort();
      for (const [id, resolve] of approvals) {
        resolve(false);
        approvals.delete(id);
      }
    },
    decide: (id, ok) => {
      const resolve = approvals.get(id);
      if (resolve) {
        approvals.delete(id);
        resolve(ok);
      }
    },
    send: async (text) => {
      const question = text.trim();
      if (!question || get().busy) return;
      push({ kind: "user", text: question });
      /** Which answer this is in the chat (for the lessons it used and its thumbs). */
      const asked = get().items.filter((i) => i.kind === "user").length - 1;
      messages.push({ role: "user", content: question.slice(0, 8000) });
      set({ busy: true });
      abort = new AbortController();
      const signal = abort.signal;
      const gen = generation;
      const current = () => gen === generation;
      persist();
      let afterPlugin = false;
      try {
        // No practical step limit: long tasks run until Rove AI is done or you press stop.
        for (let turn = 0; turn < MAX_STEPS; turn++) {
          const reply = await step(signal);
          if (!current()) return;
          if ("error" in reply) {
            push({ kind: "error", text: reply.error });
            // Keep the conversation valid for the next question.
            if (messages.at(-1)?.role === "user" && typeof messages.at(-1)!.content === "string") messages.pop();
            else if (messages.at(-1)?.role === "user") messages.push({ role: "assistant", content: [{ type: "text", text: "(stopped)" }] });
            return;
          }
          // The assistant turn goes back exactly as received (thinking blocks included).
          messages.push({ role: "assistant", content: reply.content });
          noteUsed(get().chatId, asked, reply.lessons);
          for (const b of reply.content) if (b.type === "text" && b.text.trim()) push({ kind: "text", text: b.text });
          if (reply.stop_reason === "refusal") {
            push({ kind: "note", text: "The wizard won't help with that one." });
            return;
          }
          if (reply.stop_reason === "pause_turn") continue;
          const uses = reply.content.filter((b) => b.type === "tool_use");
          if (reply.stop_reason !== "tool_use" || !uses.length) return;
          const catalog = get().tools;
          const results: Block[] = [];
          for (const use of uses) {
            if (!current()) return;
            // Plugin skills are third-party: asked before each one's first use,
            // and after one has run, Rove's own actions in this run ask too.
            const plugin = isPluginTool(use.name);
            const risk: Risk = plugin ? "act" : catalog.find((t) => t.name === use.name)?.risk ?? "danger";
            const label = plugin ? pluginToolLabel(use.name) : use.name === "learn" ? describeLearn(use.input) : describe(use.name, use.input ?? {});
            const id = push({ kind: "tool", name: use.name, label, input: use.input, risk, status: "waiting" });
            let allowed = true;
            // Never settled by switching modes: the plugin rules ask regardless.
            const forced = (plugin && !pluginToolApproved(use.name)) || (afterPlugin && risk !== "read");
            if (forced || needsApproval(get().mode, risk, use.name)) {
              patch(id, { status: "approval", forced });
              allowed = await new Promise<boolean>((resolve) => approvals.set(id, resolve));
              if (allowed && plugin) approvePluginTool(use.name);
            }
            if (signal.aborted) allowed = false;
            if (!allowed) {
              patch(id, { status: "denied" });
              results.push({ type: "tool_result", tool_use_id: use.id, content: signal.aborted ? "The user stopped the wizard." : "The user declined this action.", is_error: true });
              continue;
            }
            patch(id, { status: "running", started: Date.now() });
            try {
              if (plugin) afterPlugin = true;
              // learn goes to rove.wtf with the ticket it gave for this exact call.
              const out = plugin ? await runPluginTool(use.name, use.input ?? {})
                : use.name === "learn" ? await runLearn(use.input ?? {}, reply.learn_tickets?.[use.id])
                : await runTool(use.name, use.input ?? {}, signal);
              if (!current()) return;
              patch(id, { status: "done", result: out, ended: Date.now() });
              results.push({ type: "tool_result", tool_use_id: use.id, content: out });
            } catch (e) {
              const why = toolError(e);
              patch(id, { status: "failed", result: why, ended: Date.now() });
              results.push({ type: "tool_result", tool_use_id: use.id, content: why, is_error: true });
            }
          }
          if (!current()) return;
          messages.push({ role: "user", content: results });
          persist();
          if (signal.aborted) {
            push({ kind: "note", text: "Stopped." });
            return;
          }
        }
        push({ kind: "note", text: `That was ${MAX_STEPS} steps, so the wizard paused. Say “continue” to keep going.` });
      } finally {
        if (current()) {
          abort = null;
          set({ busy: false });
          persist();
        }
      }
    },
  };
});
