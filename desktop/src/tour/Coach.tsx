import { AnimatePresence, motion } from "motion/react";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../components/Icon";
import { logStore, useLogLines } from "../lib/logs";
import { useStore } from "../lib/store";
import type { Page } from "../lib/types";
import { tourBus, type TourEvent } from "./bus";
import { CookieHelp } from "./CookieHelp";
import { useTour, type Track } from "./state";
import { CHAPTERS, PAGE_KEYS, stepsFor, type Api, type Base, type Ctx, type PlayState, type Problem, type Step } from "./steps";
import type { VoiceId } from "./lines";
import { playSfx, setMusicEnabled, useMusicEnabled } from "../lib/sound";
import { accentsReady, hush, say as speak, setAccent, setVoiceEnabled, useAccent, useVoiceEnabled, whenQuiet } from "./voice";
import type { AccentId } from "./accents";
import { reducedMotion, Rich, useTyped, type Pose } from "./Wizard";
import { adapt, compactUI, GuideMark, inDock } from "./Guide";
import { DotMatrix, Shimmer } from "../components/DotMatrix";

const NAV_ORDER: Page[] = ["home", "accounts", "play", "servers", "execute", "monitor", "settings"];

function useSelectorPresent(selector: string): boolean {
  const [present, setPresent] = useState(() => !!document.querySelector(selector));
  useEffect(() => {
    const check = () => setPresent(!!document.querySelector(selector));
    check();
    const observer = new MutationObserver(check);
    observer.observe(document.body, { childList: true, subtree: true });
    return () => observer.disconnect();
  }, [selector]);
  return present;
}

/** Wrong-page help: where the page is and how to get there. */
function wrongPage(now: Page, want: Page, go: (p: Page) => void, leaving: boolean): Problem {
  if (compactUI()) {
    // Phones: the pages are in the bar at the bottom, some behind "more".
    const where = inDock(want) ? `Tap ${want} in the bar at the bottom.` : `Tap more in the bar at the bottom, then ${want}.`;
    return leaving
      ? { voice: `left.${want}` as VoiceId, title: `This step happens on ${want}`, fix: `You're on ${now} right now. Come back to ${want} to carry on.`, actions: [{ label: `back to ${want}`, run: () => go(want) }] }
      : { voice: `wrong.${now}` as VoiceId, title: `That's the ${now} page`, fix: where, actions: [{ label: `take me to ${want}`, run: () => go(want) }] };
  }
  const a = NAV_ORDER.indexOf(now);
  const b = NAV_ORDER.indexOf(want);
  const where = b === a + 1 ? "the tab just right of it" : b === a - 1 ? "the tab just left of it" : b > a ? `${b - a} tabs to the right` : `${a - b} tabs to the left`;
  return leaving
    ? { voice: `left.${want}` as VoiceId, title: `This step happens on ${want}`, fix: `You're on ${now} right now. Come back to ${want} (⌘${PAGE_KEYS[want]}) to carry on.`, actions: [{ label: `back to ${want}`, run: () => go(want) }] }
    : { voice: `wrong.${now}` as VoiceId, title: `That's the ${now} tab`, fix: `${want[0].toUpperCase() + want.slice(1)} is ${where} in the top bar, or press ⌘${PAGE_KEYS[want]}.`, actions: [{ label: `take me to ${want}`, run: () => go(want) }] };
}

export function Coach({ onFinish, onExit }: { onFinish: () => void; onExit: () => void }) {
  const track = useTour((s) => s.track);
  const index = useTour((s) => s.step);
  const facts = useTour((s) => s.facts);
  const minimized = useTour((s) => s.minimized);
  const setTour = useTour((s) => s.set);
  const fact = useTour((s) => s.fact);

  const page = useStore((s) => s.page);
  const accounts = useStore((s) => s.accounts);
  const instances = useStore((s) => s.instances);
  // A copy of the output for the steps (the coach is mounted only while the tour runs).
  const logs = useLogLines(true);
  const game = useStore((s) => s.game);
  const palette = useStore((s) => s.palette);
  const batch = useStore((s) => s.batch);
  const info = useStore((s) => s.info);
  const go = useStore((s) => s.go);
  const modal = useSelectorPresent('[data-tour="cookie-input"]');

  const steps = useMemo(() => stepsFor(track), [track]);
  const step: Step | undefined = steps[index];

  const [local, setLocal] = useState<Record<string, unknown>>({});
  const [eventProblem, setEventProblem] = useState<Problem | null>(null);
  const [note, setNote] = useState<{ text: string; voice?: VoiceId } | null>(null);
  const [beat, setBeat] = useState<string | null>(null);
  const [beatVoice, setBeatVoice] = useState<VoiceId | undefined>(undefined);
  const [play, setPlay] = useState<PlayState | null>(null);
  const beatTimer = useRef<number | undefined>(undefined);

  // Snapshot what the app looked like when this step began.
  const baseRef = useRef<{ id: string; base: Base } | null>(null);
  if (step && baseRef.current?.id !== step.id) {
    const s = useStore.getState();
    baseRef.current = {
      id: step.id,
      base: {
        page: s.page,
        maxId: s.instances.reduce((m, i) => Math.max(m, i.id), 0),
        seq: logStore.lastSeq(),
        accounts: s.accounts.length,
      },
    };
  }
  const base = baseRef.current?.base ?? { page, maxId: 0, seq: 0, accounts: 0 };

  useLayoutEffect(() => {
    setLocal({});
    setEventProblem(null);
  }, [step?.id]);

  const moveTo = useCallback((next: number, line: string | null = null, lineVoice?: VoiceId) => {
    window.clearTimeout(beatTimer.current);
    beatTimer.current = undefined;
    setBeat(null);
    setNote(line ? { text: line, voice: lineVoice } : null);
    if (next >= stepsFor(useTour.getState().track).length) onFinish();
    else setTour({ step: Math.max(0, next) });
  }, [onFinish, setTour]);

  const api: Api = useMemo(() => ({
    problem: (p) => setEventProblem(p),
    fact: (f) => fact(f),
    local: (patch) => setLocal((l) => ({ ...l, ...patch })),
    advance: () => {
      if (beatTimer.current !== undefined) return;
      const s = stepsFor(useTour.getState().track)[useTour.getState().step];
      const text = s?.celebrate ? s.celebrate({ ...ctxRef.current!, facts: useTour.getState().facts }) : null;
      const nice: VoiceId[] = ["yay.nice1", "yay.nice2", "yay.nice3"];
      setBeatVoice(s?.celebrateVoice?.({ ...ctxRef.current!, facts: useTour.getState().facts }) ?? nice[Math.floor(Math.random() * nice.length)]);
      setBeat(text ?? "");
      playSfx("step");
      // Show the cheer for a moment, then let the wizard finish talking
      // before the next step starts.
      const timer = window.setTimeout(() => {
        void whenQuiet().then(() => {
          if (beatTimer.current !== timer) return;
          beatTimer.current = undefined;
          moveTo(useTour.getState().step + 1);
        });
      }, text ? 2300 : 850);
      beatTimer.current = timer;
    },
    goto: (id, line, lineVoice) => {
      const at = stepsFor(useTour.getState().track).findIndex((s) => s.id === id);
      if (at >= 0) moveTo(at, line ?? null, lineVoice);
    },
    track: (t: Track, id: string) => {
      setTour({ track: t });
      const at = stepsFor(t).findIndex((s) => s.id === id);
      window.clearTimeout(beatTimer.current);
      beatTimer.current = undefined;
      setBeat(null);
      setNote(null);
      setTour({ step: Math.max(0, at) });
    },
  }), [fact, moveTo, setTour]);

  const ctx: Ctx = { page, accounts, instances, logs, game, palette, batch, info, modal, play, base, facts, track, local, api };
  const ctxRef = useRef<Ctx | null>(null);
  ctxRef.current = ctx;

  // Step logic runs whenever the app changes.
  useEffect(() => {
    if (!step || beat !== null) return;
    step.tick?.(ctx, api);
    if (step.goal && page === step.goal) api.advance();
    else if (step.done?.(ctx)) api.advance();
  }); // eslint-disable-line react-hooks/exhaustive-deps

  useEffect(() => {
    const onEvent = (e: Event) => {
      const event = (e as CustomEvent<TourEvent>).detail;
      if (event.type === "play-state") setPlay({ game: event.game, accounts: event.accounts, ready: event.ready });
      const s = stepsFor(useTour.getState().track)[useTour.getState().step];
      if (s && ctxRef.current) s.onEvent?.(event, ctxRef.current, api);
    };
    tourBus.addEventListener("tour", onEvent);
    return () => tourBus.removeEventListener("tour", onEvent);
  }, [api]);

  useEffect(() => () => window.clearTimeout(beatTimer.current), []);
  // When the ring is on a stand-in (the run button for the editor on a phone),
  // still show the pane the step is about.
  const revealRef = useRef<string | null>(null);
  useEffect(() => {
    if (revealRef.current) window.dispatchEvent(new CustomEvent("rove:reveal", { detail: revealRef.current }));
  }, [step?.id]);
  useEffect(() => () => hush(), []);

  // Speak when the line changes. The line is chosen further down, during
  // render; effects run after it, so a ref carries it here.
  const spokenRef = useRef<{ key: string | null; id?: VoiceId; problem?: string | null }>({ key: null });
  const lastSpoken = useRef<string | null>(null);
  const lastProblem = useRef<string | null>(null);
  useEffect(() => {
    const { key, id, problem } = spokenRef.current;
    if (problem !== lastProblem.current) {
      if (problem) playSfx("oops");
      lastProblem.current = problem ?? null;
    }
    if (key === lastSpoken.current) return;
    // A step that was just completed is about to cheer; don't start its line.
    if (key && !key.includes("|true|") && beatTimer.current !== undefined) return;
    lastSpoken.current = key;
    if (key === null) hush();
    else speak(id);
  });

  if (!step) return null;

  // Doing something other than what was asked.
  const launching = !!batch && !batch.done;
  let pageProblem: Problem | null = null;
  if (step.goal && page !== step.goal && page !== base.page) pageProblem = wrongPage(page, step.goal, go, false);
  else if (step.page && page !== step.page && !launching) pageProblem = wrongPage(page, step.page, go, true);

  const view = step.view(ctx);
  const rawProblem = beat !== null ? null : pageProblem ?? view.problem ?? eventProblem;
  const problem = rawProblem && { ...rawProblem, fix: adapt(rawProblem.fix) };
  const say = adapt(beat || (note && !problem ? note.text : view.say));
  const voiceId: VoiceId | undefined = beat !== null
    ? beatVoice
    : problem ? problem.voice ?? "err.generic" : note ? note.voice : view.voice;
  const pose: Pose = beat !== null ? "success" : problem ? "error" : view.pose ?? (step.target ? "pointing" : "talking");
  const aimed = typeof step.target === "function" ? step.target(ctx) : step.target ?? null;
  // Phones: the editor fills the screen, so point at the button that runs it.
  const target = aimed === ".w-editor" && step.id === "exec-run" && compactUI() ? ".run-btn" : aimed;
  revealRef.current = aimed !== target ? aimed : null;
  spokenRef.current = { key: minimized ? null : `${step.id}|${beat !== null}|${voiceId ?? ""}`, id: voiceId, problem: problem?.title ?? null };
  const spotlight = problem?.actions?.length && pageProblem ? `[data-tour="nav-${step.goal ?? step.page}"]` : target;

  return (
    <>
      {!minimized && <Spotlight selector={spotlight} strong={!!step.dim && !problem && beat === null} />}
      <Dock
        step={step}
        index={index}
        total={steps.length}
        say={say}
        pose={pose}
        problem={problem}
        status={beat === null ? view.status ?? (launching ? "launching" : null) : null}
        checklist={beat === null ? view.checklist : undefined}
        celebrating={beat !== null}
        targetSelector={target}
        minimized={minimized}
        onMinimize={(m) => setTour({ minimized: m })}
        onNext={() => api.advance()}
        onBack={() => moveTo(index - 1)}
        onSkip={() => moveTo(index + 1)}
        onExit={onExit}
      />
    </>
  );
}

// ---------- spotlight ----------

/** The first element matching `selector` that is on screen. The pages are in
 *  the top bar on desktop and in the dock or the menu sheet on phones; a page
 *  that isn't in the dock is reached through "more". */
export function visibleTarget(selector: string | null): Element | null {
  if (!selector) return null;
  for (const el of document.querySelectorAll(selector)) {
    const r = el.getBoundingClientRect();
    if (r.width > 0 && r.height > 0) return el;
  }
  if (/^\[data-tour="nav-/.test(selector)) return visibleTarget('[data-tour="nav-more"]');
  return null;
}

/** A ring of light around the real control: the app stays visible and usable. */
function Spotlight({ selector, strong }: { selector: string | null; strong: boolean }) {
  const [rect, setRect] = useState<DOMRect | null>(null);
  useEffect(() => {
    if (!selector) {
      setRect(null);
      return;
    }
    // Phones show one pane at a time: ask the page to show the one we point at.
    if (!visibleTarget(selector)) window.dispatchEvent(new CustomEvent("rove:reveal", { detail: selector }));
    // Bring it on screen if it's scrolled away (on a phone the launch panel is below the game).
    const show = window.setTimeout(() => {
      const el = visibleTarget(selector);
      const r = el?.getBoundingClientRect();
      if (el && r && (r.top < 0 || r.bottom > window.innerHeight)) el.scrollIntoView({ block: "center", behavior: reducedMotion() ? "auto" : "smooth" });
    }, 350);
    let frame = 0;
    let last = "";
    const loop = () => {
      const r = visibleTarget(selector)?.getBoundingClientRect() ?? null;
      const key = r ? `${r.x | 0},${r.y | 0},${r.width | 0},${r.height | 0}` : "";
      if (key !== last) {
        last = key;
        setRect(r && r.width > 0 ? r : null);
      }
      frame = requestAnimationFrame(loop);
    };
    loop();
    return () => {
      cancelAnimationFrame(frame);
      window.clearTimeout(show);
    };
  }, [selector]);
  const pad = 6;
  // Keep the ring inside the window (a target at the edge, like the dock).
  const box = rect && {
    left: Math.max(3, rect.left - pad),
    top: Math.max(3, rect.top - pad),
    right: Math.min(window.innerWidth - 3, rect.right + pad),
    bottom: Math.min(window.innerHeight - 3, rect.bottom + pad),
  };
  const radius = rect ? Math.min(22, Math.max(10, Math.min(rect.width, rect.height) / 2 + pad)) : 14;
  return (
    <AnimatePresence>
      {box && (
        <motion.div
          key="ring"
          className={`tour-ring ${strong ? "strong" : ""}`}
          style={{ borderRadius: radius }}
          initial={{ opacity: 0, left: box.left, top: box.top, width: box.right - box.left, height: box.bottom - box.top }}
          animate={{ opacity: 1, left: box.left, top: box.top, width: box.right - box.left, height: box.bottom - box.top }}
          exit={{ opacity: 0 }}
          transition={{ type: "spring", stiffness: 300, damping: 34 }}
        >
          <i className="tour-ring-pulse" />
          <i className="tour-ring-c tl" /><i className="tour-ring-c tr" /><i className="tour-ring-c bl" /><i className="tour-ring-c br" />
        </motion.div>
      )}
    </AnimatePresence>
  );
}

// ---------- the dock ----------

function Dock(props: {
  step: Step;
  index: number;
  total: number;
  say: string;
  pose: Pose;
  problem: Problem | null;
  status: string | null | undefined;
  checklist?: [string, boolean][];
  celebrating: boolean;
  targetSelector: string | null;
  minimized: boolean;
  onMinimize: (m: boolean) => void;
  onNext: () => void;
  onBack: () => void;
  onSkip: () => void;
  onExit: () => void;
}) {
  const { step, say, pose, problem, minimized } = props;
  const typed = useTyped(say);
  const [side, setSide] = useState<"left" | "right">("right");
  const [place, setPlace] = useState<"top" | "bottom">("bottom");
  const [dragged, setDragged] = useState(false);
  const [copied, setCopied] = useState(false);
  const [confirmExit, setConfirmExit] = useState(false);
  const compact = compactUI();

  // Stand away from what we're pointing at: the other side on a wide
  // window; above or below it on a phone.
  useEffect(() => {
    if (dragged || !props.targetSelector) return;
    const fit = () => {
      const r = visibleTarget(props.targetSelector)?.getBoundingClientRect();
      if (!r) return;
      setSide(r.left > window.innerWidth - r.right ? "left" : "right");
      // A tall target (a whole pane or chart): keep its head in view, sit below.
      setPlace(r.height > window.innerHeight * 0.45 ? "bottom" : (r.top + r.bottom) / 2 > window.innerHeight * 0.5 ? "top" : "bottom");
    };
    fit();
    const t = window.setInterval(fit, 600);
    return () => window.clearInterval(t);
  }, [props.targetSelector, step.id, dragged]);

  useEffect(() => {
    document.body.classList.toggle("tour-dock-right", side === "right" && !minimized && !compact);
    return () => document.body.classList.remove("tour-dock-right");
  }, [side, minimized, compact]);

  const talking = !typed.done && pose !== "error" && pose !== "success";
  const shownPose: Pose = talking ? "talking" : pose;

  if (minimized) {
    return (
      <motion.button className={`tour-mini ${compact ? place : side}`} onClick={() => props.onMinimize(false)} initial={{ scale: 0.8, opacity: 0 }} animate={{ scale: 1, opacity: 1 }} title="Show the wizard" aria-label="Show the wizard">
        <GuideMark pose={problem ? "error" : "idle"} size={34} />
        <span>wizard</span>
        <span className="tour-mini-n mono">{props.index + 1}/{props.total}</span>
        {problem && <span className="tour-mini-alert" />}
      </motion.button>
    );
  }

  return (
    <motion.div
      className={`tour-dock ${compact ? `compact ${place}` : side}`}
      drag={!compact}
      dragMomentum={false}
      onDragStart={() => setDragged(true)}
      initial={{ opacity: 0, y: compact && place === "top" ? -16 : 16 }}
      animate={{ opacity: 1, y: 0 }}
      transition={{ type: "spring", stiffness: 320, damping: 32 }}
    >
      <motion.div layout="position" className={`td-panel ${problem ? "has-problem" : ""} ${props.celebrating ? "cheer" : ""}`} transition={{ type: "spring", stiffness: 400, damping: 36 }}>
        <div className="td-head">
          <GuideMark pose={shownPose} size={34} />
          <div className="td-where">
            <span className="td-chapter">{CHAPTERS[step.chapter]}</span>
            <span className="td-pips" aria-label={`Chapter ${step.chapter + 1} of ${CHAPTERS.length}, step ${props.index + 1} of ${props.total}`}>
              {CHAPTERS.map((c, i) => (
                <span key={c} className={i < step.chapter ? "done" : i === step.chapter ? "on" : ""} title={c} />
              ))}
              <span className="td-count mono">{props.index + 1}/{props.total}</span>
            </span>
          </div>
          <div className="td-tools">
            <MusicToggle />
            <VoiceToggle />
            <button className="iconbtn tiny" title="Hide the wizard" aria-label="Hide the wizard" onClick={() => props.onMinimize(true)}><Icon name="minus" size={13} /></button>
            <button className="iconbtn tiny" title="End the tour" aria-label="End the tour" onClick={() => setConfirmExit(true)}><Icon name="x" size={13} /></button>
          </div>
        </div>
        <div className="td-body" onClick={typed.finish}>
          <div className="td-title">{props.celebrating ? "Nice!" : step.title}</div>
          <p className="td-say"><Rich text={say} count={typed.count} />{!typed.done && <span className="td-caret" />}</p>

          {props.status && (
            <div className="td-status mono"><DotMatrix pattern="thinking" size={14} /> <Shimmer>{props.status}</Shimmer></div>
          )}
          {props.checklist && (
            <div className="td-checks">
              {props.checklist.map(([label, ok]) => (
                <span key={label} className={ok ? "ok" : ""}><i className="td-led" />{label}</span>
              ))}
            </div>
          )}
          {step.snippet && !props.celebrating && (
            <div className="td-snippet">
              <code>{step.snippet}</code>
              <button className="btn sm" onClick={(e) => { e.stopPropagation(); void navigator.clipboard.writeText(step.snippet!); setCopied(true); setTimeout(() => setCopied(false), 1400); }}>
                <Icon name={copied ? "check" : "copy"} size={12} /> {copied ? "copied" : "copy"}
              </button>
            </div>
          )}
          <AnimatePresence initial={false}>
            {problem && (
              <motion.div key={problem.title} className="td-problem" initial={{ opacity: 0, height: 0 }} animate={{ opacity: 1, height: "auto" }} exit={{ opacity: 0, height: 0 }}>
                <div className="td-problem-in">
                  <div className="td-problem-title"><Icon name="x" size={13} /> {problem.title}</div>
                  <div className="td-problem-fix"><span className="label">how to fix it</span>{problem.fix}</div>
                  {problem.actions && (
                    <div className="row" style={{ gap: 6, flexWrap: "wrap" }}>
                      {problem.actions.map((a) => <button key={a.label} className="btn sm" onClick={(e) => { e.stopPropagation(); a.run(); }}>{a.label}</button>)}
                    </div>
                  )}
                </div>
              </motion.div>
            )}
          </AnimatePresence>
          {step.help === "cookie" && !props.celebrating && <CookieHelp />}
        </div>
        <div className="td-foot">
          {confirmExit ? (
            <>
              <span className="muted grow td-confirm">End the tour? You can replay it from Settings.</span>
              <button className="btn sm ghost" onClick={() => setConfirmExit(false)}>keep going</button>
              <button className="btn sm danger" onClick={props.onExit}>end tour</button>
            </>
          ) : (
            <>
              <button className="link-btn" disabled={props.index === 0 || props.celebrating} onClick={props.onBack}>back</button>
              <button className="link-btn" disabled={props.celebrating} onClick={props.onSkip}>skip step</button>
              <span className="grow" />
              {step.next && !props.celebrating && (
                <button className="btn sm primary" onClick={props.onNext}>{step.next.toLowerCase()} <Icon name="arrowRight" size={12} /></button>
              )}
            </>
          )}
        </div>
      </motion.div>
    </motion.div>
  );
}

/** A small LED tick, for lists of things you've done. */
export function PixelCheck({ size = 12 }: { size?: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 16 16" aria-hidden>
      <path d="M3 8.5 6.5 12 13 4.5" fill="none" stroke="currentColor" strokeWidth="2.2" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
}

export function VoiceToggle({ className = "iconbtn tiny" }: { className?: string }) {
  const on = useVoiceEnabled();
  return (
    <button className={className} title={on ? "Mute the wizard" : "Let the wizard talk"} aria-pressed={on} onClick={() => setVoiceEnabled(!on)}>
      <Icon name={on ? "volume" : "mute"} size={13} />
    </button>
  );
}

/** The wizard's accent: "auto" follows the country of your IP; picking one says a word in it. */
export function AccentPicker() {
  const { choice, inUse, detected } = useAccent();
  if (accentsReady.length < 2) return null;
  const auto = accentsReady.find((a) => a.id === detected.id) ?? accentsReady[0];
  return (
    <label className="ts-accent" title={`The wizard's accent. Auto follows where you are (${detected.from}).`}>
      <select aria-label="Wizard accent" value={choice} data-in-use={inUse} onChange={(e) => {
        setAccent(e.target.value as AccentId | "auto");
        speak("yay.nice1", { now: true });
      }}>
        <option value="auto">Auto · {auto.label}</option>
        {accentsReady.map((a) => <option key={a.id} value={a.id}>{a.label}</option>)}
      </select>
    </label>
  );
}

export function MusicToggle({ className = "iconbtn tiny" }: { className?: string }) {
  const on = useMusicEnabled();
  return (
    <button className={className} title={on ? "Turn the music off" : "Turn the music on"} aria-pressed={on} onClick={() => setMusicEnabled(!on)}>
      <Icon name={on ? "music" : "musicOff"} size={13} />
    </button>
  );
}
