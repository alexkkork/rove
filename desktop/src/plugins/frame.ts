// Builds a plugin's frame: an <iframe sandbox="allow-scripts"> (no
// allow-same-origin, so an opaque origin: no cookies, no storage, no access
// to Rove's window or other plugins' frames) whose document starts with a
// strict CSP and the SDK. The plugin's own scripts are taken out of its HTML
// here and handed to the SDK over the init message, which runs them as blob:
// scripts; nothing else may load or connect anywhere unless the user granted
// a domain.
import BOOT from "./frame-sdk.js?raw";
import { BOOT_HASH } from "./boot-hash";
import { NET_PREFIX, type CodeEntry, type EntryName } from "./manifest";
import type { InstalledPlugin } from "./registry";

export interface FrameScript { code: string; module: boolean }
export interface FrameDoc { html: string; scripts: FrameScript[] }

/** The frame's own CSP. The desktop app's CSP applies on top of it (srcdoc frames inherit it). */
export function frameCsp(granted: string[]): string {
  const hosts = granted.filter((g) => g.startsWith(NET_PREFIX)).map((g) => `https://${g.slice(NET_PREFIX.length)}`);
  const connect = hosts.length ? hosts.join(" ") : "'none'";
  return [
    "default-src 'none'",
    `script-src 'sha256-${BOOT_HASH}' blob:`,
    "style-src 'unsafe-inline'",
    "img-src data: blob:",
    "font-src data:",
    "media-src data: blob:",
    `connect-src ${connect}`,
    "frame-src 'none'",
    "child-src 'none'",
    "worker-src 'none'",
    "object-src 'none'",
    "manifest-src 'none'",
    "base-uri 'none'",
    "form-action 'none'",
  ].join("; ");
}

/** Rove's look for plugins: the same tokens as the app, with system fonts
 *  (the frame can't load Rove's font files). Plugins may override any of it. */
const THEME = `:root{color-scheme:dark;--bg:#1a1a19;--bg-2:#090909;--raised:#262523;--well:#030303;--text:#f1ede6;--muted:#a29e97;--faint:#6f6c66;--accent:#ff9d2e;--accent-2:#d97a12;--ink:#170b00;--green:#46de80;--red:#ff5f52;--amber:#ffc24a;--line:#ffffff0f;--line-2:#ffffff17;--mono:ui-monospace,Menlo,Consolas,monospace;--font:-apple-system,BlinkMacSystemFont,"Segoe UI",system-ui,sans-serif}
html,body{margin:0;background:transparent;color:var(--text);font:400 13.5px/1.5 var(--font);-webkit-font-smoothing:antialiased}
*{box-sizing:border-box}
.label{font-family:var(--mono);font-size:11px;letter-spacing:.08em;text-transform:uppercase;color:var(--faint)}
.mono{font-family:var(--mono)}.muted{color:var(--muted)}.faint{color:var(--faint)}.accent{color:var(--accent)}
.card{background:var(--bg-2);border:1px solid var(--line);border-radius:16px;padding:14px 16px}
button,.btn{font:inherit;color:var(--text);background:var(--raised);border:1px solid var(--line-2);border-radius:999px;padding:6px 14px;cursor:pointer}
button:hover,.btn:hover{border-color:#4a4844}
button.primary,.btn.primary{background:var(--accent);color:var(--ink);border-color:transparent;font-weight:600}
button:disabled{opacity:.45;cursor:default}
input,textarea,select{font:inherit;color:var(--text);background:var(--well);border:1px solid var(--line-2);border-radius:10px;padding:7px 10px;outline:none}
input:focus,textarea:focus{border-color:color-mix(in srgb,var(--accent) 60%,transparent)}
::-webkit-scrollbar{width:10px;height:10px}::-webkit-scrollbar-thumb{background:#302f2c;border-radius:10px;border:3px solid transparent;background-clip:padding-box}`;

const SCRIPT_TYPES = new Set(["", "text/javascript", "application/javascript", "module"]);

/** The frame document for one entry of a plugin, and the scripts the SDK runs. */
export function frameDocument(plugin: InstalledPlugin, entry: EntryName): FrameDoc {
  const code: CodeEntry | undefined = plugin.manifest[entry];
  const source = code?.html ?? `<!doctype html><html><head></head><body><script>${(code?.js ?? "").replace(/<\/script/gi, "<\\/script")}</script></body></html>`;
  // DOMParser documents are inert: nothing in them runs or loads here.
  const doc = new DOMParser().parseFromString(source, "text/html");
  const scripts: FrameScript[] = [];
  for (const s of [...doc.querySelectorAll("script")]) {
    const type = (s.getAttribute("type") ?? "").trim().toLowerCase();
    if (!s.hasAttribute("src") && SCRIPT_TYPES.has(type)) scripts.push({ code: s.textContent ?? "", module: type === "module" });
    s.remove();
  }
  // Nothing that loads, navigates or changes the base: external styles and
  // prefetch hints, refresh/CSP meta tags, <base>, and also <script src>
  // above (plugins bundle their code).
  for (const el of [...doc.querySelectorAll("link, meta[http-equiv], base, iframe, frame, object, embed, portal")]) el.remove();
  if (code?.js && code.html) scripts.push({ code: code.js, module: false });
  const head = doc.head;
  const meta = doc.createElement("meta");
  meta.setAttribute("http-equiv", "Content-Security-Policy");
  meta.setAttribute("content", frameCsp(plugin.granted));
  const charset = doc.createElement("meta");
  charset.setAttribute("charset", "utf-8");
  const referrer = doc.createElement("meta");
  referrer.setAttribute("name", "referrer");
  referrer.setAttribute("content", "no-referrer");
  const style = doc.createElement("style");
  style.textContent = THEME;
  const boot = doc.createElement("script");
  boot.textContent = BOOT;
  // The CSP comes first, before anything of the plugin's.
  head.prepend(meta, charset, referrer, style, boot);
  return { html: `<!doctype html>${doc.documentElement.outerHTML}`, scripts };
}

/** Feature policy for the frame: none of the powerful features. */
const ALLOW = ["camera", "microphone", "geolocation", "clipboard-read", "clipboard-write", "display-capture", "fullscreen", "payment", "usb", "serial", "hid", "bluetooth", "midi", "publickey-credentials-get", "screen-wake-lock", "accelerometer", "gyroscope", "magnetometer"]
  .map((f) => `${f} 'none'`).join("; ");

/** A new, not yet attached iframe for a plugin entry. Attributes are set
 *  before it's inserted, so the sandbox applies from its first document. */
export function createFrame(plugin: InstalledPlugin, entry: EntryName, doc: FrameDoc): HTMLIFrameElement {
  const f = document.createElement("iframe");
  f.setAttribute("sandbox", "allow-scripts");
  f.setAttribute("allow", ALLOW);
  f.setAttribute("referrerpolicy", "no-referrer");
  // Chromium: an anonymous frame (no cookies or storage at all), on top of the sandbox.
  f.setAttribute("credentialless", "");
  f.setAttribute("loading", "eager");
  f.setAttribute("title", `${plugin.manifest.name} (plugin)`);
  f.dataset.plugin = plugin.manifest.id;
  f.dataset.entry = entry;
  f.className = "plugin-frame";
  f.srcdoc = doc.html;
  return f;
}
