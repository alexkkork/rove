// node --test extension/test/*.test.mjs
// core.js is a classic content script; this runs it in a fresh context the
// way the browser does and tests what it defines.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import vm from "node:vm";

const here = dirname(fileURLToPath(import.meta.url));
const context = vm.createContext({ URLSearchParams });
vm.runInContext(readFileSync(join(here, "..", "src", "core.js"), "utf8"), context, { filename: "core.js" });
const L = context.RoveLink;

const loc = (href) => {
  const u = new URL(href);
  return { pathname: u.pathname, search: u.search };
};
const at = (href) => {
  const found = L.fromLocation(loc(href));
  return found ? { place: found.place, job: found.job } : null;
};
const JOB = "b2f7c1d0-3a4e-4f5b-9c6d-7e8f9a0b1c2d";

test("game pages give their place", () => {
  assert.deepEqual(at("https://www.roblox.com/games/1818"), { place: "1818", job: null });
  assert.deepEqual(at("https://www.roblox.com/games/1818/"), { place: "1818", job: null });
  assert.deepEqual(at("https://www.roblox.com/games/1818/Crossroads"), { place: "1818", job: null });
  assert.deepEqual(at("https://www.roblox.com/games/1818/Crossroads#!/game-instances"), { place: "1818", job: null });
  assert.deepEqual(at("https://www.roblox.com/games/920587237/Adopt-Me?privateServerLinkCode=abc"), { place: "920587237", job: null });
  assert.deepEqual(at("https://www.roblox.com/de/games/1818/Crossroads"), { place: "1818", job: null });
  assert.deepEqual(at("https://www.roblox.com/pt-br/games/1818/x"), { place: "1818", job: null });
  assert.deepEqual(at("https://www.roblox.com/zh_cn/games/1818"), { place: "1818", job: null });
  assert.deepEqual(at("https://www.roblox.com/GAMES/1818"), { place: "1818", job: null });
});

test("Roblox's join links give the place and the server", () => {
  assert.deepEqual(at(`https://www.roblox.com/games/start?placeId=1818&gameInstanceId=${JOB}`), { place: "1818", job: JOB });
  assert.deepEqual(at(`https://www.roblox.com/games/start?placeid=1818&gameinstanceid=${JOB.toUpperCase()}`), { place: "1818", job: JOB });
  assert.deepEqual(at("https://www.roblox.com/games/start?placeId=1818"), { place: "1818", job: null });
  assert.deepEqual(at(`https://www.roblox.com/games/1818/x?gameInstanceId=${JOB}`), { place: "1818", job: JOB });
  assert.deepEqual(at("https://www.roblox.com/games/start?placeId=1818&gameInstanceId=not-a-job"), { place: "1818", job: null });
  assert.deepEqual(at("https://www.roblox.com/es/games/start?placeId=1818"), { place: "1818", job: null });
});

test("anything else is not a game page", () => {
  for (const href of [
    "https://www.roblox.com/games",
    "https://www.roblox.com/games/",
    "https://www.roblox.com/games/start",
    "https://www.roblox.com/games/start?placeId=",
    "https://www.roblox.com/games/start?placeId=abc",
    "https://www.roblox.com/games/start?placeId=0",
    "https://www.roblox.com/games/0",
    "https://www.roblox.com/games/0123",
    "https://www.roblox.com/games/123456789012345678901",
    "https://www.roblox.com/games/9007199254740992",
    "https://www.roblox.com/games/start?placeId=9007199254740992",
    "https://www.roblox.com/games/12ab",
    "https://www.roblox.com/games/refer?PlaceId=1818",
    "https://www.roblox.com/discover",
    "https://www.roblox.com/catalog/1818",
    "https://www.roblox.com/foo/bar/games/1818",
    "https://www.roblox.com/users/1/games/1818",
  ]) {
    assert.equal(at(href), null, href);
  }
});

test("links are exactly the contract's format", () => {
  assert.equal(L.link("1818"), "https://play.rove.wtf/#/launch?place=1818&src=extension");
  assert.equal(L.link("1818", null), "https://play.rove.wtf/#/launch?place=1818&src=extension");
  assert.equal(L.link("1818", JOB), `https://play.rove.wtf/#/launch?place=1818&job=${JOB}&src=extension`);
  assert.equal(L.link("1818", JOB.toUpperCase()), `https://play.rove.wtf/#/launch?place=1818&job=${JOB}&src=extension`);
  assert.equal(L.link("9007199254740991"), "https://play.rove.wtf/#/launch?place=9007199254740991&src=extension");
});

test("links refuse anything that isn't a place or a job", () => {
  for (const place of ["", "0", "01", "abc", "1818 ", "18&18", "1e3", "9007199254740992", "12345678901234567890", 1818, null, undefined]) {
    assert.equal(L.link(place), null, String(place));
  }
  for (const job of ["x", `${JOB}&src=evil`, `${JOB} `, JOB.replace(/-/g, ""), "{" + JOB + "}"]) {
    assert.equal(L.link("1818", job), null, job);
  }
});

test("job ids in links and text", () => {
  assert.equal(L.jobFromHref(`/games/start?placeId=1818&gameInstanceId=${JOB}`), JOB);
  assert.equal(L.jobFromHref(`https://www.roblox.com/games/start?placeId=1818&gameInstanceId=${JOB.toUpperCase()}#x`), JOB);
  assert.equal(L.jobFromHref("/games/start?placeId=1818"), null);
  assert.equal(L.jobFromHref(`/games/start#gameInstanceId=${JOB}`), null);
  assert.equal(L.jobFromHref(null), null);
  assert.deepEqual([...L.jobsInText(`Server ID: ${JOB}`)], [JOB]);
  assert.deepEqual([...L.jobsInText(`${JOB} and ${JOB.toUpperCase()}`)], [JOB]);
  assert.deepEqual([...L.jobsInText(`a ${JOB} b 0d3e5f7a-9b1c-4d2e-8f3a-5b6c7d8e9f01`)], [JOB, "0d3e5f7a-9b1c-4d2e-8f3a-5b6c7d8e9f01"]);
  assert.deepEqual([...L.jobsInText("ID: 3a4e-4f5b")], []);
  assert.deepEqual([...L.jobsInText(`x${JOB}`)], []);
  assert.deepEqual([...L.jobsInText(`${JOB}0`)], []);
  assert.deepEqual([...L.jobsInText(`${JOB}-1`)], []);
  assert.deepEqual([...L.jobsInText(null)], []);
});
