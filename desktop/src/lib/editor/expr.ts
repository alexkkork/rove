// Reading the code around the cursor: the expression a "." or ":" follows,
// the call a "(" opens, and whether the cursor sits in a string argument.
// Pure functions over text and offsets, shared by completion, hover and
// parameter hints, and covered by expr.test.ts.
import { lex, type Tok } from "./lex.ts";

export type Segment =
  | { kind: "index"; name: string }
  | { kind: "method"; name: string; args: string[] | null }
  | { kind: "call"; args: string[] | null }
  | { kind: "key"; key: string | null };

/** A chain like game:GetService("Players").LocalPlayer: its head name and what follows. */
export interface Chain { head: string; segments: Segment[]; text: string }

/** How far back (in characters) the scanners look. */
const WINDOW = 4000;

function windowStart(text: string, offset: number): number {
  if (offset <= WINDOW) return 0;
  const nl = text.indexOf("\n", offset - WINDOW);
  return nl === -1 || nl >= offset ? offset - WINDOW : nl + 1;
}

/** The string-literal arguments of a call, or null when any argument isn't one. */
function literalArgs(toks: Tok[], open: number, close: number): string[] | null {
  const inner = toks.slice(open + 1, close);
  if (!inner.length) return [];
  const args: string[] = [];
  for (let i = 0; i < inner.length; i++) {
    const t = inner[i];
    if (t.kind === "string" && (i + 1 === inner.length || inner[i + 1].value === ",")) { args.push(t.value); i++; continue; }
    return null;
  }
  return args;
}

/** The chain ending with toks[last] (a name, ")" or "]"), or null. */
function chainEndingAt(toks: Tok[], last: number, text: string): Chain | null {
  const segments: Segment[] = [];
  let i = last;
  for (let guard = 0; guard < 64; guard++) {
    const t = toks[i];
    if (!t) return null;
    if (t.kind === "name") {
      const prev = toks[i - 1];
      if (prev && prev.kind === "op" && (prev.value === "." || prev.value === ":")) {
        const seg = segments[0];
        if (prev.value === ":" && seg && seg.kind === "call") segments[0] = { kind: "method", name: t.value, args: seg.args };
        else if (prev.value === ":") segments.unshift({ kind: "method", name: t.value, args: null });
        else segments.unshift({ kind: "index", name: t.value });
        i -= 2;
        continue;
      }
      return { head: t.value, segments, text: text.slice(t.start, toks[last].end) };
    }
    if (t.kind === "close") {
      const want = t.value === ")" ? "(" : t.value === "]" ? "[" : "{";
      let depth = 0;
      let j = i;
      for (; j >= 0; j--) {
        if (toks[j].kind === "close") depth++;
        else if (toks[j].kind === "open" && --depth === 0) break;
      }
      if (j < 0 || toks[j].value !== want || want === "{") return null;
      const before = toks[j - 1];
      if (!before || (before.kind !== "name" && before.kind !== "close")) return null;
      if (want === "(") segments.unshift({ kind: "call", args: literalArgs(toks, j, i) });
      else {
        const inner = toks.slice(j + 1, i);
        segments.unshift({ kind: "key", key: inner.length === 1 && inner[0].kind === "string" ? inner[0].value : null });
      }
      i = j - 1;
      continue;
    }
    if (t.kind === "string") {
      // f"literal" / f[[literal]]: a call with one string argument.
      const before = toks[i - 1];
      if (!before || (before.kind !== "name" && before.kind !== "close")) return null;
      segments.unshift({ kind: "call", args: [t.value] });
      i--;
      continue;
    }
    return null;
  }
  return null;
}

/**
 * The context of a member access at `offset`: the chain before the "." or ":"
 * and the partly typed member name. Null when the cursor isn't after one.
 */
export function memberAccess(text: string, offset: number): { chain: Chain; op: "." | ":"; partial: string } | null {
  const toks = lex(text, windowStart(text, offset), offset);
  let n = toks.length - 1;
  let partial = "";
  if (n >= 0 && toks[n].kind === "name" && toks[n].end === offset) { partial = toks[n].value; n--; }
  const op = toks[n];
  if (!op || op.kind !== "op" || (op.value !== "." && op.value !== ":")) return null;
  const chain = chainEndingAt(toks, n - 1, text);
  return chain ? { chain, op: op.value as "." | ":", partial } : null;
}

/** The chain that ends exactly at `end` (exclusive), e.g. for hovering a member. */
export function chainBefore(text: string, end: number): Chain | null {
  const toks = lex(text, windowStart(text, end), end);
  return toks.length ? chainEndingAt(toks, toks.length - 1, text) : null;
}

/** Parses a whole expression (a local's initializer) as a chain, or null if it isn't one. */
export function parseChain(expr: string): Chain | null {
  const toks = lex(expr).filter((t) => t.kind !== "comment");
  return toks.length ? chainEndingAt(toks, toks.length - 1, expr) : null;
}

export interface CallContext {
  /** The function being called. */
  callee: Chain;
  /** Which argument the cursor is in (0-based). */
  arg: number;
  /** Offset of the "(". */
  open: number;
}

/** The innermost unfinished call around `offset`, for parameter hints. */
export function callContext(text: string, offset: number): CallContext | null {
  const toks = lex(text, windowStart(text, offset), offset);
  const last = toks[toks.length - 1];
  if (last && (last.kind === "comment" || (last.kind === "string" && last.open))) return null;
  // Brackets still open at the cursor, with the commas seen at each level and
  // how many blocks (function bodies, do/then/repeat) were open when it opened.
  const stack: { tok: number; commas: number; blocks: number }[] = [];
  let blocks = 0;
  for (let i = 0; i < toks.length; i++) {
    const t = toks[i];
    if (t.kind === "open") stack.push({ tok: i, commas: 0, blocks });
    else if (t.kind === "close") stack.pop();
    else if (t.kind === "op" && t.value === "," && stack.length) stack[stack.length - 1].commas++;
    else if (t.kind === "keyword") {
      if (t.value === "function" || t.value === "do" || t.value === "then" || t.value === "repeat") blocks++;
      else if (t.value === "end" || t.value === "until") blocks = Math.max(0, blocks - 1);
    }
  }
  for (let s = stack.length - 1; s >= 0; s--) {
    const { tok, commas } = stack[s];
    // Inside a function body passed as an argument: hints for the outer call would be noise.
    if (toks[tok].value !== "(" || blocks > stack[s].blocks) return null;
    const callee = chainEndingAt(toks, tok - 1, text);
    if (!callee) return null;
    return { callee, arg: commas, open: toks[tok].start };
  }
  return null;
}

/** When the cursor is inside the first string argument of a call: the call and what's typed so far. */
export function stringArgument(text: string, offset: number): { callee: Chain; partial: string; quote: string } | null {
  const toks = lex(text, windowStart(text, offset), offset);
  const str = toks[toks.length - 1];
  if (!str || str.kind !== "string" || !str.open || str.end !== offset) return null;
  const open = toks[toks.length - 2];
  if (!open || open.kind !== "open" || open.value !== "(") return null;
  const callee = chainEndingAt(toks, toks.length - 3, text);
  return callee ? { callee, partial: text.slice(str.start + 1, offset), quote: text[str.start] } : null;
}

/** A dotted name for docs lookups ("task.wait", "Vector3.new"), when the chain is only plain indexing. */
export function dottedName(chain: Chain): string | null {
  if (chain.segments.some((s) => s.kind !== "index")) return null;
  return [chain.head, ...chain.segments.map((s) => (s as { name: string }).name)].join(".");
}
