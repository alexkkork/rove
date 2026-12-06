// Live autocomplete: when a client is selected on the execute page, typing
// "workspace." lists the real children of Workspace in that client. Each
// lookup is one tiny read-only script (index the path, list GetChildren
// names and classes) whose answer comes back tagged in the client's output,
// the same way Rove AI's explorer reads a game. Answers are cached for a
// while so the same path is asked once.
import { call } from "../ipc";
import { live, useStore } from "../store";
import type { LogLine } from "../types";
import type { PathStep } from "./api.ts";

export const LIVE_HEADER = "-- Rove editor: lists children for autocomplete (reads the game, changes nothing)";

export interface LiveNode { cls: string; children: [string, string][] }

const TTL = 30_000;
const cache = new Map<string, { at: number; node: LiveNode | null }>();
const pending = new Map<string, Promise<LiveNode | null>>();

/** A Luau string literal. */
function lua(s: string): string {
  return `"${s.replace(/[\\"\n\r\0-\x1f]/g, (c) => (c === "\\" ? "\\\\" : c === '"' ? '\\"' : `\\${c.charCodeAt(0).toString().padStart(3, "0")}`))}"`;
}

export function liveSource(steps: PathStep[], nonce: string): string {
  return `${LIVE_HEADER}
local NONCE, STEPS = ${lua(nonce)}, ${lua(JSON.stringify(steps.map((s) => [s.k, s.n])))}
local Http = game:GetService("HttpService")
local ok, out = pcall(function()
	local o = game
	for _, s in Http:JSONDecode(STEPS) do
		local k, n = s[1], s[2]
		if k == "s" then o = game:FindService(n) or game:FindFirstChild(n)
		elseif k == "c" then o = o:FindFirstChild(n)
		else o = o[n] end
		if typeof(o) ~= "Instance" then return nil end
	end
	local kids = {}
	for i, c in o:GetChildren() do
		if i > 300 then break end
		kids[i] = { c.Name, c.ClassName }
	end
	return Http:JSONEncode({ c = o.ClassName, k = kids })
end)
local text = ok and out or "null"
local parts = math.max(1, math.ceil(#text / 3000))
for i = 1, parts do
	print("[rove-ai " .. NONCE .. " " .. i .. "/" .. parts .. "] " .. text:sub((i - 1) * 3000 + 1, i * 3000) .. "|")
end
`;
}

const CHUNK = /^\[rove-ai ([a-z0-9]+) (\d+)\/(\d+)\] ([\s\S]*)\|$/;

/** The whole answer once every chunk tagged with nonce has arrived, else null. */
export function readAnswer(nonce: string, texts: string[]): string | null {
  const got = new Map<number, string>();
  let total = 0;
  for (const t of texts) {
    const m = CHUNK.exec(t);
    if (!m || m[1] !== nonce) continue;
    total = Number(m[3]);
    got.set(Number(m[2]), m[4]);
  }
  if (!total || got.size < total) return null;
  return Array.from({ length: total }, (_, i) => got.get(i + 1)).join("");
}

/** The selected client to read from: the first chosen one that's running with Luau ready. */
export function liveClient(): number | null {
  const { targets, instances } = useStore.getState();
  const i = instances.find((x) => targets.includes(x.id) && live(x) && x.luau_ready);
  return i ? i.id : null;
}

const keyOf = (client: number, steps: PathStep[]) => `${client}:${JSON.stringify(steps)}`;

/** What's already known about a path (no request). */
export function cachedNode(steps: PathStep[]): LiveNode | null | undefined {
  const client = liveClient();
  if (client == null) return undefined;
  const hit = cache.get(keyOf(client, steps));
  return hit && Date.now() - hit.at < TTL ? hit.node : undefined;
}

/** The class of the instance at a path, from cached answers (its parent's child list or its own). */
export function cachedClass(steps: PathStep[]): string | null {
  const own = cachedNode(steps);
  if (own) return own.cls;
  if (!steps.length) return null;
  const parent = cachedNode(steps.slice(0, -1));
  const name = steps[steps.length - 1].n;
  return parent?.children.find(([n]) => n === name)?.[1] ?? null;
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

/** Asks the selected client for the children at a path; null if there's no client or no answer in time. */
export function fetchNode(steps: PathStep[], timeout = 2500): Promise<LiveNode | null> {
  const client = liveClient();
  if (client == null) return Promise.resolve(null);
  const key = keyOf(client, steps);
  const hit = cache.get(key);
  if (hit && Date.now() - hit.at < TTL) return Promise.resolve(hit.node);
  const running = pending.get(key);
  if (running) return running;
  const job = (async () => {
    const nonce = `${Math.random().toString(36).slice(2, 9)}${Date.now().toString(36).slice(-4)}`.replace(/[^a-z0-9]/g, "x");
    try {
      const states = await call<{ id: number; state: string }[]>("execute", { ids: [client], source: liveSource(steps, nonce) });
      if (!states.some((s) => s.id === client && (s.state === "sent" || s.state === "queued"))) return null;
      const deadline = Date.now() + timeout;
      while (Date.now() < deadline) {
        await sleep(150);
        const lines = await call<LogLine[]>("logs_get", { instance: client, limit: 200 });
        const text = readAnswer(nonce, lines.filter((l) => l.instance === client && l.level === "print").map((l) => l.text));
        if (text == null) continue;
        const parsed = JSON.parse(text) as { c: string; k?: [string, string][] } | null;
        const node = parsed ? { cls: parsed.c, children: parsed.k ?? [] } : null;
        cache.set(key, { at: Date.now(), node });
        return node;
      }
    } catch {
      // No answer is fine: completion falls back to the API's members.
    } finally {
      pending.delete(key);
    }
    return null;
  })();
  pending.set(key, job);
  return job;
}
