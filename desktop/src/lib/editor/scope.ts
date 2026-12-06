// Questions about a checked script's symbols at a position: which locals are
// visible there and which declaration a name refers to. Positions are
// Monaco's (1-based lines, UTF-16 columns), as analyzer.ts produces them.
import type { Analysis, LuauField, LuauSymbol, Range } from "./analyzer.ts";

const before = (l1: number, c1: number, l2: number, c2: number) => l1 < l2 || (l1 === l2 && c1 <= c2);

export function inRange(r: Range, line: number, col: number): boolean {
  return before(r.line, r.col, line, col) && before(line, col, r.endLine, r.endCol);
}

/** The symbols usable at a position, innermost first, one per name. */
export function visibleSymbols(a: Analysis, line: number, col: number): LuauSymbol[] {
  const seen = new Map<string, LuauSymbol>();
  for (const s of a.symbols) {
    if (!inRange(s.scope, line, col)) continue;
    const prev = seen.get(s.name);
    // Later scope starts are inner (shadowing) declarations.
    if (!prev || before(prev.scope.line, prev.scope.col, s.scope.line, s.scope.col)) seen.set(s.name, s);
  }
  return [...seen.values()].sort((x, y) => (before(x.scope.line, x.scope.col, y.scope.line, y.scope.col) ? 1 : -1));
}

/** The declaration `name` refers to at a position (or the one declared right there). */
export function definitionOf(a: Analysis, name: string, line: number, col: number): LuauSymbol | null {
  for (const s of a.symbols) if (s.name === name && inRange(s.decl, line, col)) return s;
  return visibleSymbols(a, line, col).find((s) => s.name === name) ?? null;
}

/** Fields assigned on a local table: { a = 1 }, t.b = 2, function t.c() end. */
export function fieldsOf(a: Analysis, symbol: LuauSymbol): LuauField[] {
  const index = a.symbols.indexOf(symbol);
  const seen = new Set<string>();
  return a.fields.filter((f) => f.symbol === index && !seen.has(f.name) && seen.add(f.name));
}
