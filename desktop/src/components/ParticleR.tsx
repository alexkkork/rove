import { useEffect, useRef } from "react";
import { glDots } from "./particleGl";

// The dotted 3D R from rove.wtf's hero: sampled from the Rove mark, extruded,
// rotated toward the pointer, and drawn back to front. It renders only while
// visible and holds still with reduced motion.
const MARK = "M7 25V8h10c7 0 10 8 4 11l5 6h-7l-5-7h-1v7zm6-12v2h4c2 0 2-2 0-2z";

type Pt = [number, number, number, number, number];
let cache: Pt[] | null = null;

function sample(): Pt[] {
  if (cache) return cache;
  const S = 320;
  const k = S / 32;
  const off = document.createElement("canvas");
  off.width = off.height = S;
  const o = off.getContext("2d")!;
  o.scale(k, k);
  o.fill(new Path2D(MARK), "evenodd");
  const data = o.getImageData(0, 0, S, S).data;
  const inside = (x: number, y: number) =>
    x >= 0 && y >= 0 && x < S && y < S && data[(Math.round(y) * S + Math.round(x)) * 4 + 3] > 127;
  const step = 0.34;
  const px = step * k;
  const depth = 5.4;
  const layers = Math.round(depth / step);
  const pts: Pt[] = [];
  let seed = 7;
  const rnd = () => (seed = (seed * 16807) % 2147483647) / 2147483647;
  for (let y = 8 * k; y <= 25 * k; y += px) {
    for (let x = 7 * k; x <= 26 * k; x += px) {
      if (!inside(x, y)) continue;
      const edge = !inside(x - px, y) || !inside(x + px, y) || !inside(x, y - px) || !inside(x, y + px);
      const X = x / k - 16.5;
      const Y = y / k - 16.5;
      pts.push([X, Y, -depth / 2, 1, rnd()]);
      pts.push([X, Y, depth / 2, 0, rnd()]);
      if (edge) for (let i = 1; i < layers; i++) pts.push([X, Y, -depth / 2 + i * step, 0.55, rnd()]);
    }
  }
  cache = pts;
  return pts;
}

/** Sorts `order` by `depth`, far first, in place; gives up (false) after `budget` moves. */
function insertionSort(order: Uint32Array, depth: Float32Array, budget: number): boolean {
  for (let i = 1; i < order.length; i++) {
    const v = order[i];
    const z = depth[v];
    let j = i - 1;
    while (j >= 0 && depth[order[j]] < z) {
      order[j + 1] = order[j];
      j--;
      if (--budget < 0) {
        order[j + 1] = v;
        return false;
      }
    }
    order[j + 1] = v;
  }
  return true;
}

/** Draws every dot, back to front, into `out` (the canvas's RGBA bytes); sets `box` to the area touched. */
function splat(out: Uint8ClampedArray, W: number, H: number, covX: Float32Array, px: Float32Array, py: Float32Array, pz: Float32Array,
  pf: Float32Array, order: Uint32Array, faces: Uint8Array, side: Float32Array, red: Float32Array, green: Float32Array,
  blue: Float32Array, box: Int32Array) {
  let minX = W, minY = H, maxX = 0, maxY = 0;
  for (let k = 0; k < order.length; k++) {
    const i = order[k];
    const face = faces[i];
    const near = Math.min(1, Math.max(0, (6 - pz[i]) / 12));
    const light = face === 1 ? 0.6 + 0.4 * near : face === 0 ? 0.16 + 0.2 * near : 0.3 + 0.35 * near;
    const d = Math.max(1, side[i] * pf[i]);
    // An axis-aligned square with fractional edges, blended by coverage the
    // way fillRect antialiases it.
    const x0 = px[i] - d / 2, x1 = x0 + d, y0 = py[i] - d / 2, y1 = y0 + d;
    const ix0 = Math.max(0, Math.floor(x0)), ix1 = Math.min(W - 1, Math.ceil(x1) - 1);
    const iy0 = Math.max(0, Math.floor(y0)), iy1 = Math.min(H - 1, Math.ceil(y1) - 1);
    if (ix0 > ix1 || iy0 > iy1) continue;
    if (ix0 < minX) minX = ix0;
    if (iy0 < minY) minY = iy0;
    if (ix1 > maxX) maxX = ix1;
    if (iy1 > maxY) maxY = iy1;
    const r = red[i], g = green[i], b = blue[i];
    const cols = Math.min(covX.length, ix1 - ix0 + 1);
    for (let c = 0; c < cols; c++) covX[c] = light * (Math.min(x1, ix0 + c + 1) - Math.max(x0, ix0 + c));
    for (let y = iy0; y <= iy1; y++) {
      const covY = Math.min(y1, y + 1) - Math.max(y0, y);
      let k4 = (y * W + ix0) * 4;
      for (let c = 0; c < cols; c++, k4 += 4) {
        const a = covY * covX[c];
        const da = out[k4 + 3];
        if (da === 0) {
          out[k4] = r;
          out[k4 + 1] = g;
          out[k4 + 2] = b;
          out[k4 + 3] = a * 255 + 0.5;
        } else {
          // Source-over in straight alpha, as the canvas blends a fillRect.
          const below = (da / 255) * (1 - a);
          const inv = 1 / (a + below);
          out[k4] = (r * a + out[k4] * below) * inv;
          out[k4 + 1] = (g * a + out[k4 + 1] * below) * inv;
          out[k4 + 2] = (b * a + out[k4 + 2] * below) * inv;
          out[k4 + 3] = (a + below) * 255 + 0.5;
        }
      }
    }
  }
  box[0] = minX;
  box[1] = minY;
  box[2] = maxX;
  box[3] = maxY;
}

/** `paused` holds it still (say, while something covers it). */
export function ParticleR({ size = 320, interactive = true, paused = false, className }: { size?: number; interactive?: boolean; paused?: boolean; className?: string }) {
  const ref = useRef<HTMLCanvasElement>(null);
  const pause = useRef<(paused: boolean) => void>(() => {});
  const pausedNow = useRef(paused);
  pausedNow.current = paused;
  useEffect(() => pause.current(paused), [paused]);
  useEffect(() => {
    const canvas = ref.current!;
    // 1.5x is plenty for 1-2 px dots and keeps the canvas backing store small.
    const dpr = Math.min(1.5, window.devicePixelRatio || 1);
    canvas.width = size * dpr;
    canvas.height = size * dpr;
    const pts = sample();
    const accent = getComputedStyle(document.documentElement).getPropertyValue("--accent").trim() || "#bca0ff";
    const hex = accent.replace("#", "");
    const base = [parseInt(hex.slice(0, 2), 16), parseInt(hex.slice(2, 4), 16), parseInt(hex.slice(4, 6), 16)];
    const reduced = document.documentElement.dataset.motion === "reduced" || matchMedia("(prefers-reduced-motion: reduce)").matches;
    let yaw = -0.45, pitch = 0.14, tYaw = yaw, tPitch = pitch;
    let raf = 0;
    let visible = true;
    let held = pausedNow.current;
    const running = () => visible && !held && !reduced;
    // At most one frame queued, however often visibility flips. (A frame
    // already queued while stopped still draws once, then the loop ends.)
    const wake = () => {
      if (!running()) return;
      cancelAnimationFrame(raf);
      raf = requestAnimationFrame(draw);
    };
    const n = pts.length;
    const W = canvas.width, H = canvas.height;
    // Static per-dot data: colour (the accent, some dots lifted toward white) and size.
    const red = new Float32Array(n), green = new Float32Array(n), blue = new Float32Array(n), side = new Float32Array(n);
    const ox = new Float32Array(n), oy = new Float32Array(n), oz = new Float32Array(n), faces = new Uint8Array(n);
    for (let i = 0; i < n; i++) {
      [ox[i], oy[i], oz[i]] = pts[i];
      faces[i] = pts[i][3] === 1 ? 1 : pts[i][3] === 0 ? 0 : 2;
      const r1 = pts[i][4];
      const spark = r1 > 0.988 ? 0.8 : r1 * 0.22;
      red[i] = Math.round(base[0] + (242 - base[0]) * spark);
      green[i] = Math.round(base[1] + (239 - base[1]) * spark);
      blue[i] = Math.round(base[2] + (247 - base[2]) * spark);
      side[i] = size * dpr * 0.0072 * (pts[i][3] === 1 ? 1 : 0.8);
    }
    const px = new Float32Array(n), py = new Float32Array(n), pz = new Float32Array(n), pf = new Float32Array(n);
    const order = new Uint32Array(n).map((_, i) => i);
    let sorted = false;
    const cam = 46, scale = (size * dpr * 0.78) / 19, cx0 = size * dpr / 2, cy0 = size * dpr / 2;
    // Drawing 8,000 dots with fillRect, each with its own rgba() string, took
    // most of a CPU core while the R was on screen. The GPU draws them now;
    // without WebGL they are drawn straight into the canvas's pixels.
    const gpu = glDots(canvas, { x: ox, y: oy, z: oz, face: faces, red, green, blue, side }, scale);
    const g = gpu ? null : canvas.getContext("2d");
    const image = g?.createImageData(W, H);
    const out = image?.data;
    const out32 = out && new Uint32Array(out.buffer);
    const covX = new Float32Array(64);
    const box = new Int32Array([W, H, 0, 0]); // the last frame's painted area
    let last = 0;
    const draw = (time: number) => {
      // ~30 fps: the motion is slow, so this halves the work at no visible cost.
      if (time - last < 32 && last !== 0) {
        if (running()) raf = requestAnimationFrame(draw);
        return;
      }
      last = time;
      const idle = reduced ? 0 : Math.sin(time / 2600) * 0.22;
      yaw += (tYaw + idle - yaw) * 0.06;
      pitch += (tPitch - pitch) * 0.06;
      const cy = Math.cos(yaw), sy = Math.sin(yaw), cp = Math.cos(pitch), sp = Math.sin(pitch);
      if (gpu) {
        // Only the depth, for the draw order; the GPU projects.
        for (let i = 0; i < n; i++) pz[i] = oy[i] * sp + (oz[i] * cy - ox[i] * sy) * cp;
      } else for (let i = 0; i < n; i++) {
        const x = ox[i], y = oy[i], z = oz[i];
        const X = x * cy + z * sy;
        let Z = -x * sy + z * cy;
        const Y = y * cp - Z * sp;
        Z = y * sp + Z * cp;
        const f = cam / (cam + Z);
        px[i] = cx0 + X * f * scale;
        py[i] = cy0 + Y * f * scale;
        pz[i] = Z;
        pf[i] = f;
      }
      // Back to front. The view turns a little each frame, so last frame's
      // order is nearly right: an insertion sort fixes it in about one pass.
      sorted = sorted && insertionSort(order, pz, n * 8);
      if (!sorted) {
        order.sort((a, b) => pz[b] - pz[a]);
        sorted = true;
      }
      if (gpu) gpu.draw(cy, sy, cp, sp, order);
      else if (g && image && out && out32) {
        // The painted area: this frame's plus last frame's, so whatever the R
        // no longer covers is cleared.
        const [px0, py0, px1, py1] = box;
        for (let y = py0; y <= py1; y++) out32.fill(0, y * W + px0, y * W + px1 + 1);
        splat(out, W, H, covX, px, py, pz, pf, order, faces, side, red, green, blue, box);
        const bx0 = Math.min(px0, box[0]), by0 = Math.min(py0, box[1]);
        const bx1 = Math.max(px1, box[2]), by1 = Math.max(py1, box[3]);
        if (bx0 <= bx1 && by0 <= by1) g.putImageData(image, 0, 0, bx0, by0, bx1 - bx0 + 1, by1 - by0 + 1);
      }
      if (running()) raf = requestAnimationFrame(draw);
    };
    const onMove = (e: PointerEvent) => {
      if (!interactive) return;
      const r = canvas.getBoundingClientRect();
      const nx = (e.clientX - (r.left + r.width / 2)) / window.innerWidth;
      const ny = (e.clientY - (r.top + r.height / 2)) / window.innerHeight;
      tYaw = -0.45 + nx * 1.4;
      tPitch = 0.14 + ny * 0.7;
    };
    let onScreen = true;
    pause.current = (p) => {
      held = p;
      wake();
    };
    const io = new IntersectionObserver(([entry]) => {
      onScreen = entry.isIntersecting;
      visible = onScreen && document.visibilityState === "visible";
      wake();
    });
    io.observe(canvas);
    const onVis = () => {
      visible = onScreen && document.visibilityState === "visible";
      wake();
    };
    document.addEventListener("visibilitychange", onVis);
    window.addEventListener("pointermove", onMove);
    raf = requestAnimationFrame(draw);
    return () => {
      pause.current = () => {};
      held = true;
      cancelAnimationFrame(raf);
      gpu?.dispose();
      io.disconnect();
      document.removeEventListener("visibilitychange", onVis);
      window.removeEventListener("pointermove", onMove);
    };
  }, [size, interactive]);
  return <canvas ref={ref} className={className} style={{ width: size, height: size, display: "block" }} />;
}
