// The dot-matrix animations: one per thing Rove can do. Each is a function of
// (x, y) on the 7x7 grid, the clock t, the seconds since this animation
// started (st) and a progress value p (0..1), returning a brightness 0..1.
// SKILLS maps every Rove AI skill to an animation and a label; a skill that
// isn't listed yet still gets its own animation (picked from the library by
// its name) and a label made from its name, so new skills always animate.
export type Pattern = (x: number, y: number, t: number, st: number, p: number) => number;

const N = 7, C = 3, TAU = Math.PI * 2;
const hash = (a: number, b: number, c: number) => { const n = Math.sin(a * 127.1 + b * 311.7 + c * 74.7) * 43758.5453; return n - Math.floor(n); };
const clamp = (v: number) => (v < 0 ? 0 : v > 1 ? 1 : v);
const ring = (x: number, y: number) => Math.max(Math.abs(x - C), Math.abs(y - C));
const dist = (x: number, y: number) => Math.hypot(x - C, y - C);

/** A 7x7 picture from strings ("#" = on, "+" = dim), read in order for draw-on effects. */
function pic(rows: string[]): { on: Float32Array; order: Int16Array; count: number } {
  const on = new Float32Array(N * N), order = new Int16Array(N * N).fill(-1);
  let k = 0;
  for (let y = 0; y < N; y++) for (let x = 0; x < N; x++) {
    const c = rows[y]?.[x];
    if (c === "#" || c === "+") { on[y * N + x] = c === "#" ? 1 : 0.45; order[y * N + x] = k++; }
  }
  return { on, order, count: k };
}
type Pic = ReturnType<typeof pic>;
/** draw the picture on in order, then hold it with a soft shimmer sweeping across */
const drawn = (g: Pic, speed = 22): Pattern => (x, y, t, st) => {
  const i = y * N + x, o = g.order[i];
  if (o < 0) return 0;
  if (st * speed < o) return 0;
  const sweep = Math.max(0, 1 - Math.abs(((t * 1.4) % 2.2) * 6 - (x + y)) * 0.5);
  return g.on[i] * (0.72 + 0.28 * sweep);
};
/** the picture breathing */
const breathe = (g: Pic, rate = 2.2): Pattern => (x, y, t) => g.on[y * N + x] * (0.55 + 0.45 * (0.5 + 0.5 * Math.sin(t * rate)));
/** the picture with sparkles over it */
const sparkled = (g: Pic): Pattern => (x, y, t) => {
  const base = g.on[y * N + x] * 0.7;
  return Math.max(base, base > 0 && hash(x, y, Math.floor(t * 6)) > 0.86 ? 1 : 0);
};
/** frames shown in turn */
const frames = (list: Pic[], fps = 4): Pattern => (x, y, t) => list[Math.floor(t * fps) % list.length].on[y * N + x];

// ---------- pictures ----------
const CHECK = pic(["", "      #", "     # ", "#   #  ", " # #   ", "  #    ", ""]);
const CROSS = pic(["", " #   # ", "  # #  ", "   #   ", "  # #  ", " #   # ", ""]);
const PEOPLE = pic(["", " #   # ", "###+###", " #   # ", "### ###", "", ""]);
const LENS = pic([" ###   ", "#   #  ", "#   #  ", "#   #  ", " ###   ", "    #  ", "     # "]);
const PAGE = pic([" ####  ", " #  ## ", " #+++# ", " #   # ", " #+++# ", " #   # ", " ##### "]);
const SAVE = pic(["   #   ", "   #   ", " # # # ", "  ###  ", "   #   ", "#     #", "#######"]);
const UP = pic(["   #   ", "  ###  ", " # # # ", "   #   ", "   #   ", "#     #", "#######"]);
const TRASH = pic(["  ###  ", "#######", " #+#+# ", " #+#+# ", " #+#+# ", " #+#+# ", "  ###  "]);
const LOCK = pic(["  ###  ", " #   # ", " #   # ", "#######", "### ###", "### ###", "#######"]);
const UNLOCK = pic(["  ###  ", " #   # ", "     # ", "#######", "### ###", "### ###", "#######"]);
const KEY = pic(["", " ##    ", "#  ####", "#  # # ", " ##    ", "", ""]);
const SHIELD = pic(["#######", "#+++++#", "#+++++#", "#+++++#", " #+++# ", "  #+#  ", "   #   "]);
const EYE_OPEN = pic(["", "  ###  ", " #   # ", "#  #  #", " #   # ", "  ###  ", ""]);
const EYE_SHUT = pic(["", "", "", "#######", "", "", ""]);
const STAR = pic(["   #   ", "   #   ", "#######", " ##### ", "  ###  ", " ## ## ", " #   # "]);
const BELL = pic(["   #   ", "  ###  ", " ##### ", " ##### ", "#######", "", "   #   "]);
const CHAT = pic(["#######", "#     #", "# # # #", "#     #", "#######", " #     ", "#      "]);
const LINK = pic(["", "##   ##", "# # # #", "#  #  #", "# # # #", "##   ##", ""]);
const CAMERA = pic(["", " ##    ", "#######", "#  #  #", "# ### #", "#  #  #", "#######"]);
const PLUS = pic(["   #   ", "   #   ", "   #   ", "#######", "   #   ", "   #   ", "   #   "]);
const GEAR = pic(["   #   ", " ##### ", " #   # ", "##   ##", " #   # ", " ##### ", "   #   "]);
const FOLDER = pic(["", "###    ", "#######", "#     #", "#     #", "#######", ""]);
const PIN = pic([" ##### ", "#     #", "#  #  #", "#     #", " #   # ", "  # #  ", "   #   "]);
const FLAG = pic(["#####  ", "#  ####", "#     #", "#  ####", "####   ", "#      ", "#      "]);
const HOME = pic(["   #   ", "  # #  ", " #   # ", "#######", " #   # ", " # # # ", " ##### "]);
const NOTE1 = pic(["   ####", "   #  #", "   #  #", "   #  #", " ###  #", "#### ##", " ##  ##"]);
const BOLT = pic(["    ## ", "   ##  ", "  ##   ", " ######", "   ##  ", "  ##   ", " ##    "]);
const PERSON = pic(["  ###  ", "  ###  ", "   #   ", " ##### ", "   #   ", "  # #  ", " #   # "]);
const PERSON2 = pic(["  ###  ", "  ###  ", "#  #  #", " ##### ", "   #   ", "  # #  ", "  # #  "]);
const SERVER = pic(["#######", "# +   #", "#######", "# +   #", "#######", "# +   #", "#######"]);
const CODE = pic(["", " #   # ", "#  #  #", "   #   ", "#  #  #", " #   # ", ""]);

// ---------- the library ----------
export const PATTERNS: Record<string, Pattern> = {
  off: () => 0,
  // --- states ---
  idle(x, y, t) {
    const d = Math.abs(x - C) + Math.abs(y - C);
    if (d === 0) return 0.6 + 0.35 * Math.sin(t * 1.8);
    return d === 1 ? 0.14 + 0.12 * Math.sin(t * 1.8 - 1.2) : 0;
  },
  thinking(x, y, t) {
    const ax = Math.abs(x - C), ay = Math.abs(y - C), d = Math.max(ax, ay);
    const r = ((t * 3.5) % 5.2) - 0.6;
    return Math.max(0, 1 - Math.abs(d - r) * 1.25) * (ax === ay ? 1 : 0.8) * (1 - d * 0.05);
  },
  joined(x, y, t, st) {
    const o = CHECK.order[y * N + x];
    return o < 0 || st < o * 0.05 ? 0 : 0.86 + 0.14 * Math.sin(t * 2.4 - o * 0.5);
  },
  error(x, y, _t, st) {
    if (CROSS.order[y * N + x] < 0) return 0;
    return st < 0.35 ? (hash(x, y, Math.floor(st * 30)) > 0.4 ? 1 : 0.15) : 0.9;
  },
  // --- joining ---
  searching(x, y, t) {
    const dx = x - C, dy = y - C, r = Math.hypot(dx, dy);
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
  replicating: (() => {
    const fill = new Float32Array(N * N);
    for (let y = 0; y < N; y++) {
      const xs = [...Array(N).keys()].sort((a, b) => hash(a, y, 3) - hash(b, y, 3));
      xs.forEach((x, i) => (fill[y * N + x] = (N - 1 - y) * N + i));
    }
    return ((x, y, t, _st, p) => {
      const rank = fill[y * N + x], edge = p * N * N;
      if (rank < edge - 3) return 0.6 + 0.12 * Math.sin(t * 5 + rank);
      if (rank < edge) return 1;
      return hash(x, y, Math.floor(t * 10)) > 0.95 ? 0.5 : 0;
    }) as Pattern;
  })(),
  scripts(x, y, t) {
    const d = ((t * (5 + hash(x, 1, 7) * 5) + hash(x, 2, 9) * 10) % 11) - y;
    return d >= 0 && d < 4 ? Math.exp(-d * 0.75) : 0;
  },
  sandbox(x, y, t) {
    const d = Math.abs(x - C) + Math.abs(y - C);
    return d <= 3 ? Math.max(0, 0.18 + 0.5 * Math.sin(t * 1.6 - d * 0.9)) * (d === 3 ? 0.7 : 1) : 0;
  },
  // --- looking things up ---
  people: drawn(PEOPLE, 14),
  equalizer(x, y, t) {
    const h = 1 + Math.floor((0.5 + 0.5 * Math.sin(t * (3 + hash(x, 4, 1) * 4) + x * 1.7)) * 6);
    return 6 - y < h ? (6 - y === h - 1 ? 1 : 0.55) : 0;
  },
  magnify(x, y, t) {
    const cx = 3 + 1.6 * Math.cos(t * 2), cy = 3 + 1.2 * Math.sin(t * 2.6);
    const d = Math.hypot(x - cx, y - cy);
    const rim = Math.max(0, 1 - Math.abs(d - 1.6) * 1.6);
    return Math.max(rim, d < 1.1 ? 0.35 + 0.2 * hash(x, y, Math.floor(t * 5)) : 0.06);
  },
  rack(x, y, t) {
    if (y % 2 === 1) return 0;
    if (x === 0 || x === 6) return 0.25;
    return hash(x, y, Math.floor(t * 7)) > 0.6 ? 1 : 0.18;
  },
  console(x, y, t) {
    const line = y + Math.floor(t * 4);
    const len = 2 + Math.floor(hash(line, 3, 3) * 5);
    const shift = ((t * 4) % 1);
    return x < len ? (y === 6 ? 1 - shift * 0.4 : 0.35 + 0.25 * (y / 6)) : 0;
  },
  list(x, y, t, st) {
    if (y % 2 === 1) return 0;
    const row = y / 2, len = 3 + Math.floor(hash(row, 5, 5) * 4);
    const grow = clamp(st * 3 - row * 0.4) * len;
    return x === 0 ? 0.9 : x < grow + 1 && x > 1 ? 0.5 + 0.2 * Math.sin(t * 3 + row) : 0;
  },
  page(x, y, t, st) {
    const g = PAGE.on[y * N + x];
    if (g === 1) return 0.85;
    if (g > 0) return st * 12 > PAGE.order[y * N + x] ? 0.4 + 0.3 * Math.sin(t * 6 + x) : 0;
    return 0;
  },
  toggles(x, y, t) {
    if (y % 2 === 1) return 0;
    const row = y / 2, on = Math.sin(t * 1.7 + row * 1.9) > 0;
    const knob = on ? 5 : 1;
    if (Math.abs(x - knob) <= 0) return 1;
    return x >= 1 && x <= 5 ? (on ? 0.4 : 0.12) : 0;
  },
  globe(x, y, t) {
    const d = dist(x, y);
    if (d > 3.4) return 0;
    const meridian = Math.abs(Math.sin((x - C) / 3 * 1.4 + t * 2.2));
    return d > 2.6 ? 0.55 : y === C ? 0.4 : meridian < 0.25 ? 0.9 : 0.08;
  },
  eye: (() => {
    const open = breathe(EYE_OPEN, 1.5);
    return ((x, y, t, st, p) => ((t % 3.2) > 3.0 ? EYE_SHUT.on[y * N + x] * 0.8 : open(x, y, t, st, p))) as Pattern;
  })(),
  // --- doing things ---
  bolt(x, y, t, st) {
    const g = BOLT.on[y * N + x];
    const flash = Math.exp(-(st % 1.1) * 5);
    return g ? 0.45 + 0.55 * flash : hash(x, y, Math.floor(t * 12)) > 0.94 ? flash * 0.5 : 0;
  },
  exit(x, y, t) {
    const lane = hash(y, 8, 2), pos = ((t * (3 + lane * 3) + lane * 7) % 9) - 1;
    const d = pos - x;
    return d >= 0 && d < 3 ? (1 - d / 3) * (0.5 + 0.5 * (1 - x / 7)) : 0;
  },
  save(x, y, _t, st) {
    const g = SAVE.on[y * N + x];
    if (y >= 5) return g * 0.8;
    const drop = (st * 6) % 6;
    return g ? (Math.abs(y - drop) < 1.2 ? 1 : 0.3) : 0;
  },
  upload(x, y, _t, st) {
    const g = UP.on[y * N + x];
    if (y >= 5) return g * 0.8;
    const rise = 5 - ((st * 6) % 6);
    return g ? (Math.abs(y - rise) < 1.2 ? 1 : 0.3) : 0;
  },
  gear(x, y, t) {
    const d = dist(x, y), a = Math.atan2(y - C, x - C);
    if (d < 0.6) return 0.3;
    const teeth = 0.5 + 0.5 * Math.cos(a * 4 - t * 4);
    if (d > 1.4 && d < 2.6) return 0.55 + 0.4 * teeth;
    return d >= 2.6 && d < 3.5 && teeth > 0.75 ? 0.8 : 0;
  },
  implode(x, y, _t, st) {
    const r = 4.2 - ((st * 3.2) % 4.6);
    return Math.max(0, 1 - Math.abs(ring(x, y) - r) * 1.3) * (ring(x, y) === 0 ? 1.2 : 1);
  },
  explode(x, y, _t, st) {
    const r = (st * 3.2) % 4.6;
    return Math.max(0, 1 - Math.abs(ring(x, y) - r) * 1.3) * (1 - r / 5);
  },
  trash: drawn(TRASH, 30),
  minus(x, y, _t, st) {
    if (y !== C) return 0;
    const w = 3 - ((st * 1.5) % 3);
    return Math.abs(x - C) <= w ? 0.95 : 0;
  },
  plus: drawn(PLUS, 16),
  // --- motion ---
  heartbeat(x, y, t) {
    const pos = (t * 7) % 10;
    const shape = [3, 3, 1, 5, 2, 3, 3];
    if (y !== shape[x]) return 0;
    const d = pos - x;
    return d >= 0 && d < 4 ? 1 - d / 4 : 0.08;
  },
  wave(x, y, t) {
    const yy = 3 + 2.6 * Math.sin(x * 0.9 - t * 4);
    return Math.max(0, 1 - Math.abs(y - yy) * 0.9);
  },
  spiral(x, y, t) {
    const d = dist(x, y), a = Math.atan2(y - C, x - C);
    const v = Math.sin(a * 1 + d * 1.6 - t * 5);
    return d < 3.6 ? clamp(v * 1.2 - 0.2) : 0;
  },
  ripple(x, y, t) {
    const d = dist(x, y), r = (t * 3.2) % 5;
    return Math.max(0, 1 - Math.abs(d - r) * 1.2) * (1 - r / 5.5) + (d < 0.5 ? 0.5 : 0);
  },
  orbit(x, y, t) {
    if (x === C && y === C) return 0.9;
    const a = t * 3.4, ox = C + 2.6 * Math.cos(a), oy = C + 2.6 * Math.sin(a);
    const b = a + Math.PI, px = C + 1.4 * Math.cos(b * 1.5), py = C + 1.4 * Math.sin(b * 1.5);
    return Math.max(Math.max(0, 1 - Math.hypot(x - ox, y - oy) * 0.8), Math.max(0, 0.7 - Math.hypot(x - px, y - py) * 0.8), dist(x, y) > 2.2 && dist(x, y) < 3 ? 0.08 : 0);
  },
  helix(x, y, t) {
    const a = 3 + 2.4 * Math.sin(y * 0.95 + t * 3), b = 3 - 2.4 * Math.sin(y * 0.95 + t * 3);
    const front = Math.cos(y * 0.95 + t * 3) > 0;
    return Math.max(Math.max(0, 1 - Math.abs(x - a)) * (front ? 1 : 0.4), Math.max(0, 1 - Math.abs(x - b)) * (front ? 0.4 : 1));
  },
  snake(x, y, t) {
    const idx = y % 2 === 0 ? y * N + x : y * N + (N - 1 - x);
    const head = (t * 14) % (N * N);
    const d = head - idx;
    return d >= 0 && d < 7 ? 1 - d / 7 : 0;
  },
  sparkle(x, y, t) {
    const ph = hash(x, y, 1) * 6, sp = 2 + hash(x, y, 2) * 3;
    return Math.max(0, Math.sin(t * sp + ph)) ** 6;
  },
  typing(x, y, t, st) {
    const chars = Math.floor(st * 9);
    const row = Math.floor(chars / 6) % 3, col = chars % 6;
    const ry = 1 + row * 2;
    if (y % 2 === 0) return 0;
    const r = (y - 1) / 2;
    if (r < row) return hash(x, r, 4) > 0.25 && x < 6 ? 0.5 : 0;
    if (r === row) { if (x === col) return (t * 2) % 1 < 0.6 ? 1 : 0; return x < col && hash(x, r, 4) > 0.25 ? 0.5 : 0; }
    return ry > 99 ? 1 : 0;
  },
  hourglass(x, y, _t, st) {
    const shape = Math.abs(x - C) <= Math.abs(y - C) || y === C && x === C;
    if (!shape) return 0;
    if (y === 0 || y === 6) return 0.7;
    const p = (st / 3) % 1;
    if (y < C) return y >= 1 + p * 2.5 ? 0.85 : 0.1;
    if (y > C) return 6 - y <= p * 3 ? 0.85 : 0.1;
    return (st * 8) % 1 < 0.5 ? 1 : 0.3;
  },
  refresh(x, y, t) {
    const d = dist(x, y);
    if (d < 1.8 || d > 3.3) return 0;
    const a = ((Math.atan2(y - C, x - C) - t * 4) % TAU + TAU) % TAU;
    return a < 4.6 ? 0.25 + 0.75 * (a / 4.6) : 0;
  },
  clock(x, y, t) {
    const d = dist(x, y);
    if (d > 2.6 && d < 3.5) return 0.4;
    const a = t * 2.2, hx = C + Math.cos(a) * 2.2, hy = C + Math.sin(a) * 2.2;
    const along = ((x - C) * (hx - C) + (y - C) * (hy - C)) / 4.84;
    const off = Math.abs((x - C) * (hy - C) - (y - C) * (hx - C)) / 2.2;
    return along >= -0.1 && along <= 1.05 && off < 0.6 ? 1 : x === C && y === C ? 1 : 0;
  },
  pulse(x, y, t) {
    const d = dist(x, y), s = 0.5 + 0.5 * Math.sin(t * 4);
    return clamp(1.2 - d / (0.8 + s * 2.6));
  },
  glitch(x, y, t) {
    const band = Math.floor(t * 9) % 7;
    return y === band ? (hash(x, y, Math.floor(t * 30)) > 0.3 ? 1 : 0) : hash(x, y, Math.floor(t * 8)) > 0.82 ? 0.6 : 0.04;
  },
  swap(x, y, t) {
    const k = (Math.sin(t * 2.6) + 1) / 2;
    const ax = 1 + k * 4, bx = 5 - k * 4;
    return Math.max(Math.max(0, 1 - Math.hypot(x - ax, y - 2) * 0.9), Math.max(0, 1 - Math.hypot(x - bx, y - 4) * 0.9));
  },
  target(x, y, t) {
    const d = dist(x, y), s = 2.8 - ((t * 1.5) % 1) * 0.8;
    if (Math.abs(d - s) < 0.5) return 0.8;
    if ((x === C || y === C) && d > 0.8 && d < 3.5) return 0.45;
    return x === C && y === C ? 0.5 + 0.5 * Math.sin(t * 8) : 0;
  },
  chat(x, y, t) {
    const g = CHAT.on[y * N + x];
    if (y === 2 && (x === 2 || x === 4 || x === 3 || x === 1 || x === 5)) {
      const dot = (x - 1) / 2;
      return Number.isInteger(dot) ? (Math.floor(t * 3) % 3 === dot ? 1 : 0.25) : 0;
    }
    return g * 0.7;
  },
  bounce(x, y, t) {
    const ph = (t * 2.2) % 1, h = 4 * ph * (1 - ph);
    const by = 5 - h * 5, bx = C;
    if (y === 6) return 0.3 + (h < 0.15 ? 0.5 : 0);
    return Math.max(0, 1 - Math.hypot(x - bx, y - by) * 0.85);
  },
  walk: frames([PERSON, PERSON2], 3),
  fire(x, y, t) {
    const h = 3 + 2.5 * hash(x, Math.floor(t * 8), 6) - Math.abs(x - C) * 0.6;
    const fromBottom = 6 - y;
    return fromBottom < h ? clamp(1 - fromBottom / (h + 0.5)) + 0.15 : 0;
  },
  rain(x, y, t) {
    const sp = 6 + hash(x, 0, 1) * 6, ph = hash(x, 0, 2) * 7;
    const d = ((t * sp + ph) % 9) - y;
    return d >= 0 && d < 2 ? 1 - d / 2 : 0;
  },
  checker(x, y, t) {
    const k = Math.floor(t * 2.5) % 2;
    return (x + y + k) % 2 === 0 ? 0.75 : 0.06;
  },
  progress(x, y, t, _st, p) {
    if (y < 2 || y > 4) return 0;
    if (x === 0 || x === 6 || y === 2 || y === 4) return 0.35;
    const fill = p > 0 ? p * 5 : ((t * 2) % 6);
    return x - 1 < fill ? 1 : 0.06;
  },
  diamond(x, y, t) {
    const d = Math.abs(x - C) + Math.abs(y - C);
    const r = (t * 4) % 4;
    return Math.max(0, 1 - Math.abs(d - r) * 1.4);
  },
  scan(x, _y, t) {
    const pos = 3 + 3.4 * Math.sin(t * 2.4);
    return Math.max(0, 1 - Math.abs(x - pos) * 0.8) * 0.9 + 0.05;
  },
  // --- icons ---
  lens: breathe(LENS, 3),
  lock: drawn(LOCK, 26),
  unlock: drawn(UNLOCK, 26),
  key: sparkled(KEY),
  shield: breathe(SHIELD, 2.6),
  star: sparkled(STAR),
  bell(x, y, t) { const sh = Math.round(Math.sin(t * 12) * (Math.sin(t * 1.3) > 0 ? 1 : 0)); const sx = y < 5 ? x - sh : x; return sx >= 0 && sx < N ? BELL.on[y * N + sx] : 0; },
  link: drawn(LINK, 20),
  camera(x, y, _t, st) { const flash = Math.exp(-(st % 1.6) * 6); return Math.max(CAMERA.on[y * N + x] * 0.75, flash * (x > 0 && y > 1 ? 0.8 : 0)); },
  folder: drawn(FOLDER, 22),
  pin(x, y, t) { const b = Math.round(Math.abs(Math.sin(t * 3)) * 1); const sy = y + b; return sy < N ? PIN.on[sy * N + x] : 0; },
  flag(x, y, t) { const w = x > 0 && Math.sin(t * 5 - x * 1.2) > 0.4 ? 0.6 : 1; return FLAG.on[y * N + x] * w; },
  home: drawn(HOME, 18),
  music(x, y, t) { const b = Math.round(Math.sin(t * 5) * 0.6 + 0.4); const sy = y - b; return sy >= 0 && sy < N ? NOTE1.on[sy * N + x] : 0; },
  person: breathe(PERSON, 2),
  server: (x, y, t) => SERVER.on[y * N + x] === 1 ? 0.7 : SERVER.on[y * N + x] > 0 ? (hash(x, y, Math.floor(t * 5)) > 0.4 ? 1 : 0.2) : 0,
  code: drawn(CODE, 16),
  gearsmall: breathe(GEAR, 3),
};

export const ANIMATIONS = Object.keys(PATTERNS);
const LIBRARY = ANIMATIONS.filter((n) => !["off", "loading", "idle", "thinking", "joined", "error", "replicating", "sandbox"].includes(n));

/** Every skill: its animation and the label shown while it runs. */
export const SKILLS: Record<string, { anim: string; label: string }> = {
  // accounts
  list_accounts: { anim: "people", label: "Checking accounts" },
  check_accounts: { anim: "shield", label: "Checking sign-ins" },
  update_account: { anim: "gearsmall", label: "Updating account" },
  remove_accounts: { anim: "minus", label: "Removing accounts" },
  // clients
  list_clients: { anim: "equalizer", label: "Checking clients" },
  wait_for_client: { anim: "connecting", label: "Waiting to join" },
  read_logs: { anim: "console", label: "Reading output" },
  client_history: { anim: "heartbeat", label: "Reading memory" },
  leave_clients: { anim: "exit", label: "Leaving" },
  rejoin: { anim: "refresh", label: "Rejoining" },
  clear_ended: { anim: "explode", label: "Clearing ended" },
  cancel_launch: { anim: "glitch", label: "Cancelling launch" },
  launch_sandbox: { anim: "sandbox", label: "Opening sandbox" },
  leave_all: { anim: "implode", label: "Leaving everything" },
  // games
  search_games: { anim: "searching", label: "Searching games" },
  game_details: { anim: "magnify", label: "Looking it up" },
  list_favorites: { anim: "sparkle", label: "Checking favorites" },
  list_recents: { anim: "clock", label: "Checking recents" },
  favorite_game: { anim: "star", label: "Saving favorite" },
  find_player: { anim: "lens", label: "Finding player" },
  // play
  join_game: { anim: "locating", label: "Joining" },
  list_servers: { anim: "rack", label: "Finding servers" },
  join_server: { anim: "target", label: "Joining server" },
  server_hop: { anim: "orbit", label: "Hopping servers" },
  list_friends: { anim: "people", label: "Checking friends" },
  join_friend: { anim: "person", label: "Joining friend" },
  // private servers
  private_server_info: { anim: "lock", label: "Checking private servers" },
  create_private_server: { anim: "key", label: "Creating private server" },
  join_private_server: { anim: "unlock", label: "Joining private server" },
  // scripts
  run_script: { anim: "bolt", label: "Running script" },
  run_saved_script: { anim: "scripts", label: "Running saved script" },
  run_in_sandbox: { anim: "code", label: "Testing in sandbox" },
  test_script: { anim: "checker", label: "Testing script" },
  list_scripts: { anim: "list", label: "Listing scripts" },
  read_script: { anim: "page", label: "Reading script" },
  save_script: { anim: "save", label: "Saving script" },
  rename_script: { anim: "typing", label: "Renaming script" },
  set_autoexec: { anim: "spiral", label: "Setting autoexec" },
  delete_script: { anim: "trash", label: "Deleting script" },
  // looking inside a game
  find_instances: { anim: "magnify", label: "Searching the game" },
  get_tree: { anim: "list", label: "Mapping the game" },
  get_properties: { anim: "eye", label: "Inspecting" },
  list_remotes: { anim: "rack", label: "Listing remotes" },
  list_scripts_in_game: { anim: "scripts", label: "Finding scripts" },
  decompile: { anim: "code", label: "Decompiling" },
  // memory
  remember: { anim: "pin", label: "Remembering" },
  learn: { anim: "pin", label: "Learning" },
  forget: { anim: "minus", label: "Forgetting" },
  // files
  list_files: { anim: "folder", label: "Listing files" },
  read_file: { anim: "page", label: "Reading file" },
  write_file: { anim: "save", label: "Writing file" },
  make_folder: { anim: "plus", label: "Making folder" },
  rename_file: { anim: "snake", label: "Renaming file" },
  delete_file: { anim: "trash", label: "Deleting file" },
  // a client's screen
  read_gui: { anim: "scan", label: "Reading the screen" },
  click_gui: { anim: "ripple", label: "Pressing button" },
  type_gui: { anim: "typing", label: "Typing" },
  // settings and the app
  get_settings: { anim: "toggles", label: "Checking settings" },
  change_settings: { anim: "gear", label: "Changing settings" },
  open_page: { anim: "swap", label: "Opening page" },
  app_info: { anim: "pulse", label: "Checking Rove" },
  wait: { anim: "hourglass", label: "Waiting" },
  // reports
  report_bug: { anim: "flag", label: "Reporting a bug" },
  my_reports: { anim: "bell", label: "Checking reports" },
  // the network (per client)
  packet_log: { anim: "rain", label: "Capturing packets" },
  spy_remotes: { anim: "eye", label: "Watching remotes" },
  packet_stats: { anim: "equalizer", label: "Reading traffic" },
  freeze_character: { anim: "lock", label: "Freezing character" },
  block_traffic: { anim: "shield", label: "Blocking traffic" },
  unblock_traffic: { anim: "unlock", label: "Unblocking traffic" },
  fire_remote: { anim: "fire", label: "Firing remote" },
  // skills on the way: their animations are ready
  teleport: { anim: "swap", label: "Teleporting" },
  follow_player: { anim: "target", label: "Following" },
  send_chat: { anim: "chat", label: "Chatting" },
  read_chat: { anim: "chat", label: "Reading chat" },
  jump: { anim: "bounce", label: "Jumping" },
  walk_to: { anim: "walk", label: "Walking" },
  sit: { anim: "pin", label: "Sitting down" },
  stand: { anim: "bounce", label: "Standing up" },
  touch: { anim: "ripple", label: "Touching" },
  screenshot: { anim: "camera", label: "Snapshot" },
  save_instance: { anim: "folder", label: "Saving the game" },
  watch_client: { anim: "eye", label: "Watching" },
  ping: { anim: "ripple", label: "Pinging" },
  upload_file: { anim: "upload", label: "Uploading" },
  sunc_test: { anim: "checker", label: "Testing" },
  benchmark: { anim: "clock", label: "Benchmarking" },
  notify: { anim: "bell", label: "Notifying" },
  share_link: { anim: "link", label: "Sharing" },
  set_waypoint: { anim: "pin", label: "Marking spot" },
  claim: { anim: "flag", label: "Claiming" },
  go_home: { anim: "home", label: "Going home" },
  play_music: { anim: "music", label: "Playing" },
  build: { anim: "diamond", label: "Building" },
  explore: { anim: "globe", label: "Exploring" },
  stress_test: { anim: "fire", label: "Stress testing" },
  generate_script: { anim: "typing", label: "Writing Luau" },
};

/** The animation and label for any skill, listed or not. */
export function skillAnim(name: string): { anim: string; label: string } {
  const known = SKILLS[name];
  if (known && PATTERNS[known.anim]) return known;
  let h = 0;
  for (const c of name) h = (h * 31 + c.charCodeAt(0)) >>> 0;
  const words = name.replace(/[_-]+/g, " ").trim();
  return { anim: LIBRARY[h % LIBRARY.length], label: words ? words[0].toUpperCase() + words.slice(1) : "Working" };
}

PATTERNS.loading = PATTERNS.diamond;
ANIMATIONS.push("loading");
