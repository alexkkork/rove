// Builds src/lib/editor/executor-docs.json, the editor's hover text and
// parameter hints for Rove's executor functions, from the rove.wtf docs'
// executor reference (names probed from a live sandbox, signatures traced
// from the Rove source). Run after that reference changes:
//
//   node scripts/executor-docs.mjs [path to rove-homepage/docs-src/data]
//
// Each entry is [signature, description, notes?] keyed by the name a script
// uses (aliases included, library members as "crypt.hash").
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const dir = process.argv[2] ?? join(process.env.HOME, "rove-homepage/docs-src/data");
const { groups, libraries } = await import(pathToFileURL(join(dir, "executor.mjs")).href);
const { details } = await import(pathToFileURL(join(dir, "executor-details.mjs")).href);
const api = JSON.parse(readFileSync(join(here, "../src/lib/api-data.json"), "utf8"));

// Every function's own part of a signature, wherever it is written
// ("getrawmetatable(value) -> table? · setrawmetatable(value, mt?) -> value").
const own = new Map();
for (const d of Object.values(details)) {
  for (const part of d.sig.split(" · ")) {
    const m = /^(?:game:)?([\w.]+)\(/.exec(part);
    if (m && !own.has(m[1])) own.set(m[1], part.replace(/^game:/, ""));
  }
}
// Signatures the reference doesn't spell out.
const EXTRA = {
  base64_encode: "base64_encode(data: string) -> string",
  base64_decode: "base64_decode(data: string) -> string",
  jsonencode: "jsonencode(value: any) -> string",
  jsondecode: "jsondecode(json: string) -> any",
  hmac: 'hmac(key: string, data: string, algorithm = "sha256") -> string',
  setrawmetatable: "setrawmetatable(value, mt: table?) -> value",
  getthreadidentity: "getthreadidentity() -> number",
  iscclosure: "iscclosure(f: function) -> boolean",
  islclosure: "islclosure(f: function) -> boolean",
  isexecutorclosure: "isexecutorclosure(f: function) -> boolean",
  isnewcclosure: "isnewcclosure(f: function) -> boolean",
  isreadonly: "isreadonly(t: table) -> boolean",
  makereadonly: "makereadonly(t: table)",
  makewriteable: "makewriteable(t: table)",
  setconstant: "setconstant(f: function, index: number, value)",
  setupvalue: "setupvalue(f: function, index: number, value)",
  getcallstack: "getcallstack() -> {any}",
  isvalidlevel: "isvalidlevel(level: number) -> boolean",
  getreg: "getreg() -> table",
  getallthreads: "getallthreads() -> {thread}",
  getcurrentthread: "getcurrentthread() -> thread",
  getscriptfromthread: "getscriptfromthread(thread: thread) -> Instance?",
  getsenv: "getsenv(script: Instance) -> table?",
  getrenv: "getrenv() -> table",
  gettenv: "gettenv(thread: thread) -> table",
  getnilinstances: "getnilinstances() -> {Instance}",
  getinstancelist: "getinstancelist() -> {Instance}",
  cansignalreplicate: "cansignalreplicate(signal: RBXScriptSignal) -> boolean",
  getcallbackvalue: "getcallbackvalue(instance: Instance, property: string) -> function?",
  setcallbackvalue: "setcallbackvalue(instance: Instance, property: string, callback: function?)",
  iskeydown: "iskeydown(key) -> boolean",
  mouse1press: "mouse1press()",
  mouse1release: "mouse1release()",
  mouse2click: "mouse2click()",
  mouse2press: "mouse2press()",
  mouse2release: "mouse2release()",
  mousescroll: "mousescroll(delta: number)",
  isfile: "isfile(path: string) -> boolean",
  isfolder: "isfolder(path: string) -> boolean",
  makefolder: "makefolder(path: string)",
  delfolder: "delfolder(path: string)",
  delfile: "delfile(path: string)",
  rconsoleclear: "rconsoleclear()",
  rconsolesettitle: "rconsolesettitle(title: string)",
  clear_teleport_queue: "clear_teleport_queue()",
  getteleportqueue: "getteleportqueue() -> {string}",
  isrenderobj: "isrenderobj(value) -> boolean",
  getrenderproperty: "getrenderproperty(drawing, property: string) -> any",
  setrenderproperty: "setrenderproperty(drawing, property: string, value)",
  cleardrawcache: "cleardrawcache()",
  setthreadidentity: "setthreadidentity(identity: number)",
  setclipboard: "setclipboard(text: string)",
  getclipboard: "getclipboard() -> string",
  messagebox: "messagebox(text: string, caption?: string, flags?: number) -> number",
  hookmetamethod: "hookmetamethod(object, name: string, hook: function) -> function?",
  "cache.invalidate": "cache.invalidate(instance: Instance)",
  "cache.iscached": "cache.iscached(instance: Instance) -> boolean",
  "cache.replace": "cache.replace(instance: Instance, replacement: Instance)",
};
const CACHE_TEXT = {
  "cache.invalidate": "Drops an instance from the reference cache, so the next lookup makes a new reference.",
  "cache.iscached": "Whether an instance is in the reference cache.",
  "cache.replace": "Makes lookups of one instance return another's reference.",
};

/** The signature of one name from an entry. */
function sigFor(first, name) {
  if (EXTRA[name]) return EXTRA[name];
  if (own.has(name)) return own.get(name);
  const base = own.get(first) ?? EXTRA[first];
  if (base) return base.replace(first, name);
  return `${name}(…)`;
}

const out = {};
for (const group of groups) {
  for (const [names, text] of group.items) {
    const first = names[0];
    const d = details[first];
    for (const name of names) {
      const sig = sigFor(first, name);
      const alias = name !== first && !own.has(name) && !EXTRA[name] ? `Same as ${first}.` : "";
      const entry = [sig, text + (alias ? ` ${alias}` : "")];
      if (d?.notes?.length) entry.push(d.notes);
      out[name] ??= entry;
    }
  }
}

// Library members: crypt.*, cache.*, debug.* … mostly the same functions as
// the globals of the same name.
const CRYPT = {
  hash: ['crypt.hash(data: string, algorithm = "sha256") -> string', "Hashes data and returns the digest as lowercase hex (md5, sha1, sha224, sha256, sha384, sha512, sha3-*)."],
  hmac: ['crypt.hmac(key: string, data: string, algorithm = "sha256") -> string', "HMAC of data under key, returned as base64."],
  encrypt: ['crypt.encrypt(data: string, key: string, iv?: string, mode = "CBC") -> (string, string)', "AES-encrypts data. key and iv are base64; returns the ciphertext and the IV, both base64. Modes: CBC, CFB, OFB, CTR, ECB, GCM."],
  decrypt: ['crypt.decrypt(data: string, key: string, iv: string, mode = "CBC") -> string', "Decrypts base64 ciphertext made by crypt.encrypt with the same key, IV and mode."],
  generatebytes: ["crypt.generatebytes(size: number) -> string", "size cryptographically random bytes, base64-encoded (up to 131072)."],
  generatekey: ["crypt.generatekey() -> string", "A random 32-byte AES key, base64-encoded."],
  pbkdf2: ['crypt.pbkdf2(password: string, salt: string, iterations?: number, length?: number, algorithm = "sha256") -> string', "Derives a key from a password with PBKDF2."],
  derive: ['crypt.derive(secret: string, length: number, salt?: string, iterations?: number, algorithm = "sha256") -> string', "Derives length bytes of key material from a secret (PBKDF2)."],
  hex_encode: ["crypt.hex_encode(data: string) -> string", "Hex-encodes data. Also crypt.hexencode and crypt.hex.encode."],
  hex_decode: ["crypt.hex_decode(hex: string) -> string", "Decodes hex. Also crypt.hexdecode and crypt.hex.decode."],
  random: ["crypt.random(size: number) -> string", "size cryptographically random raw bytes (up to 131072)."],
};
CRYPT.hexencode = CRYPT.hex_encode;
CRYPT.hexdecode = CRYPT.hex_decode;
CRYPT.base64encode = CRYPT.base64_encode = ["crypt.base64encode(data: string) -> string", "Base64-encodes data."];
CRYPT.base64decode = CRYPT.base64_decode = ["crypt.base64decode(data: string) -> string", "Decodes base64."];
for (const [name, entry] of Object.entries(CRYPT)) out[`crypt.${name}`] = entry;
for (const [name, text] of Object.entries(CACHE_TEXT)) out[name] = [EXTRA[name], text];

const rename = (entry, from, to) => [entry[0].replace(new RegExp(`^${from.replace(/\./g, "\\.")}\\b`), to), ...entry.slice(1)];
for (const lib of libraries) {
  for (const member of lib.members.split(" ")) {
    const key = `${lib.name}.${member}`;
    if (out[key]) continue;
    if (out[member]) out[key] = rename(out[member], member, key);
  }
}
// Every library name the sandbox exposes under another table, by the same rule.
for (const g of Object.keys(api.globals)) {
  if (!g.includes(".") || out[g]) continue;
  const member = g.slice(g.lastIndexOf(".") + 1);
  const lib = g.slice(0, g.indexOf("."));
  if (["fs", "filesystem", "cache", "http", "websocket", "ws", "Websocket", "WebSocket", "base64"].includes(lib) && out[member]) out[g] = rename(out[member], member, g);
}
for (const [alias, real] of [["websocket.connect", "WebSocket.connect"], ["ws.connect", "WebSocket.connect"], ["WebSocket.Connect", "WebSocket.connect"], ["Websocket.connect", "WebSocket.connect"]]) {
  if (out[real] && !out[alias]) out[alias] = rename(out[real], real, alias);
}

for (const [name, entry] of Object.entries(out)) {
  if (!entry[0].endsWith("(…)")) continue;
  if (/console(info|warn|err|error)$/.test(name)) entry[0] = `${name}(...)`;
  else if (/console(create|destroy|hide|show|reset)$|^takeconsole$/.test(name)) entry[0] = `${name}()`;
  else if (name === "gethiddenproperties") entry[0] = "gethiddenproperties(instance) -> {[string]: any}";
  else if (name === "isparallel") entry[0] = "isparallel() -> boolean";
  else if (name === "Drawing.Fonts") entry[0] = "Drawing.Fonts: { UI, System, Plex, Monospace }";
}

const sorted = Object.fromEntries(Object.keys(out).sort().map((k) => [k, out[k]]));
writeFileSync(join(here, "../src/lib/editor/executor-docs.json"), `${JSON.stringify(sorted)}\n`);
console.log(`${Object.keys(sorted).length} executor entries`);
