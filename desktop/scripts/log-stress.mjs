// Console stress test: floods the Execute page's output in a browser build
// (the design preview, `vite build` without VITE_ROVE_WEB) and measures how
// the page holds up.
//
//   npx vite build --outDir /tmp/rove-dist
//   PLAYWRIGHT_CORE=/path/to/node_modules/playwright-core CHROME=/path/to/chrome \
//     node scripts/log-stress.mjs /tmp/rove-dist [label] [seconds]
//
// Optional: RATE, CLIENTS, BURST, THROTTLE (CPU slowdown), SHOT (screenshot path).
//
// Lines go in through the preview backend's __roveMockFlood hook (lib/mock.ts),
// as the event socket would deliver them: RATE lines a second across CLIENTS
// clients, then one BURST-line batch. While it runs the script types in the
// editor and switches pages, and records frame gaps, long tasks, input event
// durations, the JS heap and the DOM size. Prints one JSON summary.
import fs from "node:fs";
import path from "node:path";

const { chromium } = await import(process.env.PLAYWRIGHT_CORE ?? "playwright-core");
const [dist, label = "run", secondsArg = "60"] = process.argv.slice(2);
if (!dist) throw new Error("usage: log-stress.mjs <dist dir> [label] [seconds]");
const SECONDS = Number(secondsArg);
const RATE = Number(process.env.RATE ?? 5000);
const CLIENTS = Number(process.env.CLIENTS ?? 8);
const BURST = Number(process.env.BURST ?? 50000);
const CHROME = process.env.CHROME ?? `${process.env.HOME}/.cache/ms-playwright/chromium-1148/chrome-linux/chrome`;
const TYPES = { ".js": "text/javascript", ".css": "text/css", ".html": "text/html", ".svg": "image/svg+xml", ".woff2": "font/woff2", ".png": "image/png", ".webp": "image/webp", ".mp3": "audio/mpeg", ".wasm": "application/wasm", ".json": "application/json" };

const browser = await chromium.launch({ executablePath: CHROME, args: ["--no-sandbox", "--enable-precise-memory-info"] });
const ctx = await browser.newContext({ viewport: { width: 1440, height: 900 } });
await ctx.route("http://rove.test/**", async (r) => {
  const u = new URL(r.request().url());
  let f = path.join(dist, u.pathname);
  if (!fs.existsSync(f) || fs.statSync(f).isDirectory()) f = path.join(dist, "index.html");
  return r.fulfill({ status: 200, contentType: TYPES[path.extname(f)] ?? "application/octet-stream", body: fs.readFileSync(f) });
});
await ctx.addInitScript(() => {
  // The tour and first-run sheets stay closed.
  try { localStorage.setItem("rove:tour", JSON.stringify({ done: true })); } catch {}
  const m = (window.__m = { gaps: [], long: [], events: [], phase: "idle" });
  let last = 0;
  const frame = (t) => {
    if (last) m.gaps.push([m.phase, t - last]);
    last = t;
    requestAnimationFrame(frame);
  };
  requestAnimationFrame(frame);
  new PerformanceObserver((list) => { for (const e of list.getEntries()) m.long.push([m.phase, e.duration]); }).observe({ type: "longtask", buffered: true });
  new PerformanceObserver((list) => { for (const e of list.getEntries()) m.events.push([m.phase, e.name, e.duration]); }).observe({ type: "event", durationThreshold: 16, buffered: true });
  const words = ["loading", "player", "remote", "fired", "humanoid", "part", "tween", "camera", "spawned", "touched"];
  let n = 0;
  const row = (clients) => {
    const c = 1 + (n % clients);
    const i = n++;
    const level = i % 97 === 0 ? "error" : i % 23 === 0 ? "warn" : "print";
    let text = `[${words[i % 10]}] ${words[(i >> 3) % 10]} ${i} pos=(${(i * 7) % 512}.${i % 10}, ${(i * 3) % 90}, ${(i * 11) % 512}) hp=${100 - (i % 100)}`;
    if (i % 41 === 0) text += " " + "detail ".repeat(40);
    if (i % 4999 === 0) text = "x".repeat(4096);
    return [c, level, text];
  };
  // Lines owed by elapsed time, so a page that stalls gets bigger batches
  // (as a socket's buffered messages would arrive), not fewer lines.
  window.__flood = (rate, clients, seconds) => new Promise((done) => {
    const t0 = performance.now();
    let sent = 0;
    const id = setInterval(() => {
      const elapsed = Math.min(seconds, (performance.now() - t0) / 1000);
      const owed = Math.floor(rate * elapsed) - sent;
      const rows = [];
      for (let k = 0; k < owed; k++) rows.push(row(clients));
      sent += owed;
      if (rows.length) window.__roveMockFlood(rows);
      if (elapsed >= seconds) {
        clearInterval(id);
        done(sent);
      }
    }, 100);
  });
  window.__burst = (count, clients) => {
    const rows = [];
    for (let k = 0; k < count; k++) rows.push(row(clients));
    const t = performance.now();
    window.__roveMockFlood(rows);
    return performance.now() - t;
  };
});

const page = await ctx.newPage();
const errors = [];
page.on("pageerror", (e) => errors.push(e.message.slice(0, 200)));
const cdp = await ctx.newCDPSession(page);
await cdp.send("Performance.enable");
// THROTTLE=4: a CPU four times slower (a laptop on battery, a phone).
if (process.env.THROTTLE) await cdp.send("Emulation.setCPUThrottlingRate", { rate: Number(process.env.THROTTLE) });
const sample = async () => {
  await cdp.send("HeapProfiler.collectGarbage");
  const metrics = Object.fromEntries((await cdp.send("Performance.getMetrics")).metrics.map((x) => [x.name, x.value]));
  const dom = await page.evaluate(() => ({ live: document.getElementsByTagName("*").length, rows: document.querySelectorAll(".cl").length }));
  return { heap_mb: +(metrics.JSHeapUsedSize / 1048576).toFixed(1), dom_nodes: dom.live, node_objects: metrics.Nodes, console_rows: dom.rows };
};

await page.goto("http://rove.test/#execute", { waitUntil: "load" });
await page.waitForSelector(".w-console", { timeout: 20000 });
await page.keyboard.press("Escape");
await page.waitForTimeout(2500);
const idle = await sample();

// The flood, with someone using the page meanwhile.
const timings = { type_ms: [], switch_ms: [] };
await page.evaluate(() => { window.__m.phase = "flood"; });
const flood = page.evaluate(([r, c, s]) => window.__flood(r, c, s), [RATE, CLIENTS, SECONDS]);
const samples = [];
const started = Date.now();
const at = (s) => new Promise((r) => setTimeout(r, Math.max(0, started + s * 1000 - Date.now())));
for (let k = 1; k * 10 < SECONDS; k++) {
  await at(k * 10 - 5);
  // Type in the script editor.
  const editor = page.locator(".w-editor .monaco-editor .view-lines").first();
  let t = Date.now();
  await editor.click({ timeout: 30000 });
  await page.keyboard.press("End");
  await page.keyboard.type(`print("typed_${k}")`, { delay: 25 });
  await page.waitForFunction((k) => document.querySelector(".w-editor .view-lines")?.textContent?.includes(`typed_${k}`), k, { timeout: 30000 });
  timings.type_ms.push(Date.now() - t);
  // Another page and back.
  t = Date.now();
  await page.locator('[data-tour="nav-accounts"]').first().click({ timeout: 30000 });
  await page.waitForFunction(() => !document.querySelector(".w-console"), null, { timeout: 30000 });
  await page.locator('[data-tour="nav-execute"]').first().click({ timeout: 30000 });
  await page.waitForSelector(".w-console", { timeout: 30000 });
  timings.switch_ms.push(Date.now() - t);
  await at(k * 10);
  samples.push(await sample());
}
const sent = await flood;
const afterFlood = await sample();

await page.evaluate(() => { window.__m.phase = "burst"; });
const burstCall = await page.evaluate(([n, c]) => window.__burst(n, c), [BURST, CLIENTS]);
await page.waitForTimeout(3000);
await page.evaluate(() => { window.__m.phase = "after"; });
const afterBurst = await sample();

const m = await page.evaluate(() => window.__m);
const stats = (xs) => {
  if (!xs.length) return { n: 0 };
  const s = [...xs].sort((a, b) => a - b);
  const q = (p) => +s[Math.min(s.length - 1, Math.floor(p * s.length))].toFixed(1);
  return { n: s.length, p50: q(0.5), p95: q(0.95), p99: q(0.99), max: +s[s.length - 1].toFixed(1) };
};
const phase = (rows, name) => rows.filter((r) => r[0] === name);
const gaps = (name) => {
  const g = phase(m.gaps, name).map((r) => r[1]);
  return { ...stats(g), over_50ms: g.filter((x) => x > 50).length, over_100ms: g.filter((x) => x > 100).length, fps: +(1000 / (g.reduce((a, b) => a + b, 0) / Math.max(1, g.length))).toFixed(1) };
};
const long = (name) => {
  const l = phase(m.long, name).map((r) => r[1]);
  return { count: l.length, total_ms: Math.round(l.reduce((a, b) => a + b, 0)), max_ms: Math.round(Math.max(0, ...l)) };
};
const report = {
  label, seconds: SECONDS, throttle: Number(process.env.THROTTLE ?? 1), rate: RATE, clients: CLIENTS, lines_sent: sent, burst: BURST,
  idle,
  frames: { flood: gaps("flood"), burst: gaps("burst") },
  long_tasks: { flood: long("flood"), burst: long("burst") },
  input_events: { flood: stats(phase(m.events, "flood").map((r) => r[2])), worst: phase(m.events, "flood").sort((a, b) => b[2] - a[2]).slice(0, 3).map((r) => `${r[1]} ${Math.round(r[2])}ms`) },
  user: { type_ms: timings.type_ms, switch_ms: timings.switch_ms },
  during_flood: { heap_mb_max: Math.max(...samples.map((s) => s.heap_mb)), dom_nodes_max: Math.max(...samples.map((s) => s.dom_nodes)), console_rows_max: Math.max(...samples.map((s) => s.console_rows)) },
  after_flood: afterFlood,
  burst_ingest_ms: +burstCall.toFixed(1),
  after_burst: afterBurst,
  page_errors: errors,
};
console.log(JSON.stringify(report, null, 2));
if (process.env.SHOT) await page.screenshot({ path: process.env.SHOT });
await browser.close();
