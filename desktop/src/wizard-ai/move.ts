// Rove AI's character skills (sit, stand, jump, walk_to, touch, observe,
// interact): the Luau they run in a client (move.lua, after the
// explorer's path helpers) and how their answers read. The character moves the
// way a player's does (the Humanoid walks, jumps and sits; Rove's physics
// sends the motion and the touches; prompts and click detectors are pressed
// from within reach), so the game's server decides what happens, as it would
// for a player.
import MOVE_LUA from "./move.lua?raw";
import { explorePrelude, luaString } from "./explore";

export const MOVE_HEADER = "-- Rove AI move:";

export type MoveAction = "sit" | "stand" | "jump" | "walk_to" | "touch" | "observe" | "interact";

export const MOVE_ACTIONS: Record<string, MoveAction> = {
  sit: "sit",
  stand: "stand",
  jump: "jump",
  walk_to: "walk_to",
  touch: "touch",
  observe: "observe",
  interact: "interact",
};

/** How long the app waits for an answer, in seconds (the script's own timeout plus slack). */
export function moveWait(action: MoveAction, args: Record<string, unknown>): number {
  if (action === "jump") return 8;
  if (action === "stand") return 10;
  if (action === "observe") return 12;
  const timeout = Math.min(60, Math.max(1, Number(args.timeout_seconds ?? 20) || 20));
  if (action === "interact") return timeout + 24;
  return timeout + 12;
}

/** Luau that performs one character action, answering in chunks tagged with nonce. */
export function moveSource(action: MoveAction, args: Record<string, unknown>, nonce: string): string {
  return `${MOVE_HEADER} ${action.replace("_", " ")}\n`
    + `local NONCE, ACTION, ARGS_JSON = ${luaString(nonce)}, ${luaString(action)}, ${luaString(JSON.stringify(args))}\n`
    + explorePrelude()
    // A failure inside the tool comes back as its answer, so it can't be
    // confused with errors the game's own scripts print.
    + "local __rove_ok, __rove_err = xpcall(function()\n"
    + MOVE_LUA
    + "\nend, debug.traceback)\nif not __rove_ok then emit(encode({ error = \"The tool's script failed: \" .. tostring(__rove_err) })) end\n";
}

type Pose = { position?: number[]; state?: string; seat?: string | null; sit?: boolean; health?: number };

const at = (p?: Pose) => (p?.position ? `(${p.position.map((v) => Math.round(v * 10) / 10).join(", ")})` : "(unknown)");

/** What a player would notice after an action: tools gained or lost, a big move, new text on screen. */
function changeList(c: any): string[] {
  if (!c) return [];
  return [
    c.got_tools?.length ? `got ${c.got_tools.join(", ")}` : "",
    c.lost_tools?.length ? `lost ${c.lost_tools.join(", ")}` : "",
    c.moved_studs ? `the character moved ${c.moved_studs} studs` : "",
    c.new_text?.length ? `new on screen: ${c.new_text.map((t: string) => `“${t}”`).join(", ")}` : "",
  ].filter(Boolean);
}
const changedText = (c: any) => {
  const list = changeList(c);
  return list.length ? ` Afterwards: ${list.join("; ")} (a menu or prompt on screen may need click_gui).` : "";
};

/** One sentence (or a few) saying what happened. Observe comes back as compact JSON. */
export function formatMove(action: MoveAction, a: any, where: string): string {
  const after: Pose = a?.after ?? {};
  const state = after.state ? `, ${after.state}` : "";
  const hurt = after.health != null ? `, health ${after.health}` : "";
  const noPath = a?.path_status && a.path_status !== "Success" ? ` Pathfinding found no route (${a.path_status}), so it walked straight; walk_to nearer points one at a time (around corners, through doorways), or open a door first (interact).` : "";
  const stuck = a?.stuck_on ? ` It got stuck on ${a.stuck_on}; try walk_to a spot around it, jump, or another route.${noPath}` : "";
  switch (action) {
    case "sit":
      if (a?.seated) return `${where} sat in ${a.seat} (${a.seat_class ?? "seat"}); the server seated the character${a.how ? `, reached by ${a.how}` : ""}. Now at ${at(after)}${state}.`;
      return `${where} reached ${a?.seat ?? "the seat"} ${a?.how ? `by ${a.how} ` : ""}but the server did not seat the character (it is at ${at(after)}${state}${a?.occupant ? `; the seat is held by ${a.occupant}` : ""}). The seat may be blocked or scripted; get_properties on it shows Disabled and Occupant, and place: true puts the character on it.`;
    case "stand":
      return a?.note ? `${where}: ${a.note}` : `${where} ${a?.stood ? "stood up" : "is still seated"} at ${at(after)}${state}.`;
    case "jump": {
      const states: string[] = Array.isArray(a?.states) ? a.states : [];
      return `${where} jumped: ${states.length ? states.join(" → ") : "no state change (the Humanoid may not be able to jump here)"}. Now at ${at(after)}${state}.`;
    }
    case "walk_to": {
      const how = String(a?.how ?? "").split("+").map((h) => (h === "path" ? "a computed path" : "walking straight")).join(", then ");
      const climb = a?.height_difference ? ` The goal is ${Math.abs(a.height_difference)} studs ${a.height_difference > 0 ? "above" : "below"} where it stopped (another floor? look for stairs or a ladder).` : "";
      return `${where} ${a?.arrived ? "arrived" : `stopped ${a?.distance_left ?? "?"} studs short`} near (${(a?.goal ?? []).join(", ")}) by ${how || "walking"}; now at ${at(after)}${state}${hurt}.${a?.arrived ? "" : stuck + climb}`;
    }
    case "touch": {
      const reacted = !a?.touched && (a?.changed?.moved_studs || a?.changed?.new_text?.length);
      if (reacted) return `${where} walked into ${a?.part}: the game reacted, so the server got the touch even though the client saw no Touched event; now at ${at(after)}${state}${hurt}.${changedText(a?.changed)}`;
      return `${where} walked into ${a?.part}: ${a?.touched ? "the character touched it" : `no touch was seen (${a?.distance_left ?? "?"} studs away)`}; now at ${at(after)}${state}${hurt}.${a?.touched ? "" : stuck}${a?.note ? ` ${a.note}` : ""}${changedText(a?.changed)}`;
    }
    case "interact": {
      if (!a?.used) return `${where} couldn't get within reach of ${a?.target} (${a?.distance} studs away, reach ${a?.reach}); now at ${at(after)}${state}.${stuck}`;
      const what = a.kind === "ProximityPrompt"
        ? `pressed the prompt ${a.target}${a.prompt?.action ? ` (“${a.prompt.action}${a.prompt.object ? ` ${a.prompt.object}` : ""}”${a.prompt.hold_seconds ? `, held ${a.prompt.hold_seconds} s` : ""})` : ""}`
        : `clicked ${a.target}`;
      const seen = [
        ...changeList(a.changed),
        a.still_there === false ? "it is gone now" : a.still_enabled === false ? "the prompt turned off" : "",
      ].filter(Boolean);
      return `${where} ${what}${a.how && a.how !== "already in reach" ? ` after walking there` : ""}. ${seen.length ? `Afterwards: ${seen.join("; ")}.` : "Nothing visible changed for the character within a moment (the effect may be elsewhere: observe or get_properties shows it)."} Now at ${at(after)}${state}${hurt}.`;
    }
    case "observe":
      return `${where}: ${JSON.stringify(a)}`;
  }
}
