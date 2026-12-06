// Types of expressions, members, docs and signatures.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { docFor, findMember, members, resolve, setApiData, signatureParams, splitParams, type ResolveContext } from "../../src/lib/editor/api.ts";
import { parseChain } from "../../src/lib/editor/expr.ts";

const json = (p: string) => JSON.parse(readFileSync(new URL(p, import.meta.url), "utf8"));
setApiData(json("../../src/lib/api-data.json"), json("../../src/lib/editor/executor-docs.json"));

const locals: Record<string, { init: string | null; annotation: string | null }> = {
  Players: { init: `game:GetService("Players")`, annotation: null },
  player: { init: "Players.LocalPlayer", annotation: null },
  char: { init: "player.Character or player.CharacterAdded:Wait()", annotation: null },
  hum: { init: `player.Character:WaitForChild("Humanoid")`, annotation: null },
  part: { init: `Instance.new("Part")`, annotation: null },
  typed: { init: "nil", annotation: "Model?" },
  pos: { init: "Vector3.new(1, 2, 3)", annotation: null },
};
const ctx: ResolveContext = { local: (n) => locals[n] ?? null };
const type = (expr: string, c = ctx) => resolve(parseChain(expr)!, c)?.type ?? null;

test("resolves services, properties, children and constructors", () => {
  assert.equal(type("game"), "DataModel");
  assert.equal(type("Players"), "Players");
  assert.equal(type("player"), "Player");
  assert.equal(type("player.Character"), "Model");
  assert.equal(type("hum"), "Humanoid");
  assert.equal(type("part"), "Part");
  assert.equal(type("typed"), "Model");
  assert.equal(type("pos"), "Vector3");
  assert.equal(type("pos.Unit"), "Vector3");
  assert.equal(type("workspace.CurrentCamera"), "Camera");
  assert.equal(type("game.Players"), "Players");
  assert.equal(type("part.Touched"), "RBXScriptSignal");
  assert.equal(type(`workspace:FindFirstChildOfClass("Terrain")`), "Terrain");
  assert.equal(type("CFrame.new(1, 2, 3).Position"), "Vector3");
  assert.equal(type("unknownThing.Foo"), null);
});

test("instance paths from game, and live classes for children", () => {
  const r = resolve(parseChain(`workspace.Map:WaitForChild("Coins")`)!, ctx)!;
  assert.deepEqual(r.path, [{ k: "s", n: "Workspace" }, { k: "i", n: "Map" }, { k: "c", n: "Coins" }]);
  assert.equal(r.type, "Instance");
  const live: ResolveContext = { ...ctx, liveClass: (p) => (p.length === 3 ? "Folder" : p.length === 2 ? "Model" : null) };
  assert.equal(type(`workspace.Map:WaitForChild("Coins")`, live), "Folder");
  const lp = resolve(parseChain("player.Character")!, ctx)!;
  assert.deepEqual(lp.path, [{ k: "s", n: "Players" }, { k: "i", n: "LocalPlayer" }, { k: "i", n: "Character" }]);
});

test("members walk superclasses, nearest first", () => {
  const m = findMember("Part", "FindFirstChild")!;
  assert.equal(m.kind, "method");
  assert.equal(m.owner, "Instance");
  assert.ok(m.kind === "method" && m.params === "name: string, recursive: boolean?");
  const list = members("Part");
  assert.ok(list.some((x) => x.member.name === "Shape" && x.depth === 0));
  assert.ok(list.some((x) => x.member.name === "Anchored"));
  assert.equal(findMember("RBXScriptSignal", "Connect")?.kind, "method");
});

test("docs: executor functions, Luau libraries and constructors", () => {
  assert.match(docFor("getgenv")!.sig, /^getgenv\(\) -> table/);
  assert.match(docFor("hookfunction")!.doc, /Replaces a function/);
  assert.match(docFor("task.wait")!.sig, /seconds: number\?/);
  assert.match(docFor("Vector3.new")!.sig, /-> Vector3$/);
  assert.equal(docFor("nope"), null);
});

test("signature parameters", () => {
  assert.deepEqual(splitParams("a: number, f: (x: number, y: string) -> (), t: {[string]: any}"), ["a: number", "f: (x: number, y: string) -> ()", "t: {[string]: any}"]);
  const sig = "math.clamp(x: number, min: number, max: number) -> number";
  assert.deepEqual(signatureParams(sig).map((p) => sig.slice(p.start, p.end)), ["x: number", "min: number", "max: number"]);
  assert.deepEqual(signatureParams("getgenv() -> table"), []);
});
