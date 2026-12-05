// The tour's guide: a 7x7 LED matrix in a black tile, the same language as
// the app's status capsules and Rove AI. Its pose is a pattern: an equaliser
// while it talks, an arrow while it points at something, a scan while it
// waits, a check when you did it, a cross when something went wrong.
import { DotMatrix, type Tone } from "../components/DotMatrix";
import { DOCK } from "../components/TopBar";
import { PATTERNS } from "../components/skillAnims";
import { COMPACT } from "../lib/hooks";
import type { Page } from "../lib/types";
import type { Pose } from "./Wizard";

const C = 3;

// Patterns the tour adds to the library (registered here, used by name).
if (!PATTERNS.talk) {
  /** An equaliser: the guide is speaking. */
  PATTERNS.talk = (x, y, t) => {
    const h = 0.6 + 2.6 * Math.abs(Math.sin(t * 5.2 + x * 1.7) * Math.cos(t * 2.3 - x * 0.9));
    const d = Math.abs(y - C);
    return d <= h ? (d <= h - 1 ? 0.95 : 0.55) : 0.04;
  };
  /** A chevron sweeping right: look over there. */
  PATTERNS.point = (x, y, t) => {
    const c = (t * 7) % 10 - 2;
    const k = x - (c - Math.abs(y - C));
    const lead = k <= 0 && k > -1 ? 1 : k <= -1 && k > -3 ? 0.35 + 0.25 * (k + 3) / 2 : 0;
    return Math.max(lead, Math.abs(y - C) === 0 && x === 6 ? 0.25 : 0);
  };
  /** Rings closing in on the centre, faster as it charges. */
  PATTERNS.charge = (x, y, t, st) => {
    const d = Math.max(Math.abs(x - C), Math.abs(y - C));
    const speed = 3 + Math.min(6, st * 4);
    const r = 3.6 - ((t * speed) % 4.2);
    return Math.max(d === 0 ? 0.5 + 0.5 * Math.min(1, st / 1.2) : 0, Math.max(0, 1 - Math.abs(d - r) * 1.4));
  };
}

const POSE: Record<Pose, { pattern: string; tone: Tone }> = {
  idle: { pattern: "idle", tone: "accent" },
  talking: { pattern: "talk", tone: "accent" },
  pointing: { pattern: "point", tone: "accent" },
  working: { pattern: "thinking", tone: "accent" },
  success: { pattern: "joined", tone: "ok" },
  error: { pattern: "error", tone: "bad" },
};

/** The guide's face: a dot matrix in a black tile. */
export function GuideMark({ pose, size = 40, className }: { pose: Pose; size?: number; className?: string }) {
  const p = POSE[pose];
  return (
    <span className={`guide-mark tone-${p.tone} ${className ?? ""}`} style={{ ["--gm" as string]: `${size}px` }} role="img" aria-label="The Rove wizard">
      <DotMatrix pattern={p.pattern} tone={p.tone} size={Math.round(size * 0.52)} />
    </span>
  );
}

const media = (q: string) => typeof matchMedia === "function" && matchMedia(q).matches;
/** Phones and tablets: the pages are in the bar at the bottom. */
export const compactUI = () => media(COMPACT);
/** No keyboard to speak of: say tap, and leave the shortcuts out. */
export const touchUI = () => media("(hover: none) and (pointer: coarse)");

/** The dock's pages at this width (the rest are behind "more"); see TopBar. */
export function inDock(page: Page): boolean {
  const d = DOCK.find((x) => x.page === page);
  return !!d && (!d.wide || media("(min-width: 600px)"));
}

/**
 * The tour's lines were written for the desktop app (a top bar, a mouse, a
 * keyboard). On a phone they point at the bottom bar and say tap instead.
 */
export function adapt(text: string): string {
  let s = text;
  if (compactUI()) {
    s = s
      .replace(/in the top bar/g, "in the bar at the bottom")
      .replace(/ at the bottom right/g, " below")
      .replace(/under \*\*accounts\*\* on the right/g, "under **accounts** below")
      .replace(/in the clients list on the right/g, "in the **clients** tab")
      .replace(/Your saved scripts are on the left\./g, "Your saved scripts are under **scripts**.");
  }
  if (touchUI()) {
    s = s
      .replace(/press \[⌘↵\] to run it/g, "tap **execute** to run it")
      .replace(/press ⌘↵ again/g, "tap execute again")
      .replace(/Last trick: press \[⌘K\]\./g, "Last trick: tap the search button at the top.")
      .replace(/Now press \[esc\] to close it/g, "Now tap outside it to close it")
      .replace(/,? or press \[?⌘[0-9↵]\]?/g, "")
      .replace(/,? or \[⌘↵\]/g, "")
      .replace(/\bClick at the end\b/g, "Tap at the end")
      .replace(/\bClick\b/g, "Tap")
      .replace(/\bclick\b/g, "tap");
  }
  return s;
}
