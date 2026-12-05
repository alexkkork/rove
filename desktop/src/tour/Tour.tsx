import { AnimatePresence, motion } from "motion/react";
import { useEffect, useRef, useState, type ReactNode } from "react";
import { Switch } from "../components/Controls";
import { Icon, type IconName } from "../components/Icon";
import { accountLabel, useStore } from "../lib/store";
import type { Accent } from "../lib/types";
import { AccentPicker, Coach, MusicToggle, VoiceToggle } from "./Coach";
import { music, playSfx } from "../lib/sound";
import type { VoiceId } from "./lines";
import { hush, say as speak } from "./voice";
import { Finale } from "./Finale";
import { unlockAudio } from "./sfx";
import { savedProgress, useTour, type Stage, type Track } from "./state";
import { stepsFor } from "./steps";
import { Rich, useTyped, type Pose } from "./Wizard";
import { adapt, GuideMark, touchUI } from "./Guide";
import { DotMatrix, MatrixPill } from "../components/DotMatrix";

let offered = false;

export function Tour() {
  const stage = useTour((s) => s.stage);
  const setTour = useTour((s) => s.set);
  const settings = useStore((s) => s.settings);
  const saveSettings = useStore((s) => s.saveSettings);

  // Ask on the first launch (and on every launch until finished or skipped).
  useEffect(() => {
    if (!settings || offered) return;
    offered = true;
    if (!settings.onboarding?.completed && !settings.onboarding?.skipped) setTour({ stage: "welcome" });
  }, [settings, setTour]);

  useEffect(() => {
    if (stage === "off") {
      hush();
      return;
    }
    window.addEventListener("pointerdown", unlockAudio);
    window.addEventListener("keydown", unlockAudio);
    return () => {
      window.removeEventListener("pointerdown", unlockAudio);
      window.removeEventListener("keydown", unlockAudio);
    };
  }, [stage]);

  const skip = () => {
    setTour({ stage: "off" });
    void saveSettings({ onboarding: { skipped: true } });
  };
  const finish = () => {
    setTour({ stage: "off", facts: {} });
    void saveSettings({ onboarding: { completed: true, skipped: false } });
  };

  const fullscreen = stage === "welcome" || stage === "explain" || stage === "setup" || stage === "path";

  // Music while the tour is open; a whoosh between its full-screen screens.
  const lastStage = useRef<Stage>("off");
  useEffect(() => {
    const from = lastStage.current;
    lastStage.current = stage;
    if (stage === "off") {
      music.stop();
      return;
    }
    if (stage !== "finale") music.start("wizard-theme");
    if (stage === "welcome") playSfx("appear");
    else if (from !== "off" && from !== stage && stage !== "coach" && stage !== "finale") playSfx("whoosh");
  }, [stage]);
  return (
    <>
      <AnimatePresence>
        {fullscreen && (
          <motion.div key="stage" className="tour-stage" initial={{ opacity: 0 }} animate={{ opacity: 1 }} exit={{ opacity: 0, transition: { duration: 0.35 } }}>
            <div className="ts-drag" data-tauri-drag-region />
            <div className="ts-top">
              <Progress stage={stage} />
              <div className="ts-voice"><AccentPicker /><MusicToggle className="iconbtn" /><VoiceToggle className="iconbtn" /></div>
            </div>
            <div className="ts-scroll">
              <AnimatePresence mode="wait">
                <motion.div key={stage} className="ts-scene" initial={{ opacity: 0, y: 12 }} animate={{ opacity: 1, y: 0 }} exit={{ opacity: 0, y: -8 }} transition={{ duration: 0.32, ease: [0.16, 1, 0.3, 1] }}>
                  {stage === "welcome" && <Welcome onSkip={skip} />}
                  {stage === "explain" && <Explain />}
                  {stage === "setup" && <Setup />}
                  {stage === "path" && <PathChoice />}
                </motion.div>
              </AnimatePresence>
            </div>
          </motion.div>
        )}
      </AnimatePresence>
      {stage === "coach" && <Coach onFinish={() => setTour({ stage: "finale" })} onExit={skip} />}
      <AnimatePresence>{stage === "finale" && <Finale key="finale" onDone={finish} />}</AnimatePresence>
    </>
  );
}

// ---------- shared pieces ----------

const STAGE_NAMES: Partial<Record<Stage, string>> = { welcome: "welcome", explain: "how it works", setup: "make it yours", path: "first steps" };

/** Four LEDs: where you are in the setup. */
function Progress({ stage }: { stage: Stage }) {
  const order: Stage[] = ["welcome", "explain", "setup", "path"];
  const at = order.indexOf(stage);
  return (
    <div className="ts-progress" aria-label={`Step ${at + 1} of ${order.length}: ${STAGE_NAMES[stage]}`}>
      <span className="ts-leds" aria-hidden>{order.map((s, i) => <i key={s} className={i < at ? "done" : i === at ? "on" : ""} />)}</span>
      <span className="ts-stage-name mono">{STAGE_NAMES[stage]}</span>
      <span className="ts-stage-n mono">{at + 1}/{order.length}</span>
    </div>
  );
}

function Speaker({ pose, text, voice, now = false, children, className }: {
  pose?: Pose; text: string; voice?: VoiceId; now?: boolean; children?: ReactNode; className?: string;
}) {
  const line = adapt(text);
  const typed = useTyped(line);
  // `now`: this screen was opened on purpose, so its line replaces the last one.
  useEffect(() => {
    if (voice) speak(voice, { now });
  }, [voice]); // eslint-disable-line react-hooks/exhaustive-deps
  const shown: Pose = !typed.done ? "talking" : pose ?? "idle";
  return (
    <div className={`ts-speaker ${className ?? ""}`}>
      <div className="ts-bubble" onClick={typed.finish}>
        <div className="ts-who">
          <GuideMark pose={shown} size={40} />
          <span className="ts-name">rove wizard</span>
        </div>
        <p><Rich text={line} count={typed.count} />{!typed.done && <span className="td-caret" />}</p>
        {children}
      </div>
    </div>
  );
}

// ---------- welcome ----------

function Welcome({ onSkip }: { onSkip: () => void }) {
  const setTour = useTour((s) => s.set);
  const saved = savedProgress();
  const steps = saved ? stepsFor(saved.track) : [];
  return (
    <div className="ts-welcome">
      <div className="ts-hero">
        <MatrixPill pattern="talk" label="Setting up Rove" size="lg" />
        <h1 className="ts-title">Welcome to Rove<span className="accent">.</span></h1>
      </div>
      <Speaker pose="idle" voice="welcome" now text={"Hi! I'm the **Rove wizard**. Rove plays Roblox without the Roblox app: each client is tiny, and you can run Luau in all of them at once.\n\nWant me to set you up? It takes about two minutes, and you'll do every step yourself."}>
        <div className="ts-actions">
          <button className="btn primary lg ts-go" onClick={() => setTour({ stage: "explain" })}>
            let's go <Icon name="arrowRight" size={14} />
          </button>
          {saved && saved.step < steps.length && (
            <button className="btn lg" onClick={() => setTour({ stage: "coach", track: saved.track, step: saved.step, facts: saved.facts, minimized: false })}>
              continue from step {saved.step + 1} of {steps.length}
            </button>
          )}
          <button className="btn ghost lg" onClick={onSkip}>skip the tour</button>
        </div>
        <div className="ts-fine mono">≈ 2 min · replay it from Settings any time</div>
      </Speaker>
    </div>
  );
}

// ---------- how Rove works: four runes to flip ----------

const RUNES: { icon: IconName; pattern: string; title: string; text: string; say: string }[] = [
  { icon: "users", pattern: "lock", title: "accounts", text: "Your Roblox sign-ins, locked in an encrypted vault. Add as many alts as you like.", say: "**Accounts** hold your sign-ins. They're encrypted, and the key lives in your Mac's Keychain." },
  { icon: "play", pattern: "walk", title: "play", text: "Join any game with one account or twenty. Pick servers, follow friends, paste private links.", say: "**Play** sends your accounts into games, one at a time or all at once." },
  { icon: "code", pattern: "code", title: "execute", text: "Write Luau once, run it in every client at the same time, and read the output live.", say: "**Execute** is my favourite. Write a script once and it runs in every client you pick." },
  { icon: "activity", pattern: "pulse", title: "monitor", text: "Every client is its own process. See exactly how much memory and CPU each one uses.", say: "**Monitor** shows what every client costs. Spoiler: not much." },
];

function Explain() {
  const setTour = useTour((s) => s.set);
  const [open, setOpen] = useState<number[]>([]);
  const last = open[open.length - 1];
  const all = open.length === RUNES.length;
  const say = all
    ? "That's all of Rove. Now let's make it yours."
    : last === undefined ? "Here's Rove in four runes. **Click each one** to reveal it." : RUNES[last].say;
  return (
    <div className="ts-explain">
      <div className="ts-explain-head">
        <span className="label">how rove works</span>
        <h2>Four runes<span className="accent">.</span></h2>
      </div>
      <div className="ts-runes-row">
        {RUNES.map((r, i) => {
          const on = open.includes(i);
          return (
            <button key={r.title} className={`ts-rune ${on ? "on" : ""}`} onClick={() => {
              if (on) return;
              playSfx("flip");
              setOpen([...open, i]);
            }} aria-pressed={on} aria-label={on ? r.title : `Reveal ${["I", "II", "III", "IV"][i]}`}>
              <span className="ts-rune-top">
                <span className="ts-rune-mx"><DotMatrix pattern={on ? r.pattern : "idle"} tone={on ? "accent" : "dim"} size={26} /></span>
                <span className="ts-rune-n mono">{["I", "II", "III", "IV"][i]}</span>
              </span>
              {/* One face at a time: the back turns away to edge-on, then the
                  front turns in. No 3D back faces, so text never shows mirrored. */}
              <AnimatePresence mode="wait" initial={false}>
                {on ? (
                  <motion.span key="front" className="ts-rune-face front" initial={{ opacity: 0, y: 6 }} animate={{ opacity: 1, y: 0 }}
                    transition={{ duration: 0.28, ease: [0.16, 1, 0.3, 1] }}>
                    <b>{r.title}</b>
                    <span className="ts-rune-text">{r.text}</span>
                  </motion.span>
                ) : (
                  <motion.span key="back" className="ts-rune-face back" exit={{ opacity: 0, y: -4 }} transition={{ duration: 0.14 }}>
                    <span className="ts-rune-hint mono">{touchUI() ? "tap" : "click"} to reveal</span>
                  </motion.span>
                )}
              </AnimatePresence>
            </button>
          );
        })}
      </div>
      <div className="ts-rune-line" aria-hidden><i style={{ width: `${(open.length / RUNES.length) * 100}%` }} /></div>
      <Speaker key={say} pose={all ? "success" : last === undefined ? "pointing" : "idle"} text={say}
        voice={all ? "explain.done" : last === undefined ? "explain.intro" : (`explain.${RUNES[last].title}` as VoiceId)}
        now={last === undefined}>
        <div className="ts-actions">
          <button className="btn primary" disabled={!all} onClick={() => setTour({ stage: "setup" })}>
            got it <Icon name="arrowRight" size={13} />
          </button>
          {!all && <button className="link-btn" onClick={() => setOpen([0, 1, 2, 3])}>reveal all</button>}
        </div>
      </Speaker>
    </div>
  );
}

// ---------- setup: make it yours ----------

const ACCENTS: { id: Accent; color: string; say: string }[] = [
  { id: "amber", color: "#ff9d2e", say: "**Amber**, warm like a torch in a dungeon." },
  { id: "teal", color: "#85d5cb", say: "**Teal.** Calm and sharp." },
  { id: "rose", color: "#f6a5c0", say: "**Rose!** Bold. I like it." },
  { id: "ice", color: "#a9c8ff", say: "**Ice.** Very cool. Literally." },
];

function Setup() {
  const settings = useStore((s) => s.settings);
  const save = useStore((s) => s.saveSettings);
  const setTour = useTour((s) => s.set);
  const [voice, setVoice] = useState<VoiceId>("setup.intro");
  const [say, setSay] = useState("Let's make Rove yours. Pick a colour, and choose how your clients should run. You can change all of this later in **Settings**.");
  if (!settings) return null;
  const a = settings.appearance;
  const l = settings.launch;
  const feather = l.lightweight && !l.physics;
  return (
    <div className="ts-setup">
      <Speaker pose="pointing" text={say} voice={voice} now={voice === "setup.intro"} />
      <div className="ts-panel">
        <div className="ts-field">
          <span className="label">colour</span>
          <div className="ts-orbs">
            {ACCENTS.map((c) => (
              <button key={c.id} className={`ts-orb ${(a.accent === "lavender" ? "amber" : a.accent) === c.id ? "on" : ""}`} style={{ ["--orb" as string]: c.color }} title={c.id} aria-label={c.id}
                onClick={() => { playSfx("select"); void save({ appearance: { accent: c.id } }); setSay(c.say); setVoice(`setup.${c.id}` as VoiceId); }}>
                <i /><span>{c.id}</span>
              </button>
            ))}
          </div>
        </div>
        <div className="ts-field">
          <span className="label">how clients run</span>
          <div className="ts-modes">
            <button className={`ts-mode ${!feather ? "on" : ""}`} onClick={() => { playSfx("select"); void save({ launch: { physics: true, lightweight: false } }); setVoice("setup.balanced"); setSay("**Balanced** keeps physics on, so your character stands, walks and falls like normal."); }}>
              <Icon name="sparkles" size={18} />
              <b>Balanced</b>
              <span>Physics on, every property loaded. Best for playing and testing scripts.</span>
            </button>
            <button className={`ts-mode ${feather ? "on" : ""}`} onClick={() => { playSfx("select"); void save({ launch: { physics: false, lightweight: true } }); setVoice("setup.feather"); setSay("**Featherweight** skips physics and visual assets. Pick it when you run lots of alts at once."); }}>
              <Icon name="memory" size={18} />
              <b>Featherweight</b>
              <span>No physics, no visual and audio assets. The least memory per client.</span>
            </button>
          </div>
        </div>
        <div className="ts-field ts-toggles">
          <label><span>Circle cursor<small>the rove.wtf cursor ring</small></span><Switch on={a.cursor} onChange={(v) => { playSfx("select"); void save({ appearance: { cursor: v } }); setVoice(v ? "setup.cursor_on" : "setup.cursor_off"); setSay(v ? "Cursor ring **on**. Fancy." : "Plain cursor. Fair enough."); }} /></label>
          <label><span>Reduce motion<small>calmer animations</small></span><Switch on={a.reduced_motion} onChange={(v) => { playSfx("select"); void save({ appearance: { reduced_motion: v } }); setVoice(v ? "setup.calm" : "setup.motion"); setSay(v ? "Calmer it is. I'll keep my magic tidy." : "Full motion. Let's sparkle."); }} /></label>
        </div>
        <div className="ts-actions end">
          <button className="btn ghost" onClick={() => setTour({ stage: "explain" })}>back</button>
          <button className="btn primary" onClick={() => setTour({ stage: "path" })}>continue <Icon name="arrowRight" size={13} /></button>
        </div>
      </div>
    </div>
  );
}

// ---------- choose a path ----------

function PathChoice() {
  const accounts = useStore((s) => s.accounts);
  const setTour = useTour((s) => s.set);
  const existing = accounts.find((a) => a.status === "valid");
  const start = (track: Track) => {
    playSfx("select");
    setTour({ stage: "coach", track, step: 0, facts: track === "existing" && existing ? { account: accountLabel(existing) } : {}, minimized: false });
  };
  return (
    <div className="ts-path">
      <Speaker pose="pointing" voice="path" now text="Now the real thing. I'll ask, you click. If something goes wrong, I'll tell you what happened and how to fix it. **How do you want to start?**" />
      <div className="ts-paths">
        {existing && (
          <PathCard pattern="people" title={`Use ${accountLabel(existing)}`} onClick={() => start("existing")}>
            You already have a signed-in account. We'll join a game with it, run a script, and check its memory.
          </PathCard>
        )}
        <PathCard pattern="key" title="Add my Roblox account" onClick={() => start("account")}>
          Sign in with your account's cookie (I'll show you where it is), then join a real game.
        </PathCard>
        <PathCard pattern="sandbox" title="Practice in a sandbox" onClick={() => start("sandbox")}>
          No account needed. An offline client with its own little world, perfect for trying scripts.
        </PathCard>
      </div>
      <div className="ts-actions ts-back"><button className="btn ghost" onClick={() => setTour({ stage: "setup" })}>back</button></div>
    </div>
  );
}

function PathCard({ pattern, title, onClick, children }: { pattern: string; title: string; onClick: () => void; children: ReactNode }) {
  return (
    <motion.button className="ts-pathcard" onClick={onClick} whileTap={{ scale: 0.985 }}>
      <span className="ts-pathicon"><DotMatrix pattern={pattern} size={22} /></span>
      <span className="ts-pathtitle">{title}</span>
      <span className="ts-pathtext">{children}</span>
      <span className="ts-pathgo" aria-hidden><Icon name="arrowRight" size={15} /></span>
    </motion.button>
  );
}
