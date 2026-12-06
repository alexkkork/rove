// Saved versions: what a save keeps, folds or drops.
import { test } from "node:test";
import assert from "node:assert/strict";
import { AUTO_WINDOW, keepVersion, lineDelta, MAX_VERSIONS, memoryStore, plan, setVersionStore, versions, type Version } from "../../src/lib/editor/history.ts";

const v = (key: number, kind: Version["kind"], at: number, source = `s${key}`): Version => ({ key, script: "a", kind, at, source });

test("a save identical to the newest version is skipped", () => {
  assert.equal(plan([v(1, "save", 0, "x")], { script: "a", kind: "save", at: 5, source: "x" }).skip, true);
});

test("autosaves fold into the newest autosave within the window, saves never do", () => {
  const list = [v(1, "save", 0), v(2, "auto", 1000)];
  assert.equal(plan(list, { script: "a", kind: "auto", at: 1000 + AUTO_WINDOW - 1, source: "new" }).replace, 2);
  assert.equal(plan(list, { script: "a", kind: "auto", at: 1000 + AUTO_WINDOW + 1, source: "new" }).replace, null);
  assert.equal(plan(list, { script: "a", kind: "save", at: 1001, source: "new" }).replace, null);
  assert.equal(plan([v(1, "save", 0)], { script: "a", kind: "auto", at: 1, source: "new" }).replace, null);
});

test("only the last 50 versions are kept", () => {
  const list = Array.from({ length: MAX_VERSIONS }, (_, i) => v(i + 1, "save", i));
  assert.deepEqual(plan(list, { script: "a", kind: "save", at: 999, source: "new" }).drop, [1]);
  assert.deepEqual(plan(list.slice(0, 10), { script: "a", kind: "save", at: 999, source: "new" }).drop, []);
});

test("keepVersion against a store: newest first, capped, autosaves folded", async () => {
  setVersionStore(memoryStore());
  for (let i = 0; i < 60; i++) await keepVersion("s1", `print(${i})`, "save", 1000 + i);
  let list = await versions("s1");
  assert.equal(list.length, MAX_VERSIONS);
  assert.equal(list[0].source, "print(59)");
  assert.equal(list[list.length - 1].source, "print(10)");
  await keepVersion("s1", "a", "auto", 5000);
  await keepVersion("s1", "ab", "auto", 6000);
  await keepVersion("s1", "abc", "auto", 7000);
  list = await versions("s1");
  assert.equal(list[0].source, "abc");
  assert.equal(list[1].source, "print(59)");
  assert.equal((await versions("other")).length, 0);
});

test("line delta counts added and removed lines", () => {
  assert.deepEqual(lineDelta("a\nb\nc", "a\nc\nd\ne"), { added: 2, removed: 1 });
  assert.deepEqual(lineDelta("x", "x"), { added: 0, removed: 0 });
});
