// A 7x7 LED matrix that shows what a client is doing while it joins: a radar
// while it looks for the game, a scan bar while Roblox finds a server, two
// endpoints trading packets while it connects, the world filling in bottom-up
// while it replicates (driven by real progress), code rain while scripts start,
// a check when it is in, a cross when it failed. Amber LEDs, like rove.wtf.
// One animation loop drives every matrix on the page.
import { useEffect, useRef } from "react";
import { PATTERNS } from "./skillAnims";

const N = 7;

export type Stage = string;
type Rgb = [number, number, number];
export type Tone = "violet" | "accent" | "ok" | "bad" | "warn" | "dim";
export type MatrixTone = Tone;
export type MatrixPattern = string;
const TONES: Record<Tone, { off: Rgb; on: Rgb; peak: Rgb }> = {
  violet: { off: [58, 31, 12], on: [255, 150, 40], peak: [255, 216, 120] },
  ok: { off: [16, 46, 28], on: [70, 222, 128], peak: [200, 255, 220] },
  bad: { off: [58, 20, 16], on: [255, 84, 70], peak: [255, 190, 175] },
  accent: { off: [58, 31, 12], on: [255, 150, 40], peak: [255, 216, 120] },
  warn: { off: [58, 44, 10], on: [255, 194, 74], peak: [255, 236, 180] },
  dim: { off: [30, 29, 27], on: [110, 108, 102], peak: [180, 176, 168] },
};

const reduce = typeof matchMedia === "function" && matchMedia("(prefers-reduced-motion: reduce)").matches;

class Matrix {
  lv = new Float32Array(N * N);
  stage: Stage = "idle";
  tone = TONES.violet;
  col = { off: [...TONES.violet.off] as Rgb, on: [...TONES.violet.on] as Rgb, peak: [...TONES.violet.peak] as Rgb };
  t0 = performance.now();
  last = 0;
  p = 0;
  constructor(public canvas: HTMLCanvasElement, public size: number, public pad: number) { this.resize(); }
  resize() {
    const dpr = Math.min(devicePixelRatio || 1, 3), full = this.size + this.pad * 2;
    this.canvas.width = this.canvas.height = Math.round(full * dpr);
    this.canvas.style.width = this.canvas.style.height = `${full}px`;
    this.canvas.style.margin = `${-this.pad}px`;
  }
  set(stage: Stage, tone: Tone) {
    if (stage !== this.stage) { this.stage = stage; this.t0 = performance.now(); }
    this.tone = TONES[tone];
  }
  frame(now: number) {
    const ctx = this.canvas.getContext("2d");
    if (!ctx) return;
    const dpr = this.canvas.width / (this.size + this.pad * 2);
    const { lv, col, tone } = this;
    const dt = Math.min(0.05, (now - this.last) / 1000 || 0); this.last = now;
    const t = reduce ? 0.6 : now / 1000, st = reduce ? 9 : (now - this.t0) / 1000;
    const up = 1 - Math.exp(-dt * 28), down = 1 - Math.exp(-dt * 14), kc = 1 - Math.exp(-dt * 7);
    for (const k of ["off", "on", "peak"] as const) for (let i = 0; i < 3; i++) col[k][i] += (tone[k][i] - col[k][i]) * (reduce ? 1 : kc);
    const f = PATTERNS[this.stage] ?? PATTERNS.idle, pitch = this.size / N, led = pitch * 0.74, inset = (pitch - led) / 2;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, this.size + this.pad * 2, this.size + this.pad * 2);
    for (let y = 0; y < N; y++) for (let x = 0; x < N; x++) {
      const i = y * N + x, target = Math.min(1, Math.max(0, f(x, y, t, st, this.p)));
      const v = (lv[i] += (target - lv[i]) * (reduce ? 1 : target > lv[i] ? up : down));
      const a = v < 0.6 ? col.off : col.on, b = v < 0.6 ? col.on : col.peak, m = v < 0.6 ? v / 0.6 : (v - 0.6) / 0.4;
      ctx.fillStyle = `rgb(${(a[0] + (b[0] - a[0]) * m) | 0},${(a[1] + (b[1] - a[1]) * m) | 0},${(a[2] + (b[2] - a[2]) * m) | 0})`;
      ctx.shadowColor = `rgba(${col.on[0] | 0},${col.on[1] | 0},${col.on[2] | 0},${v * 0.9})`;
      ctx.shadowBlur = v > 0.25 && this.size > 24 ? (2 + v * 7) * dpr : 0;
      ctx.beginPath();
      const px = this.pad + x * pitch + inset, py = this.pad + y * pitch + inset;
      if (ctx.roundRect) ctx.roundRect(px, py, led, led, led * 0.28); else ctx.rect(px, py, led, led);
      ctx.fill();
    }
  }
}

// one loop for every matrix on the page; it stops when none is mounted
const live = new Set<Matrix>();
let raf = 0;
function loop(now: number) {
  for (const m of live) m.frame(now);
  raf = live.size && !reduce ? requestAnimationFrame(loop) : 0;
}
function wake() { if (!raf) raf = requestAnimationFrame(loop); }

export function DotMatrix({ stage: stageProp, pattern, tone = "violet", progress = 0, size = 56, className }: { stage?: Stage; pattern?: Stage; tone?: Tone; progress?: number; size?: number; className?: string }) {
  const stage = stageProp ?? pattern ?? "idle";
  const ref = useRef<HTMLCanvasElement>(null);
  const m = useRef<Matrix | null>(null);
  const pad = Math.round(size * 0.22);
  useEffect(() => {
    if (!ref.current) return;
    const mx = (m.current = new Matrix(ref.current, size, pad));
    live.add(mx); wake();
    const onResize = () => mx.resize();
    addEventListener("resize", onResize);
    return () => { live.delete(mx); removeEventListener("resize", onResize); };
  }, [size, pad]);
  useEffect(() => {
    m.current?.set(stage, tone);
    wake();
    if (reduce) requestAnimationFrame((now) => m.current?.frame(now));
  }, [stage, tone]);
  useEffect(() => {
    if (m.current) m.current.p = progress;
    if (reduce) requestAnimationFrame((now) => m.current?.frame(now));
  }, [progress]);
  return <canvas ref={ref} className={className} aria-hidden="true" style={{ display: "block", flex: "none" }} />;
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

const SETTLED = new Set(["joined", "error", "idle", "off"]);
/** The big black capsule: a dot matrix and a word. */
export function MatrixPill({ pattern, tone = "accent", label, progress, size = "md" }: {
  pattern: MatrixPattern;
  tone?: MatrixTone;
  label: string;
  progress?: number;
  size?: "md" | "lg";
}) {
  return (
    <span className={`mpill ${size} tone-${tone}`} role="status">
      <DotMatrix pattern={pattern} tone={tone} size={size === "lg" ? 48 : 22} progress={progress} />
      <Shimmer on={!SETTLED.has(pattern)}>{label}</Shimmer>
    </span>
  );
}
