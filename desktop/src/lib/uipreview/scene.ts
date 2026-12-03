// Draws a client's GUI frame as DOM nodes and turns clicks, typing and wheel
// input into ui_gui actions. Port of the GUI half of ui/workspace.js (plus
// gui-clip.js and gui-scroll.js) so the app draws exactly what the `rove`
// CLI's local session draws. Coordinates are the client's screen pixels; the
// caller scales the root element to fit its stage.
import { FontCache, type FontReply } from "./fonts";
import { applyImage, clearImage, type ImageState } from "./image";
import { applyText, clearMeasurer, disposeMeasurer, editorOffset, isText, removeText, type TextEntry } from "./text";
import type { Color3, Gradient, GuiAction, GuiNode, RenderFrame, Stroke, TextEditor, TextFocus } from "./types";

const SVG = "http://www.w3.org/2000/svg";
const finite = (x: unknown, fallback = 0) => (typeof x === "number" && Number.isFinite(x) ? x : fallback);
const rgb = (value: Color3 | { $color3: number[] } | undefined | null, alpha = 1) => {
  const c = value?.$color3;
  return Array.isArray(c) && c.length === 3
    ? `rgba(${c.map((x) => Math.round(Math.max(0, Math.min(1, Number(x) || 0)) * 255)).join(",")},${alpha})`
    : "transparent";
};
function svgElement(tag: string, attributes: Record<string, unknown> = {}) {
  const element = document.createElementNS(SVG, tag);
  for (const [name, value] of Object.entries(attributes)) element.setAttribute(name, String(value));
  return element as SVGElement;
}

interface Entry extends TextEntry {
  element: HTMLElement;
  image: ImageState | null;
  frame?: GuiNode;
  font?: GuiNode["fontFace"];
  textFrame?: GuiNode | null;
  gradientFill?: SVGElement | null;
  gradientSignature?: string | null;
  textGradient?: SVGElement | null;
  textGradientSignature?: string | null;
  borders?: SVGElement | null;
  borderSignature?: string | null;
  focusRevision?: number;
  editorRevision?: number;
  editorSource?: string;
  lastSelection?: { editorRevision: number; cursor: number; anchor: number } | null;
  pendingEdit?: Record<string, unknown> | null;
}

interface FocusState {
  revision: number;
  pending: number;
  tail: Promise<void>;
  mirroring: boolean;
  selection?: boolean;
}
const freshTextFocus = (): FocusState => ({ revision: -1, pending: 0, tail: Promise.resolve(), mirroring: false });

export interface AssetReply {
  ok?: boolean;
  mime?: string;
  data?: string;
  weight?: number;
  style?: number;
  /** Alternative names some bridges use. */
  content_type?: string;
  base64?: string;
}

export interface SceneOptions {
  root: HTMLElement;
  /** Sends one ui_gui action; resolves to its result (with textFocus for text actions). */
  send: (action: GuiAction) => Promise<Record<string, unknown> | null | undefined>;
  /** One ui_asset request. */
  asset: (request: Record<string, unknown>) => Promise<AssetReply>;
  /** Client-screen position of a pointer event (undoes the stage scale). */
  toLocal: (clientX: number, clientY: number) => [number, number];
  onError: (message: string) => void;
  /** Called with every action that was sent, for the status line and tests. */
  onAction?: (action: GuiAction) => void;
  enabled: () => boolean;
}

function errorMessage(e: unknown) {
  if (typeof e === "string") return e;
  if (e && typeof e === "object" && "message" in e) return String((e as { message: unknown }).message);
  return "The client didn't accept that";
}

export function normalizeAsset(reply: AssetReply | null | undefined): { mime: string; data: string; weight?: number; style?: number } | null {
  if (!reply || reply.ok === false) return null;
  const mime = reply.mime ?? reply.content_type;
  const data = reply.data ?? reply.base64;
  if (typeof mime !== "string" || typeof data !== "string") return null;
  return { mime, data, weight: reply.weight, style: reply.style };
}

export class GuiScene {
  private nodes = new Map<string, Entry>();
  private fonts: FontCache;
  private fontGeneration = 0;
  private textFocus = freshTextFocus();
  private textEncoder?: TextEncoder;
  private textBuffer?: Uint8Array;
  private nextGradient = 0;
  private images = new Map<string, Promise<string | null>>();
  private imageUrls = new Set<string>();
  private pointer: { id: string; target: string; pointerId: number } | null = null;
  private actionTail: Promise<unknown> = Promise.resolve();
  private wheelQueue: GuiAction[] = [];
  private wheelBusy = false;
  private generation = 0;
  private disposed = false;
  private assetActive = 0;
  private assetWaiting: (() => void)[] = [];

  constructor(private o: SceneOptions) {
    this.fonts = new FontCache(
      async (family, weight, style) => {
        const reply = normalizeAsset(await this.limitedAsset({ kind: "font", reference: family, weight, style }));
        return (reply ?? { ok: false }) as FontReply;
      },
      () => {
        ++this.fontGeneration;
        for (const entry of this.nodes.values()) {
          this.fonts.apply(entry.element, entry.font);
          if (entry.textFrame) applyText(entry, entry.textFrame, this.fonts, this.fontGeneration);
        }
      },
    );
    o.root.addEventListener("wheel", this.onWheel, { passive: false });
    window.addEventListener("pointerup", this.onPointerUp);
    window.addEventListener("pointercancel", this.onPointerUp);
  }

  get size() {
    return this.nodes.size;
  }

  // ---------- assets ----------

  /** At most four asset fetches at once (the worker's own limit). */
  private async limitedAsset(request: Record<string, unknown>) {
    if (this.assetActive >= 4) await new Promise<void>((resolve) => this.assetWaiting.push(resolve));
    this.assetActive++;
    try {
      return await this.o.asset(request);
    } finally {
      this.assetActive--;
      this.assetWaiting.shift()?.();
    }
  }

  /** Image reference -> blob: URL, fetched once per reference and kept while the scene lives. */
  private resolveImage = (reference: string): Promise<string | null> => {
    let pending = this.images.get(reference);
    if (!pending) {
      const generation = this.generation;
      pending = this.limitedAsset({ kind: "image", reference }).then(
        (reply) => {
          const asset = normalizeAsset(reply);
          if (!asset || !asset.mime.startsWith("image/") || this.disposed) return null;
          const bytes = Uint8Array.from(atob(asset.data), (c) => c.charCodeAt(0));
          const url = URL.createObjectURL(new Blob([bytes], { type: asset.mime }));
          this.imageUrls.add(url);
          return url;
        },
        () => {
          // Failed: forget it after a while so a later frame can try again.
          window.setTimeout(() => {
            if (this.generation === generation) this.images.delete(reference);
          }, 15000);
          return null;
        },
      );
      this.images.set(reference, pending);
    }
    return pending;
  };

  // ---------- actions ----------

  /** Ordered: pointer down/up and clicks must reach the client in the order they happened. */
  private queueAction(action: GuiAction): Promise<boolean> {
    const run = this.actionTail.then(async () => {
      if (this.disposed) return false;
      try {
        this.o.onAction?.(action);
        await this.o.send(action);
        return true;
      } catch (e) {
        this.o.onError(errorMessage(e));
        return false;
      }
    });
    this.actionTail = run;
    return run;
  }

  private sendLoaded = async () => true; // the worker has no image_loaded handler; never send it

  private onPointerDown(entry: Entry, event: PointerEvent) {
    const target = entry.element.dataset.pointerTarget;
    if (!target || event.button !== 0 || this.pointer || !this.o.enabled()) return;
    this.pointer = { id: entry.frame?.id ?? "", target, pointerId: event.pointerId };
    // Capture so the release reaches us even off the button; a TextBox keeps the
    // browser's own caret and selection dragging instead.
    if (entry.element.tagName !== "TEXTAREA") {
      try { entry.element.setPointerCapture(event.pointerId); } catch { /* element detached */ }
    }
    void this.queueAction({ id: target, kind: "pointer_down" });
  }

  private onPointerUp = (event: PointerEvent) => {
    const pointer = this.pointer;
    if (!pointer || pointer.pointerId !== event.pointerId) return;
    this.pointer = null;
    void this.queueAction({ id: pointer.target, kind: "pointer_up" });
  };

  /** Release a held pointer (tab hidden, client switched) so the client's button isn't stuck down. */
  releasePointer() {
    const pointer = this.pointer;
    this.pointer = null;
    if (pointer) void this.queueAction({ id: pointer.target, kind: "pointer_up" });
  }

  // ---------- wheel (gui-scroll.js) ----------

  private onWheel = (event: WheelEvent) => {
    if (this.disposed || !this.o.enabled()) return;
    let element = event.target as HTMLElement | null;
    let frame: GuiNode | undefined;
    while (element && element !== this.o.root) {
      const id = element.dataset?.instance;
      frame = id ? this.nodes.get(id)?.frame : undefined;
      if (frame) break;
      element = element.parentElement;
    }
    if (!frame?.id || (!frame.scrollTarget && !frame.wheelTarget)) return;
    const delta = wheelDelta(event, frame.scrollViewport || [frame.box[2], frame.box[3]]);
    if (!delta) return;
    const position = this.o.toLocal(event.clientX, event.clientY);
    if (position.some((v) => !Number.isFinite(v) || Math.abs(v) > 32768)) return;
    const steps = -Math.sign(event.deltaY);
    event.preventDefault();
    event.stopPropagation();
    const tail = this.wheelQueue[this.wheelQueue.length - 1] as (GuiAction & { delta: number[]; position: number[]; steps: number }) | undefined;
    // Same-direction bursts coalesce; reversals stay separate so an edge hit can't eat movement.
    if (tail && tail.id === frame.id && tail.steps * steps >= 0 && tail.delta.every((v, i) => v * delta[i] >= 0) &&
      tail.position.every((v, i) => v === position[i]) && Math.abs(tail.steps + steps) <= 128) {
      tail.delta = tail.delta.map((v, i) => limit(v + delta[i]));
      tail.steps += steps;
    } else if (this.wheelQueue.length < 32) {
      this.wheelQueue.push({ id: frame.id, kind: "wheel", delta, position: position.map((v) => Math.round(v * 100) / 100), steps });
    }
    void this.flushWheel();
  };

  private async flushWheel() {
    if (this.wheelBusy || this.disposed || !this.wheelQueue.length) return;
    this.wheelBusy = true;
    const epoch = this.generation;
    const action = this.wheelQueue.shift()!;
    try {
      this.o.onAction?.(action);
      await this.o.send(action);
    } catch (e) {
      if (epoch === this.generation) {
        this.wheelQueue = [];
        this.o.onError(errorMessage(e));
      }
    } finally {
      this.wheelBusy = false;
      if (!this.disposed) void this.flushWheel();
    }
  }

  // ---------- TextBox (workspace.js queueTextAction / bindTextBox) ----------

  private queueTextAction(entry: Entry, action: Record<string, unknown>) {
    const state = this.textFocus;
    state.pending++;
    state.tail = state.tail
      .then(async () => {
        if (state !== this.textFocus) return;
        const data = { ...action, id: entry.element.dataset.instance! } as GuiAction;
        if (entry.pendingEdit === action) entry.pendingEdit = null;
        if (data.kind !== "text_focus") {
          if (entry.focusRevision === undefined) return;
          data.revision = entry.focusRevision;
        } else entry.focusRevision = undefined;
        this.o.onAction?.(data);
        const result = await this.o.send(data);
        const focus = (result?.textFocus ?? (result?.data as { textFocus?: TextFocus } | undefined)?.textFocus) as TextFocus | undefined;
        if (state !== this.textFocus || !focus) return;
        state.revision = Math.max(state.revision, focus.revision);
        if (data.kind === "text_focus" && focus.id === data.id) entry.focusRevision = focus.revision;
      })
      .catch((e) => {
        if (state === this.textFocus) this.o.onError(errorMessage(e));
      })
      .finally(() => {
        state.pending--;
      });
  }

  private queueEditorChange(entry: Entry, changes: Record<string, unknown>) {
    if (entry.pendingEdit) Object.assign(entry.pendingEdit, changes);
    else {
      entry.pendingEdit = { kind: "text_select", ...changes };
      this.queueTextAction(entry, entry.pendingEdit);
    }
  }

  private readTextSelection(entry: Entry) {
    if (entry.editorRevision === undefined) return {};
    const e = entry.element as HTMLTextAreaElement, backward = e.selectionDirection === "backward";
    const source = entry.editorSource ?? "";
    const start = editorOffset(source, e.selectionStart, true) + 1;
    const end = editorOffset(source, e.selectionEnd, true) + 1;
    const selection = { editorRevision: entry.editorRevision, cursor: backward ? start : end, anchor: start === end ? -1 : backward ? end : start };
    entry.lastSelection = selection;
    return selection;
  }

  private bindTextBox(entry: Entry) {
    const e = entry.element as HTMLTextAreaElement;
    let submitted = false, composing = false;
    e.addEventListener("focus", () => {
      submitted = false;
      if (this.textFocus.revision < 0 || this.textFocus.mirroring) return;
      const clear = entry.textFrame?.clearTextOnFocus && !e.readOnly;
      if (clear) e.value = "";
      entry.editorSource = clear ? "" : String(entry.textFrame?.text ?? e.value);
      entry.editorRevision = this.textFocus.selection ? 0 : undefined;
      entry.lastSelection = null;
      this.queueTextAction(entry, { kind: "text_focus" });
    });
    e.addEventListener("blur", () => {
      entry.pendingEdit = null;
      composing = false;
      if (this.textFocus.revision >= 0 && !this.textFocus.mirroring) this.queueTextAction(entry, { kind: "text_blur", submitted });
    });
    e.addEventListener("change", () => {
      if (this.textFocus.revision < 0 && !this.textFocus.mirroring)
        void this.queueAction({ id: e.dataset.instance!, kind: "text", text: e.value.slice(0, 4096) });
    });
    const edit = (event: Event) => {
      if ((event as InputEvent).isComposing || composing) return;
      if (!entry.multiLine && /[\r\n]/.test(e.value)) e.value = e.value.replace(/[\r\n]+/g, " ");
      if (this.textFocus.revision < 0 || e.readOnly) return;
      this.textEncoder ??= new TextEncoder();
      this.textBuffer ??= new Uint8Array(4096);
      const { read } = this.textEncoder.encodeInto(e.value, this.textBuffer);
      if ((read ?? 0) < e.value.length) e.value = e.value.slice(0, read);
      entry.editorSource = e.value;
      this.queueEditorChange(entry, { kind: "text_edit", text: e.value, ...this.readTextSelection(entry) });
    };
    e.addEventListener("input", edit);
    e.addEventListener("compositionstart", () => {
      composing = true;
    });
    e.addEventListener("compositionend", (event) => {
      composing = false;
      edit(event);
    });
    const selectionChanged = () => {
      if (document.activeElement !== e || composing || this.textFocus.mirroring || entry.editorRevision === undefined) return;
      const previous = entry.lastSelection, selection = this.readTextSelection(entry) as { cursor: number; anchor: number };
      if (!previous || previous.cursor !== selection.cursor || previous.anchor !== selection.anchor) this.queueEditorChange(entry, selection);
    };
    e.addEventListener("selectionchange", selectionChanged);
    // Textareas don't fire selectionchange everywhere (WebKit); keys and clicks cover the rest.
    e.addEventListener("keyup", selectionChanged);
    e.addEventListener("mouseup", selectionChanged);
    e.addEventListener("keydown", (event) => {
      event.stopPropagation();
      if (event.key === "Enter" && !entry.multiLine && !event.isComposing) {
        submitted = true;
        event.preventDefault();
        e.blur();
      }
    });
  }

  private applyTextFocus(focus: TextFocus | undefined, editor: TextEditor | undefined) {
    const state = this.textFocus;
    if (!focus || state.pending || focus.revision < state.revision) return;
    state.revision = focus.revision;
    state.selection = !!editor;
    const entry = focus.id ? this.nodes.get(focus.id) : undefined;
    const target = entry?.element as HTMLTextAreaElement | undefined;
    const active = document.activeElement as HTMLElement | null;
    state.mirroring = true;
    try {
      if (active?.matches?.("textarea.uip-node") && this.o.root.contains(active) && active !== target) active.blur();
      if (entry && target && !target.inert) {
        const changedFocus = entry.focusRevision !== focus.revision || active !== target;
        entry.focusRevision = focus.revision;
        if (active !== target) target.focus({ preventScroll: true });
        if (editor && (changedFocus || entry.editorRevision !== editor.revision)) {
          entry.editorSource = String(entry.textFrame?.text ?? "");
          entry.editorRevision = editor.revision;
          target.value = entry.editorSource;
          const cursor = editorOffset(entry.editorSource, editor.cursor - 1, false);
          const anchor = editor.anchor < 0 ? cursor : editorOffset(entry.editorSource, editor.anchor - 1, false);
          target.setSelectionRange(Math.min(cursor, anchor), Math.max(cursor, anchor), cursor < anchor ? "backward" : "forward");
          this.readTextSelection(entry);
        }
      }
    } finally {
      state.mirroring = false;
    }
  }

  // ---------- gradients and strokes ----------

  private syncLayer(layer: SVGElement, owner: HTMLElement) {
    for (const property of ["left", "top", "width", "height", "transform", "zIndex", "clipPath", "visibility"] as const)
      layer.style[property] = owner.style[property];
  }

  private gradientPaint(layer: SVGElement, gradient: Gradient, width: number, height: number, tint: { $color3: number[] } | undefined, opacity: number) {
    const x = width * (0.5 + gradient.offset[0]), y = height * (0.5 + gradient.offset[1]);
    const id = `rove-uip-gradient-${++this.nextGradient}`;
    const attributes = { id, gradientUnits: "userSpaceOnUse", spreadMethod: ["pad", "repeat", "reflect"][gradient.tile ?? 0] || "pad", "color-interpolation": "sRGB" };
    let paint: SVGElement;
    if (gradient.type === 1) {
      paint = svgElement("radialGradient", { ...attributes, cx: x, cy: y, r: ((width + height) * gradient.scale) / 4 });
    } else if (gradient.type === 3) {
      const rx = (width * gradient.scale) / 2, ry = (height * gradient.scale) / 2;
      paint = svgElement("radialGradient", { ...attributes, cx: 0, cy: 0, r: 1, gradientTransform: `translate(${x} ${y}) rotate(${gradient.rotation}) scale(${rx} ${ry})` });
    } else {
      const angle = (gradient.rotation * Math.PI) / 180, dx = Math.cos(angle), dy = Math.sin(angle);
      const half = Math.min(width / (2 * Math.abs(dx)), height / (2 * Math.abs(dy))) * gradient.scale;
      paint = svgElement("linearGradient", { ...attributes, x1: x - dx * half, y1: y - dy * half, x2: x + dx * half, y2: y + dy * half });
    }
    const times = [...new Set([...gradient.colors, ...gradient.alpha].map((stop) => stop[0]))].sort((a, b) => a - b);
    const base = tint?.$color3 || [0, 0, 0];
    for (const time of times) {
      const [before, after] = gradientSample(gradient.colors, time);
      const [[alphaBefore], [alphaAfter]] = gradientSample(gradient.alpha, time);
      const append = (color: number[], alpha: number) =>
        paint.append(svgElement("stop", { offset: time, "stop-color": rgb({ $color3: color.map((c, i) => c * base[i]) }), "stop-opacity": alpha * opacity }));
      append(before, alphaBefore);
      if (alphaBefore !== alphaAfter || before.some((c, i) => c !== after[i])) append(after, alphaAfter);
    }
    const defs = svgElement("defs");
    defs.append(paint);
    layer.append(defs);
    return `url(#${id})`;
  }

  private appendConicSectors(layer: SVGElement, gradient: Gradient, width: number, height: number, tint: { $color3: number[] } | undefined, opacity: number) {
    const x = width * (0.5 + gradient.offset[0]), y = height * (0.5 + gradient.offset[1]);
    const radius = Math.hypot(Math.max(Math.abs(x), Math.abs(width - x)), Math.max(Math.abs(y), Math.abs(height - y))) + 1;
    const scale = Math.min(gradient.scale, 1), angle = (gradient.rotation * Math.PI) / 180;
    const sectors = 256, turn = 2 * Math.PI;
    const group = svgElement("g", { "shape-rendering": "crispEdges" });
    const base = tint?.$color3 || [0, 0, 0];
    for (let i = 0; i < sectors; i++) {
      const progress = (i + 0.5) / (sectors * scale);
      const t = gradient.tile === 1 ? progress % 1 : gradient.tile === 2 ? 1 - Math.abs((progress % 2) - 1) : Math.min(progress, 1);
      const [, color] = gradientSample(gradient.colors, t);
      const [, [alpha]] = gradientSample(gradient.alpha, t);
      if (!alpha) continue;
      const a = angle + (turn * i) / sectors, b = angle + (turn * (i + 1)) / sectors;
      const start = [x + Math.cos(a) * radius, y + Math.sin(a) * radius];
      const end = [x + Math.cos(b) * radius, y + Math.sin(b) * radius];
      group.append(svgElement("path", { d: `M ${x} ${y} L ${start.join(" ")} L ${end.join(" ")} Z`, fill: rgb({ $color3: color.map((c, k) => c * base[k]) }), "fill-opacity": alpha * opacity }));
    }
    layer.append(group);
  }

  private appendPaintedRect(layer: SVGElement, attributes: Record<string, unknown>, channel: "fill" | "stroke",
    { gradient, width, height, color, opacity, padding = 0, svgOnly = false }: { gradient?: Gradient | null; width: number; height: number; color?: { $color3: number[] }; opacity: number; padding?: number; svgOnly?: boolean }) {
    if (gradient?.type !== 2) {
      attributes[channel] = gradient ? this.gradientPaint(layer, gradient, width, height, color, opacity) : rgb(color, opacity);
      layer.append(svgElement("rect", attributes));
      return;
    }
    if (svgOnly) {
      this.appendConicSectors(layer, gradient, width, height, color, opacity);
      return;
    }
    const bounds = { x: -padding, y: -padding, width: width + 2 * padding, height: height + 2 * padding };
    const id = `rove-uip-gradient-${++this.nextGradient}`;
    const mask = svgElement("mask", { ...bounds, id, maskUnits: "userSpaceOnUse", maskContentUnits: "userSpaceOnUse" });
    mask.append(svgElement("rect", { ...attributes, [channel]: "white" }));
    const defs = svgElement("defs");
    defs.append(mask);
    const foreign = svgElement("foreignObject", { ...bounds, mask: `url(#${id})` });
    const surface = document.createElement("div");
    const x = width * (0.5 + gradient.offset[0]) + padding, y = height * (0.5 + gradient.offset[1]) + padding;
    const origin = `${x}px ${y}px`;
    const base = color?.$color3 || [0, 0, 0];
    Object.assign(surface.style, {
      width: "100%", height: "100%", opacity: String(opacity),
      backgroundImage: conicPaint(gradient, origin, gradient.colors, (value) => rgb({ $color3: value.map((c, i) => c * base[i]) })),
      maskImage: conicPaint(gradient, origin, gradient.alpha, ([alpha]) => `rgba(0,0,0,${alpha})`),
    });
    foreign.append(surface);
    layer.append(defs, foreign);
  }

  private gradientFilter = (layer: SVGElement, gradient: Gradient, width: number, height: number, color: { $color3: number[] }) => {
    const id = `rove-uip-gradient-${++this.nextGradient}`;
    const region = { x: 0, y: 0, width, height };
    const paint = svgElement("g", { id: `${id}-source` });
    this.appendPaintedRect(paint, { width, height }, "fill", { gradient, width, height, color, opacity: 1, svgOnly: true });
    const filter = svgElement("filter", { ...region, id, filterUnits: "userSpaceOnUse", primitiveUnits: "userSpaceOnUse", "color-interpolation-filters": "sRGB" });
    filter.append(svgElement("feImage", { ...region, href: `#${id}-source`, result: "paint" }));
    filter.append(svgElement("feComposite", { in: "SourceGraphic", in2: "paint", operator: "arithmetic", k1: 1 }));
    const defs = svgElement("defs");
    defs.append(paint, filter);
    layer.append(defs);
    return `url(#${id})`;
  };

  private updateTextGradient(entry: Entry, g: GuiNode) {
    const e = entry.element, gradient = g.backgroundGradient;
    if (!gradient || g.class === "TextBox") {
      if (entry.textGradient) {
        entry.textGradient.remove();
        entry.textGradient = null;
        e.style.filter = "";
      }
      return;
    }
    if (!entry.textGradient) {
      entry.textGradient = svgElement("svg", { class: "gui-text-gradient", "aria-hidden": true });
      e.before(entry.textGradient);
      entry.textGradientSignature = null;
    }
    const [, , width, height] = g.box;
    const signature = JSON.stringify([width, height, gradient]);
    if (entry.textGradientSignature === signature) return;
    entry.textGradientSignature = signature;
    entry.textGradient.replaceChildren();
    e.style.filter = this.gradientFilter(entry.textGradient, gradient, width, height, { $color3: [1, 1, 1] });
  }

  private updateGradientFill(entry: Entry, g: GuiNode, opacity: number) {
    if (!g.backgroundGradient || !opacity) {
      entry.gradientFill?.remove();
      entry.gradientFill = null;
      return false;
    }
    if (!entry.gradientFill) {
      entry.gradientFill = svgElement("svg", { class: "uip-node gui-gradient-fill", "aria-hidden": true });
      entry.element.before(entry.gradientFill);
      entry.gradientSignature = null;
    }
    const layer = entry.gradientFill;
    this.syncLayer(layer, entry.element);
    const [, , width, height] = g.box;
    const signature = JSON.stringify([width, height, g.cornerRadius, g.background, g.backgroundGradient, opacity]);
    if (entry.gradientSignature !== signature) {
      entry.gradientSignature = signature;
      layer.replaceChildren();
      this.appendPaintedRect(layer, { width, height, rx: Math.max(0, Math.min(width / 2, height / 2, finite(g.cornerRadius))) }, "fill",
        { gradient: g.backgroundGradient, width, height, color: g.background, opacity });
    }
    return true;
  }

  private updateBorderStrokes(entry: Entry, g: GuiNode) {
    const strokes: Stroke[] = g.borderStrokes ?? (g.stroke ? [g.stroke] : []);
    if (!strokes.length) {
      entry.borders?.remove();
      entry.borders = null;
      return;
    }
    const e = entry.element;
    if (!entry.borders) {
      entry.borders = svgElement("svg", { class: "uip-node gui-border-strokes", "aria-hidden": true });
      e.after(entry.borders);
      entry.borderSignature = null;
    }
    const layer = entry.borders;
    this.syncLayer(layer, e);
    const [, , width, height] = g.box;
    const radius = Math.max(0, Math.min(width / 2, height / 2, finite(g.cornerRadius)));
    const signature = JSON.stringify([width, height, radius, strokes]);
    if (entry.borderSignature === signature) return;
    entry.borderSignature = signature;
    layer.replaceChildren();
    for (const stroke of strokes) {
      const thickness = Math.max(0, Math.min(1000, finite(stroke.thickness)));
      if (!thickness) continue;
      const position = [0, 1, 2].includes(stroke.position as number) ? (stroke.position as number) : 1;
      // Offset moves the center line; if it collapses the outer extent becomes a filled shape.
      const shift = finite(stroke.offset) + ((1 - position) * thickness) / 2;
      const filled = width + 2 * shift <= 0 || height + 2 * shift <= 0;
      const edge = filled ? shift + thickness / 2 : shift;
      const w = width + 2 * edge, h = height + 2 * edge;
      if (w <= 0 || h <= 0) continue;
      const opacity = Math.max(0, Math.min(1, 1 - finite(stroke.transparency)));
      const attrs = { x: -edge, y: -edge, width: w, height: h, rx: radius ? Math.max(0, Math.min(w / 2, h / 2, radius + edge)) : 0,
        fill: "none", stroke: "none", "stroke-width": thickness, "stroke-linejoin": ["round", "bevel", "miter"][stroke.join ?? 0] || "round" };
      const padding = Math.max(0, edge + (filled ? 0 : thickness / 2));
      this.appendPaintedRect(layer, attrs, filled ? "fill" : "stroke", { gradient: stroke.gradient, width, height, color: stroke.color, opacity, padding });
    }
  }

  // ---------- frame ----------

  private removeEntry(entry: Entry) {
    entry.image = null;
    entry.gradientFill?.remove();
    entry.textGradient?.remove();
    entry.borders?.remove();
    removeText(entry);
  }

  private create(g: GuiNode): Entry {
    const tag = g.class === "TextBox" ? "textarea" : g.interactive ? "button" : "div";
    const element = document.createElement(tag) as HTMLElement;
    element.className = `uip-node${g.interactive ? " interactive" : ""}`;
    element.dataset.instance = g.id;
    element.setAttribute("aria-label", String(g.name));
    if (tag === "button") (element as HTMLButtonElement).type = "button";
    if (tag === "textarea") {
      (element as HTMLTextAreaElement).spellcheck = false;
      element.setAttribute("autocomplete", "off");
    }
    const entry: Entry = { element, image: null };
    element.addEventListener("pointerdown", (e) => {
      if (entry.frame?.interactive) e.stopPropagation();
      this.onPointerDown(entry, e);
    });
    element.addEventListener("lostpointercapture", this.onPointerUp);
    // Keyboard activation (Enter/Space on a focused button) is a click.
    element.addEventListener("click", (e) => {
      const target = element.dataset.pointerTarget;
      if (e.detail === 0 && target && tag === "button" && this.o.enabled()) void this.queueAction({ id: target, kind: "click" });
    });
    this.o.root.append(element);
    this.nodes.set(g.id, entry);
    if (g.class === "TextBox") this.bindTextBox(entry);
    return entry;
  }

  update(frame: RenderFrame) {
    if (this.disposed) return;
    this.fonts.observe(frame.gui);
    const seen = new Set<string>();
    for (const g of frame.gui || []) {
      if (!Array.isArray(g.box) || g.box.length !== 5 || g.box.some((x) => !Number.isFinite(x))) continue;
      seen.add(g.id);
      const entry = this.nodes.get(g.id) ?? this.create(g);
      entry.frame = g;
      const e = entry.element, [x, y, w, h, angle] = g.box;
      if (g.class === "ImageButton") (e as HTMLButtonElement).disabled = g.imageButtonEnabled === false;
      e.dataset.pointerTarget = g.pointerTarget || "";
      e.classList.toggle("interactive", !!g.interactive);
      e.classList.toggle("scrollable", Boolean(g.scrollTarget || g.wheelTarget));
      e.setAttribute("aria-label", String(g.contentText || g.text || g.name));
      e.style.left = `${x}px`;
      e.style.top = `${y}px`;
      e.style.width = `${w}px`;
      e.style.height = `${h}px`;
      e.style.transform = `rotate(${angle}deg)`;
      applyClip(e, g);
      // Background alpha must not fade text or children.
      e.style.borderRadius = `${Math.max(0, Math.min(w / 2, h / 2, finite(g.cornerRadius)))}px`;
      e.style.zIndex = String(Math.max(-100000, Math.min(100000, finite(g.displayOrder) * 1000 + finite(g.z, 1))));
      const backgroundAlpha = Math.max(0, Math.min(1, 1 - finite(g.backgroundTransparency)));
      e.style.backgroundColor = this.updateGradientFill(entry, g, backgroundAlpha) ? "transparent" : rgb(g.background, backgroundAlpha);
      this.updateBorderStrokes(entry, g);
      const textAlpha = Math.max(0, Math.min(1, 1 - finite(g.textTransparency)));
      e.style.color = rgb(g.textColor, textAlpha);
      if (g.class === "TextBox") e.style.setProperty("--placeholder-color", rgb(g.placeholderColor, textAlpha));
      entry.font = g.fontFace;
      this.fonts.apply(e, g.fontFace);
      entry.textFrame = isText(g) ? g : null;
      if (entry.textFrame) {
        applyText(entry, g, this.fonts, this.fontGeneration);
        this.updateTextGradient(entry, g);
      } else if (g.image || g.imageHover || g.imagePressed || entry.image) {
        applyImage(entry, g, this.gradientFilter, this.sendLoaded, this.resolveImage);
      } else if (e.textContent !== String(g.text || "")) e.textContent = String(g.text || "");
    }
    for (const [id, entry] of this.nodes)
      if (!seen.has(id)) {
        if (entry.image) clearImage(entry);
        this.removeEntry(entry);
        this.nodes.delete(id);
      }
    this.applyTextFocus(frame.textFocus, frame.textEditor);
  }

  /** Drop everything drawn (switching clients). Cached images stay unless `assets`. */
  clear(assets = false) {
    this.generation++;
    this.wheelQueue = [];
    this.pointer = null;
    this.fonts.clear();
    clearMeasurer();
    this.textFocus.mirroring = true;
    for (const entry of this.nodes.values()) this.removeEntry(entry);
    this.nodes.clear();
    this.textFocus = freshTextFocus();
    if (assets) this.dropImages();
  }

  private dropImages() {
    for (const url of this.imageUrls) URL.revokeObjectURL(url);
    this.imageUrls.clear();
    this.images.clear();
  }

  dispose() {
    this.releasePointer();
    this.clear(true);
    this.disposed = true;
    this.fonts.dispose();
    disposeMeasurer();
    this.o.root.removeEventListener("wheel", this.onWheel);
    window.removeEventListener("pointerup", this.onPointerUp);
    window.removeEventListener("pointercancel", this.onPointerUp);
  }
}

// ---------- helpers ----------

function gradientSample(stops: number[][], time: number): [number[], number[]] {
  const next = stops.findIndex((stop) => stop[0] >= time);
  const first = stops[next];
  if (!first) {
    const last = stops[stops.length - 1].slice(1);
    return [last, last];
  }
  if (first[0] === time) {
    let last = next;
    while (stops[last + 1]?.[0] === time) last++;
    return [first.slice(1), stops[last].slice(1)];
  }
  const previous = stops[next - 1] ?? first, fraction = previous === first ? 0 : (time - previous[0]) / (first[0] - previous[0]);
  const value = previous.slice(1).map((c, i) => c + (first[i + 1] - c) * fraction);
  return [value, value];
}

function conicPaint(gradient: Gradient, origin: string, stops: number[][], color: (value: number[]) => string) {
  const scale = Math.min(gradient.scale, 1);
  const positioned = stops.map(([time, ...value]) => `${color(value)} ${time * scale}turn`);
  if (gradient.tile === 2) {
    for (let i = stops.length - 2; i >= 0; i--) {
      const [time, ...value] = stops[i];
      positioned.push(`${color(value)} ${(2 - time) * scale}turn`);
    }
  }
  const name = gradient.tile ? "repeating-conic-gradient" : "conic-gradient";
  return `${name}(from ${gradient.rotation + 90}deg at ${origin}, ${positioned.join(", ")})`;
}

/** gui-clip.js: ancestor clips are display rectangles; CSS clip paths use the node's unrotated box. */
export function clipping(box: number[], clip: unknown) {
  if (!Array.isArray(clip)) return { path: "", visible: true };
  if (clip.length !== 4 || clip.some((v) => !Number.isFinite(v))) return { path: "polygon(0px 0px, 0px 0px, 0px 0px)", visible: false };
  const [x, y, w, h, angle] = box, [left, top, width, height] = clip as number[];
  const radians = (-angle * Math.PI) / 180, c = Math.cos(radians), s = Math.sin(radians);
  const local = ([px, py]: number[]) => {
    const dx = px - x - w / 2, dy = py - y - h / 2;
    return [dx * c - dy * s + w / 2, dx * s + dy * c + h / 2];
  };
  const points = [[left, top], [left + width, top], [left + width, top + height], [left, top + height]].map(local);
  // Intersect with the node's own box only to decide visibility; draw with the full polygon so strokes survive.
  let visible = points;
  for (const [axis, bound, sign] of [[0, 0, 1], [0, w, -1], [1, 0, 1], [1, h, -1]]) {
    const result: number[][] = [];
    for (let i = 0; i < visible.length; i++) {
      const a = visible[i], b = visible[(i + 1) % visible.length];
      const da = (a[axis] - bound) * sign, db = (b[axis] - bound) * sign;
      if (da >= 0) result.push(a);
      if (da >= 0 !== db >= 0) {
        const t = da / (da - db);
        result.push([a[0] + t * (b[0] - a[0]), a[1] + t * (b[1] - a[1])]);
      }
    }
    visible = result;
  }
  let area = 0;
  for (let i = 0; i < visible.length; i++) {
    const a = visible[i], b = visible[(i + 1) % visible.length];
    area += a[0] * b[1] - b[0] * a[1];
  }
  return { path: `polygon(${points.map((p) => p.map((v) => `${v}px`).join(" ")).join(", ")})`, visible: width > 0 && height > 0 && Math.abs(area) > 1e-8 };
}

function applyClip(element: HTMLElement, frame: GuiNode) {
  const result = clipping(frame.box, frame.clip);
  element.style.clipPath = result.path;
  element.style.visibility = result.visible ? "" : "hidden";
  element.inert = !result.visible;
  if (!result.visible && element === document.activeElement) element.blur();
}

const limit = (value: number) => Math.max(-4096, Math.min(4096, value));

/** gui-scroll.js wheelDelta: pixels, with line/page modes scaled. */
export function wheelDelta(event: WheelEvent, viewport: number[]) {
  if (!event.isTrusted || event.ctrlKey || event.metaKey || !Number.isFinite(event.deltaX) || !Number.isFinite(event.deltaY)) return null;
  const mode = event.deltaMode || 0;
  if (![0, 1, 2].includes(mode)) return null;
  let x = event.deltaX, y = event.deltaY;
  if (event.shiftKey && !x) {
    x = y;
    y = 0;
  }
  const scale = mode === 1 ? [16, 16] : mode === 2 ? viewport : [1, 1];
  if (!Array.isArray(scale) || scale.length !== 2 || scale.some((v) => !Number.isFinite(v) || v < 0)) return null;
  x = limit(x * scale[0]);
  y = limit(y * scale[1]);
  return x || y ? [x, y] : null;
}
