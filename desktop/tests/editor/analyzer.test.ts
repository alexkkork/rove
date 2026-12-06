// Inline errors and lints: Luau's own parser (luau-check.wasm) plus the
// checker's walk. Run with: npm run test:editor
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { LuauChecker, type Analysis } from "../../src/lib/editor/analyzer.ts";
import { definitionOf, fieldsOf, visibleSymbols } from "../../src/lib/editor/scope.ts";

const wasm = readFileSync(new URL("../../src/lib/editor/luau-check.wasm", import.meta.url));
const checker = await LuauChecker.load(wasm);
checker.setGlobals(["print", "game", "workspace", "task", "pcall", "Instance", "Vector3", "pairs", "ipairs", "math", "string", "getgenv", "_G", "shared"]);

const errors = (a: Analysis) => a.diagnostics.filter((d) => d.severity === "error");
const codes = (a: Analysis) => a.diagnostics.filter((d) => d.code).map((d) => `${d.code}:${d.line}:${d.col}`);

test("valid Luau has no errors, including type syntax", async () => {
  const a = await checker.check(`--!strict
type Point = { x: number, y: number }
export type Maybe<T> = T?
local function add<T>(a: number, b: number): number
  return a + b
end
local p: Point = { x = 1, y = 2 }
local s = \`{p.x}, {p.y}\`
local n = if p.x > 0 then 1 else 2
local c = 0
c += 1
for i = 1, 10 do
  if i % 2 == 0 then continue end
  print(i, add(i, c), s, n, (p :: any).x)
end
`);
  assert.deepEqual(errors(a), []);
});

test("a missing end is reported where Luau reports it, naming the opener", async () => {
  const a = await checker.check("local function f()\n  if true then\n    print(1)\n  \nend\n");
  const [e] = errors(a);
  assert.match(e.message, /Expected 'end' \(to close 'function' at line 1\), got <eof>/);
  assert.match(e.message, /did you forget to close 'then' at line 2\?/);
  // The end of the file is a blank line: the squiggle goes on the last character written.
  assert.equal(e.line, 5);
});

test("an unfinished expression points at the bad token", async () => {
  const a = await checker.check("local x = 1 +\nlocal y = 2\n");
  const [e] = errors(a);
  assert.equal(e.line, 2);
  assert.match(e.message, /Expected identifier when parsing expression, got 'print'|Expected/);
});

test("several errors are reported, not just the first", async () => {
  const a = await checker.check("local a = )\nlocal b = 1\nlocal c = (\n");
  assert.ok(errors(a).length >= 2, JSON.stringify(errors(a)));
});

test("nesting past the parser's limit is an error, and the checker keeps working", async () => {
  const deep = await checker.check(`local x = ${"(".repeat(5000)}1${")".repeat(5000)}`);
  assert.match(errors(deep)[0].message, /recursion/i);
  const after = await checker.check("print('fine')");
  assert.deepEqual(after.diagnostics, []);
});

test("unknown globals are warnings; globals the script defines are not", async () => {
  const a = await checker.check(`foo = 1
function helper() return foo end
getgenv().Settings = { speed = 2 }
_G.Shared = true
print(helper(), Settings.speed, Shared, missing)
`);
  assert.deepEqual(codes(a), ["UnknownGlobal:5:41"]);
  assert.equal(a.diagnostics[0].message, "Unknown global 'missing'");
  assert.equal(a.diagnostics[0].severity, "warning");
});

test("wait, spawn and delay suggest their task versions", async () => {
  const a = await checker.check("wait(1)\nspawn(function() end)\ndelay(1, print)\ntask.wait(1)\n");
  assert.deepEqual(a.diagnostics.map((d) => d.message), [
    "Global 'wait' is deprecated, use 'task.wait' instead",
    "Global 'spawn' is deprecated, use 'task.spawn' instead",
    "Global 'delay' is deprecated, use 'task.delay' instead",
  ]);
  // A local named wait is not the global.
  const b = await checker.check("local wait = task.wait\nwait(1)\n");
  assert.deepEqual(b.diagnostics, []);
});

test("unused locals, functions and imports are hints; _ names and parameters are not", async () => {
  const a = await checker.check(`local Players = game:GetService("Players")
local unused = 1
local _quiet = 2
local function never() end
local used = 3
local x
x = 5
for i, v in ipairs({}) do end
local function f(a, b) return a end
print(used, f)
`);
  assert.deepEqual(codes(a), ["ImportUnused:1:7", "LocalUnused:2:7", "FunctionUnused:4:16", "LocalUnused:6:7"]);
  assert.ok(a.diagnostics.every((d) => d.severity === "hint"));
  assert.equal(a.diagnostics[1].message, "Variable 'unused' is never used; prefix with '_' to silence");
});

test("unused-local hints wait until the script parses", async () => {
  const a = await checker.check("local half = \n");
  assert.deepEqual(codes(a), []);
});

test("symbols: scopes, shadowing and go-to-definition", async () => {
  const src = `local a = 1
local function f(p)
  local a = p
  return a
end
print(a, f)
`;
  const r = await checker.check(src);
  // Inside f the inner a shadows the outer one.
  assert.equal(definitionOf(r, "a", 4, 10)!.decl.line, 3);
  assert.equal(definitionOf(r, "a", 6, 7)!.decl.line, 1);
  assert.equal(definitionOf(r, "p", 3, 13)!.kind, 2);
  const names = visibleSymbols(r, 4, 3).map((s) => s.name);
  assert.deepEqual(names.sort(), ["a", "f", "p"]);
  // Outside the function its locals are gone.
  assert.deepEqual(visibleSymbols(r, 6, 1).map((s) => s.name).sort(), ["a", "f"]);
});

test("fields of a local table come from its constructor and later assignments", async () => {
  const r = await checker.check(`local M = { speed = 1, jump = function(h) end }
M.name = "x"
function M.go(where, how) end
function M:stop() end
return M
`);
  const m = r.symbols.find((s) => s.name === "M")!;
  assert.deepEqual(fieldsOf(r, m).map((f) => `${f.name}:${f.kind}`), ["speed:0", "jump:1", "name:0", "go:1", "stop:1"]);
  const go = fieldsOf(r, m).find((f) => f.name === "go")!;
  assert.deepEqual([go.args!.line, go.args!.col, go.args!.endCol], [3, 14, 26]);
});

test("columns count UTF-16 units, not bytes", async () => {
  const r = await checker.check(`print("héllo — 🙂", missing)\n`);
  const d = r.diagnostics[0];
  assert.equal(d.code, "UnknownGlobal");
  const line = `print("héllo — 🙂", missing)`;
  assert.equal(d.col, line.indexOf("missing") + 1);
  assert.equal(d.endCol, line.indexOf("missing") + 1 + "missing".length);
});

test("a 5,000-line script checks in well under a frame budget per keystroke pause", async () => {
  const chunk = readFileSync(new URL("./fixtures/bench-chunk.luau", import.meta.url), "utf8");
  const lines = chunk.split("\n").length;
  let src = "";
  for (let i = 0; src.split("\n").length < 5000; i++) src += chunk.replaceAll("NAME", `n${i}`);
  await checker.check(src);
  const t0 = performance.now();
  const r = await checker.check(src);
  const ms = performance.now() - t0;
  assert.deepEqual(errors(r), []);
  assert.ok(ms < 100, `${ms} ms for ${src.split("\n").length} lines (${lines}-line chunk)`);
});

test("an analysis packs for the trip between threads and unpacks the same", async () => {
  const { pack, unpack } = await import("../../src/lib/editor/analyzer.ts");
  const a = await checker.check(`local M = { x = 1 }\nfunction M.go(a: number): string return "" end\nlocal function f(p) return p end\nprint(M, f, nope)\n`);
  const back = unpack(structuredClone(pack(a)));
  assert.deepEqual(back, a);
});
