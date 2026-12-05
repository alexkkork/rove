// Rove AI's character skills (sit, stand, jump, walk_to, touch): the Luau
// they run in a client (move.lua) and how their answers read. The character
// moves the way a player's does (the Humanoid walks, jumps and sits; Rove's
// physics sends the motion and the touches), so the game's server decides
// what happens, as it would for a player.
import MOVE_LUA from "./move.lua?raw";
import { luaString } from "./explore";

export const MOVE_HEADER = "-- Rove AI move:";

export type MoveAction = "sit" | "stand" | "jump" | "walk_to" | "touch";

export const MOVE_ACTIONS: Record<string, MoveAction> = {
  sit: "sit",
  stand: "stand",
  jump: "jump",
  walk_to: "walk_to",
  touch: "touch",
};

/** How long the app waits for an answer, in seconds (the script's own timeout plus slack). */
export function moveWait(action: MoveAction, args: Record<string, unknown>): number {
  if (action === "jump") return 8;
  if (action === "stand") return 10;
  const timeout = Math.min(60, Math.max(1, Number(args.timeout_seconds ?? 20) || 20));
  return timeout + 12;
}

/** Luau that performs one character action, answering in chunks tagged with nonce. */
export function moveSource(action: MoveAction, args: Record<string, unknown>, nonce: string): string {
  return `${MOVE_HEADER} ${action.replace("_", " ")}\n`
    + `local NONCE, ACTION, ARGS_JSON = ${luaString(nonce)}, ${luaString(action)}, ${luaString(JSON.stringify(args))}\n`
    + MOVE_LUA;
}

type Pose = { position?: number[]; state?: string; seat?: string | null; sit?: boolean };

const at = (p?: Pose) => (p?.position ? `(${p.position.map((v) => Math.round(v * 10) / 10).join(", ")})` : "(unknown)");

/** One sentence (or a few) saying what happened. */
export function formatMove(action: MoveAction, a: any, where: string): string {
  const after: Pose = a?.after ?? {};
  const state = after.state ? `, ${after.state}` : "";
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
    case "walk_to":
      return `${where} ${a?.arrived ? "arrived" : `stopped ${a?.distance_left ?? "?"} studs short`} near (${(a?.goal ?? []).join(", ")}) by ${a?.how === "path" ? "a computed path" : "walking straight"}; now at ${at(after)}${state}.`;
    case "touch":
      return `${where} walked into ${a?.part}: ${a?.touched ? "the character touched it" : "no touch was seen (it may be out of reach or behind something)"}; now at ${at(after)}${state}.`;
  }
}
