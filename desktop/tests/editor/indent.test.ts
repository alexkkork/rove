// The fallback formatter only re-indents, and never touches long strings.
import { test } from "node:test";
import assert from "node:assert/strict";
import { reindent } from "../../src/lib/editor/indent.ts";

test("indents blocks, else branches and tables", () => {
  const src = `local function f(x)
if x then
print(1)
elseif x == 2 then
print(2)
else
print(3)
end
local t = {
a = 1,
}
repeat
x -= 1
until x < 0
end`;
  assert.equal(reindent(src, "  "), `local function f(x)
  if x then
    print(1)
  elseif x == 2 then
    print(2)
  else
    print(3)
  end
  local t = {
    a = 1,
  }
  repeat
    x -= 1
  until x < 0
end`);
});

test("a call wrapping a function indents its body once", () => {
  const src = `task.spawn(function()
print("hi")
end)
foo({
bar = function()
return 1
end,
})`;
  assert.equal(reindent(src, "\t"), `task.spawn(function()
\tprint("hi")
end)
foo({
\tbar = function()
\t\treturn 1
\tend,
})`);
});

test("long strings and block comments keep their lines exactly", () => {
  const src = `do\nlocal s = [[\n   keep   \n  this ]]\n--[[\n  note   \n]]\nend`;
  assert.equal(reindent(src, "  "), `do\n  local s = [[\n   keep   \n  this ]]\n  --[[\n  note   \n]]\nend`);
});

test("keywords inside strings and comments don't count", () => {
  assert.equal(reindent(`if a then\nprint("end") -- then do\nend`, "  "), `if a then\n  print("end") -- then do\nend`);
});
