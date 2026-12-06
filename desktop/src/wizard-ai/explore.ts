// Rove AI's game explorer and test runs: the Luau they send to a client and
// how their answers come back. The Luau lives in explore.lua and test-run.lua;
// this file prepends the arguments, and reads the tagged lines the client
// prints back out of the console. Nothing here touches the network or a
// secret: the code only reads the game the client is in (the explorer) or
// runs the script the agent is testing (test_script).
import EXPLORE_LUA from "./explore.lua?raw";
import TEST_LUA from "./test-run.lua?raw";
import FIRE_LUA from "./fire-remote.lua?raw";

export const EXPLORE_TOOLS = ["find_instances", "get_tree", "get_properties", "list_remotes", "list_scripts_in_game", "decompile"] as const;
export type ExploreTool = (typeof EXPLORE_TOOLS)[number];
export const isExploreTool = (name: string): name is ExploreTool => (EXPLORE_TOOLS as readonly string[]).includes(name);

/** A Luau string literal holding `s` exactly. */
export function luaString(s: string): string {
  let out = '"';
  for (const ch of s) {
    const c = ch.codePointAt(0)!;
    if (ch === "\\") out += "\\\\";
    else if (ch === '"') out += '\\"';
    else if (ch === "\n") out += "\\n";
    else if (ch === "\r") out += "\\r";
    else if (ch === "\t") out += "\\t";
    else if (c < 32 || c === 127) out += `\\${String(c).padStart(3, "0")}`;
    else out += ch;
  }
  return `${out}"`;
}

/** The text of a literal made by luaString (the browser preview reads sources back with it). */
export function unluaString(literal: string): string {
  const esc: Record<string, string> = { n: "\n", r: "\r", t: "\t" };
  return literal.slice(1, -1).replace(/\\(\d{3}|.)/g, (_, e: string) => (e.length === 3 ? String.fromCharCode(Number(e)) : esc[e] ?? e));
}

export const newNonce = () => `${Math.random().toString(36).slice(2, 9)}${Date.now().toString(36).slice(-4)}`.replace(/[^a-z0-9]/g, "x");

// ---------- the explorer ----------

export const EXPLORE_HEADER = "-- Rove AI explorer:";

/** Luau that runs one explorer tool with these arguments and prints its answer tagged with nonce. */
export function exploreSource(tool: ExploreTool, args: Record<string, unknown>, nonce: string): string {
  return `${EXPLORE_HEADER} ${tool} (reads the game, changes nothing)\n`
    + `local NONCE, TOOL, ARGS_JSON = ${luaString(nonce)}, ${luaString(tool)}, ${luaString(JSON.stringify(args))}\n`
    + EXPLORE_LUA;
}

const CHUNK = /^\[rove-ai ([a-z0-9]+) (\d+)\/(\d+)\] ([\s\S]*)\|$/;

/** The answer split into console lines, as explore.lua prints it (the browser preview uses this). */
export function chunkLines(nonce: string, text: string, size = 3000): string[] {
  const parts: string[] = [];
  for (let i = 0; i < text.length || !parts.length; i += size) parts.push(text.slice(i, i + size));
  return parts.map((p, i) => `[rove-ai ${nonce} ${i + 1}/${parts.length}] ${p}|`);
}

/** The whole answer once every chunk tagged with nonce has arrived, else null. */
export function readChunks(nonce: string, texts: string[]): string | null {
  const got = new Map<number, string>();
  let total = 0;
  for (const t of texts) {
    const m = CHUNK.exec(t);
    if (!m || m[1] !== nonce) continue;
    total = Number(m[3]);
    got.set(Number(m[2]), m[4]);
  }
  if (!total || got.size < total) return null;
  let out = "";
  for (let i = 1; i <= total; i++) {
    const part = got.get(i);
    if (part === undefined) return null;
    out += part;
  }
  return out;
}

/** The explorer's answer as the agent reads it: JSON, except a tree and decompiled code, which read better as text. */
export function formatExplore(tool: ExploreTool, answer: any, where: string): string {
  if (tool === "get_tree" && Array.isArray(answer?.lines)) {
    const head = `${where}: ${answer.path} (${answer.class}), ${answer.depth} level${answer.depth === 1 ? "" : "s"} deep. Each line is a name (bracketed when a path needs brackets) and its class.`;
    return [head, ...answer.lines, ...(answer.note ? [`(${answer.note})`] : [])].join("\n");
  }
  if (tool === "decompile" && typeof answer?.source === "string") {
    const more = answer.next_start_line
      ? `cut at line ${answer.to_line}: decompile again with start_line ${answer.next_start_line} for the rest`
      : "to the end";
    const head = `${where}: ${answer.path} (${answer.class}), lines ${answer.from_line}-${answer.to_line} of ${answer.total_lines} (${answer.total_chars} characters), ${more}.`;
    return `${head}\n${answer.source}${answer.next_start_line ? `\n-- … cut here (line ${answer.to_line} of ${answer.total_lines})` : ""}`;
  }
  return `${where}: ${JSON.stringify(answer)}`;
}

// ---------- firing a game remote (fire_remote, always asked first) ----------

export const FIRE_HEADER = "-- Rove AI fire_remote:";

/** The explorer's helpers (fail, emit, encode, paths, resolve) without its tools. */
export function explorePrelude(): string {
  const start = EXPLORE_LUA.indexOf("local HttpService");
  const end = EXPLORE_LUA.indexOf("-- ---------- values ----------");
  if (start < 0 || end < start) throw new Error("The explorer's path resolver is missing from this build.");
  return EXPLORE_LUA.slice(start, end);
}

/** Luau that fires (or invokes) one remote through the game's own remote, answering like the explorer. */
export function fireRemoteSource(args: { path: string; args: unknown[]; method?: string; timeout?: number }, nonce: string): string {
  // JSON null would leave a hole in a Luau array: send it as {"$nil":true} and say how many there are.
  // Keys starting with $ travel as "__rove_tag:" keys, because the client's own JSONDecode reads some
  // $-tagged objects (like {"$cframe":…}) as datatypes in its own format; fire-remote.lua turns them back.
  const retag = (v: unknown): unknown =>
    Array.isArray(v) ? v.map(retag)
    : v && typeof v === "object" ? Object.fromEntries(Object.entries(v).map(([k, x]) => [k.startsWith("$") ? `__rove_tag:${k.slice(1)}` : k, retag(x)]))
    : v;
  const list = args.args.map((v) => retag(v === null ? { $nil: true } : v));
  const body = { path: args.path, args: list, count: list.length, method: args.method, timeout: args.timeout };
  return `${FIRE_HEADER} ${args.path} (approved by the user)\n`
    + `local NONCE, ARGS_JSON = ${luaString(nonce)}, ${luaString(JSON.stringify(body))}\n`
    + explorePrelude() + FIRE_LUA;
}

// ---------- test runs ----------

export const TEST_HEADER = "-- Rove AI test run";

/** Luau that compiles and runs `source` under xpcall and reports how it went. */
export function testSource(source: string, nonce: string): string {
  return `${TEST_HEADER} ${nonce}\nlocal NONCE, SOURCE = ${luaString(nonce)}, ${luaString(source)}\n${TEST_LUA}`;
}

export type TestReport = {
  status: "ok" | "error" | "compile_error";
  seconds?: number;
  error?: string;
  line?: number;
  stack?: string[];
  returned?: string[];
};

const TEST_LINE = /^\[rove-ai-test ([a-z0-9]+)\] ([\s\S]*)$/;

/** What a test run's tagged lines say: whether it started, and its report once it finished. */
export function readTest(nonce: string, text: string): { start: true } | { report: TestReport } | null {
  const m = TEST_LINE.exec(text);
  if (!m || m[1] !== nonce) return null;
  if (m[2] === "start") return { start: true };
  try {
    const report = JSON.parse(m[2].replace(/\|$/, ""));
    return report && typeof report.status === "string" ? { report } : null;
  } catch {
    return null;
  }
}

/** The console line a test run prints for its report (the browser preview uses this). */
export const testLine = (nonce: string, body: "start" | TestReport) => `[rove-ai-test ${nonce}] ${body === "start" ? "start" : `${JSON.stringify(body)}|`}`;
