// Reading the code before the cursor: member access, calls, string arguments.
import { test } from "node:test";
import assert from "node:assert/strict";
import { callContext, chainBefore, dottedName, memberAccess, parseChain, stringArgument } from "../../src/lib/editor/expr.ts";
import { lex } from "../../src/lib/editor/lex.ts";

/** Splits "text|more" into the text and the cursor offset. */
const at = (s: string) => ({ text: s.replace("|", ""), offset: s.indexOf("|") });

test("lexer: strings, long strings, comments and operators", () => {
  const toks = lex(`local s = "a\\"b" .. [==[x]]y]==] -- note\nx //= 2 --[[ c ]] y ...`);
  assert.deepEqual(toks.map((t) => t.kind), ["keyword", "name", "op", "string", "op", "string", "comment", "name", "op", "number", "comment", "name", "op"]);
  assert.equal(toks[3].value, 'a"b');
  assert.equal(toks[5].value, "x]]y");
  assert.equal(toks[8].value, "//=");
  assert.equal(toks[12].value, "...");
});

test("member access after a dot or colon, with the partial name", () => {
  const a = at(`local p = game:GetService("Players").Loc|`);
  const m = memberAccess(a.text, a.offset)!;
  assert.equal(m.op, ".");
  assert.equal(m.partial, "Loc");
  assert.equal(m.chain.head, "game");
  assert.deepEqual(m.chain.segments, [{ kind: "method", name: "GetService", args: ["Players"] }]);

  const b = at(`workspace.Map["Spawn Area"]:|`);
  const n = memberAccess(b.text, b.offset)!;
  assert.equal(n.op, ":");
  assert.deepEqual(n.chain.segments, [{ kind: "index", name: "Map" }, { kind: "key", key: "Spawn Area" }]);
});

test("no member access in plain code, numbers or after a string", () => {
  assert.equal(memberAccess("local x = 1.", 12), null);
  assert.equal(memberAccess('local s = "a".', 14), null);
  assert.equal(memberAccess("local abc", 9), null);
});

test("chains across lines and with call arguments", () => {
  const a = at(`player.Character\n  :WaitForChild("Humanoid")\n  .|`);
  const m = memberAccess(a.text, a.offset)!;
  assert.equal(m.chain.head, "player");
  assert.deepEqual(m.chain.segments.map((s) => s.kind), ["index", "method"]);
  const c = parseChain(`Instance.new("Part", workspace)`)!;
  assert.deepEqual(c.segments, [{ kind: "index", name: "new" }, { kind: "call", args: null }]);
  assert.equal(dottedName(parseChain("task.wait")!), "task.wait");
  assert.equal(dottedName(parseChain("a:b")!), null);
  assert.equal(chainBefore("x = Vector3.new", 15)!.text, "Vector3.new");
});

test("call context: which call and which argument", () => {
  const a = at(`task.delay(2, function() end, |`);
  const c = callContext(a.text, a.offset)!;
  assert.equal(dottedName(c.callee), "task.delay");
  assert.equal(c.arg, 2);

  const b = at(`print(math.clamp(x, |`);
  assert.equal(dottedName(callContext(b.text, b.offset)!.callee), "math.clamp");

  const d = at(`part:SetAttribute("a", {1, 2}, |`);
  const cd = callContext(d.text, d.offset)!;
  assert.equal(cd.arg, 2);
  assert.deepEqual(cd.callee.segments, [{ kind: "method", name: "SetAttribute", args: null }]);

  // Commas inside strings and nested calls don't count.
  const e = at(`f("a, b", g(1, 2), |`);
  assert.equal(callContext(e.text, e.offset)!.arg, 2);
});

test("no parameter hints inside a function body passed to a call, or after it closes", () => {
  const a = at(`task.spawn(function()\n  local x = 1\n  |`);
  assert.equal(callContext(a.text, a.offset), null);
  const b = at(`print(1)|`);
  assert.equal(callContext(b.text, b.offset), null);
  const c = at(`-- print(|`);
  assert.equal(callContext(c.text, c.offset), null);
});

test("string arguments: GetService, Instance.new, WaitForChild", () => {
  const a = at(`local RS = game:GetService("Rep|`);
  const s = stringArgument(a.text, a.offset)!;
  assert.equal(s.partial, "Rep");
  assert.deepEqual(s.callee.segments, [{ kind: "method", name: "GetService", args: null }]);
  const b = at(`Instance.new('|`);
  assert.equal(dottedName(stringArgument(b.text, b.offset)!.callee), "Instance.new");
  const c = at(`print("closed")|`);
  assert.equal(stringArgument(c.text, c.offset), null);
});
