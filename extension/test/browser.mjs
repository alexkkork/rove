// Loads the built Chrome extension (dist/chrome, or --ext <dir>) into
// Chromium's new headless mode and checks what it does on roblox.com game
// pages:
//
//   fixtures (always): test/fixtures/game.html served at www.roblox.com
//     addresses through request interception. Every other request is
//     refused and counted, so the only requests a run may make are the
//     fixture pages themselves and the play.rove.wtf pages its clicks open
//     (answered locally too).
//   real page (--real): www.roblox.com/games/1818, logged out, one view.
//     play.rove.wtf is still answered locally; nothing signs in.
//
// node extension/test/browser.mjs [--real] [--ext <dir>] [--shots <dir>]
// env: PLAYWRIGHT_MODULE (path to the playwright package, default
//      "playwright"), CHROMIUM_PATH (a Chromium that still accepts
//      --load-extension: Chromium or Chrome for Testing, not branded Chrome).
import { createRequire } from "node:module";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { execFileSync } from "node:child_process";

const here = dirname(fileURLToPath(import.meta.url));
const root = join(here, "..");
const argv = process.argv.slice(2);
const flag = (name) => argv.includes(name);
const value = (name, fallback) => (argv.includes(name) ? resolve(argv[argv.indexOf(name) + 1]) : fallback);

const EXT = value("--ext", join(root, "dist", "chrome"));
const SHOTS = value("--shots", null);
const REAL = flag("--real");
const FIXTURE = readFileSync(join(here, "fixtures", "game.html"), "utf8");
const UA = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const LINK = "https://play.rove.wtf/#/launch";
const STUB = "<!doctype html><title>play.rove.wtf (test stub)</title><p>stub</p>";

if (!existsSync(join(EXT, "manifest.json"))) {
  execFileSync(process.execPath, [join(root, "build.mjs")], { stdio: "inherit" });
}
if (SHOTS) mkdirSync(SHOTS, { recursive: true });

const req = createRequire(import.meta.url);
const { chromium } = req(process.env.PLAYWRIGHT_MODULE || "playwright");

let failures = 0;
let passes = 0;
function check(ok, what, detail) {
  if (ok) {
    passes++;
    console.log(`  ok    ${what}`);
  } else {
    failures++;
    console.log(`  FAIL  ${what}${detail === undefined ? "" : `: ${typeof detail === "string" ? detail : JSON.stringify(detail)}`}`);
  }
}

const profile = mkdtempSync(join(tmpdir(), "rove-ext-test-"));
const context = await chromium.launchPersistentContext(profile, {
  executablePath: process.env.CHROMIUM_PATH || undefined,
  headless: false, // the flag below asks for the new headless mode, which runs extensions
  args: ["--headless=new", `--disable-extensions-except=${EXT}`, `--load-extension=${EXT}`],
  viewport: { width: 1366, height: 900 },
  userAgent: UA,
});

const requests = [];
context.on("request", (r) => requests.push({ url: r.url(), type: r.resourceType(), when: Date.now() }));

async function stubRove(route) {
  await route.fulfill({ status: 200, contentType: "text/html", body: STUB });
}

async function links(page, selector) {
  return page.$$eval(selector, (els) => els.map((a) => ({ href: a.getAttribute("href"), text: a.textContent, target: a.getAttribute("target"), rel: a.getAttribute("rel") })));
}

async function waitCount(page, selector, count, ms = 4000) {
  const end = Date.now() + ms;
  let n = -1;
  while (Date.now() < end) {
    n = await page.$$eval(selector, (els) => els.length);
    if (n === count) return n;
    await page.waitForTimeout(100);
  }
  return n;
}

async function clickOpens(page, selector) {
  const [opened] = await Promise.all([context.waitForEvent("page", { timeout: 10000 }), page.click(selector)]);
  await opened.waitForLoadState("domcontentloaded");
  const url = opened.url();
  const opener = await opened.evaluate(() => window.opener === null);
  const referrer = await opened.evaluate(() => document.referrer);
  await opened.close();
  return { url, noOpener: opener, referrer };
}

const serverLink = (job) => `${LINK}?place=1818&job=${job}&src=extension`;

async function fixtures() {
  console.log("fixtures (served at www.roblox.com addresses, every other request refused)");
  const refused = [];
  await context.route("**/*", async (route) => {
    const url = route.request().url();
    if (url.startsWith("https://www.roblox.com/") && route.request().resourceType() === "document") {
      return route.fulfill({ status: 200, contentType: "text/html; charset=utf-8", body: FIXTURE });
    }
    if (url.startsWith("https://play.rove.wtf/")) return stubRove(route);
    refused.push(url);
    return route.abort();
  });
  const start = requests.length;
  let documents = 0;
  let opened = 0;
  const page = await context.newPage();
  const open = async (url) => {
    documents++;
    await page.goto(url, { waitUntil: "domcontentloaded" });
  };

  // 1. React-rendered cards (what a signed-in visitor gets).
  await open("https://www.roblox.com/games/1818/Fixture?fixture=react");
  check((await waitCount(page, "a.rove-oir-main", 1)) === 1, "one Open in Rove link on a game page");
  let main = (await links(page, "a.rove-oir-main"))[0] || {};
  check(main.href === `${LINK}?place=1818&src=extension`, "game link is exact", main.href);
  check(main.target === "_blank" && main.rel === "noopener noreferrer", "opens in a new tab with no opener or referrer", main);
  check(
    await page.$eval("a.rove-oir-main", (a) => a.previousElementSibling && a.previousElementSibling.id === "game-details-play-button-container"),
    "the link sits right under the Play button",
  );
  check((await waitCount(page, "a.rove-oir-server", 4)) === 4, "server links on the 3 public cards whose id matches and the friends card");
  const ids = await page.evaluate(() => window.fixture.ids);
  const serverHrefs = (await links(page, "a.rove-oir-server")).map((l) => l.href).sort();
  const want = [ids.a, ids.b, ids.c, ids.friend].map(serverLink).sort();
  check(JSON.stringify(serverHrefs) === JSON.stringify(want), "server links are exact", serverHrefs);
  check(!serverHrefs.some((h) => h.includes(ids.staleProps) || h.includes(ids.staleShown)), "no link on a card whose shown id doesn't match its props");
  check((await page.$$("#rbx-private-running-games a.rove-oir-server")).length === 0, "no link on private servers");
  check((await page.$$("#rbx-private-running-games [data-rove-job], #rbx-private-running-games [data-rove-place]")).length === 0, "page.js copies nothing from a private server card");
  if (SHOTS) await page.screenshot({ path: join(SHOTS, "fixture-react-light.png"), fullPage: true });

  let click = await clickOpens(page, "a.rove-oir-main");
  opened++;
  check(click.url === `${LINK}?place=1818&src=extension`, "clicking opens exactly the game link", click.url);
  check(click.noOpener && click.referrer === "", "the opened tab has no opener and no referrer", click);
  click = await clickOpens(page, `a.rove-oir-server[href="${serverLink(ids.b)}"]`);
  opened++;
  check(click.url === serverLink(ids.b), "clicking a server link opens exactly that server's link", click.url);

  await page.evaluate(() => window.fixture.loadMore());
  check((await waitCount(page, "a.rove-oir-server", 6)) === 6, "Load More cards get links too");
  await page.evaluate(() => window.fixture.reuse());
  let reusedOk = false;
  for (let i = 0; i < 30 && !reusedOk; i++) {
    const hrefs = (await links(page, "a.rove-oir-server")).map((l) => l.href);
    reusedOk = hrefs.includes(serverLink(ids.reused)) && !hrefs.includes(serverLink(ids.a));
    if (!reusedOk) await page.waitForTimeout(100);
  }
  check(reusedOk, "a card React reuses for another server gets that server's link");
  await page.evaluate(() => window.fixture.clear());
  check((await waitCount(page, "a.rove-oir-server", 0)) === 0, "links go when their cards go");
  check((await page.$$("a.rove-oir-main")).length === 1, "still exactly one main link after all that");
  await page.evaluate(() => window.fixture.navigate("/games/920587237/Other"));
  let moved = null;
  for (let i = 0; i < 30 && moved !== `${LINK}?place=920587237&src=extension`; i++) {
    await page.waitForTimeout(100);
    moved = (await links(page, "a.rove-oir-main"))[0]?.href;
  }
  check(moved === `${LINK}?place=920587237&src=extension`, "an address change without a reload moves the link to the new game", moved);
  await page.evaluate(() => window.fixture.navigate("/home"));
  check((await waitCount(page, "a.rove-oir", 0)) === 0, "leaving game pages without a reload takes the links away");

  // 2. Dark theme: Rove's light button.
  await open("https://www.roblox.com/games/1818/Fixture?fixture=react&theme=dark");
  await waitCount(page, "a.rove-oir-server", 4);
  const colors = await page.$eval("a.rove-oir-main", (a) => getComputedStyle(a).color);
  check(colors === "rgb(10, 10, 10)", "dark theme uses the light button with dark text", colors);
  if (SHOTS) await page.screenshot({ path: join(SHOTS, "fixture-react-dark.png"), fullPage: true });

  // 3. Ids written in the markup (no React props).
  await open("https://www.roblox.com/games/1818/Fixture?fixture=dom");
  check((await waitCount(page, "a.rove-oir-server", 3)) === 3, "links on cards with a data-gameid, an id in the text, a gameInstanceId link");
  const domHrefs = (await links(page, "a.rove-oir-server")).map((l) => l.href).sort();
  check(JSON.stringify(domHrefs) === JSON.stringify([ids.dom, ids.text, ids.href].map(serverLink).sort()), "those links are exact", domHrefs);
  check(!domHrefs.some((h) => h.includes(ids.two1) || h.includes(ids.two2)), "no link on a card with two different ids");
  check(!domHrefs.some((h) => h.includes(ids.vip)), "no link on a private card even with an id in it");

  // 4. Roblox's markup alone: only 9 characters of each id, so no server links.
  await open("https://www.roblox.com/games/1818/Fixture?fixture=none");
  await waitCount(page, "a.rove-oir-main", 1);
  await page.waitForTimeout(600);
  check((await page.$$("a.rove-oir-server")).length === 0, "no server links when the page holds no full id");

  // 5. Roblox's join link with a server: the main link carries the job.
  const job = "0f1e2d3c-4b5a-4968-8776-a5b4c3d2e1f0";
  await open(`https://www.roblox.com/games/start?placeId=1818&gameInstanceId=${job.toUpperCase()}&fixture=none`);
  check((await waitCount(page, "a.rove-oir-main", 1)) === 1, "a /games/start join link gets the main link");
  main = (await links(page, "a.rove-oir-main"))[0] || {};
  check(main.href === serverLink(job) && main.text === "Open server in Rove", "it opens that server (job id lower-cased)", main);

  // 6. Localized address.
  await open("https://www.roblox.com/de/games/1818/Fixture?fixture=none");
  main = (await links(page, "a.rove-oir-main"))[0] || {};
  check((await waitCount(page, "a.rove-oir-main", 1)) === 1 && main.href === `${LINK}?place=1818&src=extension`, "localized /de/games/<id> pages work", main.href);

  // 7. Not a game: /games without an id, /games/start without a place.
  await open("https://www.roblox.com/games/?fixture=none");
  await page.waitForTimeout(800);
  check((await page.$$("a.rove-oir")).length === 0, "no link on /games without a place id");
  await open("https://www.roblox.com/games/start?fixture=none");
  await page.waitForTimeout(800);
  check((await page.$$("a.rove-oir")).length === 0, "no link on /games/start without a placeId");

  // 8. No Play button: a small link under the title once the wait is over.
  await open("https://www.roblox.com/games/1818/Fixture?fixture=noplay");
  await page.waitForTimeout(1500);
  check((await page.$$("a.rove-oir-main")).length === 0, "without a Play button, nothing at first (it may still come)");
  check((await waitCount(page, "a.rove-oir-main.rove-oir-small", 1, 12000)) === 1, "then a small link under the title");
  check(
    await page.$eval("a.rove-oir-main", (a) => a.previousElementSibling && a.previousElementSibling.classList.contains("game-title-row")),
    "placed right after the title row",
  );
  if (SHOTS) await page.screenshot({ path: join(SHOTS, "fixture-noplay.png") });

  // 9. Neither a Play button nor a title: no link.
  await open("https://www.roblox.com/games/1818/Fixture?fixture=bare");
  await page.waitForTimeout(9000);
  check((await page.$$("a.rove-oir")).length === 0, "no Play button and no title: no link");

  await page.close();
  await context.unroute("**/*");
  const made = requests.slice(start);
  const docs = made.filter((r) => r.url.startsWith("https://www.roblox.com/") && r.type === "document").length;
  const rove = made.filter((r) => r.url.startsWith("https://play.rove.wtf/")).length;
  check(refused.length === 0, "no request other than the pages themselves", refused);
  check(docs === documents && rove === opened && made.length === documents + opened, `requests: ${documents} fixture pages + ${opened} opened links, nothing else`, made.map((r) => r.url));
}

async function real() {
  console.log("real page (www.roblox.com/games/1818, logged out, one view)");
  await context.route("https://play.rove.wtf/**", stubRove);
  const start = requests.length;
  const page = await context.newPage();
  await page.goto("https://www.roblox.com/games/1818", { waitUntil: "domcontentloaded", timeout: 60000 });
  check((await waitCount(page, "a.rove-oir-main", 1, 30000)) === 1, "one Open in Rove link on the real page");
  const main = (await links(page, "a.rove-oir-main"))[0] || {};
  check(main.href === `${LINK}?place=1818&src=extension`, "the link is exact", main.href);
  const box = await page.$eval("a.rove-oir-main", (a) => {
    const r = a.getBoundingClientRect();
    const play = document.querySelector("#game-details-play-button-container").getBoundingClientRect();
    return { top: r.top, height: r.height, width: r.width, playBottom: play.bottom, playWidth: play.width };
  });
  check(box.height >= 30 && Math.abs(box.width - box.playWidth) < 2 && box.top >= box.playBottom, "it sits under the Play button, as wide as it", box);
  await page.waitForTimeout(1500);
  if (SHOTS) {
    await page.screenshot({ path: join(SHOTS, "real-1818.png") });
    await page.screenshot({ path: join(SHOTS, "real-1818-button.png"), clip: { x: 830, y: 50, width: 340, height: 430 } });
  }
  const before = requests.slice(start);
  check(!before.some((r) => r.url.includes("rove.wtf")), "nothing went to Rove before the click");
  const click = await clickOpens(page, "a.rove-oir-main");
  check(click.url === `${LINK}?place=1818&src=extension`, "clicking opens exactly the game link", click.url);
  const tab = await page.$("#tab-game-instances a");
  if (tab) {
    await tab.click();
    await page.waitForTimeout(3000);
  }
  check((await page.$$("a.rove-oir-server")).length === 0, "logged out, the Servers tab lists no servers, so no server links");
  check((await page.$$("a.rove-oir-main")).length === 1, "still one main link after opening the Servers tab");
  const made = requests.slice(start);
  const ext = made.filter((r) => r.url.startsWith("chrome-extension://"));
  const rove = made.filter((r) => r.url.includes("rove.wtf"));
  check(ext.length === 0, "the extension loaded nothing of its own into the page", ext);
  check(rove.length === 1 && rove[0].url.startsWith("https://play.rove.wtf/"), "the only Rove request is the opened link (answered locally)", rove.map((r) => r.url));
  const hosts = [...new Set(made.map((r) => { try { return new URL(r.url).host; } catch { return r.url; } }))].sort();
  console.log(`  info  ${made.length} requests to ${hosts.length} hosts, all the page's own: ${hosts.join(" ")}`);
  await page.close();
}

try {
  await fixtures();
  if (REAL) await real();
} catch (error) {
  failures++;
  console.log(`  FAIL  ${error && error.stack ? error.stack : error}`);
} finally {
  await context.close();
  rmSync(profile, { recursive: true, force: true });
}
console.log(`${passes} passed, ${failures} failed`);
process.exit(failures ? 1 : 0);
