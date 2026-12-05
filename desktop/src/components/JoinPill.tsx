// What a client is doing while it joins, as the dot matrix plus a shimmering
// label: signing in, finding a server, connecting, replicating the world
// (filling in with real progress), starting Luau, then a check when it's in.
import { AnimatePresence, motion } from "motion/react";
import { useEffect, useRef, useState } from "react";
import type { Instance } from "../lib/types";
import { DotMatrix, type Stage, type Tone } from "./DotMatrix";

export interface JoinState { stage: Stage; tone: Tone; label: string; progress: number; still?: boolean }

/** The join stage of a client, from what the worker reports. */
export function joinState(i: Instance, now = Date.now()): JoinState {
  if (i.ended_at && i.failed) return { stage: "error", tone: "bad", label: "Failed", progress: 0, still: true };
  if (i.rejoin_at) return { stage: "thinking", tone: "violet", label: "Rejoining", progress: 0 };
  if (i.ended_at) return { stage: "idle", tone: "violet", label: "Ended", progress: 0, still: true };
  if (i.sandbox) return i.luau_ready ? { stage: "sandbox", tone: "ok", label: "Sandbox", progress: 1, still: true } : { stage: "scripts", tone: "violet", label: "Starting Luau", progress: 0 };
  if (i.luau_ready) return { stage: "joined", tone: "ok", label: "Joined", progress: 1, still: true };
  switch (i.phase) {
    case "allocating": return { stage: "locating", tone: "violet", label: "Finding server", progress: 0 };
    case "connecting": return { stage: "connecting", tone: "violet", label: "Connecting", progress: 0 };
    case "connected": {
      // The world streams in after the connection: no total is known up front,
      // so progress follows time since connecting and the memory it has filled.
      const since = Math.max(0, now - (i.connected_at ?? now));
      const byTime = 1 - Math.exp(-since / 5000);
      const byMemory = Math.min(1, Math.max(0, (i.rss - 12e6) / 30e6));
      return { stage: "replicating", tone: "violet", label: "Replicating", progress: Math.min(0.96, Math.max(byTime, byMemory * 0.9)) };
    }
    default: return { stage: "thinking", tone: "violet", label: "Signing in", progress: 0 };
  }
}

/** True while a client is joining, and for a few seconds after it got in. */
export function useJoining(i: Instance): boolean {
  const ready = i.luau_ready || !!i.ended_at;
  const [recent, setRecent] = useState(false);
  const was = useRef(ready);
  useEffect(() => {
    if (ready && !was.current) {
      setRecent(true);
      const t = setTimeout(() => setRecent(false), i.ended_at && !i.failed ? 0 : 3200);
      was.current = ready;
      return () => clearTimeout(t);
    }
    was.current = ready;
  }, [ready, i.ended_at, i.failed]);
  return !ready || recent || !!i.rejoin_at;
}

export function JoinPill({ state, size = "sm", text }: { state: JoinState; size?: "sm" | "md" | "lg"; text?: string }) {
  const label = text ?? state.label;
  const big = size === "lg";
  return (
    <div className={`jp jp-${size} ${state.stage === "joined" ? "jp-joined" : ""} ${state.stage === "error" ? "jp-error" : ""}`} role="status" aria-live="polite" aria-label={label}>
      <DotMatrix stage={state.stage} tone={state.tone} progress={state.progress} size={big ? 56 : size === "md" ? 36 : 22} />
      <span className="jp-label">
        <AnimatePresence mode="popLayout" initial={false}>
          <motion.span key={label} className={`jp-word ${state.still ? "still" : ""} ${state.tone}`}
            initial={{ opacity: 0, y: big ? 16 : 8, filter: "blur(6px)" }} animate={{ opacity: 1, y: 0, filter: "blur(0px)" }}
            exit={{ opacity: 0, y: big ? -16 : -8, filter: "blur(6px)" }} transition={{ type: "spring", stiffness: 420, damping: 34 }}>
            <span className="jp-glow" aria-hidden="true">{label}</span>
            <span className="jp-txt">{label}</span>
          </motion.span>
        </AnimatePresence>
      </span>
      {state.stage === "replicating" && <span className="jp-pct mono">{Math.round(state.progress * 100)}%</span>}
    </div>
  );
}
