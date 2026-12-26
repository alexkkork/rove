// Draws the extension's icons: Rove's purple R on a dark rounded tile, the
// mark rove.wtf uses as its favicon. Writes icons/icon.svg (the 128 px
// source) and icons/icon-{16,32,48,128}.png, rendered by Chromium at each
// exact size so the small ones stay sharp.
//
// Only needed when the icon changes (the PNGs are checked in). Needs
// Playwright and a Chromium:
//   PLAYWRIGHT_MODULE=/path/to/node_modules/playwright \
//   CHROMIUM_PATH=/path/to/chrome node extension/tools/icons.mjs
import { createRequire } from "node:module";
import { writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const out = join(here, "..", "icons");

// Rove's R, from rove.wtf's favicon.svg (bounding box 187.5,252 609.5x526).
const R_PATHS = [
  '<path fill-rule="evenodd" d="M190 384 L262 266 Q271 252 290 252 L622 252 A175 175 0 0 1 622 602 L590 602 L768 778 L565 778 L380 602 L328 602 L360 541 Q372 517 357 500 L345 492 Z M196 388 L602 388 A50 50 0 0 1 602 488 L372 488 Q361 488 352 494 Z"/>',
  '<path d="M188 393 Q191 389 196 392 L338 495 Q352 506 345 520 L318 572 L318 778 L200 778 L200 425 Q200 410 192 401 Q186 396 188 393 Z"/>',
];
const R_BOX = { x: 187.5, y: 252, w: 609.5, h: 526 };

// size: canvas; inset: transparent margin around the tile (the Chrome Web
// Store asks for 16 px around a 96 px icon at 128); mark: R width / tile width.
function iconSvg(size, inset, radius, mark) {
  const tile = size - inset * 2;
  const k = (tile * mark) / R_BOX.w;
  const cx = size / 2;
  const cy = size / 2;
  const tx = cx - (R_BOX.x + R_BOX.w / 2) * k;
  const ty = cy - (R_BOX.y + R_BOX.h / 2) * k;
  const n = (v) => Number(v.toFixed(4));
  return [
    `<svg xmlns="http://www.w3.org/2000/svg" width="${size}" height="${size}" viewBox="0 0 ${size} ${size}">`,
    `<defs><linearGradient id="t" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#1d1b25"/><stop offset="1" stop-color="#09080b"/></linearGradient></defs>`,
    `<rect x="${inset}" y="${inset}" width="${tile}" height="${tile}" rx="${radius}" fill="url(#t)"/>`,
    `<rect x="${inset + 0.5}" y="${inset + 0.5}" width="${tile - 1}" height="${tile - 1}" rx="${radius - 0.5}" fill="none" stroke="#ffffff" stroke-opacity="0.1"/>`,
    `<g fill="#9362f4" transform="matrix(${n(k)} 0 0 ${n(k)} ${n(tx)} ${n(ty)})">${R_PATHS.join("")}</g>`,
    `</svg>`,
  ].join("");
}

const SIZES = {
  16: iconSvg(16, 0, 3.5, 0.74),
  32: iconSvg(32, 0, 7, 0.7),
  48: iconSvg(48, 0, 10.5, 0.66),
  128: iconSvg(128, 16, 22, 0.64),
};

async function loadPlaywright() {
  const req = createRequire(import.meta.url);
  const where = process.env.PLAYWRIGHT_MODULE || "playwright";
  return req(where);
}

const { chromium } = await loadPlaywright();
const browser = await chromium.launch({
  executablePath: process.env.CHROMIUM_PATH || undefined,
  headless: false,
  args: ["--headless=new"],
});
try {
  // All sizes on one page, side by side, each clipped out at its own size.
  const page = await browser.newPage({ deviceScaleFactor: 1, viewport: { width: 400, height: 200 } });
  writeFileSync(join(out, "icon.svg"), SIZES[128] + "\n");
  let x = 0;
  const spots = [];
  const cells = Object.entries(SIZES).map(([size, svg]) => {
    const cell = `<div style="position:absolute;left:${x}px;top:0;width:${size}px;height:${size}px">${svg}</div>`;
    spots.push([Number(size), x]);
    x += Number(size) + 8;
    return cell;
  });
  await page.setContent(
    `<!doctype html><html><body style="margin:0;background:transparent">${cells.join("")}</body></html>`,
  );
  for (const [s, left] of spots) {
    const png = await page.screenshot({ clip: { x: left, y: 0, width: s, height: s }, omitBackground: true });
    writeFileSync(join(out, `icon-${s}.png`), png);
    console.log(`icons/icon-${s}.png ${png.length} bytes`);
  }
} finally {
  await browser.close();
}
