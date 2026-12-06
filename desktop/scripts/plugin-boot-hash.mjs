// The plugin frame SDK (src/plugins/frame-sdk.js) runs inline in every
// plugin frame, allowed by its hash: in the frame's own CSP
// (src/plugins/boot-hash.ts) and in the desktop app's CSP
// (src-tauri/tauri.conf.json), which srcdoc frames inherit.
//
//   node scripts/plugin-boot-hash.mjs          checks both (exit 1 if stale)
//   node scripts/plugin-boot-hash.mjs --write  updates both
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.join(path.dirname(fileURLToPath(import.meta.url)), "..");
const sdk = fs.readFileSync(path.join(root, "src/plugins/frame-sdk.js"), "utf8");
if (/<\/script/i.test(sdk)) throw new Error("frame-sdk.js must not contain </script");
const hash = createHash("sha256").update(sdk, "utf8").digest("base64");
const tsFile = path.join(root, "src/plugins/boot-hash.ts");
const confFile = path.join(root, "src-tauri/tauri.conf.json");
const ts = fs.readFileSync(tsFile, "utf8");
const confText = fs.readFileSync(confFile, "utf8");
const csp = JSON.parse(confText).app.security.csp;

const nextTs = ts.replace(/BOOT_HASH = "[^"]*"/, `BOOT_HASH = "${hash}"`);
const nextCsp = csp.replace(/script-src ([^;]*)/, (_, list) => {
  const kept = list.split(/\s+/).filter((s) => s && !/^'sha256-/.test(s) && s !== "blob:");
  return `script-src ${[...kept, `'sha256-${hash}'`, "blob:"].join(" ")}`;
});

if (process.argv.includes("--write")) {
  fs.writeFileSync(tsFile, nextTs);
  // A text edit of the one value, so the rest of the file keeps its formatting.
  fs.writeFileSync(confFile, confText.replace(JSON.stringify(csp), JSON.stringify(nextCsp)));
  console.log(`plugin SDK hash ${hash} written`);
} else if (nextTs !== ts || nextCsp !== csp) {
  console.error(`plugin SDK hash is stale (now ${hash}); run node scripts/plugin-boot-hash.mjs --write`);
  process.exit(1);
} else {
  console.log(`plugin SDK hash ${hash} ok`);
}
