// UI preview: a running client's screen GUI (PlayerGui, CoreGui/gethui) drawn
// on a black stage at the client's screen size, live. Clicks, typing and the
// wheel go back to the client through ui_gui, so buttons fire and TextBoxes
// take text as if the game were on screen.
import { useEffect, useMemo, useRef, useState } from "react";
import { Empty, Segmented } from "../components/Controls";
import { call, errorText } from "../lib/ipc";
import { live, useStore } from "../lib/store";
import type { Instance } from "../lib/types";
import { GuiScene, type AssetReply } from "../lib/uipreview/scene";
import type { GuiAction, RenderReply } from "../lib/uipreview/types";
import "../styles/uipreview.css";

type SizeMode = "window" | "720" | "1080";
const FIXED: Record<Exclude<SizeMode, "window">, [number, number]> = { "720": [1280, 720], "1080": [1920, 1080] };
const FRAME_MS = 66; // ~15 fps; the client re-samples its GUI at most every 100 ms
const EXITED = /exited|is gone|isn't running/i;

// Kept across tab switches.
let lastChoice: number | null = null;
let lastMode: SizeMode = "window";

const nameOf = (i: Instance) => (i.sandbox ? "Local sandbox" : i.display_name ?? i.user_name ?? i.label);

export function UiPreview() {
  const instances = useStore((s) => s.instances);
  const consoleFilter = useStore((s) => s.consoleFilter);
  const targets = useStore((s) => s.targets);
  const go = useStore((s) => s.go);
  const running = useMemo(() => instances.filter(live), [instances]);
  const [choice, setChoice] = useState<number | null>(lastChoice);
  const [mode, setMode] = useState<SizeMode>(lastMode);

  // Default: the chosen client if it still runs, else the console's or execute's
  // selection, else the first running client.
  const fallback = [choice, consoleFilter, ...targets].find((id) => id != null && running.some((i) => i.id === id)) ?? running[0]?.id ?? null;
  const known = choice != null && instances.some((i) => i.id === choice);
  const selected = known ? choice : fallback;
  useEffect(() => {
    lastChoice = selected;
    // Pin the default, so the stage keeps showing this client after it exits.
    if (selected != null && choice !== selected) setChoice(selected);
  }, [selected]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => {
    lastMode = mode;
  }, [mode]);
  const instance = instances.find((i) => i.id === selected) ?? null;

  return (
    <div className="page uip-page">
      <div className="page-head">
        <div>
          <h1 className="page-title">ui preview<span className="accent">.</span></h1>
          <div className="page-sub">A client's on-screen UI, live. Click, type and scroll in it and the game gets the input.</div>
        </div>
        {instance && (
          <div className="row uip-controls">
            <select
              className="select uip-picker"
              aria-label="Client"
              value={selected ?? ""}
              onChange={(e) => setChoice(Number(e.target.value))}
            >
              {instance && !live(instance) && <option value={instance.id}>{nameOf(instance)} · {instance.game_name ?? "no game"} · exited · #{instance.id}</option>}
              {running.map((i) => (
                <option key={i.id} value={i.id}>
                  {nameOf(i)} · {i.game_name ?? (i.place_id ? `place ${i.place_id}` : "no game")} · #{i.id}
                </option>
              ))}
            </select>
            <Segmented<SizeMode>
              value={mode}
              onChange={setMode}
              options={[{ value: "window", label: "fit" }, { value: "720", label: "720p" }, { value: "1080", label: "1080p" }]}
            />
          </div>
        )}
      </div>
      {!instance ? (
        <div className="card" style={{ padding: 50 }}>
          <Empty icon="eye" title="No client to look at" action={<button className="btn primary" onClick={() => go("play")}>launch a client</button>}>
            Start a client and its on-screen UI shows up here on a black screen, ready to click.
          </Empty>
        </div>
      ) : (
        <Stage key={instance.id} instance={instance} mode={mode} />
      )}
    </div>
  );
}

interface Status {
  fps: number | null;
  objects: number;
  viewport: [number, number] | null;
  error: string | null;
  waiting: string | null;
  exited: boolean;
  paused: boolean;
  last: string | null;
}

function Stage({ instance, mode }: { instance: Instance; mode: SizeMode }) {
  const area = useRef<HTMLDivElement>(null);
  const screen = useRef<HTMLDivElement>(null);
  const root = useRef<HTMLDivElement>(null);
  const [areaSize, setAreaSize] = useState<[number, number]>([0, 0]);
  const [viewport, setViewport] = useState<[number, number] | null>(null);
  const [status, setStatus] = useState<Status>({ fps: null, objects: 0, viewport: null, error: null, waiting: "Waiting for the first frame…", exited: false, paused: false, last: null });
  const ended = !!instance.ended_at;
  const id = instance.id;
  const geometry = useRef({ scale: 1 });

  // The area the stage may fill.
  useEffect(() => {
    const el = area.current;
    if (!el) return;
    const measure = () => setAreaSize([Math.floor(el.clientWidth), Math.floor(el.clientHeight)]);
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  // The client's screen: what it reports, else what we asked for, else 16:9.
  const wanted: [number, number] | null = mode === "window"
    ? areaSize[0] > 0 && areaSize[1] > 0 ? [Math.max(320, areaSize[0]), Math.max(240, areaSize[1])] : null
    : FIXED[mode];
  const screenSize = viewport ?? wanted ?? [1920, 1080];
  const scale = areaSize[0] > 0 ? Math.min(areaSize[0] / screenSize[0], areaSize[1] / screenSize[1]) : 1;
  geometry.current.scale = scale > 0 ? scale : 1;

  // Tell the client its screen size once the stage settles (debounced).
  const sentDisplay = useRef("");
  const [displayRetry, setDisplayRetry] = useState(0);
  useEffect(() => {
    if (!wanted || ended) return;
    const key = wanted.join("x");
    if (sentDisplay.current === key) return;
    const timer = window.setTimeout(() => {
      call("ui_display", { instance: id, display: { size: wanted } }).then(
        () => { sentDisplay.current = key; },
        (e) => {
          // Usually "still loading": try again shortly.
          setStatus((s) => ({ ...s, error: errorText(e) }));
          window.setTimeout(() => setDisplayRetry((n) => n + 1), 2500);
        },
      );
    }, sentDisplay.current ? 400 : 60);
    return () => window.clearTimeout(timer);
  }, [wanted?.[0], wanted?.[1], id, ended, displayRetry]); // eslint-disable-line react-hooks/exhaustive-deps

  // Scene + polling loop. When the client ends, polling stops and the last
  // frame stays on screen, dimmed.
  const stopped = useRef(ended);
  stopped.current = ended || status.exited;
  useEffect(() => {
    const el = root.current;
    if (!el) return;
    let disposed = false;
    let busy = false;
    let sample: number | null = null;
    let failures = 0;
    let timer = 0;
    let presented = 0;
    let lastActionNote = 0;
    const active = () => !document.hidden && document.hasFocus();
    const scene = new GuiScene({
      root: el,
      enabled: () => !disposed && !stopped.current,
      send: (action: GuiAction) => call<Record<string, unknown>>("ui_gui", { instance: id, action }),
      asset: (request) => call<AssetReply>("ui_asset", { instance: id, request }),
      toLocal: (x, y) => {
        const rect = el.getBoundingClientRect(), s = geometry.current.scale;
        return [(x - rect.left) / s, (y - rect.top) / s];
      },
      onError: (message) => {
        if (EXITED.test(message)) setStatus((s) => ({ ...s, exited: true }));
        setStatus((s) => ({ ...s, error: message }));
      },
      onAction: (action) => {
        const now = Date.now();
        if (now - lastActionNote < 150 && action.kind !== "pointer_down") return;
        lastActionNote = now;
        setStatus((s) => ({ ...s, last: `${action.kind.replace("_", " ")} ${shortId(action.id)}` }));
      },
    });

    const fpsTimer = window.setInterval(() => {
      // Read before resetting: React runs the updater later.
      const fps = presented, paused = !active();
      presented = 0;
      setStatus((s) => ({ ...s, fps, paused }));
    }, 1000);

    const schedule = (ms: number) => {
      window.clearTimeout(timer);
      timer = window.setTimeout(tick, ms);
    };
    const tick = async () => {
      if (disposed || busy || stopped.current) return;
      if (!active()) {
        scene.releasePointer();
        return; // resumed by the focus / visibility listeners
      }
      busy = true;
      const started = performance.now();
      let delay = FRAME_MS;
      try {
        const reply = await call<RenderReply>("ui_render", sample == null ? { instance: id } : { instance: id, after: sample });
        if (disposed) return;
        failures = 0;
        presented++;
        if (reply?.frame && (reply.sample == null || reply.sample !== sample)) {
          scene.update(reply.frame);
          sample = typeof reply.sample === "number" ? reply.sample : null;
          const vp = reply.frame.viewport;
          const next = Array.isArray(vp) && vp[0] > 0 && vp[1] > 0 ? ([vp[0], vp[1]] as [number, number]) : null;
          setViewport((old) => (old && next && old[0] === next[0] && old[1] === next[1] ? old : next));
          setStatus((s) => ({ ...s, objects: reply.frame!.gui?.length ?? 0, viewport: next, waiting: null, error: null }));
        } else if (reply?.pending || reply?.message) {
          setStatus((s) => ({ ...s, waiting: reply.message || "The client is preparing its screen…" }));
        }
      } catch (e) {
        if (disposed) return;
        const message = errorText(e);
        failures++;
        delay = Math.min(5000, 250 * 2 ** Math.min(failures, 5));
        if (EXITED.test(message)) {
          stopped.current = true;
          setStatus((s) => ({ ...s, exited: true, error: null, waiting: sample == null ? s.waiting : null }));
        } else setStatus((s) => ({ ...s, error: message, waiting: sample == null ? message : s.waiting }));
      } finally {
        busy = false;
      }
      if (!disposed && !stopped.current) schedule(Math.max(16, delay - (performance.now() - started)));
    };
    const wake = () => {
      if (!disposed && !busy && active()) schedule(0);
    };
    const sleep = () => {
      scene.releasePointer();
      setStatus((s) => ({ ...s, paused: true }));
    };
    window.addEventListener("focus", wake);
    window.addEventListener("blur", sleep);
    document.addEventListener("visibilitychange", wake);
    void tick();
    return () => {
      disposed = true;
      window.clearTimeout(timer);
      window.clearInterval(fpsTimer);
      window.removeEventListener("focus", wake);
      window.removeEventListener("blur", sleep);
      document.removeEventListener("visibilitychange", wake);
      scene.dispose();
      el.replaceChildren();
    };
  }, [id]);

  const exited = ended || status.exited;
  useEffect(() => {
    if (exited) setStatus((s) => ({ ...s, waiting: null }));
  }, [exited]);
  const [w, h] = screenSize;
  return (
    <div className="uip-wrap">
      <div className="uip-area" ref={area}>
        <div
          className={`uip-screen${exited ? " exited" : ""}`}
          ref={screen}
          style={{ width: Math.round(w * scale), height: Math.round(h * scale) }}
        >
          <div className="uip-gui" ref={root} style={{ width: w, height: h, transform: `scale(${scale})` }} />
          {(exited || status.waiting) && (
            <div className="uip-veil">
              <span>{exited ? (status.objects ? "This client has exited. Its last screen stays here." : "This client has exited.") : status.waiting}</span>
            </div>
          )}
        </div>
      </div>
      <div className="uip-status mono">
        <span className={`dot ${exited ? "bad" : status.error ? "warm" : status.paused ? "" : status.objects || !status.waiting ? "live" : "busy pulse"}`} />
        <span>{exited ? "client exited" : status.paused ? "paused · focus the window to resume" : status.fps == null ? "connecting…" : `${status.fps} fps`}</span>
        <span className="sep" />
        <span>{status.objects} ui objects</span>
        <span className="sep" />
        <span>{w}×{h}{Math.abs(scale - 1) > 0.01 ? ` at ${Math.round(scale * 100)}%` : ""}</span>
        {status.last && (
          <>
            <span className="sep" />
            <span className="faint ellipsis">sent {status.last}</span>
          </>
        )}
        {status.error && !exited && <span className="uip-error ellipsis" title={status.error}>{status.error}</span>}
      </div>
    </div>
  );
}

const shortId = (id: string) => (id.length > 10 ? `${id.slice(0, 8)}…` : id);
