// Browser check of the script editor in the preview build (mock data, no
// VITE_ROVE_WEB): inline errors, hover docs, completion, parameter hints,
// format, saved versions, find in tabs, live children, screenshots at 1440
// and 390 px, and the 5,000-line typing benchmark (keystroke to paint).
//
//   npx vite build && node tests/editor/browser-check.mjs [dist] [out dir]
//
// Needs playwright-core (PLAYWRIGHT_CORE=path/to/playwright-core) and
// Chromium (CHROME=path/to/chrome).
import { createServer } from "node:http";
import { readFileSync, existsSync, statSync, mkdirSync, writeFileSync } from "node:fs";
import { extname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const HOME = process.env.HOME;
const { chromium } = await import(pathToFileURL(join(process.env.PLAYWRIGHT_CORE ?? `${HOME}/luraph-agents/tiktok/node_modules/playwright-core`, "index.mjs")).href);
const CHROME = process.env.CHROME ?? `${HOME}/.cache/ms-playwright/chromium-1148/chrome-linux/chrome`;
const DIST = resolve(process.argv[2] ?? "dist");
const OUT = resolve(process.argv[3] ?? "/tmp/editor-check");
const ONLY_BENCH = process.env.ONLY_BENCH === "1";
mkdirSync(OUT, { recursive: true });

const TYPES = { ".js": "text/javascript", ".css": "text/css", ".html": "text/html", ".svg": "image/svg+xml", ".woff2": "font/woff2", ".png": "image/png", ".webp": "image/webp", ".mp3": "audio/mpeg", ".wasm": "application/wasm", ".json": "application/json" };
const server = createServer((req, res) => {
  const url = new URL(req.url, "http://x");
  let file = join(DIST, decodeURIComponent(url.pathname));
  if (!existsSync(file) || statSync(file).isDirectory()) file = join(DIST, "index.html");
  res.writeHead(200, { "content-type": TYPES[extname(file)] ?? "application/octet-stream" });
  res.end(readFileSync(file));
});
await new Promise((r) => server.listen(0, "127.0.0.1", r));
const BASE = `http://127.0.0.1:${server.address().port}`;

const browser = await chromium.launch({ executablePath: CHROME, args: ["--no-sandbox"] });
const results = [];
const check = (name, ok, extra = "") => { results.push({ name, ok, extra }); console.log(`${ok ? "ok  " : "FAIL"} ${name}${extra ? ` · ${extra}` : ""}`); };

async function open(width, height) {
  const ctx = await browser.newContext({ viewport: { width, height }, isMobile: width < 500, hasTouch: width < 500, deviceScaleFactor: width < 500 ? 2 : 1 });
  // Skip the first-run tour and the welcome so the editor is in view.
  await ctx.addInitScript(() => {
    localStorage.setItem("rove:tour", JSON.stringify({ done: true }));
    localStorage.setItem("rove:tour-done", "1");
  });
  const page = await ctx.newPage();
  const errors = [];
  page.on("pageerror", (e) => errors.push(e.message.slice(0, 200)));
  await page.goto(`${BASE}/#execute`, { waitUntil: "load" });
  await page.waitForSelector(".w-editor .monaco-editor", { timeout: 20000 });
  await page.waitForTimeout(800);
  // Close anything that pops up over the page (welcome, tour).
  for (let i = 0; i < 3; i++) await page.keyboard.press("Escape");
  return { ctx, page, errors };
}

async function focusEditor(page) {
  await page.locator(".w-editor .monaco-editor .view-lines").first().click({ position: { x: 200, y: 10 } });
}
async function setText(page, text) {
  await focusEditor(page);
  await page.keyboard.press("Control+A");
  await page.keyboard.press("Delete");
  if (text) await paste(page, text);
}
/** Puts text into the editor as one edit, like a paste (typing 5,000 lines key by key would take minutes). */
async function paste(page, text) {
  await page.evaluate((t) => {
    const ed = window.__roveEditor;
    const model = ed.getModel();
    ed.pushUndoStop();
    ed.executeEdits("paste", [{ range: ed.getSelection(), text: t }]);
    ed.pushUndoStop();
    ed.setPosition(model.getPositionAt(model.getValueLength()));
    ed.focus();
  }, text);
}
const visibleText = (page) => page.evaluate(() => [...document.querySelectorAll(".w-editor .ed-monaco .view-line")]
  .map((l) => ({ top: parseFloat(l.style.top), text: l.textContent.replace(/ /g, " ") })).sort((a, b) => a.top - b.top).map((l) => l.text).join("\n"));
const suggestions = (page) => page.evaluate(() => [...document.querySelectorAll(".suggest-widget .monaco-list-row .label-name")].map((e) => e.textContent));
async function hoverWord(page, word, nth = 0) {
  const box = await page.evaluate(([w, n]) => {
    const spans = [...document.querySelectorAll(".w-editor .ed-monaco .view-line span span")].filter((s) => s.textContent.includes(w));
    const s = spans[n];
    if (!s) return null;
    const r = s.getBoundingClientRect();
    const i = s.textContent.indexOf(w);
    const cw = r.width / s.textContent.length;
    return { x: r.left + cw * (i + w.length / 2), y: r.top + r.height / 2 };
  }, [word, nth]);
  if (!box) return false;
  await page.mouse.move(box.x, box.y - 30);
  await page.mouse.move(box.x, box.y, { steps: 4 });
  return true;
}

// ---------- features at 1440 ----------
if (!ONLY_BENCH) {
  const { ctx, page, errors } = await open(1440, 900);

  // 1. A syntax error shows a red squiggle and the strip counts it.
  await setText(page, `local Players = game:GetService("Players")\nlocal player = Players.LocalPlayer\n\nlocal function greet(name: string)\n    print("hi " .. name)\n    wait(1)\n\ngreet(player.Name)\nprint(undefinedThing)\n`);
  await page.waitForSelector(".w-editor .squiggly-error", { timeout: 5000 }).catch(() => {});
  const squiggles = await page.locator(".w-editor .squiggly-error").count();
  const bar = await page.locator(".ed-problems").textContent();
  check("syntax error squiggle", squiggles > 0, `${squiggles} squiggle(s), strip: "${bar.trim()}"`);
  const warns = await page.locator(".w-editor .squiggly-warning").count();
  check("lint warnings (wait, unknown global)", warns >= 2, `${warns} warning squiggle(s)`);
  await page.waitForTimeout(300);
  // Hover the error to read its message.
  const errBox = await page.locator(".w-editor .squiggly-error").first().boundingBox();
  await page.mouse.move(errBox.x + 3, errBox.y + errBox.height / 2 - 4);
  await page.waitForTimeout(1200);
  const errHover = (await page.locator(".monaco-hover:not(.hidden)").allTextContents().catch(() => [])).join(" ");
  check("error message on hover", /Expected 'end'/.test(errHover), errHover.slice(0, 120));
  await page.screenshot({ path: join(OUT, "1440-error.png") });

  // 2. Hover docs for a Roblox member and an executor function.
  await setText(page, `local Players = game:GetService("Players")\nlocal player = Players.LocalPlayer\nlocal t = task.wait(0.5)\nlocal env = getgenv()\nprint(player.Character, t, env)\n`);
  await page.waitForTimeout(500);
  await page.mouse.move(5, 5);
  await hoverWord(page, "wait");
  await page.waitForSelector(".monaco-hover:not(.hidden) .hover-contents", { timeout: 4000 }).catch(() => {});
  const h1 = await page.locator(".monaco-hover:not(.hidden)").first().textContent().catch(() => "");
  check("hover: task.wait docs", /task\.wait\(seconds/.test(h1), h1.slice(0, 140));
  await page.mouse.move(5, 5);
  await page.waitForTimeout(300);
  await hoverWord(page, "LocalPlayer");
  await page.waitForTimeout(900);
  const h2 = await page.locator(".monaco-hover:not(.hidden)").first().textContent().catch(() => "");
  check("hover: Players.LocalPlayer type", /LocalPlayer: Player/.test(h2), h2.slice(0, 140));
  await page.mouse.move(5, 5);
  await page.waitForTimeout(300);
  await hoverWord(page, "getgenv");
  await page.waitForTimeout(900);
  const h3 = await page.locator(".monaco-hover:not(.hidden)").first().textContent().catch(() => "");
  check("hover: executor function getgenv", /getgenv\(\) -> table/.test(h3) && /shared global table/.test(h3), h3.slice(0, 140));
  await page.screenshot({ path: join(OUT, "1440-hover.png") });
  await page.mouse.move(5, 5);

  // 3. Completion: locals in scope, services, members, enums, snippets.
  await setText(page, `local coins = 0\nlocal function addCoins(n)\n    coins += n\nend\n`);
  await page.keyboard.press("Control+End");
  await page.keyboard.type("add", { delay: 30 });
  await page.waitForSelector(".suggest-widget.visible", { timeout: 4000 }).catch(() => {});
  let s = await suggestions(page);
  check("completion: local function", s.includes("addCoins"), s.slice(0, 6).join(", "));
  await page.keyboard.press("Escape");
  await page.keyboard.press("Control+A"); await page.keyboard.press("Delete");
  await page.keyboard.type(`local RS = game:GetService("Rep`, { delay: 15 });
  await page.waitForTimeout(600);
  s = await suggestions(page);
  check("completion: GetService names", s.includes("ReplicatedStorage"), s.slice(0, 5).join(", "));
  await page.screenshot({ path: join(OUT, "1440-complete-service.png") });
  await page.keyboard.press("Escape");
  await setText(page, "");
  await page.keyboard.type("local mat = Enum.Material.", { delay: 15 });
  await page.waitForTimeout(600);
  s = await suggestions(page);
  check("completion: Enum members", s.includes("Neon") || s.includes("Plastic"), s.slice(0, 5).join(", "));
  await page.keyboard.press("Escape");
  await setText(page, `local Players = game:GetService("Players")\n`);
  await page.keyboard.press("Control+End");
  await page.keyboard.type("Players.LocalPlayer.", { delay: 15 });
  await page.waitForTimeout(1500);
  const live = await suggestions(page);
  await page.keyboard.type("Char", { delay: 30 });
  await page.waitForTimeout(400);
  s = await suggestions(page);
  check("completion: members by type (plus the client's children)", s.includes("Character") && s.includes("CharacterAdded") && live.includes("PlayerGui"), `${live.slice(0, 4).join(", ")} … then ${s.slice(0, 4).join(", ")}`);
  await page.screenshot({ path: join(OUT, "1440-complete-members.png") });
  await page.keyboard.press("Escape");
  await setText(page, "");
  await page.keyboard.type("forpa", { delay: 20 });
  await page.waitForTimeout(500);
  s = await suggestions(page);
  check("completion: snippets", s.includes("forpairs"), s.slice(0, 4).join(", "));
  await page.keyboard.press("Escape");

  // 4. Live children from the selected (mock) client.
  await setText(page, "");
  await page.keyboard.type("workspace.", { delay: 20 });
  await page.waitForTimeout(1800);
  s = await suggestions(page);
  check("completion: live children of workspace", s.includes("Baseplate") && s.includes("Map"), s.slice(0, 6).join(", "));
  await page.screenshot({ path: join(OUT, "1440-live-children.png") });
  await page.keyboard.press("Escape");

  // 5. Parameter hints.
  await setText(page, "");
  await page.keyboard.type("math.clamp(5, ", { delay: 20 });
  await page.waitForSelector(".parameter-hints-widget.visible", { timeout: 3000 }).catch(() => {});
  const sig = await page.locator(".parameter-hints-widget").first().textContent().catch(() => "");
  const active = await page.locator(".parameter-hints-widget .parameter.active").first().textContent().catch(() => "");
  check("parameter hints", /math\.clamp\(x: number, min: number, max: number\)/.test(sig) && active === "min: number", `active: ${active}`);
  await page.screenshot({ path: join(OUT, "1440-signature.png") });
  await page.keyboard.press("Escape");

  // 6. Go to definition (F12) on a local.
  await setText(page, `local target = 1\n\n\nprint(target)\n`);
  await page.waitForTimeout(500);
  await page.keyboard.press("Control+End");
  await page.keyboard.press("ArrowUp");
  await page.keyboard.press("End");
  await page.keyboard.press("ArrowLeft");
  await page.keyboard.press("ArrowLeft");
  await page.keyboard.press("F12");
  await page.waitForTimeout(400);
  const pos = await page.locator(".ed-pos").textContent();
  check("go to definition", /Ln 1,/.test(pos), pos);

  // 7. Format.
  await setText(page, `local   x=1\nif x then\nprint(  x )\nend\nlocal t={a=1,b=2}`);
  await page.waitForTimeout(300);
  await page.locator(".ed-bar button[aria-label='Format document']").click();
  await page.waitForTimeout(2500);
  const formatted = await visibleText(page);
  check("format document (StyLua)", formatted.startsWith("local x = 1\nif x then\n    print(x)\nend\nlocal t = { a = 1, b = 2 }"), JSON.stringify(formatted.slice(0, 80)));

  // 8. Saved versions: save twice, restore the first.
  await setText(page, `print("version one")\n`);
  await page.keyboard.press("Control+S");
  await page.waitForTimeout(400);
  await setText(page, `print("version two")\nprint("more")\n`);
  await page.keyboard.press("Control+S");
  await page.waitForTimeout(400);
  await page.locator(".ed-bar button[aria-label='Saved versions']").click();
  await page.waitForSelector(".ed-history .ed-version", { timeout: 4000 });
  const rows = await page.locator(".ed-history .ed-version").count();
  const one = page.locator(".ed-history .ed-version", { hasText: "+" }).filter({ hasText: "saved" });
  await page.locator(".ed-history .ed-version").nth(1).click();
  await page.waitForTimeout(800);
  await page.screenshot({ path: join(OUT, "1440-history.png") });
  await page.locator(".ed-history .ed-restore").click();
  await page.waitForTimeout(800);
  const restored = await visibleText(page);
  check("history: restore a version", rows >= 2 && restored.startsWith('print("version one")'), `${rows} versions, now: ${JSON.stringify(restored.slice(0, 40))}`);
  void one;
  // Undo brings the newer text back.
  await focusEditor(page);
  await page.keyboard.press("Control+Z");
  await page.waitForTimeout(300);
  check("history: undo after restore", (await visibleText(page)).startsWith('print("version two")'));

  // 9. Find across open tabs.
  for (const name of ["esp boxes", "server info"]) await page.locator(".script-item", { hasText: name }).click();
  await page.waitForTimeout(500);
  await focusEditor(page);
  await page.keyboard.press("Control+Shift+F");
  await page.waitForSelector(".ed-search input", { timeout: 3000 });
  await page.locator(".ed-search input").first().fill("Players");
  await page.waitForTimeout(500);
  const count = await page.locator(".ed-search-count").textContent();
  const tabsHit = await page.locator(".ed-search-tab").count();
  check("find in open tabs", tabsHit >= 2, count);
  await page.locator(".ed-search button[title='Replace']").click();
  await page.locator(".ed-search input").nth(1).fill("PlayersService");
  await page.waitForTimeout(300);
  await page.screenshot({ path: join(OUT, "1440-find-in-tabs.png") });
  await page.keyboard.press("Escape");

  // 10. Minimap and font size.
  await page.locator(".ed-bar button[aria-label='Minimap']").click();
  await page.locator(".ed-bar button[aria-label='Larger text']").click();
  await page.waitForTimeout(400);
  const mini = await page.locator(".w-editor .minimap").count();
  const size = await page.locator(".ed-size").textContent();
  check("minimap toggle and font size", mini > 0 && size === "14.5", `minimap ${mini}, size ${size}`);
  await setText(page, `local Players = game:GetService("Players")\nlocal RunService = game:GetService("RunService")\n\nlocal function onHeartbeat(dt: number)\n    for _, player in Players:GetPlayers() do\n        local character = player.Character\n        if character and character:FindFirstChild("Humanoid") then\n            print(player.Name, dt)\n        end\n    end\nend\n\nRunService.Heartbeat:Connect(onHeartbeat)\n`);
  await page.waitForTimeout(800);
  await page.screenshot({ path: join(OUT, "1440-editor.png") });
  await page.locator(".ed-bar button[aria-label='Minimap']").click();
  await page.locator(".ed-size").click();

  check("no page errors at 1440", errors.length === 0, errors.join(" | "));
  await ctx.close();
}

// ---------- phone (390) ----------
if (!ONLY_BENCH) {
  const { ctx, page, errors } = await open(390, 844);
  await page.waitForTimeout(500);
  await setText(page, `local Players = game:GetService("Players")\nlocal function f(x)\n    print(x\n`);
  await page.waitForTimeout(1200);
  await page.screenshot({ path: join(OUT, "390-editor.png") });
  const barBox = await page.locator(".ed-bar").boundingBox();
  check("390: tool strip visible", !!barBox && barBox.width <= 390 && barBox.height >= 40, JSON.stringify(barBox));
  await page.keyboard.press("Control+S");
  await page.waitForTimeout(300);
  await page.locator(".ed-bar button[aria-label='Saved versions']").tap();
  await page.waitForTimeout(800);
  await page.screenshot({ path: join(OUT, "390-history.png") });
  const first = page.locator(".ed-history .ed-version").first();
  if (await first.count()) { await first.tap(); await page.waitForTimeout(900); await page.screenshot({ path: join(OUT, "390-history-diff.png") }); }
  const sw = await page.evaluate(() => document.documentElement.scrollWidth);
  check("390: no sideways scroll", sw <= 390, `scrollWidth ${sw}`);
  check("no page errors at 390", errors.length === 0, errors.join(" | "));
  await ctx.close();
}

// ---------- benchmark: typing in a 5,000-line script ----------
{
  const { ctx, page } = await open(1440, 900);
  const chunk = readFileSync(new URL("./fixtures/bench-chunk.luau", import.meta.url), "utf8");
  let src = "";
  for (let i = 0; src.split("\n").length < 5000; i++) src += chunk.replaceAll("NAME", `n${i}`);
  const lines = src.split("\n").length;
  await setText(page, src);
  await page.waitForTimeout(2500);
  // Middle of the file, inside a function body.
  await page.keyboard.press("Control+G");
  await page.waitForTimeout(200);
  await page.keyboard.type(String(Math.floor(lines / 2)));
  await page.keyboard.press("Enter");
  await page.keyboard.press("End");
  await page.keyboard.press("Enter");
  await page.waitForTimeout(1500);
  // BENCH_OPTS='{"…"}' tries editor options (to find what a cost comes from).
  if (process.env.BENCH_OPTS) await page.evaluate((o) => window.__roveEditor.updateOptions(JSON.parse(o)), process.env.BENCH_OPTS);
  await page.evaluate(() => {
    const w = window;
    w.__lat = [];
    w.__long = [];
    w.__events = [];
    document.addEventListener("keydown", (e) => {
      const t0 = e.timeStamp;
      requestAnimationFrame(() => {
        const ch = new MessageChannel();
        ch.port1.onmessage = () => w.__lat.push(performance.now() - t0);
        ch.port2.postMessage(0);
      });
    }, true);
    new PerformanceObserver((l) => { for (const e of l.getEntries()) w.__long.push(e.duration); }).observe({ type: "longtask" });
    new PerformanceObserver((l) => { for (const e of l.getEntries()) if (e.name === "keydown") w.__events.push(e.duration); }).observe({ type: "event", durationThreshold: 16 });
  });
  const text = "local value = math.clamp(player.Character and 1 or 0, 0, 10) -- typed during the benchmark ";
  // PROFILE=1 saves a CPU profile of the typing.
  const cdp = process.env.PROFILE ? await page.context().newCDPSession(page) : null;
  if (cdp) { await cdp.send("Profiler.enable"); await cdp.send("Profiler.setSamplingInterval", { interval: 200 }); await cdp.send("Profiler.start"); }
  for (let round = 0; round < 2; round++) await page.keyboard.type(text, { delay: 45 });
  if (cdp) writeFileSync(join(OUT, "bench.cpuprofile"), JSON.stringify((await cdp.send("Profiler.stop")).profile));
  await page.waitForTimeout(1500);
  const m = await page.evaluate(() => ({ lat: window.__lat, long: window.__long, events: window.__events }));
  const sorted = [...m.lat].sort((a, b) => a - b);
  const pct = (p) => sorted[Math.min(sorted.length - 1, Math.floor(p * sorted.length))];
  const stats = { lines, keys: sorted.length, median: +pct(0.5).toFixed(1), p95: +pct(0.95).toFixed(1), max: +sorted[sorted.length - 1].toFixed(1), longTasks: m.long.length, longestTask: m.long.length ? Math.max(...m.long) : 0, slowKeydownEvents: m.events.length };
  check("5,000-line typing: keystroke to paint", stats.p95 < 50, JSON.stringify(stats));
  writeFileSync(join(OUT, `bench-${process.env.BENCH_TAG ?? "editor"}.json`), JSON.stringify(stats, null, 2));
  await page.screenshot({ path: join(OUT, "1440-bench.png") });
  await ctx.close();
}

await browser.close();
server.close();
const failed = results.filter((r) => !r.ok);
console.log(`\n${results.length - failed.length}/${results.length} passed${failed.length ? `; failed: ${failed.map((f) => f.name).join(", ")}` : ""}`);
process.exit(failed.length ? 1 : 0);
