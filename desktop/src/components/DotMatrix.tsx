// The dot-matrix indicator: a 7×7 grid of LEDs on a small canvas. Every status
// in the app is shown on one (the island, client status pills, the wizard's
// thinking line, the boot screen). All grids share a single animation frame
// loop; a grid that has settled (a check mark, an X, off) or scrolled out of
// view stops costing anything. LED colours follow the app's accent.
import { useEffect, useRef } from "react";

export type MatrixPattern =
  | "off" | "idle" | "thinking" | "searching" | "locating" | "connecting"
  | "loading" | "replicating" | "scripts" | "joined" | "error";
export type MatrixTone = "accent" | "ok" | "bad" | "warn" | "dim";

const N = 7;
const TAU = Math.PI * 2;
const hash = (a: number, b: number, c: number) => {
  const n = Math.sin(a * 127.1 + b * 311.7 + c * 74.7) * 43758.5453;
  return n - Math.floor(n);
};
const glyph = (cells: [number, number][]) => {
  const m = new Int8Array(N * N).fill(-1);
  cells.forEach(([x, y], i) => (m[y * N + x] = i));
  return m;
};
const CHECK = glyph([[0, 3], [1, 4], [2, 5], [3, 4], [4, 3], [5, 2], [6, 1]]);
const CROSS = glyph([[1, 1], [5, 5], [2, 2], [4, 4], [3, 3], [4, 2], [2, 4], [5, 1], [1, 5]]);
// Bottom-up fill order, shuffled inside each row.
const FILL = (() => {
  const r = new Float32Array(N * N);
  for (let y = 0; y < N; y++) {
    const xs = [...Array(N).keys()].sort((a, b) => hash(a, y, 3) - hash(b, y, 3));
    xs.forEach((x, i) => (r[y * N + x] = (N - 1 - y) * N + i));
  }
  return r;
})();
const fill = (x: number, y: number, t: number, p: number) => {
  const rank = FILL[y * N + x], edge = p * N * N;
  if (rank < edge - 3) return 0.6 + 0.12 * Math.sin(t * 5 + rank);
  if (rank < edge) return 1;
  return hash(x, y, Math.floor(t * 10)) > 0.95 ? 0.5 : 0;
};

/** (x, y, time, time in this pattern, progress 0..1) → brightness 0..1 */
type PatternFn = (x: number, y: number, t: number, st: number, p: number) => number;
const PATTERNS: Record<MatrixPattern, PatternFn> = {
  off: () => 0,
  idle(x, y, t) {
    const d = Math.abs(x - 3) + Math.abs(y - 3);
    if (d === 0) return 0.6 + 0.35 * Math.sin(t * 1.8);
    return d === 1 ? 0.14 + 0.12 * Math.sin(t * 1.8 - 1.2) : 0;
  },
  // A dot that blooms into a square and fades at the edge.
  thinking(x, y, t) {
    const ax = Math.abs(x - 3), ay = Math.abs(y - 3), d = Math.max(ax, ay);
    const r = ((t * 3.5) % 5.2) - 0.6;
    return Math.max(0, 1 - Math.abs(d - r) * 1.25) * (ax === ay ? 1 : 0.8) * (1 - d * 0.05);
  },
  // Radar sweep.
  searching(x, y, t) {
    const dx = x - 3, dy = y - 3, r = Math.hypot(dx, dy);
    if (r < 0.5) return 1;
    if (r > 3.7) return 0;
    const behind = (((t * 4.4 - Math.atan2(dy, dx)) % TAU) + TAU) % TAU;
    return Math.exp(-behind * 1.15);
  },
  // A scan bar with candidate servers blinking.
  locating(x, y, t) {
    const bar = Math.max(0, 1 - Math.abs(y - (3 + 3.2 * Math.sin(t * 3))) * 0.9) * 0.6;
    return Math.max(bar, hash(x, y, Math.floor(t * 4)) > 0.9 ? 1 : 0);
  },
  // Two endpoints trading packets.
  connecting(x, y, t) {
    if ((x === 0 || x === 6) && y >= 2 && y <= 4) return y === 3 ? 0.95 : 0.5;
    if (y === 2) return Math.max(0, 1 - Math.abs(x - (((t * 10) % 9) - 1)) * 0.75);
    if (y === 4) return Math.max(0, 1 - Math.abs(x - (7 - ((t * 10 + 4) % 9))) * 0.75);
    return 0;
  },
  // The grid filling in, over and over (no known progress).
  loading: (x, y, t, st) => fill(x, y, t, Math.min(1, ((st % 2.6) / 2.6) * 1.15)),
  // The grid filling in to `progress`.
  replicating: (x, y, t, _st, p) => fill(x, y, t, p),
  // Code rain.
  scripts(x, y, t) {
    const d = ((t * (5 + hash(x, 1, 7) * 5) + hash(x, 2, 9) * 10) % 11) - y;
    return d >= 0 && d < 4 ? Math.exp(-d * 0.75) : 0;
  },
  joined(x, y, _t, st) {
    const i = CHECK[y * N + x];
    return i < 0 || st < i * 0.05 ? 0 : 0.95;
  },
  error(x, y, _t, st) {
    if (CROSS[y * N + x] < 0) return 0;
    return st < 0.35 ? (hash(x, y, Math.floor(st * 30)) > 0.4 ? 1 : 0.15) : 0.9;
  },
};
// Patterns that stop moving: once drawn, they are left alone.
const SETTLES: Partial<Record<MatrixPattern, number>> = { off: 0.6, joined: 1.2, error: 1.2 };

type RGB = [number, number, number];
const TONE_VAR: Record<MatrixTone, string> = { accent: "--accent", ok: "--green", bad: "--red", warn: "--amber", dim: "--faint" };
const FALLBACK: Record<MatrixTone, RGB> = { accent: [255, 157, 46], ok: [70, 222, 128], bad: [255, 95, 82], warn: [255, 194, 74], dim: [111, 108, 102] };
const mix = (a: RGB, b: RGB, k: number): RGB => [a[0] + (b[0] - a[0]) * k, a[1] + (b[1] - a[1]) * k, a[2] + (b[2] - a[2]) * k];

// One palette per tone, re-read from the stylesheet when the accent changes.
let themeVersion = 0;
const palettes = new Map<MatrixTone, { v: number; off: RGB; on: RGB; peak: RGB }>();
function palette(tone: MatrixTone) {
  const hit = palettes.get(tone);
  if (hit && hit.v === themeVersion) return hit;
  let on = FALLBACK[tone];
  const raw = getComputedStyle(document.documentElement).getPropertyValue(TONE_VAR[tone]).trim();
  const m = /^#([0-9a-f]{6})/i.exec(raw);
  if (m) {
    const n = parseInt(m[1], 16);
    on = [(n >> 16) & 255, (n >> 8) & 255, n & 255];
  }
  const p = { v: themeVersion, on, off: mix([10, 10, 10], on, tone === "dim" ? 0.28 : 0.2), peak: mix(on, [255, 255, 255], tone === "dim" ? 0.1 : 0.5) };
  palettes.set(tone, p);
  return p;
}

class Matrix {
  private ctx: CanvasRenderingContext2D;
  private lv = new Float32Array(N * N);
  private pattern: MatrixPattern = "off";
  private tone: MatrixTone = "accent";
  private col: { off: RGB; on: RGB; peak: RGB } | null = null;
  private t0 = 0;
  private last = 0;
  private settled = false;
  private dpr = 1;
  private pad: number;
  visible = true;
  p = 0;

  constructor(private canvas: HTMLCanvasElement, private size: number) {
    this.ctx = canvas.getContext("2d")!;
    this.pad = size >= 20 ? Math.round(size * 0.22) : 2;
    this.resize();
  }
  resize() {
    const dpr = (this.dpr = Math.min(window.devicePixelRatio || 1, 3));
    const full = this.size + this.pad * 2, c = this.canvas;
    c.width = c.height = Math.round(full * dpr);
    c.style.width = c.style.height = `${full}px`;
    c.style.margin = `${-this.pad}px`;
    this.settled = false;
  }
  set(pattern: MatrixPattern, tone: MatrixTone) {
    if (pattern === this.pattern && tone === this.tone) return;
    this.pattern = pattern;
    this.tone = tone;
    this.t0 = performance.now();
    this.settled = false;
  }
  wake() {
    this.settled = false;
  }
  frame(now: number, still: boolean) {
    if (this.settled || !this.visible) return;
    const { ctx, dpr, lv, size, pad } = this;
    const target = palette(this.tone);
    const dt = Math.min(0.05, (now - this.last) / 1000 || 0);
    this.last = now;
    const t = still ? 0.6 : now / 1000;
    const st = still ? 9 : (now - this.t0) / 1000;
    const up = still ? 1 : 1 - Math.exp(-dt * 28), down = still ? 1 : 1 - Math.exp(-dt * 14), kc = still ? 1 : 1 - Math.exp(-dt * 7);
    const col = (this.col ??= { off: [...target.off] as RGB, on: [...target.on] as RGB, peak: [...target.peak] as RGB });
    let moving = false;
    for (const k of ["off", "on", "peak"] as const)
      for (let i = 0; i < 3; i++) {
        const d = target[k][i] - col[k][i];
        if (Math.abs(d) > 0.5) moving = true;
        col[k][i] += d * kc;
      }

    const f = PATTERNS[this.pattern], pitch = size / N, led = pitch * 0.74, inset = (pitch - led) / 2, glow = size >= 20;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, size + pad * 2, size + pad * 2);
    for (let y = 0; y < N; y++)
      for (let x = 0; x < N; x++) {
        const i = y * N + x, want = Math.min(1, Math.max(0, f(x, y, t, st, this.p)));
        const d = want - lv[i];
        if (Math.abs(d) > 0.01) moving = true;
        const v = (lv[i] += d * (d > 0 ? up : down));
        const a = v < 0.6 ? col.off : col.on, b = v < 0.6 ? col.on : col.peak, m = v < 0.6 ? v / 0.6 : (v - 0.6) / 0.4;
        ctx.fillStyle = `rgb(${(a[0] + (b[0] - a[0]) * m) | 0},${(a[1] + (b[1] - a[1]) * m) | 0},${(a[2] + (b[2] - a[2]) * m) | 0})`;
        if (glow) {
          ctx.shadowColor = `rgba(${col.on[0] | 0},${col.on[1] | 0},${col.on[2] | 0},${v * 0.9})`;
          ctx.shadowBlur = v > 0.25 ? (1 + v * size * 0.11) * dpr : 0;
        }
        const px = pad + x * pitch + inset, py = pad + y * pitch + inset;
        ctx.beginPath();
        if (ctx.roundRect) ctx.roundRect(px, py, led, led, led * 0.28);
        else ctx.rect(px, py, led, led);
        ctx.fill();
      }
    const rest = SETTLES[this.pattern];
    if (still || (rest !== undefined && st > rest && !moving)) this.settled = true;
  }
}

// ---- the shared loop ----
const live = new Set<Matrix>();
let raf = 0;
let observer: IntersectionObserver | null = null;
const byCanvas = new WeakMap<Element, Matrix>();
const reduced = () => document.documentElement.dataset.motion === "reduced" || window.matchMedia("(prefers-reduced-motion: reduce)").matches;

function tick(now: number) {
  const still = reduced();
  for (const m of live) m.frame(now, still);
  raf = live.size ? requestAnimationFrame(tick) : 0;
}
function wakeAll() {
  themeVersion++;
  for (const m of live) m.wake();
}
let wired = false;
function wire() {
  if (wired) return;
  wired = true;
  // The accent and the motion setting live on <html> (applyAppearance).
  new MutationObserver(wakeAll).observe(document.documentElement, { attributes: true, attributeFilter: ["data-accent", "data-motion"] });
  window.addEventListener("resize", () => { for (const m of live) m.resize(); });
  observer = new IntersectionObserver((entries) => {
    for (const e of entries) {
      const m = byCanvas.get(e.target);
      if (m) { m.visible = e.isIntersecting; if (e.isIntersecting) m.wake(); }
    }
  });
}

export function DotMatrix({ pattern, tone = "accent", size = 16, progress, className }: {
  pattern: MatrixPattern;
  tone?: MatrixTone;
  /** Side of the grid in CSS pixels. 20 and up get a glow. */
  size?: number;
  /** 0..1, for the "replicating" pattern. */
  progress?: number;
  className?: string;
}) {
  const ref = useRef<HTMLCanvasElement>(null);
  const matrix = useRef<Matrix | null>(null);
  useEffect(() => {
    const canvas = ref.current!;
    wire();
    const m = (matrix.current = new Matrix(canvas, size));
    byCanvas.set(canvas, m);
    observer?.observe(canvas);
    live.add(m);
    if (!raf) raf = requestAnimationFrame(tick);
    return () => {
      live.delete(m);
      observer?.unobserve(canvas);
      matrix.current = null;
    };
  }, [size]);
  useEffect(() => {
    matrix.current?.set(pattern, tone);
  }, [pattern, tone, size]);
  useEffect(() => {
    if (matrix.current && progress !== undefined) matrix.current.p = progress;
  }, [progress, size]);
  return <canvas ref={ref} className={`dm ${className ?? ""}`} style={{ width: size, height: size }} aria-hidden="true" />;
}

/** Text with a highlight sweeping through it, for something in progress. */
export function Shimmer({ children, on = true, className }: { children: string; on?: boolean; className?: string }) {
  return (
    <span className={`shimmer ${on ? "on" : ""} ${className ?? ""}`}>
      <span className="shimmer-glow" aria-hidden="true">{children}</span>
      <span className="shimmer-text">{children}</span>
    </span>
  );
}

/** The big black capsule: a dot matrix and a word. */
export function MatrixPill({ pattern, tone = "accent", label, progress, size = "md" }: {
  pattern: MatrixPattern;
  tone?: MatrixTone;
  label: string;
  progress?: number;
  size?: "md" | "lg";
}) {
  const moving = !(pattern in SETTLES) && pattern !== "idle";
  return (
    <span className={`mpill ${size} tone-${tone}`} role="status">
      <DotMatrix pattern={pattern} tone={tone} size={size === "lg" ? 48 : 22} progress={progress} />
      <Shimmer on={moving}>{label}</Shimmer>
    </span>
  );
}
