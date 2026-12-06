// click_gui's helpers: which element a player would click for some text, and
// what a click changed on screen. Pure functions over UI preview frames.
import type { UiGuiObject } from "../lib/types";

export const guiName = (o: UiGuiObject) => `${o.class} “${o.text ? o.text.slice(0, 40) : o.name}” (${o.id})`;
export const visibleGui = (list: UiGuiObject[]) => list.filter((o) => o.box[2] > 0 && o.box[3] > 0);

/**
 * The element a player would click for `want`: text or name equal (ignoring
 * case and spaces), then containing it; buttons first, then whatever a click
 * on it reaches (pointerTarget). index picks among equal matches.
 */
export function pickGui(list: UiGuiObject[], want: string, index = 1): { found?: UiGuiObject; why: string; note?: string } {
  const norm = (t: string) => t.toLowerCase().replace(/\s+/g, " ").trim();
  const w = norm(want);
  const shown = visibleGui(list);
  const byId = new Map(shown.map((o) => [o.id, o]));
  const target = (o: UiGuiObject) => (o.interactive ? o : o.pointerTarget ? byId.get(o.pointerTarget) : undefined);
  for (const exact of [true, false]) {
    const hits = shown.filter((o) => [o.text, o.name].some((t) => t && (exact ? norm(t) === w : norm(t).includes(w))));
    const clickable: UiGuiObject[] = [];
    for (const o of hits) {
      const t = target(o);
      if (t && !clickable.includes(t)) clickable.push(t);
    }
    if (clickable.length) {
      const found = clickable[Math.min(clickable.length, Math.max(1, index)) - 1];
      return { found, why: "", note: clickable.length > 1 ? `${clickable.length} buttons match; this is number ${Math.min(clickable.length, Math.max(1, index))}, index picks another` : undefined };
    }
    if (hits.length && exact) {
      return { why: `“${want}” is on screen (${hits.slice(0, 3).map(guiName).join(", ")}) but nothing clickable is there. read_gui with interactive_only lists the buttons.` };
    }
  }
  const buttons = shown.filter((o) => o.interactive).slice(0, 12).map((o) => o.text || o.name);
  return { why: `Nothing on screen says “${want}”. Buttons now: ${buttons.length ? buttons.join(", ") : "none"}.` };
}

/** What a click changed on screen, in a line or two. */
export function guiChanges(before: UiGuiObject[], after: UiGuiObject[]): string {
  const label = (o: UiGuiObject) => (o.text ? o.text.replace(/\s+/g, " ").slice(0, 40) : "");
  const was = new Set(visibleGui(before).map(label).filter(Boolean));
  const now = new Set(visibleGui(after).map(label).filter(Boolean));
  const appeared = [...now].filter((t) => !was.has(t)).slice(0, 8);
  const gone = [...was].filter((t) => !now.has(t)).slice(0, 8);
  const count = (l: UiGuiObject[]) => visibleGui(l).length;
  if (!appeared.length && !gone.length) {
    return count(before) === count(after)
      ? "The screen looks the same a moment later (the game may react off screen, or the button may need something first)."
      : `${count(after)} elements on screen now (was ${count(before)}); no text changed.`;
  }
  return [gone.length ? `Gone from the screen: ${gone.map((t) => `“${t}”`).join(", ")}.` : "", appeared.length ? `New on screen: ${appeared.map((t) => `“${t}”`).join(", ")}.` : ""].filter(Boolean).join(" ");
}

