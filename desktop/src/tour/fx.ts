// The finale's light show, drawn on the page's own dot grid (16 px, like the
// charcoal background): the LEDs near the centre are drawn in while the
// guide charges, a ring of light closes on the centre, and on the hit a wave
// rolls out across the whole screen and leaves a few dots twinkling.
const PITCH = 16;

type Point = { x: number; y: number };

export class DotField {
  private canvas: HTMLCanvasElement;
  private ctx: CanvasRenderingContext2D;
  private frameId = 0;
  private w = 0;
  private h = 0;
  private rgb: [number, number, number] = [255, 157, 46];
  private charge: { at: Point; from: number; until: number } | null = null;
  private close: { at: Point; start: number; dur: number; onImpact: () => void } | null = null;
  private waves: { at: Point; start: number }[] = [];
  private twinkle = 0;

  constructor(canvas: HTMLCanvasElement) {
    this.canvas = canvas;
    this.ctx = canvas.getContext("2d")!;
    const accent = getComputedStyle(document.documentElement).getPropertyValue("--accent").trim();
    const m = /^#?([0-9a-f]{2})([0-9a-f]{2})([0-9a-f]{2})$/i.exec(accent);
    if (m) this.rgb = [parseInt(m[1], 16), parseInt(m[2], 16), parseInt(m[3], 16)];
    this.resize();
    window.addEventListener("resize", this.resize);
    this.frameId = requestAnimationFrame(this.frame);
  }

  destroy() {
    cancelAnimationFrame(this.frameId);
    window.removeEventListener("resize", this.resize);
  }

  private resize = () => {
    const dpr = Math.min(2, window.devicePixelRatio || 1);
    this.w = window.innerWidth;
    this.h = window.innerHeight;
    this.canvas.width = Math.round(this.w * dpr);
    this.canvas.height = Math.round(this.h * dpr);
    this.ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  };

  /** Light gathers towards `at` for `ms`. */
  startCharge(at: Point, ms: number) {
    const now = performance.now();
    this.charge = { at, from: now, until: now + ms };
  }

  /** A ring of light closes on `at`; then the hit. */
  fire(at: Point, ms: number, onImpact: () => void) {
    this.charge = null;
    this.close = { at, start: performance.now(), dur: ms, onImpact };
  }

  /** After the hit: a few LEDs keep twinkling. */
  ambient() {
    this.twinkle = performance.now();
  }

  private frame = (now: number) => {
    const { ctx, w, h } = this;
    ctx.clearRect(0, 0, w, h);
    const reach = Math.hypot(w, h) / 2 + 60;
    const [r, g, b] = this.rgb;

    let closeR = -1;
    let closeAt: Point | null = null;
    if (this.close) {
      const t = Math.min(1, (now - this.close.start) / this.close.dur);
      closeAt = this.close.at;
      closeR = (1 - t * t) * reach * 0.62;
      if (t >= 1) {
        const done = this.close.onImpact;
        this.waves.push({ at: this.close.at, start: now });
        this.close = null;
        done();
      }
    }
    this.waves = this.waves.filter((wv) => now - wv.start < 2600);

    const cols = Math.ceil(w / PITCH) + 1;
    const rows = Math.ceil(h / PITCH) + 1;
    for (let j = 0; j < rows; j++) {
      for (let i = 0; i < cols; i++) {
        const x = i * PITCH + 1;
        const y = j * PITCH + 1;
        let v = 0;
        if (this.charge) {
          const { at, from, until } = this.charge;
          const p = Math.min(1, (now - from) / (until - from));
          const d = Math.hypot(x - at.x, y - at.y);
          // a soft disc that grows and pulses, plus rings drifting inwards
          v += Math.max(0, 1 - d / (40 + p * 150)) * (0.35 + 0.45 * p);
          // rings travelling inwards (the phase moves towards the centre)
          const wave = 0.5 + 0.5 * Math.cos((d / 70 + now / 260) * Math.PI * 2);
          v += wave ** 6 * 0.5 * p * Math.max(0, 1 - d / 380);
        }
        if (closeAt) {
          const d = Math.hypot(x - closeAt.x, y - closeAt.y);
          v += Math.exp(-((d - closeR) ** 2) / 900) * 0.95 + Math.max(0, 1 - d / 120) * 0.5;
        }
        for (const wv of this.waves) {
          const k = (now - wv.start) / 2600;
          const d = Math.hypot(x - wv.at.x, y - wv.at.y);
          const front = k * reach * 1.25;
          v += Math.exp(-((d - front) ** 2) / (1400 + k * 5000)) * (1 - k) * 1.05;
          v += Math.max(0, 1 - d / 160) * Math.max(0, 1 - k * 2.2) * 0.8;
        }
        if (this.twinkle) {
          const seed = Math.sin(i * 127.1 + j * 311.7) * 43758.5453;
          const n = seed - Math.floor(seed);
          if (n > 0.93) v += Math.max(0, Math.sin(now / 700 + n * 40)) * 0.32 * Math.min(1, (now - this.twinkle) / 1200);
        }
        if (v < 0.04) continue;
        v = Math.min(1, v);
        const s = 1.6 + v * 2.2;
        if (v > 0.45) {
          ctx.fillStyle = `rgba(${r},${g},${b},${(v - 0.45) * 0.35})`;
          ctx.fillRect(x - s * 1.6, y - s * 1.6, s * 3.2, s * 3.2);
        }
        // hot LEDs run from the accent towards white
        const hot = Math.max(0, v - 0.7) / 0.3;
        ctx.fillStyle = `rgba(${Math.round(r + (255 - r) * hot * 0.7)},${Math.round(g + (243 - g) * hot * 0.7)},${Math.round(b + (226 - b) * hot * 0.7)},${0.25 + v * 0.75})`;
        ctx.fillRect(x - s / 2, y - s / 2, s, s);
      }
    }
    this.frameId = requestAnimationFrame(this.frame);
  };
}
