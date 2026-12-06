// The editor's view settings, kept on this device.
import { useSyncExternalStore } from "react";

export interface EditorSettings {
  fontSize: number;
  minimap: boolean;
  /** Ask the selected client for real children when completing instance paths. */
  live: boolean;
}

const KEY = "rove:editor";
const DEFAULTS: EditorSettings = { fontSize: 13.5, minimap: false, live: true };
export const FONT_MIN = 10;
export const FONT_MAX = 24;

function load(): EditorSettings {
  try {
    return { ...DEFAULTS, ...(JSON.parse(localStorage.getItem(KEY) ?? "{}") as Partial<EditorSettings>) };
  } catch {
    return DEFAULTS;
  }
}

let current = load();
const listeners = new Set<() => void>();

export const editorSettings = () => current;

export function setEditorSettings(patch: Partial<EditorSettings>) {
  current = { ...current, ...patch };
  current.fontSize = Math.min(FONT_MAX, Math.max(FONT_MIN, Math.round(current.fontSize * 2) / 2));
  localStorage.setItem(KEY, JSON.stringify(current));
  for (const l of listeners) l();
}

export function onEditorSettings(f: () => void): () => void {
  listeners.add(f);
  return () => listeners.delete(f);
}

export function useEditorSettings(): EditorSettings {
  return useSyncExternalStore(onEditorSettings, editorSettings);
}
