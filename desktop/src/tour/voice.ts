// The wizard's voice: pre-rendered lines (scripts/voice.mjs) played as the
// wizard talks. A line is never cut off by the next one: new lines wait for
// the current one to finish (only the newest waiting line is kept). Moving to
// a new screen on purpose (`now`) is the one thing that interrupts. If WebKit
// won't play before the first click or key press, the line waits for it.
//
// Accents: the same lines in other accents live in assets/voice/<accent>/. The
// wizard speaks with the accent of where the Mac is (accents.ts) unless one is
// picked, and only uses an accent whose every line is there; otherwise it keeps
// the original recording, so it never switches voice halfway through.
import { useSyncExternalStore } from "react";
import { music } from "../lib/sound";
import { inApp, inWeb } from "../lib/ipc";
import { ACCENTS, accentForCountry, detectAccent, type AccentId } from "./accents";
import { VOICE, type VoiceId } from "./lines";

const files = import.meta.glob("../assets/voice/**/*.mp3", { eager: true, query: "?url", import: "default" }) as Record<string, string>;
const packs = new Map<AccentId, Map<string, string>>();
for (const [path, url] of Object.entries(files)) {
  const parts = path.replace("../assets/voice/", "").split("/");
  const accent = (parts.length > 1 ? parts[0] : "american") as AccentId;
  if (!packs.has(accent)) packs.set(accent, new Map());
  packs.get(accent)!.set(parts.at(-1)!.replace(/\.mp3$/, ""), url);
}
const lineIds = Object.keys(VOICE);
/** Accents with every line rendered, in the order of ACCENTS. */
export const accentsReady = ACCENTS.filter((a) => {
  const pack = packs.get(a.id);
  return pack && lineIds.every((id) => pack.has(id));
});
// The accent for where this IP is (rove.wtf/api/geo, once per launch, cached a
// day); the Mac's time zone until that answers, or if it can't.
let detected: { id: AccentId; from: string } = detectAccent();
const GEO_KEY = "rove:wizard-country";
const GEO_URL = inApp ? "https://rove.wtf/api/geo" : inWeb ? "/api/geo" : null;
function applyCountry(country: string) {
  detected = { id: accentForCountry(country), from: country };
  listeners.forEach((l) => l());
}
async function lookUpCountry() {
  await null; // after this module has finished loading
  if (!GEO_URL) return;
  try {
    const cached = JSON.parse(localStorage.getItem(GEO_KEY) ?? "null");
    if (cached && typeof cached.country === "string" && Date.now() - cached.at < 86_400_000) return applyCountry(cached.country);
  } catch {
    /* no cache */
  }
  try {
    const res = await fetch(GEO_URL, { cache: "no-store", signal: AbortSignal.timeout(2500) });
    const { country } = await res.json();
    if (typeof country !== "string" || !/^[A-Z]{2}$/.test(country)) return;
    applyCountry(country);
    try {
      localStorage.setItem(GEO_KEY, JSON.stringify({ country, at: Date.now() }));
    } catch {
      /* storage unavailable */
    }
  } catch {
    /* offline: keep the time zone's accent */
  }
}
// Lines asked for before the country is known wait for it (at most 2.5 s), so
// the wizard never starts in one accent and switches to another.
let pendingStart: VoiceId | null = null;
let geoPending: Promise<void> | null = lookUpCountry().finally(() => {
  geoPending = null;
  const id = pendingStart;
  pendingStart = null;
  if (id) start(id);
});

const ACCENT_KEY = "rove:wizard-accent";
let accentChoice: AccentId | "auto" = (() => {
  try {
    const saved = localStorage.getItem(ACCENT_KEY);
    return saved && accentsReady.some((a) => a.id === saved) ? (saved as AccentId) : "auto";
  } catch {
    return "auto";
  }
})();
function accentInUse(): AccentId {
  const want = accentChoice === "auto" ? detected.id : accentChoice;
  return accentsReady.some((a) => a.id === want) ? want : "american";
}
const urlFor = (id: VoiceId) => packs.get(accentInUse())?.get(id) ?? packs.get("american")?.get(id);

const KEY = "rove:wizard-voice";
let enabled = (() => {
  try {
    return localStorage.getItem(KEY) !== "off";
  } catch {
    return true;
  }
})();
const listeners = new Set<() => void>();
let current: { id: VoiceId; audio: HTMLAudioElement } | null = null;
let queued: VoiceId | null = null;
let blocked: VoiceId | null = null;
let quietWaiters: (() => void)[] = [];

export function voiceEnabled(): boolean {
  return enabled;
}

export function setVoiceEnabled(on: boolean) {
  enabled = on;
  try {
    localStorage.setItem(KEY, on ? "on" : "off");
  } catch {
    /* storage unavailable */
  }
  if (!on) hush();
  listeners.forEach((l) => l());
}

export function useVoiceEnabled(): boolean {
  return useSyncExternalStore(
    (l) => {
      listeners.add(l);
      return () => listeners.delete(l);
    },
    () => enabled,
  );
}

/** Pick an accent, or "auto" to follow the Mac's location. */
export function setAccent(choice: AccentId | "auto") {
  accentChoice = choice;
  try {
    localStorage.setItem(ACCENT_KEY, choice);
  } catch {
    /* storage unavailable */
  }
  listeners.forEach((l) => l());
}

/** The picked accent ("auto" or an id), the one actually speaking, and what "auto" found. */
export function useAccent(): { choice: AccentId | "auto"; inUse: AccentId; detected: { id: AccentId; from: string } } {
  const choice = useSyncExternalStore(
    (l) => {
      listeners.add(l);
      return () => listeners.delete(l);
    },
    () => accentChoice,
  );
  const found = useSyncExternalStore(
    (l) => {
      listeners.add(l);
      return () => listeners.delete(l);
    },
    () => detected,
  );
  return { choice, inUse: accentInUse(), detected: found };
}

function settle() {
  if (current || queued || blocked || pendingStart) return;
  music.duck(false);
  const waiters = quietWaiters;
  quietWaiters = [];
  waiters.forEach((w) => w());
}

/** Stop talking and forget anything waiting. */
export function hush() {
  queued = null;
  blocked = null;
  pendingStart = null;
  if (current) {
    current.audio.pause();
    current = null;
  }
  settle();
}

function finished(audio: HTMLAudioElement) {
  if (current?.audio !== audio) return;
  current = null;
  const next = queued;
  queued = null;
  if (next) start(next);
  else settle();
}

function waitForGesture(id: VoiceId) {
  if (blocked == null) {
    const go = () => {
      window.removeEventListener("pointerdown", go, true);
      window.removeEventListener("keydown", go, true);
      const id = blocked;
      blocked = null;
      if (id) start(id);
      else settle();
    };
    window.addEventListener("pointerdown", go, true);
    window.addEventListener("keydown", go, true);
  }
  blocked = id;
}

function start(id: VoiceId) {
  if (geoPending) {
    pendingStart = id;
    return;
  }
  const url = urlFor(id);
  if (!url || !enabled) {
    settle();
    return;
  }
  const audio = new Audio(url);
  audio.volume = 0.9;
  current = { id, audio };
  music.duck(true);
  audio.addEventListener("ended", () => finished(audio));
  audio.addEventListener("error", () => finished(audio));
  audio.play().catch((e: unknown) => {
    if (current?.audio !== audio) return;
    current = null;
    if (e instanceof DOMException && e.name === "NotAllowedError") waitForGesture(id);
    else finished(audio);
  });
}

/**
 * Speak a line. It waits for the current line to finish unless `now` is set
 * (a deliberate move to a new screen). Unknown or missing lines are skipped.
 */
export function say(id: VoiceId | null | undefined, opts: { now?: boolean } = {}) {
  if (!id || !enabled || !urlFor(id)) return;
  if (opts.now) {
    queued = null;
    blocked = null;
    if (current) {
      const old = current.audio;
      current = null;
      old.pause();
    }
    start(id);
    return;
  }
  if (blocked) {
    blocked = id;
    return;
  }
  if (current) {
    if (current.id !== id) queued = id;
    return;
  }
  start(id);
}

/** Resolves once the wizard has finished everything it was saying (or after `maxMs`). */
export function whenQuiet(maxMs = 9000): Promise<void> {
  if (!current && !queued && !blocked && !pendingStart) return Promise.resolve();
  return new Promise((resolve) => {
    const timer = window.setTimeout(done, maxMs);
    function done() {
      window.clearTimeout(timer);
      quietWaiters = quietWaiters.filter((w) => w !== done);
      resolve();
    }
    quietWaiters.push(done);
  });
}

/** Speak a line and resolve when it (and anything queued before it) is done. */
export function sayAndWait(id: VoiceId, opts: { now?: boolean; maxMs?: number } = {}): Promise<void> {
  say(id, opts);
  return whenQuiet(opts.maxMs);
}
