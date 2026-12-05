// The wizard's agent loop. Claude (through rove.wtf) picks the next step;
// the actions themselves run here, in the app, after the permission mode
// says they may.
import { create } from "zustand";
import { inApp, inWeb } from "../lib/ipc";
import { useStore } from "../lib/store";
import { describe, runTool, toolError, type Risk, type ToolInfo } from "./tools";

export const API = "https://rove.wtf/api/rove";
export type Mode = "ask" | "auto" | "bypass";
export const MODES: { id: Mode; label: string; hint: string }[] = [
  { id: "ask", label: "Ask first", hint: "Every action waits for your OK. Looking things up runs freely." },
  { id: "auto", label: "Auto-approve", hint: "Normal actions run on their own. Risky ones (leave all, removing things) still ask." },
  { id: "bypass", label: "Bypass permissions", hint: "Everything runs without asking, including risky actions." },
];

type Block = { type: string; [k: string]: any };
type Msg = { role: "user" | "assistant"; content: string | Block[] };
export type Item =
  | { id: number; kind: "user"; text: string }
  | { id: number; kind: "text"; text: string }
  | { id: number; kind: "tool"; name: string; label: string; input: any; risk: Risk; status: "waiting" | "approval" | "running" | "done" | "failed" | "denied"; result?: string }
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
  setOpen: (open: boolean) => void;
  setMode: (mode: Mode) => void;
  loadConfig: () => Promise<void>;
  send: (text: string) => Promise<void>;
  stop: () => void;
  reset: () => void;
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

function needsApproval(mode: Mode, risk: Risk) {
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

  async function step(signal: AbortSignal): Promise<{ content: Block[]; stop_reason: string; stop_details?: any } | { error: string }> {
    const userId = useStore.getState().accounts.find((a) => a.status !== "expired")?.user_id ?? useStore.getState().accounts[0]?.user_id;
    if (!userId) return { error: "Add a Roblox account on the Accounts page first. The wizard works for people signed in to Rove." };
    let r: Response;
    try {
      r = await fetch(`${API}?action=ask`, { method: "POST", signal, headers: { "content-type": "application/json" }, body: JSON.stringify({ userId, messages }) });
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
        if (item.kind === "tool" && item.status === "approval" && !needsApproval(mode, item.risk)) get().decide(item.id, true);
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
      messages = [];
      set({ items: [] });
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
      messages.push({ role: "user", content: question.slice(0, 8000) });
      set({ busy: true });
      abort = new AbortController();
      const signal = abort.signal;
      try {
        for (let turn = 0; turn < 24; turn++) {
          const reply = await step(signal);
          if ("error" in reply) {
            push({ kind: "error", text: reply.error });
            // Keep the conversation valid for the next question.
            if (messages.at(-1)?.role === "user" && typeof messages.at(-1)!.content === "string") messages.pop();
            else if (messages.at(-1)?.role === "user") messages.push({ role: "assistant", content: [{ type: "text", text: "(stopped)" }] });
            return;
          }
          // The assistant turn goes back exactly as received (thinking blocks included).
          messages.push({ role: "assistant", content: reply.content });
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
            const risk: Risk = catalog.find((t) => t.name === use.name)?.risk ?? "danger";
            const id = push({ kind: "tool", name: use.name, label: describe(use.name, use.input ?? {}), input: use.input, risk, status: "waiting" });
            let allowed = true;
            if (needsApproval(get().mode, risk)) {
              patch(id, { status: "approval" });
              allowed = await new Promise<boolean>((resolve) => approvals.set(id, resolve));
            }
            if (signal.aborted) allowed = false;
            if (!allowed) {
              patch(id, { status: "denied" });
              results.push({ type: "tool_result", tool_use_id: use.id, content: signal.aborted ? "The user stopped the wizard." : "The user declined this action.", is_error: true });
              continue;
            }
            patch(id, { status: "running" });
            try {
              const out = await runTool(use.name, use.input ?? {}, signal);
              patch(id, { status: "done", result: out });
              results.push({ type: "tool_result", tool_use_id: use.id, content: out });
            } catch (e) {
              const why = toolError(e);
              patch(id, { status: "failed", result: why });
              results.push({ type: "tool_result", tool_use_id: use.id, content: why, is_error: true });
            }
          }
          messages.push({ role: "user", content: results });
          if (signal.aborted) {
            push({ kind: "note", text: "Stopped." });
            return;
          }
        }
        push({ kind: "note", text: "That took a lot of steps, so the wizard paused. Say “continue” to keep going." });
      } finally {
        abort = null;
        set({ busy: false });
      }
    },
  };
});
