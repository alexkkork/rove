// API keys (Settings → API keys): personal keys for Rove's public API,
// made with this browser's Discord sign-in. The server keeps only a hash of
// each key; the whole key is in the answer to `create`, once.

import { discordToken } from "./discord";

const BUILT_API = (import.meta.env.VITE_ROVE_API as string | undefined)?.replace(/\/$/, "") ?? "";
/** Rove's server (rovesource /play points the app at its own at run time). */
export function apiBase(): string {
  const runtime = (globalThis as { __ROVE_API__?: unknown }).__ROVE_API__;
  return typeof runtime === "string" && runtime ? runtime.replace(/\/$/, "") : BUILT_API || location.origin;
}

export type Scope = "read" | "control" | "execute" | "accounts";

export interface ApiKey {
  id: string;
  name: string;
  scopes: Scope[];
  created: number;
  hint: string;
  last_used: { at: number; endpoint: string } | null;
}

export interface KeyList {
  keys: ApiKey[];
  max: number;
  /** This Discord account has a Rove session linked (the web app links it by itself). */
  linked: boolean;
  scopes: { id: Scope; label: string }[];
}

export interface AuditEntry {
  /** When (ms). */
  t: number;
  /** Method and route, like "POST /execute". */
  e: string;
  /** HTTP status. */
  s: number;
  ok: boolean;
}

async function rpc<T>(action: string, body: Record<string, unknown> = {}): Promise<T> {
  const token = discordToken();
  if (!token) throw new Error("Sign in with Discord first");
  const r = await fetch(`${apiBase()}/api/keys/${action}`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ ...body, token }),
  });
  const reply = (await r.json().catch(() => ({ ok: false, error: "Rove's server didn't answer" }))) as { ok: boolean; data?: T; error?: string };
  if (!reply.ok) throw new Error(reply.error === "signed-out" ? "Your Discord sign-in expired; sign in again" : reply.error || "That didn't work");
  return reply.data as T;
}

export const listKeys = () => rpc<KeyList>("list");
export const createKey = (name: string, scopes: Scope[]) => rpc<KeyList & { key: string; created: ApiKey }>("create", { name, scopes });
export const revokeKey = (id: string) => rpc<KeyList>("revoke", { id });
export const keyAudit = (id: string) => rpc<{ entries: AuditEntry[]; days: number }>("audit", { id });

/** A first request to try with a new key. */
export function quickStart(key: string): string {
  return `curl -H "Authorization: Bearer ${key}" ${apiBase()}/api/v1/clients`;
}
