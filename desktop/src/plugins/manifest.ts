// Rove plugin manifests (format v1): one JSON file that says what a plugin
// adds (a page, a client-card button or panel, an on-join Luau script, Rove
// AI skills, background code) and which permissions it needs. Code is inline
// in the file or in files next to it ("src"), which are fetched once at
// install time and frozen into the installed copy, so what the user reviewed
// is exactly what runs until they approve an update.

export const MANIFEST_VERSION = 1;
export const MAX_MANIFEST_BYTES = 1_000_000;

export type Risk = "read" | "act" | "danger";

/** Every permission a plugin can ask for, as the install screen shows it. */
export const PERMISSIONS: Record<string, { label: string; detail: string; risk: Risk }> = {
  clients: { label: "See your clients", detail: "Which clients are running: account names, games, servers, status, ping and memory.", risk: "read" },
  logs: { label: "Read client output", detail: "Everything your clients print, as it arrives.", risk: "read" },
  chat: { label: "Read in-game chat", detail: "The chat messages your clients' accounts see.", risk: "read" },
  network: { label: "See network stats", detail: "Each client's packet rates and totals.", risk: "read" },
  control: { label: "Control your clients", detail: "Leave, rejoin and move your clients to other servers.", risk: "act" },
  execute: { label: "Run code in your clients", detail: "Run any Luau it chooses in your clients, as your accounts.", risk: "danger" },
  onjoin: { label: "Run its script when a client joins", detail: "Runs the Luau script shown below in every client that joins a game.", risk: "danger" },
  ai: { label: "Add Rove AI skills", detail: "Rove AI can call this plugin's skills. Rove asks you before the first use of each one.", risk: "act" },
};

/** A domain the plugin may connect to: "net:api.example.com" or "net:*.example.com". */
export const NET_PREFIX = "net:";
const HOST = /^(\*\.)?([a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}$/;
/** Never grantable: Rove's own servers and anything local. */
const BLOCKED_HOSTS = [/(^|\.)rove\.wtf$/, /(^|\.)localhost$/, /(^|\.)local$/, /(^|\.)internal$/, /(^|\.)sslip\.io$/, /(^|\.)vercel\.app$/];

export function permissionInfo(p: string): { label: string; detail: string; risk: Risk } {
  if (p.startsWith(NET_PREFIX)) {
    const host = p.slice(NET_PREFIX.length);
    return { label: `Connect to ${host}`, detail: `Send and receive data from ${host.startsWith("*.") ? `any address under ${host.slice(2)}` : host} (no cookies or sign-ins of yours go with it).`, risk: "act" };
  }
  return PERMISSIONS[p] ?? { label: p, detail: "Unknown permission", risk: "danger" };
}

export interface CodeEntry {
  /** An HTML document (UI entries) */
  html?: string;
  /** A script; becomes <script> in an empty document */
  js?: string;
}

export interface Skill {
  /** a-z, 0-9 and _ (at most 20) */
  name: string;
  description: string;
  input_schema: JsonSchema;
}

export interface JsonSchema {
  type?: string;
  description?: string;
  properties?: Record<string, JsonSchema>;
  required?: string[];
  items?: JsonSchema;
  enum?: (string | number)[];
  minimum?: number;
  maximum?: number;
  minLength?: number;
  maxLength?: number;
  minItems?: number;
  maxItems?: number;
  additionalProperties?: boolean;
}

export interface Manifest {
  rove_plugin: 1;
  id: string;
  name: string;
  version: string;
  author: string;
  description: string;
  homepage?: string;
  permissions: string[];
  /** A tab in the nav */
  page?: CodeEntry & { title: string };
  /** On every client card: a button (handled by `background`) or a panel */
  card?: CodeEntry & { kind: "button" | "panel"; label: string; height?: number };
  /** Hidden code that runs while the plugin is enabled (skills, card buttons, events) */
  background?: CodeEntry;
  /** Luau run in each client once it joins a game */
  onJoin?: { luau: string; sandbox?: boolean; places?: number[] };
  skills?: Skill[];
}

export type EntryName = "page" | "card" | "background";

const ID = /^[a-z0-9](?:[a-z0-9-]{1,30}[a-z0-9])$/;
const SKILL = /^[a-z][a-z0-9_]{0,19}$/;
const VERSION = /^[0-9A-Za-z.+-]{1,20}$/;

class Invalid extends Error {}
const fail = (why: string): never => { throw new Invalid(why); };

function str(v: unknown, what: string, max: number, required = true): string {
  if (v == null || v === "") {
    if (required) fail(`${what} is missing`);
    return "";
  }
  if (typeof v !== "string") return fail(`${what} must be text`);
  if (v.length > max) fail(`${what} is too long (max ${max} characters)`);
  return v;
}

/** Plain text for names and labels: no control characters or bidi overrides. */
function plain(v: string): string {
  return v.replace(/[\u0000-\u001f\u007f‎‏‪-‮⁦-⁩]/g, " ").replace(/\s+/g, " ").trim();
}

function code(entry: unknown, what: string): CodeEntry {
  if (!entry || typeof entry !== "object") return fail(`${what} must be an object`);
  const e = entry as Record<string, unknown>;
  const html = str(e.html, `${what}.html`, 400_000, false);
  const js = str(e.js, `${what}.js`, 400_000, false);
  if (!html && !js) fail(`${what} needs html or js (or a src file)`);
  return { ...(html ? { html } : {}), ...(js ? { js } : {}) };
}

/** A JSON-schema subset that Rove AI's server also accepts for plugin skills. */
export function checkSchema(s: unknown, what: string, depth = 0): JsonSchema {
  if (!s || typeof s !== "object" || Array.isArray(s)) return fail(`${what} must be an object`);
  if (depth > 3) fail(`${what} is nested too deeply`);
  const o = s as Record<string, unknown>;
  const allowed = new Set(["type", "description", "properties", "required", "items", "enum", "minimum", "maximum", "minLength", "maxLength", "minItems", "maxItems", "additionalProperties"]);
  for (const k of Object.keys(o)) if (!allowed.has(k)) fail(`${what}: "${k}" isn't supported`);
  const out: JsonSchema = {};
  const type = o.type;
  if (!["object", "string", "integer", "number", "boolean", "array"].includes(String(type))) fail(`${what}.type must be object, string, integer, number, boolean or array`);
  out.type = String(type);
  if (o.description != null) out.description = plain(str(o.description, `${what}.description`, 300));
  for (const k of ["minimum", "maximum", "minLength", "maxLength", "minItems", "maxItems"] as const) {
    if (o[k] != null) {
      if (typeof o[k] !== "number" || !Number.isFinite(o[k])) fail(`${what}.${k} must be a number`);
      out[k] = o[k] as number;
    }
  }
  if (o.enum != null) {
    if (!Array.isArray(o.enum) || !o.enum.length || o.enum.length > 50 || !o.enum.every((x) => (typeof x === "string" && x.length <= 100) || typeof x === "number")) fail(`${what}.enum must be a short list of strings or numbers`);
    out.enum = o.enum as (string | number)[];
  }
  if (out.type === "object") {
    const props = o.properties ?? {};
    if (typeof props !== "object" || Array.isArray(props)) fail(`${what}.properties must be an object`);
    const keys = Object.keys(props as object);
    if (keys.length > 16) fail(`${what} has too many properties (max 16)`);
    out.properties = {};
    for (const k of keys) {
      if (!/^[A-Za-z_][A-Za-z0-9_]{0,39}$/.test(k)) fail(`${what}: property name "${k}" isn't allowed`);
      out.properties[k] = checkSchema((props as Record<string, unknown>)[k], `${what}.${k}`, depth + 1);
    }
    if (o.required != null) {
      if (!Array.isArray(o.required) || !o.required.every((r) => typeof r === "string" && keys.includes(r))) fail(`${what}.required must list its properties`);
      out.required = o.required as string[];
    }
    out.additionalProperties = false;
  } else if (out.type === "array") {
    if (o.items == null) fail(`${what}.items is missing`);
    out.items = checkSchema(o.items, `${what}.items`, depth + 1);
  }
  return out;
}

export function checkPermission(p: unknown): string {
  if (typeof p !== "string") return fail("permissions must be text");
  if (p.startsWith(NET_PREFIX)) {
    const host = p.slice(NET_PREFIX.length).toLowerCase();
    if (!HOST.test(host)) fail(`"${p}" isn't a domain name (use net:api.example.com)`);
    if (BLOCKED_HOSTS.some((b) => b.test(host.replace(/^\*\./, "")))) fail(`Plugins can't connect to ${host}`);
    if (host.startsWith("*.") && host.split(".").length < 3) fail(`"${p}" is too broad`);
    return `${NET_PREFIX}${host}`;
  }
  if (!Object.hasOwn(PERMISSIONS, p)) fail(`Unknown permission "${p}"`);
  return p;
}

/**
 * Checks and normalizes a manifest. `src` references must already be
 * resolved (see resolveSources). Throws an Error with a readable reason.
 */
export function parseManifest(input: unknown): Manifest {
  try {
    if (!input || typeof input !== "object" || Array.isArray(input)) fail("A plugin file is a JSON object");
    const m = input as Record<string, unknown>;
    if (m.rove_plugin !== MANIFEST_VERSION) fail(`This isn't a Rove plugin (rove_plugin must be ${MANIFEST_VERSION})`);
    const id = str(m.id, "id", 32);
    if (!ID.test(id) || id.includes("--")) fail("id must be 3-32 lowercase letters, digits and single dashes");
    const permissions = Array.isArray(m.permissions) ? [...new Set(m.permissions.map(checkPermission))] : m.permissions == null ? [] : fail("permissions must be a list");
    if (permissions.length > 16) fail("Too many permissions (max 16)");
    const out: Manifest = {
      rove_plugin: 1,
      id,
      name: plain(str(m.name, "name", 40)),
      version: str(m.version, "version", 20),
      author: plain(str(m.author, "author", 60, false)),
      description: plain(str(m.description, "description", 300, false)),
      permissions,
    };
    if (!out.name) fail("name is missing");
    if (!VERSION.test(out.version)) fail("version may use letters, digits, dots, + and -");
    if (m.homepage != null) {
      const h = str(m.homepage, "homepage", 300);
      if (!/^https:\/\/[^\s]+$/.test(h)) fail("homepage must be an https:// link");
      out.homepage = h;
    }
    if (m.page != null) {
      const p = m.page as Record<string, unknown>;
      out.page = { ...code(p, "page"), title: plain(str(p.title, "page.title", 16)) };
    }
    if (m.card != null) {
      const c = m.card as Record<string, unknown>;
      const kind = c.kind === "panel" ? "panel" : c.kind === "button" ? "button" : fail('card.kind must be "button" or "panel"');
      const label = plain(str(c.label, "card.label", 24));
      if (kind === "panel") {
        const height = c.height == null ? 120 : typeof c.height === "number" ? Math.round(Math.min(400, Math.max(40, c.height))) : fail("card.height must be a number");
        out.card = { ...code(c, "card"), kind, label, height };
      } else {
        if (c.html != null || c.js != null) fail("A card button has no code of its own: its clicks go to background (rove.card.onClick)");
        out.card = { kind, label };
      }
    }
    if (m.background != null) out.background = code(m.background, "background");
    if (m.onJoin != null) {
      const j = m.onJoin as Record<string, unknown>;
      const luau = str(j.luau, "onJoin.luau", 200_000);
      const places = j.places == null ? undefined : Array.isArray(j.places) && j.places.length <= 50 && j.places.every((x) => Number.isSafeInteger(x) && (x as number) > 0) ? (j.places as number[]) : fail("onJoin.places must be a list of place ids");
      out.onJoin = { luau, ...(j.sandbox === true ? { sandbox: true } : {}), ...(places ? { places } : {}) };
      if (!permissions.includes("onjoin")) fail('An onJoin script needs the "onjoin" permission');
    }
    if (m.skills != null) {
      if (!Array.isArray(m.skills) || m.skills.length > 8) fail("skills must be a list of at most 8");
      const names = new Set<string>();
      out.skills = (m.skills as unknown[]).map((raw, i) => {
        const s = (raw ?? {}) as Record<string, unknown>;
        const name = str(s.name, `skills[${i}].name`, 20);
        if (!SKILL.test(name)) fail(`skills[${i}].name must be lowercase letters, digits and _ (starting with a letter)`);
        if (names.has(name)) fail(`Two skills are called ${name}`);
        names.add(name);
        const schema = checkSchema(s.input_schema ?? { type: "object", properties: {} }, `skills[${i}].input_schema`);
        if (schema.type !== "object") fail(`skills[${i}].input_schema must be an object schema`);
        if (JSON.stringify(schema).length > 4000) fail(`skills[${i}].input_schema is too big`);
        return { name, description: plain(str(s.description, `skills[${i}].description`, 600)), input_schema: schema };
      });
      if (out.skills.length && !permissions.includes("ai")) fail('Skills need the "ai" permission');
      if (out.skills.length && !out.background) fail("Skills are answered by background code: add background");
    }
    if (out.card?.kind === "button" && !out.background) fail("A card button needs background code to handle its clicks");
    if (!out.page && !out.card && !out.background && !out.onJoin) fail("This plugin adds nothing (no page, card, background or onJoin)");
    return out;
  } catch (e) {
    if (e instanceof Invalid) throw new Error(e.message);
    throw e;
  }
}

/** The plugin's files (manifest and code) for "view source". */
export function sourceFiles(m: Manifest): { name: string; text: string; lang: string }[] {
  const files: { name: string; text: string; lang: string }[] = [];
  const add = (name: string, e?: CodeEntry) => {
    if (e?.html) files.push({ name: `${name}.html`, text: e.html, lang: "html" });
    if (e?.js) files.push({ name: `${name}.js`, text: e.js, lang: "js" });
  };
  add("page", m.page);
  add("card", m.card);
  add("background", m.background);
  if (m.onJoin) files.push({ name: "on-join.luau", text: m.onJoin.luau, lang: "luau" });
  files.unshift({ name: "plugin.json", text: JSON.stringify(m, null, 2), lang: "json" });
  return files;
}

/** Fetches a URL for a plugin install: https (or this site), no credentials, size-capped. */
export async function fetchText(url: string, max = MAX_MANIFEST_BYTES): Promise<string> {
  let u: URL;
  try { u = new URL(url, location.href); } catch { throw new Error("That isn't a link"); }
  const sameSite = u.origin === location.origin;
  if (u.protocol !== "https:" && !sameSite) throw new Error("Plugins install from https:// links only");
  let r: Response;
  try {
    r = await fetch(u.href, { credentials: "omit", referrerPolicy: "no-referrer", cache: "no-store", redirect: "follow", mode: sameSite ? "same-origin" : "cors" });
  } catch {
    throw new Error(`Couldn't download ${u.host}${u.pathname}. The server must allow downloads from other sites (CORS), like raw GitHub and gist links do.`);
  }
  if (!r.ok) throw new Error(`Couldn't download it (${r.status})`);
  const text = await r.text();
  if (text.length > max) throw new Error("That file is too big for a plugin");
  return text;
}

/** Inlines "src" files (relative to the manifest's URL; fetched once, at install). */
export async function resolveSources(raw: Record<string, unknown>, base: string | null): Promise<Record<string, unknown>> {
  const out: Record<string, unknown> = { ...raw };
  const load = async (src: unknown, what: string) => {
    if (typeof src !== "string" || !src) throw new Error(`${what}.src must be a file name`);
    if (!base) throw new Error(`${what}.src points to a file, but this plugin wasn't installed from a link. Put the code inline.`);
    const u = new URL(src, base);
    if (new URL(base).origin !== u.origin) throw new Error(`${what}.src must be next to the plugin file`);
    return fetchText(u.href, 400_000);
  };
  for (const key of ["page", "card", "background"] as const) {
    const e = raw[key] as Record<string, unknown> | undefined;
    if (e && typeof e === "object" && e.src != null) {
      const text = await load(e.src, key);
      const { src, ...rest } = e;
      out[key] = { ...rest, ...(String(src).endsWith(".js") ? { js: text } : { html: text }) };
    }
  }
  const j = raw.onJoin as Record<string, unknown> | undefined;
  if (j && typeof j === "object" && j.src != null) {
    const { src, ...rest } = j;
    out.onJoin = { ...rest, luau: await load(src, "onJoin") };
  }
  return out;
}

/** A stable fingerprint of what runs (shown on install and update). */
export async function fingerprint(m: Manifest): Promise<string> {
  const text = JSON.stringify(m);
  if (globalThis.crypto?.subtle) {
    const d = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
    return [...new Uint8Array(d)].slice(0, 8).map((b) => b.toString(16).padStart(2, "0")).join("");
  }
  // Not a secure context (some previews): a non-cryptographic fallback.
  let h1 = 0x811c9dc5, h2 = 0x01000193;
  for (let i = 0; i < text.length; i++) {
    h1 = Math.imul(h1 ^ text.charCodeAt(i), 16777619);
    h2 = Math.imul(h2 ^ text.charCodeAt(i), 2246822519);
  }
  return ((h1 >>> 0).toString(16).padStart(8, "0") + (h2 >>> 0).toString(16).padStart(8, "0"));
}

/** Permissions in `next` that `prev` didn't ask for. */
export function addedPermissions(prev: string[], next: string[]): string[] {
  return next.filter((p) => !prev.includes(p));
}
