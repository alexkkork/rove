// Runs luau-check.wasm (Luau's own parser plus a few lints, built from
// scripts/luau-check) over a script and turns its answer into editor
// positions: 1-based lines and UTF-16 columns, as Monaco counts them.
// Plain TypeScript with no DOM or Monaco imports, so the worker and the unit
// tests (node --test) share it.

export type Severity = "error" | "warning" | "hint";
export type LintCode = "UnknownGlobal" | "LocalUnused" | "FunctionUnused" | "ImportUnused" | "DeprecatedGlobal";

export interface Range { line: number; col: number; endLine: number; endCol: number }

export interface Diagnostic extends Range {
  message: string;
  severity: Severity;
  /** Lints only; syntax errors have none. */
  code?: LintCode;
}

/** What a symbol is: 0 local, 1 local function, 2 parameter, 3 loop variable, 4 global function, 5 global assigned in the script. */
export type SymbolKind = 0 | 1 | 2 | 3 | 4 | 5;

export interface LuauSymbol {
  name: string;
  kind: SymbolKind;
  decl: Range;
  /** Where the name can be used: from its declaration to the end of its block. */
  scope: Range;
  /** Functions: the parameter list "(a, b)"; locals: the initializer. */
  a: Range | null;
  /** Functions: the return annotation; locals: the type annotation. */
  b: Range | null;
}

export interface LuauField {
  symbol: number;
  name: string;
  kind: 0 | 1;
  decl: Range;
  /** The parameter list when the field is a function. */
  args: Range | null;
}

export interface Analysis {
  diagnostics: Diagnostic[];
  symbols: LuauSymbol[];
  fields: LuauField[];
  /** Milliseconds the check took (parse and walk, inside WebAssembly). */
  ms: number;
}

type Raw = {
  e: [number, number, number, number, string][];
  w: [number, number, number, number, LintCode, string][];
  s: [string, SymbolKind, number, number, number, number, number, number, number, number, 0 | number[], 0 | number[]][];
  f: [number, string, 0 | 1, number, number, number, number, 0 | number[]][];
};

interface Exports {
  memory: WebAssembly.Memory;
  _initialize?: () => void;
  rv_alloc(size: number): number;
  rv_free(ptr: number): void;
  rv_globals(ptr: number, size: number): void;
  rv_check(ptr: number, size: number): number;
  rv_result_size(): number;
  rv_fatal_line(): number;
  rv_fatal_col(): number;
  rv_fatal_message(): number;
}

const MAX_DIAGNOSTICS = 300;

/** The WASI calls the C++ runtime links in. None is used on the checker's path. */
const wasiStubs = {
  wasi_snapshot_preview1: {
    fd_close: () => 0,
    fd_seek: () => 0,
    fd_write: () => 0,
    random_get: () => 0,
  },
};

/** Maps Luau's (0-based line, UTF-8 byte column) to Monaco's (1-based line, UTF-16 column). */
export class Positions {
  private starts: number[] = [0];
  private wide = new Map<number, boolean>();
  private text: string;
  constructor(text: string) {
    this.text = text;
    for (let i = text.indexOf("\n"); i !== -1; i = text.indexOf("\n", i + 1)) this.starts.push(i + 1);
  }
  get lineCount() { return this.starts.length; }
  lineText(line0: number): string {
    const start = this.starts[line0] ?? this.text.length;
    const next = this.starts[line0 + 1];
    return this.text.slice(start, next === undefined ? undefined : next - 1);
  }
  /** UTF-16 column (1-based) for a 0-based line and UTF-8 byte column. */
  col(line0: number, byteCol: number): number {
    if (line0 >= this.starts.length) return 1;
    let wide = this.wide.get(line0);
    if (wide === undefined) {
      wide = /[^\x00-\x7f]/.test(this.lineText(line0));
      this.wide.set(line0, wide);
    }
    if (!wide) return byteCol + 1;
    const text = this.lineText(line0);
    let bytes = 0;
    let i = 0;
    while (i < text.length && bytes < byteCol) {
      const c = text.codePointAt(i)!;
      bytes += c < 0x80 ? 1 : c < 0x800 ? 2 : c < 0x10000 ? 3 : 4;
      i += c > 0xffff ? 2 : 1;
    }
    return i + 1;
  }
  range(l: number, c: number, el: number, ec: number): Range {
    // Luau marks "past the end" with huge positions (scopes that run to the end of the file).
    const last = this.starts.length - 1;
    if (el > last) { el = last; ec = Number.MAX_SAFE_INTEGER; }
    const endCol = ec === Number.MAX_SAFE_INTEGER ? this.lineText(el).length + 1 : this.col(el, ec);
    return { line: l + 1, col: this.col(l, c), endLine: el + 1, endCol };
  }
  /** The text inside a range from this source. */
  slice(r: Range): string {
    const from = (this.starts[r.line - 1] ?? this.text.length) + r.col - 1;
    const to = (this.starts[r.endLine - 1] ?? this.text.length) + r.endCol - 1;
    return this.text.slice(from, to);
  }
}

export class LuauChecker {
  private ex!: Exports;
  private buffer = 0;
  private capacity = 0;
  private globals: string[] = [];
  private encoder = new TextEncoder();
  private decoder = new TextDecoder();

  private module: WebAssembly.Module;
  private constructor(module: WebAssembly.Module) {
    this.module = module;
  }

  static async load(wasm: BufferSource | WebAssembly.Module): Promise<LuauChecker> {
    const module = wasm instanceof WebAssembly.Module ? wasm : await WebAssembly.compile(wasm);
    const checker = new LuauChecker(module);
    await checker.start();
    return checker;
  }

  private async start() {
    const instance = await WebAssembly.instantiate(this.module, wasiStubs);
    this.ex = instance.exports as unknown as Exports;
    this.ex._initialize?.();
    this.buffer = 0;
    this.capacity = 0;
    if (this.globals.length) this.writeGlobals();
  }

  /** The globals every script may read without defining them (Roblox, Luau and Rove's executor functions). */
  setGlobals(names: Iterable<string>) {
    this.globals = [...names];
    this.writeGlobals();
  }

  private writeGlobals() {
    const bytes = this.encoder.encode(this.globals.join("\n"));
    const ptr = this.ex.rv_alloc(bytes.length + 1);
    new Uint8Array(this.ex.memory.buffer, ptr, bytes.length).set(bytes);
    this.ex.rv_globals(ptr, bytes.length);
    this.ex.rv_free(ptr);
  }

  private cString(ptr: number): string {
    const mem = new Uint8Array(this.ex.memory.buffer);
    let end = ptr;
    while (mem[end]) end++;
    return this.decoder.decode(mem.subarray(ptr, end));
  }

  async check(source: string): Promise<Analysis> {
    const t0 = performance.now();
    const need = source.length * 3 + 1;
    if (need > this.capacity) {
      if (this.buffer) this.ex.rv_free(this.buffer);
      this.capacity = Math.max(need, 64 * 1024);
      this.buffer = this.ex.rv_alloc(this.capacity);
    }
    const { written } = this.encoder.encodeInto(source, new Uint8Array(this.ex.memory.buffer, this.buffer, this.capacity));
    let raw: Raw;
    try {
      const ptr = this.ex.rv_check(this.buffer, written);
      const size = this.ex.rv_result_size();
      raw = JSON.parse(this.decoder.decode(new Uint8Array(this.ex.memory.buffer, ptr, size)));
    } catch (e) {
      if (!(e instanceof WebAssembly.RuntimeError)) throw e;
      // A fatal parse error (nesting too deep) traps: read it, then start over.
      const line = this.ex.rv_fatal_line(), col = this.ex.rv_fatal_col();
      const message = this.cString(this.ex.rv_fatal_message()) || "The script is too deeply nested to check";
      await this.start();
      raw = { e: [[line, col, line, col + 1, message]], w: [], s: [], f: [] };
    }
    return decode(raw, source, performance.now() - t0);
  }
}

const loc = (p: Positions, a: 0 | number[]) => (a ? p.range(a[0], a[1], a[2], a[3]) : null);

export function decode(raw: Raw, source: string, ms: number): Analysis {
  const p = new Positions(source);
  const diagnostics: Diagnostic[] = [];
  for (const [l, c, el, ec, message] of raw.e) {
    if (diagnostics.length >= MAX_DIAGNOSTICS) break;
    diagnostics.push({ ...widen(p, p.range(l, c, el, ec)), message, severity: "error" });
  }
  for (const [l, c, el, ec, code, message] of raw.w) {
    if (diagnostics.length >= MAX_DIAGNOSTICS) break;
    const severity: Severity = code === "LocalUnused" || code === "FunctionUnused" || code === "ImportUnused" ? "hint" : "warning";
    diagnostics.push({ ...p.range(l, c, el, ec), message, severity, code });
  }
  const symbols = raw.s.map(([name, kind, l, c, el, ec, sl, sc, sel, sec, a, b]): LuauSymbol => ({
    name, kind, decl: p.range(l, c, el, ec), scope: p.range(sl, sc, sel, sec), a: loc(p, a), b: loc(p, b),
  }));
  const fields = raw.f.map(([symbol, name, kind, l, c, el, ec, args]): LuauField => ({
    symbol, name, kind, decl: p.range(l, c, el, ec), args: loc(p, args),
  }));
  return { diagnostics, symbols, fields, ms };
}

/** An empty range (an error at end of file, say) gets one character so it shows. */
function widen(p: Positions, r: Range): Range {
  if (r.line !== r.endLine || r.col !== r.endCol) return r;
  const text = p.lineText(r.line - 1);
  if (r.col <= text.length) return { ...r, endCol: r.col + 1 };
  // At the end of a line (or of the file, past blank lines): mark the last
  // character written before it instead.
  for (let line = r.line; line >= 1; line--) {
    const t = p.lineText(line - 1).replace(/\s+$/, "");
    if (t.length) return { line, col: t.length, endLine: line, endCol: t.length + 1 };
  }
  return r;
}

// ---------- sending an analysis between threads ----------
// A long script has thousands of symbols; cloning them as objects costs the
// main thread several milliseconds per check. Packed, the numbers travel as
// one transferable Int32Array and only the names are cloned.

export interface PackedAnalysis {
  diagnostics: Diagnostic[];
  names: string[];
  fieldNames: string[];
  /** Per symbol: kind, decl, scope, a, b (ranges as 4 ints; -1 when absent). Per field: symbol, kind, decl, args. */
  ints: Int32Array;
  symbolCount: number;
  ms: number;
}

const SYM = 17;
const FIELD = 10;

export function pack(a: Analysis): PackedAnalysis {
  const ints = new Int32Array(a.symbols.length * SYM + a.fields.length * FIELD);
  let i = 0;
  const range = (r: Range | null) => {
    if (!r) { ints.fill(-1, i, i + 4); i += 4; return; }
    ints[i++] = r.line; ints[i++] = r.col; ints[i++] = r.endLine; ints[i++] = r.endCol;
  };
  for (const s of a.symbols) { ints[i++] = s.kind; range(s.decl); range(s.scope); range(s.a); range(s.b); }
  for (const f of a.fields) { ints[i++] = f.symbol; ints[i++] = f.kind; range(f.decl); range(f.args); }
  return { diagnostics: a.diagnostics, names: a.symbols.map((s) => s.name), fieldNames: a.fields.map((f) => f.name), ints, symbolCount: a.symbols.length, ms: a.ms };
}

export function unpack(p: PackedAnalysis): Analysis {
  const ints = p.ints;
  let i = 0;
  const range = (): Range | null => {
    if (ints[i] === -1) { i += 4; return null; }
    const r = { line: ints[i], col: ints[i + 1], endLine: ints[i + 2], endCol: ints[i + 3] };
    i += 4;
    return r;
  };
  const symbols: LuauSymbol[] = p.names.map((name) => {
    const kind = ints[i++] as SymbolKind;
    return { name, kind, decl: range()!, scope: range()!, a: range(), b: range() };
  });
  const fields: LuauField[] = p.fieldNames.map((name) => {
    const symbol = ints[i++];
    const kind = ints[i++] as 0 | 1;
    return { symbol, name, kind, decl: range()!, args: range() };
  });
  return { diagnostics: p.diagnostics, symbols, fields, ms: p.ms };
}
