// ImageLabel / ImageButton drawing. Port of ui/gui-image.js (RoveImage); the
// only change is where pixels come from: `resolve` turns an image reference
// into a URL (a blob: URL from ui_asset) instead of the CLI's local route.
import type { GuiNode } from "./types";

const NS = "http://www.w3.org/2000/svg";
let serial = 0;
const clamp = (v: number, min: number, max: number) => Math.min(max, Math.max(min, v));
const finite = (v: unknown, fallback: number) => (typeof v === "number" && Number.isFinite(v) ? v : fallback);

function svg(tag: string, attributes: Record<string, unknown> = {}) {
  const e = document.createElementNS(NS, tag);
  for (const [name, value] of Object.entries(attributes)) e.setAttribute(name, String(value));
  return e;
}

/** Image references the client may show: asset ids and Roblox CDN URLs. */
export function imageReference(value: unknown): string {
  if (typeof value !== "string") return "";
  if (/^rbxassetid:\/\/[0-9]+$/.test(value)) return value;
  if (/^https?:\/\/(www\.)?roblox\.com\/asset\/?\?id=[0-9]+$/i.test(value)) return `rbxassetid://${value.match(/[0-9]+$/)![0]}`;
  return /^https:\/\/[a-z0-9.-]+\.rbxcdn\.com\//i.test(value) ? value : "";
}

type Region = { source: number[]; target: number[] };

function sliceAxis(source: number, start: number, end: number, target: number, scale: number) {
  const left = start * scale, right = (source - end) * scale;
  const split = left + right > target ? (target * left) / (left + right) : null;
  return { source: [0, start, end, source], target: [0, split ?? left, split ?? target - right, target] };
}

export function layout(g: GuiNode, naturalWidth: number, naturalHeight: number): { regions: Region[]; tile?: number[] } {
  const [, , width, height] = g.box;
  const [rw, rh] = g.imageRect?.$vector2 || [0, 0];
  const crop = rw > 0 && rh > 0;
  const [rawX, rawY] = g.imageOffset?.$vector2 || [0, 0];
  const source = crop ? [finite(rawX, 0), finite(rawY, 0), rw, rh] : [0, 0, naturalWidth, naturalHeight];
  const [sx, sy, sw, sh] = source;
  if (g.imageMode === 2) {
    const [tw, th] = g.imageTile || [width, height];
    const tile = [Math.max(1, finite(tw, width)), Math.max(1, finite(th, height))];
    return { tile, regions: [{ source, target: [0, 0, ...tile] }] };
  }
  const slice = g.imageSlice?.$rect;
  if (g.imageMode === 1 && slice) {
    const [left, top] = slice[0]?.$vector2 || [0, 0], [right, bottom] = slice[1]?.$vector2 || [0, 0];
    const x0 = clamp(finite(left, 0), 0, sw), x1 = clamp(finite(right, 0), 0, sw);
    const y0 = clamp(finite(top, 0), 0, sh), y1 = clamp(finite(bottom, 0), 0, sh);
    if (x1 > x0 && y1 > y0) {
      const scale = clamp(finite(g.imageSliceScale, 1), 0, 1000);
      const x = sliceAxis(sw, x0, x1, width, scale), y = sliceAxis(sh, y0, y1, height, scale);
      const regions: Region[] = [];
      for (let row = 0; row < 3; row++)
        for (let col = 0; col < 3; col++) {
          const src = [sx + x.source[col], sy + y.source[row], x.source[col + 1] - x.source[col], y.source[row + 1] - y.source[row]];
          const target = [x.target[col], y.target[row], x.target[col + 1] - x.target[col], y.target[row + 1] - y.target[row]];
          if (src[2] > 0 && src[3] > 0 && target[2] > 0 && target[3] > 0) regions.push({ source: src, target });
        }
      return { regions };
    }
  }
  if (g.imageMode === 3 || g.imageMode === 4) {
    const ratio = (g.imageMode === 3 ? Math.min : Math.max)(width / sw, height / sh);
    const w = sw * ratio, h = sh * ratio;
    return { regions: [{ source, target: [(width - w) / 2, (height - h) / 2, w, h] }] };
  }
  return { regions: [{ source, target: [0, 0, width, height] }] };
}

export type GradientFilter = (layer: SVGElement, gradient: NonNullable<GuiNode["backgroundGradient"]>, w: number, h: number, color: { $color3: number[] }) => string;
export type ImageResolver = (reference: string) => Promise<string | null>;
export type LoadedReceipt = (action: { kind: "image_loaded"; id: string; token: string }) => Promise<boolean>;

interface Request {
  role: "base" | "hover" | "pressed";
  ref: string;
  token?: string;
  src?: string;
  loader: HTMLImageElement;
  attempts: number;
  retryAt: number;
  sent: boolean;
  signature?: string;
  layer?: HTMLSpanElement;
}

export interface ImageState {
  variants: Partial<Record<Request["role"], Request>>;
  frame: GuiNode;
  gradientFilter: GradientFilter;
  sendLoaded: LoadedReceipt;
  resolve: ImageResolver;
}

export interface ImageEntry {
  element: HTMLElement;
  image: ImageState | null;
}

function render(entry: ImageEntry, request: Request) {
  const state = entry.image;
  if (!state || state.variants[request.role] !== request || !request.loader.naturalWidth || !request.loader.naturalHeight) return;
  const g = state.frame;
  const [, , width, height] = g.box;
  const signature = JSON.stringify([width, height, g.imageMode, g.imageRect, g.imageOffset, g.imageTile, g.imageSlice, g.imageSliceScale,
    g.imageColor, g.imageTransparency, g.imagePixelated, g.backgroundGradient]);
  if (request.signature === signature) return;
  request.signature = signature;
  const id = `rove-uip-image-${++serial}`;
  const root = svg("svg", { viewBox: `0 0 ${width} ${height}`, preserveAspectRatio: "none", "aria-hidden": true, class: "gui-image" });
  root.style.opacity = String(1 - clamp(finite(g.imageTransparency, 0), 0, 1));
  const defs = svg("defs");
  const picture = svg("image", { id, href: request.src, width: request.loader.naturalWidth, height: request.loader.naturalHeight, preserveAspectRatio: "none" });
  if (g.imagePixelated) (picture as SVGElement).style.imageRendering = "pixelated";
  defs.append(picture);
  root.append(defs);
  const group = svg("g");
  const tint = (g.imageColor?.$color3 || [1, 1, 1]).map((v) => clamp(finite(v, 1), 0, 1));
  if (g.backgroundGradient) {
    group.setAttribute("filter", state.gradientFilter(root as SVGElement, g.backgroundGradient, width, height, { $color3: tint }));
  } else if (tint.some((v) => v !== 1)) {
    const filter = svg("filter", { id: `${id}-tint`, "color-interpolation-filters": "sRGB" });
    filter.append(svg("feColorMatrix", { type: "matrix", values: `${tint[0]} 0 0 0 0  0 ${tint[1]} 0 0 0  0 0 ${tint[2]} 0 0  0 0 0 1 0` }));
    defs.append(filter);
    group.setAttribute("filter", `url(#${id}-tint)`);
  }
  const { regions, tile } = layout(g, request.loader.naturalWidth, request.loader.naturalHeight);
  let target: Element = group;
  if (tile) {
    target = svg("pattern", { id: `${id}-tile`, patternUnits: "userSpaceOnUse", width: tile[0], height: tile[1] });
    defs.append(target);
    group.append(svg("rect", { width, height, fill: `url(#${id}-tile)` }));
  }
  for (const region of regions) {
    const [x, y, w, h] = region.target;
    const patch = svg("svg", { x, y, width: w, height: h, viewBox: region.source.join(" "), preserveAspectRatio: "none", overflow: "hidden" });
    patch.append(svg("use", { href: `#${id}` }));
    target.append(patch);
  }
  root.append(group);
  if (!request.layer) {
    request.layer = document.createElement("span");
    request.layer.className = `gui-image-layer gui-image-${request.role}`;
    entry.element.append(request.layer);
  }
  request.layer.replaceChildren(root);
}

function reportLoad(entry: ImageEntry, request: Request) {
  const state = entry.image;
  if (request.role !== "base" || !state || state.variants.base !== request || !request.signature || !request.token || state.frame.imageLoaded ||
    request.sent || request.attempts >= 3 || Date.now() < request.retryAt) return;
  request.sent = true;
  request.attempts++;
  void state.sendLoaded({ kind: "image_loaded", id: state.frame.id, token: request.token }).then((ok) => {
    if (ok) return;
    request.sent = false;
    request.retryAt = Date.now() + 250 * request.attempts;
  });
}

export function clearImage(entry: ImageEntry) {
  if (!entry.image) return;
  entry.image = null;
  entry.element.replaceChildren();
}

export function applyImage(entry: ImageEntry, g: GuiNode, gradientFilter: GradientFilter, sendLoaded: LoadedReceipt, resolve: ImageResolver) {
  const refs = { base: imageReference(g.image), hover: imageReference(g.imageHover), pressed: imageReference(g.imagePressed) };
  if (!Object.values(refs).some(Boolean)) {
    clearImage(entry);
    return;
  }
  if (!entry.image) {
    entry.element.replaceChildren();
    entry.image = { variants: {}, gradientFilter, sendLoaded, resolve, frame: g };
  }
  const state = entry.image;
  state.frame = g;
  for (const [role, ref] of Object.entries(refs) as [Request["role"], string][]) {
    const token = role === "base" ? g.imageLoadToken : undefined;
    let request = state.variants[role];
    if (request && (request.ref !== ref || request.token !== token)) {
      request.layer?.remove();
      delete state.variants[role];
      request = undefined;
    }
    if (!ref) continue;
    if (!request) {
      const loader = document.createElement("img");
      const created: Request = { role, ref, token, loader, attempts: 0, retryAt: 0, sent: false };
      request = created;
      state.variants[role] = created;
      loader.addEventListener("load", () => {
        render(entry, created);
        reportLoad(entry, created);
      }, { once: true });
      void state.resolve(ref).then((src) => {
        if (src && state.variants[role] === created) {
          created.src = src;
          loader.src = src;
        }
      });
    }
    render(entry, request);
    reportLoad(entry, request);
  }
}
