// The fallback formatter, used when StyLua's WebAssembly can't load: it only
// re-indents lines by block depth and trims trailing spaces, and never
// touches the inside of long strings or block comments, so it can't change
// what a script does.
import { lex, type Tok } from "./lex.ts";

const OPENERS = new Set(["function", "do", "then", "repeat", "{", "(", "["]);
const CLOSERS = new Set(["end", "until", "}", ")", "]"]);

export function reindent(text: string, unit = "    "): string {
  const toks = lex(text);
  const lines = text.split("\n");
  // Offsets where each line starts.
  const starts: number[] = [0];
  for (let i = 0; i < lines.length - 1; i++) starts.push(starts[i] + lines[i].length + 1);
  const lineOf = (offset: number) => {
    let lo = 0, hi = starts.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (starts[mid] <= offset) lo = mid; else hi = mid - 1;
    }
    return lo;
  };

  // Lines that start inside a multi-line string or comment keep their text exactly.
  const frozen = new Uint8Array(lines.length);
  const byLine: Tok[][] = lines.map(() => []);
  for (const t of toks) {
    const first = lineOf(t.start);
    const last = lineOf(Math.max(t.start, t.end - 1));
    for (let l = first + 1; l <= last; l++) frozen[l] = 1;
    byLine[first].push(t);
  }

  // Each open block remembers the line it opened on; the indent of a line is
  // the number of distinct lines among the blocks open at its start, so
  // foo(function() … end) indents its body once, not twice.
  const stack: number[] = [];
  const out: string[] = [];
  const depth = () => {
    let n = 0;
    for (let i = 0; i < stack.length; i++) if (i === 0 || stack[i] !== stack[i - 1]) n++;
    return n;
  };
  for (let l = 0; l < lines.length; l++) {
    const line = lines[l];
    const toksHere = byLine[l];
    if (frozen[l]) {
      out.push(line);
    } else {
      // Leading closers (end, }, else …) belong to the outer level.
      let i = 0;
      let lead = 0;
      for (; i < toksHere.length; i++) {
        const v = toksHere[i].kind === "string" || toksHere[i].kind === "comment" ? "" : toksHere[i].value;
        if (CLOSERS.has(v) || v === "else" || v === "elseif") lead++;
        else break;
      }
      const saved = stack.slice();
      for (let k = 0; k < lead && stack.length; k++) stack.pop();
      const body = line.trim();
      out.push(body ? unit.repeat(depth()) + body : "");
      stack.length = 0;
      stack.push(...saved);
    }
    for (const t of toksHere) {
      if (t.kind === "string" || t.kind === "comment" || t.kind === "number" || t.kind === "name") continue;
      const v = t.value;
      if (v === "else") { stack.pop(); stack.push(l); continue; }
      if (v === "elseif") { stack.pop(); continue; }
      if (CLOSERS.has(v)) { stack.pop(); continue; }
      if (OPENERS.has(v)) stack.push(l);
    }
  }
  // Trailing spaces go, except where a long string or comment continues.
  return out.map((s, l) => (frozen[l + 1] ? s : s.replace(/[ \t]+$/, ""))).join("\n");
}
