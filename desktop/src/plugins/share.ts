// Sharing links. play.rove.wtf/#plugin=<url> opens the install screen for
// the plugin file at <url>; #plugin-file=<data> carries a small plugin file
// itself (base64url JSON), for plugins that aren't hosted anywhere. The part
// after # never reaches any server. A link only ever opens the review
// screen: nothing installs without the user's click.
import { inWeb } from "../lib/ipc";
import type { InstalledPlugin } from "./registry";

const SITE = "https://play.rove.wtf/";
export const MAX_INLINE_LINK = 60_000;

function base(): string {
  return inWeb ? `${location.origin}${location.pathname}` : SITE;
}

function toBase64Url(text: string): string {
  const bytes = new TextEncoder().encode(text);
  let bin = "";
  for (let i = 0; i < bytes.length; i += 0x8000) bin += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

export function fromBase64Url(data: string): string {
  const bin = atob(data.replace(/-/g, "+").replace(/_/g, "/"));
  return new TextDecoder().decode(Uint8Array.from(bin, (c) => c.charCodeAt(0)));
}

/** A link that opens this plugin's install screen, or null when it's too big to carry inline. */
export function shareLink(p: InstalledPlugin): string | null {
  if (p.origin.kind === "url") return `${base()}#plugin=${encodeURIComponent(p.origin.url)}`;
  const data = toBase64Url(JSON.stringify(p.manifest));
  return data.length > MAX_INLINE_LINK ? null : `${base()}#plugin-file=${data}`;
}

/** What a location hash asks to install, if anything. */
export function linkTarget(hash: string): { url: string } | { file: string } | null {
  const h = hash.replace(/^#/, "");
  if (h.startsWith("plugin=")) {
    const url = decodeURIComponent(h.slice("plugin=".length));
    return url ? { url } : null;
  }
  if (h.startsWith("plugin-file=")) {
    try { return { file: fromBase64Url(h.slice("plugin-file=".length)) }; } catch { return null; }
  }
  return null;
}
