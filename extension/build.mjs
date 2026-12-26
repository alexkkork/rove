// Builds the Open in Rove extension for Chrome/Edge and Firefox:
//   dist/chrome/, dist/firefox/                     unpacked, for "Load unpacked"
//   dist/open-in-rove-chrome-<version>.zip          for the Chrome Web Store / Edge Add-ons
//   dist/open-in-rove-firefox-<version>.zip         for addons.mozilla.org
// Only the files the manifest names are packed. The zips are byte-for-byte
// the same on every build of the same sources (sorted entries, one fixed
// timestamp, no compression, no extra fields), so anyone can check a
// published zip against this folder.
//
//   node extension/build.mjs [--dist <dir>] [--copy-to <dir>]
// Node 18 or newer; no packages.
import { createHash } from "node:crypto";
import { copyFileSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { basename, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = dirname(fileURLToPath(import.meta.url));
const TARGETS = ["chrome", "firefox"];
// 26 Dec 2026 00:00:00, the Rove 1.00 release date, for every zip entry.
const DOS_DATE = ((2026 - 1980) << 9) | (12 << 5) | 26;
const DOS_TIME = 0;

function args(argv) {
  const out = { dist: join(root, "dist"), copyTo: null };
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--dist") out.dist = resolve(argv[++i]);
    else if (argv[i] === "--copy-to") out.copyTo = resolve(argv[++i]);
    else throw new Error(`unknown argument ${argv[i]}`);
  }
  return out;
}

function readManifest(target) {
  return JSON.parse(readFileSync(join(root, `manifest.${target}.json`), "utf8"));
}

// Every file a manifest refers to, sorted, plus manifest.json itself.
function filesOf(manifest) {
  const files = new Set(Object.values(manifest.icons || {}));
  for (const entry of manifest.content_scripts || []) {
    for (const file of [...(entry.js || []), ...(entry.css || [])]) files.add(file);
  }
  for (const file of files) {
    if (!/^[a-z0-9][a-z0-9/_.-]*$/.test(file) || file.includes("..")) throw new Error(`odd file name in manifest: ${file}`);
    if (!existsSync(join(root, file))) throw new Error(`manifest names a missing file: ${file}`);
  }
  return [...files].sort();
}

const CRC_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let n = 0; n < 256; n++) {
    let c = n;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    table[n] = c >>> 0;
  }
  return table;
})();

function crc32(buf) {
  let c = 0xffffffff;
  for (let i = 0; i < buf.length; i++) c = CRC_TABLE[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}

// A plain zip of stored (uncompressed) entries: [{name, data}] in the given order.
function zip(entries) {
  const locals = [];
  const centrals = [];
  let offset = 0;
  for (const { name, data } of entries) {
    const nameBuf = Buffer.from(name, "ascii");
    const crc = crc32(data);
    const local = Buffer.alloc(30);
    local.writeUInt32LE(0x04034b50, 0);
    local.writeUInt16LE(10, 4); // version needed: 1.0, stored
    local.writeUInt16LE(0, 6); // flags
    local.writeUInt16LE(0, 8); // method: stored
    local.writeUInt16LE(DOS_TIME, 10);
    local.writeUInt16LE(DOS_DATE, 12);
    local.writeUInt32LE(crc, 14);
    local.writeUInt32LE(data.length, 18);
    local.writeUInt32LE(data.length, 22);
    local.writeUInt16LE(nameBuf.length, 26);
    local.writeUInt16LE(0, 28); // no extra field
    locals.push(local, nameBuf, data);

    const central = Buffer.alloc(46);
    central.writeUInt32LE(0x02014b50, 0);
    central.writeUInt16LE((3 << 8) | 20, 4); // made by: Unix, zip 2.0
    central.writeUInt16LE(10, 6);
    central.writeUInt16LE(0, 8);
    central.writeUInt16LE(0, 10);
    central.writeUInt16LE(DOS_TIME, 12);
    central.writeUInt16LE(DOS_DATE, 14);
    central.writeUInt32LE(crc, 16);
    central.writeUInt32LE(data.length, 20);
    central.writeUInt32LE(data.length, 24);
    central.writeUInt16LE(nameBuf.length, 28);
    central.writeUInt16LE(0, 30); // extra
    central.writeUInt16LE(0, 32); // comment
    central.writeUInt16LE(0, 34); // disk
    central.writeUInt16LE(0, 36); // internal attributes
    central.writeUInt32LE((0o100644 << 16) >>> 0, 38); // -rw-r--r--
    central.writeUInt32LE(offset, 42);
    centrals.push(central, nameBuf);
    offset += 30 + nameBuf.length + data.length;
  }
  const centralSize = centrals.reduce((n, b) => n + b.length, 0);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(0, 4);
  end.writeUInt16LE(0, 6);
  end.writeUInt16LE(entries.length, 8);
  end.writeUInt16LE(entries.length, 10);
  end.writeUInt32LE(centralSize, 12);
  end.writeUInt32LE(offset, 16);
  end.writeUInt16LE(0, 20);
  return Buffer.concat([...locals, ...centrals, end]);
}

function build(target, dist) {
  const manifest = readManifest(target);
  const files = filesOf(manifest);
  const dir = join(dist, target);
  rmSync(dir, { recursive: true, force: true });
  const entries = [{ name: "manifest.json", data: readFileSync(join(root, `manifest.${target}.json`)) }];
  for (const file of files) entries.push({ name: file, data: readFileSync(join(root, file)) });
  entries.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
  for (const { name, data } of entries) {
    mkdirSync(dirname(join(dir, name)), { recursive: true });
    writeFileSync(join(dir, name), data);
  }
  const zipPath = join(dist, `open-in-rove-${target}-${manifest.version}.zip`);
  const bytes = zip(entries);
  writeFileSync(zipPath, bytes);
  return { target, version: manifest.version, dir, zipPath, bytes: bytes.length, files: entries.length, sha256: createHash("sha256").update(bytes).digest("hex") };
}

const opts = args(process.argv.slice(2));
const versions = new Set(TARGETS.map((t) => readManifest(t).version));
if (versions.size !== 1) throw new Error(`the manifests disagree on the version: ${[...versions].join(", ")}`);
mkdirSync(opts.dist, { recursive: true });
for (const target of TARGETS) {
  const result = build(target, opts.dist);
  console.log(`${basename(result.zipPath)}  ${result.bytes} bytes, ${result.files} files, sha256 ${result.sha256}`);
  if (opts.copyTo) {
    mkdirSync(opts.copyTo, { recursive: true });
    copyFileSync(result.zipPath, join(opts.copyTo, basename(result.zipPath)));
  }
}
