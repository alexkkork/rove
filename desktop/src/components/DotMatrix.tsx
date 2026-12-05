// A 7x7 LED matrix that shows what a client is doing while it joins: a radar
// while it looks for the game, a scan bar while Roblox finds a server, two
// endpoints trading packets while it connects, the world filling in bottom-up
// while it replicates (driven by real progress), code rain while scripts start,
// a check when it is in, a cross when it failed. Purple, like Rove.
// One animation loop drives every matrix on the page.
import { useEffect, useRef } from "react";

const N = 7;
const TAU = Math.PI * 2;
const hash = (a: number, b: number, c: number) => { const n = Math.sin(a * 127.1 + b * 311.7 + c * 74.7) * 43758.5453; return n - Math.floor(n); };
const glyph = (cells: number[][]) => { const m = new Int8Array(N * N).fill(-1); cells.forEach(([x, y], i) => (m[y * N + x] = i)); return m; };
const CHECK = glyph([[0, 3], [1, 4], [2, 5], [3, 4], [4, 3], [5, 2], [6, 1]]);
const CROSS = glyph([[1, 1], [5, 5], [2, 2], [4, 4], [3, 3], [4, 2], [2, 4], [5, 1], [1, 5]]);
const FILL = (() => {
  // bottom-up fill order, shuffled inside each row
  const r = new Float32Array(N * N);
  for (let y = 0; y < N; y++) {
    const xs = [...Array(N).keys()].sort((a, b) => hash(a, y, 3) - hash(b, y, 3));
    xs.forEach((x, i) => (r[y * N + x] = (N - 1 - y) * N + i));
  }
  return r;
})();

export type Stage = "idle" | "thinking" | "searching" | "locating" | "connecting" | "replicating" | "scripts" | "joined" | "error" | "sandbox";
type Pattern = (x: number, y: number, t: number, st: number, p: number) => number;

const PATTERNS: Record<Stage, Pattern> = {
  idle(x, y, t) {
    const d = Math.abs(x - 3) + Math.abs(y - 3);
    if (d === 0) return 0.6 + 0.35 * Math.sin(t * 1.8);
    return d === 1 ? 0.14 + 0.12 * Math.sin(t * 1.8 - 1.2) : 0;
  },
  thinking(x, y, t) {
    const ax = Math.abs(x - 3), ay = Math.abs(y - 3), d = Math.max(ax, ay);
    const r = ((t * 3.5) % 5.2) - 0.6;
    return Math.max(0, 1 - Math.abs(d - r) * 1.25) * (ax === ay ? 1 : 0.8) * (1 - d * 0.05);
  },
  searching(x, y, t) {
    const dx = x - 3, dy = y - 3, r = Math.hypot(dx, dy);
    if (r < 0.5) return 1;
    if (r > 3.7) return 0;
    const behind = ((((t * 4.4 - Math.atan2(dy, dx)) % TAU) + TAU) % TAU);
    return Math.exp(-behind * 1.15);
  },
  locating(x, y, t) {
    const bar = Math.max(0, 1 - Math.abs(y - (3 + 3.2 * Math.sin(t * 3))) * 0.9) * 0.6;
    return Math.max(bar, hash(x, y, Math.floor(t * 4)) > 0.9 ? 1 : 0);
  },
  connecting(x, y, t) {
    if ((x === 0 || x === 6) && y >= 2 && y <= 4) return y === 3 ? 0.95 : 0.5;
    if (y === 2) return Math.max(0, 1 - Math.abs(x - (((t * 10) % 9) - 1)) * 0.75);
    if (y === 4) return Math.max(0, 1 - Math.abs(x - (7 - ((t * 10 + 4) % 9))) * 0.75);
    return 0;
  },
  replicating(x, y, t, _st, p) {
    const rank = FILL[y * N + x], edge = p * N * N;
    if (rank < edge - 3) return 0.6 + 0.12 * Math.sin(t * 5 + rank);
    if (rank < edge) return 1;
    return hash(x, y, Math.floor(t * 10)) > 0.95 ? 0.5 : 0;
  },
  scripts(x, y, t) {
    const d = ((t * (5 + hash(x, 1, 7) * 5) + hash(x, 2, 9) * 10) % 11) - y;
    return d >= 0 && d < 4 ? Math.exp(-d * 0.75) : 0;
  },
  joined(x, y, t, st) {
    const i = CHECK[y * N + x];
    return i < 0 || st < i * 0.05 ? 0 : 0.86 + 0.14 * Math.sin(t * 2.4 - i * 0.5);
  },
  error(x, y, _t, st) {
    if (CROSS[y * N + x] < 0) return 0;
    return st < 0.35 ? (hash(x, y, Math.floor(st * 30)) > 0.4 ? 1 : 0.15) : 0.9;
  },
  sandbox(x, y, t) {
    // a slow breathing diamond: a world of its own, no server
    const d = Math.abs(x - 3) + Math.abs(y - 3);
    return d <= 3 ? Math.max(0, 0.18 + 0.5 * Math.sin(t * 1.6 - d * 0.9)) * (d === 3 ? 0.7 : 1) : 0;
  },
};

type Rgb = [number, number, number];
export type Tone = "violet" | "ok" | "bad";
const TONES: Record<Tone, { off: Rgb; on: Rgb; peak: Rgb }> = {
  violet: { off: [34, 22, 66], on: [158, 112, 255], peak: [226, 208, 255] },
  ok: { off: [30, 22, 64], on: [186, 150, 255], peak: [246, 238, 255] },
  bad: { off: [58, 20, 30], on: [255, 84, 110], peak: [255, 196, 206] },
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
    const f = PATTERNS[this.stage], pitch = this.size / N, led = pitch * 0.74, inset = (pitch - led) / 2;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, this.size + this.pad * 2, this.size + this.pad * 2);
    for (let y = 0; y < N; y++) for (let x = 0; x < N; x++) {
      const i = y * N + x, target = Math.min(1, Math.max(0, f(x, y, t, st, this.p)));
      const v = (lv[i] += (target - lv[i]) * (reduce ? 1 : target > lv[i] ? up : down));
      const a = v < 0.6 ? col.off : col.on, b = v < 0.6 ? col.on : col.peak, m = v < 0.6 ? v / 0.6 : (v - 0.6) / 0.4;
      ctx.fillStyle = `rgb(${(a[0] + (b[0] - a[0]) * m) | 0},${(a[1] + (b[1] - a[1]) * m) | 0},${(a[2] + (b[2] - a[2]) * m) | 0})`;
      ctx.shadowColor = `rgba(${col.on[0] | 0},${col.on[1] | 0},${col.on[2] | 0},${v * 0.9})`;
      ctx.shadowBlur = v > 0.25 ? (2 + v * 7) * dpr : 0;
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

export function DotMatrix({ stage, tone = "violet", progress = 0, size = 56, className }: { stage: Stage; tone?: Tone; progress?: number; size?: number; className?: string }) {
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
