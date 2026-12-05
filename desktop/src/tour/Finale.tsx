import { AnimatePresence, motion } from "motion/react";
import { useEffect, useRef, useState } from "react";
import { PixelCheck } from "./Coach";
import { DotMatrix } from "../components/DotMatrix";
import { mb } from "../lib/format";
import { DotField } from "./fx";
import { sfxCharge, sfxChime, sfxFire, sfxImpact } from "./sfx";
import { music } from "../lib/sound";
import { say as speak, sayAndWait } from "./voice";
import { useTour } from "./state";
import { GuideMark } from "./Guide";
import { Rich, reducedMotion, useTyped, type Pose } from "./Wizard";

type Phase = "talk" | "charge" | "fire" | "hit" | "card";

/**
 * The end of the tour: the guide says well done, gathers light on the page's
 * dot grid, sends one wave across the screen, and the summary card comes up.
 * With reduced motion it goes straight to the card.
 */
export function Finale({ onDone }: { onDone: () => void }) {
  const facts = useTour((s) => s.facts);
  const track = useTour((s) => s.track);
  const reduced = reducedMotion();
  const [phase, setPhase] = useState<Phase>(reduced ? "card" : "talk");
  const canvas = useRef<HTMLCanvasElement>(null);
  const core = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (reduced || !canvas.current) return;
    const engine = new DotField(canvas.current);
    const centre = () => {
      const r = core.current?.getBoundingClientRect();
      return r ? { x: r.left + r.width / 2, y: r.top + r.height / 2 } : { x: window.innerWidth / 2, y: window.innerHeight * 0.45 };
    };
    let cancelled = false;
    const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
    // Each beat waits for the wizard to finish its line, so nothing is cut off.
    void (async () => {
      await Promise.all([sayAndWait("fin.did_it", { now: true }), sleep(2300)]);
      if (cancelled) return;
      setPhase("charge");
      music.stop(1400);
      engine.startCharge(centre(), 1400);
      sfxCharge(1.4);
      await Promise.all([sayAndWait("fin.spell"), sleep(1450)]);
      if (cancelled) return;
      setPhase("fire");
      sfxFire();
      engine.fire(centre(), 620, () => {
        if (cancelled) return;
        setPhase("hit");
        sfxImpact();
        engine.ambient();
        window.setTimeout(() => {
          if (cancelled) return;
          setPhase("card");
          sfxChime();
        }, 700);
      });
    })();
    return () => {
      cancelled = true;
      engine.destroy();
    };
  }, [reduced]);

  useEffect(() => {
    if (phase === "card") speak("fin.card");
  }, [phase]);

  const pose: Pose = phase === "talk" ? "talking" : phase === "charge" ? "working" : "success";
  const line = phase === "talk"
    ? "You did it! You know your way around Rove now."
    : phase === "charge" ? "One last spell. Hold still…" : "";
  const typed = useTyped(line);
  const achievements: [string, string][] = [
    track === "sandbox"
      ? ["Started a practice client", "Offline sandbox"]
      : [facts.account ? `Signed in as ${facts.account}` : "Account ready", "Locked in the vault"],
    [track === "sandbox" ? "Woke up the sandbox" : `Joined ${facts.game ?? "a game"}`, track === "sandbox" ? "Official Luau VM" : "No Roblox app needed"],
    ["Cast your first script", facts.printed ? `“${facts.printed.slice(0, 32)}”` : "Executed in your client"],
    ["Read the memory", facts.ram ? `${mb(facts.ram)} MB for a whole client` : "Live, from the OS"],
  ];

  return (
    <motion.div className={`tour-finale phase-${phase}`} initial={{ opacity: 0 }} animate={{ opacity: 1 }} exit={{ opacity: 0, transition: { duration: 0.45 } }}>
      <div className="tf-drag" data-tauri-drag-region />
      <div className="tf-dark" />
      <canvas ref={canvas} className="tf-canvas" />

      <AnimatePresence>
        {phase !== "card" && (
          <motion.div key="core" className="tf-stage" initial={{ opacity: 0, scale: 0.96 }} animate={{ opacity: 1, scale: 1 }} exit={{ opacity: 0, scale: 0.9, transition: { duration: 0.3 } }}>
            <div ref={core} className="tf-core">
              <DotMatrix pattern={phase === "talk" ? "talk" : phase === "charge" ? "charge" : phase === "fire" ? "thinking" : "joined"} tone="accent" size={86} />
            </div>
            <div className="tf-line" aria-live="polite">
              {line && <><GuideMark pose={pose} size={26} /><span><Rich text={line} count={typed.count} /></span></>}
            </div>
          </motion.div>
        )}
      </AnimatePresence>

      <AnimatePresence>
        {phase === "card" && (
          <motion.div className="tf-card" initial={{ opacity: 0, y: 24 }} animate={{ opacity: 1, y: 0 }} transition={{ type: "spring", stiffness: 240, damping: 28 }}>
            <div className="tf-badge">
              <span className="tf-badge-mx"><DotMatrix pattern="joined" tone="accent" size={40} /></span>
            </div>
            <div className="label tf-kicker">tutorial complete</div>
            <h1 className="tf-title">You're a Rove wizard now<span className="accent">.</span></h1>
            <p className="tf-sub">Everything you just did, you can do with twenty accounts at once.</p>
            <div className="tf-list">
              {achievements.map(([a, b], i) => (
                <motion.div key={a} className="tf-item" initial={{ opacity: 0, y: 6 }} animate={{ opacity: 1, y: 0 }} transition={{ delay: 0.25 + i * 0.09, duration: 0.35, ease: [0.16, 1, 0.3, 1] }}>
                  <span className="tf-tick"><PixelCheck size={13} /></span>
                  <span className="tf-item-a">{a}</span>
                  <span className="tf-item-b faint">{b}</span>
                </motion.div>
              ))}
            </div>
            <motion.button className="btn primary lg tf-go" onClick={onDone} initial={{ opacity: 0, y: 8 }} animate={{ opacity: 1, y: 0 }} transition={{ delay: 0.7 }}>
              start using rove
            </motion.button>
            <div className="faint tf-foot">You can replay this tour from Settings → About.</div>
          </motion.div>
        )}
      </AnimatePresence>
    </motion.div>
  );
}
