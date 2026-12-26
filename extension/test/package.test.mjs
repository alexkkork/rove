// node --test extension/test/*.test.mjs
// What the stores and reviewers look at: the manifests ask for nothing
// beyond the two game-page patterns, the code has no way to send or keep
// anything, the icons are the sizes they claim, and two builds give the same
// zip bytes.
import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const read = (file) => readFileSync(join(root, file));
const manifest = (target) => JSON.parse(read(`manifest.${target}.json`));
const MATCHES = ["https://www.roblox.com/games/*", "https://www.roblox.com/*/games/*"];

for (const target of ["chrome", "firefox"]) {
  test(`${target} manifest asks for nothing`, () => {
    const m = manifest(target);
    assert.equal(m.manifest_version, 3);
    assert.equal(m.version, "1.0.0");
    for (const key of ["permissions", "optional_permissions", "host_permissions", "optional_host_permissions", "background", "web_accessible_resources", "externally_connectable", "content_security_policy", "action", "options_page", "options_ui", "commands", "declarative_net_request", "oauth2", "key", "update_url"]) {
      assert.equal(m[key], undefined, `${key} must not be set`);
    }
    assert.ok(m.description.length <= 132, "store description limit");
    assert.equal(m.content_scripts.length, 2);
    const [pageScript, buttons] = m.content_scripts;
    assert.deepEqual(pageScript, { matches: MATCHES, js: ["src/page.js"], run_at: "document_idle", world: "MAIN" });
    assert.deepEqual(buttons, { matches: MATCHES, js: ["src/core.js", "src/content.js"], css: ["src/content.css"], run_at: "document_idle" });
  });
}

test("the two manifests differ only in the browser-specific keys", () => {
  const chrome = manifest("chrome");
  const firefox = manifest("firefox");
  assert.equal(chrome.minimum_chrome_version, "111"); // "world": "MAIN" in the manifest
  assert.deepEqual(firefox.browser_specific_settings, {
    gecko: { id: "open-in-rove@rove.wtf", strict_min_version: "128.0", data_collection_permissions: { required: ["none"] } },
  });
  delete chrome.minimum_chrome_version;
  delete firefox.browser_specific_settings;
  assert.deepEqual(chrome, firefox);
});

test("icons are PNGs of the sizes the manifest says", () => {
  for (const [size, file] of Object.entries(manifest("chrome").icons)) {
    const png = read(file);
    assert.equal(png.subarray(1, 4).toString("ascii"), "PNG", file);
    assert.equal(png.readUInt32BE(16), Number(size), `${file} width`);
    assert.equal(png.readUInt32BE(20), Number(size), `${file} height`);
  }
});

test("the scripts can't send, keep or run anything", () => {
  const banned = [
    /\bfetch\s*\(/, /XMLHttpRequest/, /WebSocket/, /EventSource/, /sendBeacon/, /RTCPeerConnection/, /importScripts/, /\bimport\s*\(/,
    /\beval\s*\(/, /new\s+Function/, /setTimeout\s*\(\s*["'`]/, /setInterval/, /innerHTML/, /outerHTML/, /insertAdjacentHTML/, /document\.write/,
    /\bchrome\./, /\bbrowser\./, /document\.cookie/, /localStorage/, /sessionStorage/, /indexedDB/, /caches\./, /postMessage/,
    /window\.open/, /location\s*=/, /location\.(href|assign|replace)\s*[=(]/, /\.src\s*=/, /createElement\(\s*["'](script|iframe|img|link|object|embed)/,
  ];
  for (const file of readdirSync(join(root, "src")).filter((f) => f.endsWith(".js"))) {
    const code = read(join("src", file)).toString("utf8").replace(/^\s*\/\/.*$/gm, "");
    for (const pattern of banned) assert.doesNotMatch(code, pattern, `${file}: ${pattern}`);
  }
  const css = read("src/content.css").toString("utf8");
  assert.doesNotMatch(css, /url\(|@import/, "the stylesheet loads nothing");
});

test("page.js only reads: it writes nothing but its two attributes", () => {
  const code = read("src/page.js").toString("utf8").replace(/^\s*\/\/.*$/gm, "");
  const writes = [...code.matchAll(/\.(setAttribute|removeAttribute)\(\s*([a-z]+)/g)].map((m) => m[1]);
  assert.deepEqual(writes, ["removeAttribute", "setAttribute"]);
  assert.match(code, /put\(cards\[i\], "data-rove-job"/);
  assert.match(code, /put\(cards\[i\], "data-rove-place"/);
  assert.doesNotMatch(code, /\.(appendChild|insertBefore|remove|replaceWith|append|prepend)\(/);
  assert.doesNotMatch(code, /=\s*function|\.prototype\.|defineProperty/, "patches nothing of the page's");
});

test("two builds give byte-identical zips", () => {
  const a = mkdtempSync(join(tmpdir(), "rove-ext-a-"));
  const b = mkdtempSync(join(tmpdir(), "rove-ext-b-"));
  try {
    execFileSync(process.execPath, [join(root, "build.mjs"), "--dist", a], { stdio: "pipe" });
    execFileSync(process.execPath, [join(root, "build.mjs"), "--dist", b], { stdio: "pipe" });
    const zips = readdirSync(a).filter((f) => f.endsWith(".zip")).sort();
    assert.deepEqual(zips, ["open-in-rove-chrome-1.0.0.zip", "open-in-rove-firefox-1.0.0.zip"]);
    for (const zip of zips) assert.ok(readFileSync(join(a, zip)).equals(readFileSync(join(b, zip))), zip);
    const listing = execFileSync("unzip", ["-Z1", join(a, zips[0])]).toString().trim().split("\n");
    assert.deepEqual(listing, ["icons/icon-128.png", "icons/icon-16.png", "icons/icon-32.png", "icons/icon-48.png", "manifest.json", "src/content.css", "src/content.js", "src/core.js", "src/page.js"]);
    assert.ok(readFileSync(join(a, "chrome", "manifest.json")).equals(read("manifest.chrome.json")));
    assert.ok(readFileSync(join(a, "firefox", "manifest.json")).equals(read("manifest.firefox.json")));
  } finally {
    rmSync(a, { recursive: true, force: true });
    rmSync(b, { recursive: true, force: true });
  }
});
