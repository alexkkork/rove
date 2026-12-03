// The owner vault (Rove on the web with ROVE_WEB_OWNER_VAULT, e.g.
// rovesource /play): up to a million accounts kept on the server. The
// interface never loads them all; it pages through them in blocks, and acts
// on selections described by a filter instead of by long id lists.
import { useCallback, useEffect, useRef, useState } from "react";
import { call } from "./ipc";
import type { Account, Presence } from "./types";

export interface VaultFilter {
  query?: string;
  /** "valid" | "expired" | "unchecked" | "usable" */
  status?: string;
  group?: string;
  favorite?: boolean;
  sort?: "order" | "name" | "added" | "checked";
  desc?: boolean;
}

/** Explicit ids, or everything matching a filter (optionally the first N), minus `exclude`. */
export interface VaultSelection {
  ids?: string[];
  filter?: VaultFilter;
  first?: number;
  exclude?: string[];
}

export interface VaultStats {
  total: number;
  valid: number;
  expired: number;
  unchecked: number;
  favorites: number;
  groups: { name: string; count: number }[];
  check_queued: number;
}

export interface CheckStatus {
  running: boolean;
  queued: number;
  done: number;
  valid: number;
  expired: number;
  errors: number;
  skipped: number;
  rate_limited: number;
  concurrency: number;
  rate: number;
  waiting_until: number;
  last_error: string;
}

export interface ImportProgress {
  job: string;
  received: number;
  total: number;
  lines: number;
  added: number;
  updated: number;
  duplicates: number;
  invalid: number;
  done: boolean;
  resume_at?: number;
}

export const vaultInfo = () => call<{ owner: boolean; stats: VaultStats; check: CheckStatus }>("vault_info");
export const vaultPage = (filter: VaultFilter, offset: number, limit: number) =>
  call<{ total: number; offset: number; rows: Account[] }>("vault_page", { filter, offset, limit });
export const vaultCount = (selection: VaultSelection) => call<number>("vault_count", { selection });
export const vaultUpdate = (selection: VaultSelection, patch: Partial<Pick<Account, "alias" | "note" | "group" | "color" | "favorite">>) =>
  call<{ changed: number }>("vault_update", { selection, patch });
export const vaultRemove = (selection: VaultSelection) => call<{ removed: number }>("vault_remove", { selection });
export const vaultCheck = (selection: VaultSelection, concurrency = 4, rate = 5) => call<CheckStatus>("vault_check", { selection, concurrency, rate });
export const vaultCheckResume = (concurrency = 4, rate = 5) => call<CheckStatus>("vault_check_resume", { concurrency, rate });
export const vaultCheckCancel = () => call<CheckStatus>("vault_check_cancel");
export const vaultPageInfo = (ids: string[]) =>
  call<{ avatars: Record<string, string>; presence: Record<string, Presence> }>("vault_page_info", { ids });

const CHUNK = 8 * 1024 * 1024;

/** Uploads an account file in 8 MB pieces (resuming after a dropped reply). */
export async function vaultImportFile(file: Blob, group: string, onProgress: (p: ImportProgress) => void, signal: AbortSignal): Promise<ImportProgress> {
  const { webVaultImportChunk } = await import("./web");
  const job = `imp${Date.now().toString(36)}${Math.random().toString(36).slice(2, 8)}`;
  let offset = 0;
  let last: ImportProgress | null = null;
  let failures = 0;
  while (!last?.done) {
    if (signal.aborted) throw "Import stopped";
    const end = Math.min(offset + CHUNK, file.size);
    try {
      const p = (await webVaultImportChunk({ job, offset, total: file.size, last: end >= file.size, group }, file.slice(offset, end))) as unknown as ImportProgress;
      failures = 0;
      last = p;
      offset = p.resume_at ?? end;
      onProgress(p);
      if (file.size === 0) break;
    } catch (e) {
      // A network blip: ask again from where the server says it is.
      if (++failures > 5) throw e;
      await new Promise((r) => setTimeout(r, 1000 * failures));
    }
  }
  return last!;
}

export async function vaultExport() {
  const { webVaultExportUrl } = await import("./web");
  const a = document.createElement("a");
  a.href = await webVaultExportUrl();
  a.download = "rove-accounts.txt";
  document.body.appendChild(a);
  a.click();
  a.remove();
}

const BLOCK = 200;

/**
 * Rows of a filtered, sorted vault view, fetched in blocks of 200 as they
 * come into view. `rowAt(i)` is undefined until its block arrives.
 */
export function useVaultRows(filter: VaultFilter, version: number) {
  const key = JSON.stringify(filter);
  const [total, setTotal] = useState<number | null>(null);
  const [, setTick] = useState(0);
  const blocks = useRef(new Map<number, Account[]>());
  const pending = useRef(new Set<number>());
  const generation = useRef(0);

  const lastKey = useRef("");
  const view = useRef<[number, number]>([0, BLOCK]);

  useEffect(() => {
    const keyChanged = lastKey.current !== key;
    lastKey.current = key;
    generation.current++;
    const gen = generation.current;
    pending.current = new Set();
    // A new filter starts over; a refresh (same filter) reloads the blocks
    // on screen in place, so rows never flash empty.
    let want = [0];
    if (keyChanged) blocks.current = new Map();
    else {
      const [from, to] = view.current;
      want = [];
      for (let b = Math.floor(from / BLOCK); b <= Math.floor(to / BLOCK); b++) want.push(b);
      for (const k of [...blocks.current.keys()]) if (!want.includes(k)) blocks.current.delete(k);
    }
    for (const b of want) {
      pending.current.add(b);
      vaultPage(filter, b * BLOCK, BLOCK)
        .then((p) => {
          if (gen !== generation.current) return;
          blocks.current.set(b, p.rows);
          setTotal(p.total);
          setTick((t) => t + 1);
        })
        .catch(() => gen === generation.current && b === 0 && setTotal((t) => t ?? 0))
        .finally(() => gen === generation.current && pending.current.delete(b));
    }
  }, [key, version]); // eslint-disable-line react-hooks/exhaustive-deps

  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const fetchView = useCallback(() => {
    const gen = generation.current;
    const [from, to] = view.current;
    const lo = Math.floor(from / BLOCK);
    const hi = Math.floor(to / BLOCK);
    for (let b = lo; b <= hi; b++) {
      if (blocks.current.has(b) || pending.current.has(b)) continue;
      pending.current.add(b);
      vaultPage(filter, b * BLOCK, BLOCK)
        .then((p) => {
          if (gen !== generation.current) return;
          blocks.current.set(b, p.rows);
          // Keep memory flat while scrolling through a million rows: drop
          // blocks far from what's on screen now.
          if (blocks.current.size > 40) {
            const mid = Math.floor((view.current[0] + view.current[1]) / 2 / BLOCK);
            for (const k of [...blocks.current.keys()]) if (Math.abs(k - mid) > 15) blocks.current.delete(k);
          }
          setTotal(p.total);
          setTick((t) => t + 1);
        })
        .finally(() => gen === generation.current && pending.current.delete(b));
    }
  }, [key]); // eslint-disable-line react-hooks/exhaustive-deps

  /** Rows `from..to` are on screen. Blocks load once the view has been still
   *  for a moment, so a fast fling doesn't queue a fetch for every frame. */
  const ensure = useCallback(
    (from: number, to: number) => {
      const next: [number, number] = [Math.max(0, from), Math.max(0, to)];
      const same = view.current[0] === next[0] && view.current[1] === next[1];
      view.current = next;
      const lo = Math.floor(next[0] / BLOCK);
      const hi = Math.floor(next[1] / BLOCK);
      let missing = false;
      for (let b = lo; b <= hi; b++) if (!blocks.current.has(b) && !pending.current.has(b)) missing = true;
      if (!missing) return;
      if (same && !timer.current) return fetchView();
      if (timer.current) clearTimeout(timer.current);
      timer.current = setTimeout(() => {
        timer.current = null;
        fetchView();
      }, 80);
    },
    [fetchView],
  );
  useEffect(() => () => { if (timer.current) clearTimeout(timer.current); }, []);

  const rowAt = useCallback((i: number): Account | undefined => blocks.current.get(Math.floor(i / BLOCK))?.[i % BLOCK], []);
  return { total, rowAt, ensure };
}
