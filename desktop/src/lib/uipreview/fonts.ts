// Roblox fonts for the UI preview, fetched through ui_asset and scoped to the
// text currently on screen. Port of ui/font-loader.js (RoveFonts.FontCache).
import type { FontFace as GuiFont, GuiNode } from "./types";

export interface FontReply {
  ok?: boolean;
  mime?: string;
  data?: string;
  weight?: number;
  style?: number;
}

type Loader = (family: string, weight: number, style: number) => Promise<FontReply>;

interface Entry {
  font: { family: string; weight: number; style: number };
  status: "pending" | "ready" | "failed";
  attempts: number;
  retryAt?: number;
  face?: globalThis.FontFace;
  name?: string;
  bytes?: number;
}

let serial = 0;

function descriptor(font: GuiFont | null | undefined) {
  if (!font || typeof font.family !== "string" || font.family.length > 512 || !Number.isInteger(font.weight) ||
    font.weight! < 100 || font.weight! > 900 || font.weight! % 100 || ![0, 1].includes(font.style as number)) return null;
  return { family: font.family, weight: font.weight as number, style: font.style as number };
}
const keyOf = (font: { family: string; weight: number; style: number }) => JSON.stringify([font.family, font.weight, font.style]);

export class FontCache {
  private entries = new Map<string, Entry>();
  private queue: { id: string; entry: Entry; epoch: number }[] = [];
  private active = 0;
  private epoch = 0;
  private disposed = false;
  private bytes = 0;
  constructor(private load: Loader, private onChange: () => void = () => {}) {}

  observe(gui: GuiNode[] | undefined) {
    const visible = new Set<string>();
    for (const node of gui || []) {
      for (const item of [node, ...(Array.isArray(node.richRuns) ? node.richRuns : [])]) {
        const font = descriptor((item as { fontFace?: GuiFont }).fontFace);
        if (font) visible.add(keyOf(font));
      }
    }
    for (const [id, entry] of this.entries) {
      if (!visible.has(id)) {
        if (entry.face) document.fonts.delete(entry.face);
        this.bytes -= entry.bytes || 0;
        this.entries.delete(id);
      }
    }
  }

  apply(element: HTMLElement, input: GuiFont | null | undefined) {
    const font = descriptor(input);
    element.style.fontWeight = String(font?.weight || 400);
    element.style.fontStyle = font?.style ? "italic" : "normal";
    element.style.fontFamily = "Arial, sans-serif";
    if (!font) {
      element.dataset.fontStatus = "unavailable";
      return;
    }
    const id = keyOf(font);
    let entry = this.entries.get(id);
    if (!entry && !this.disposed && this.entries.size < 64) {
      entry = { font, status: "pending", attempts: 0 };
      this.entries.set(id, entry);
      this.queue.push({ id, entry, epoch: this.epoch });
      this.pump();
    }
    if (entry?.status === "failed" && entry.attempts < 3 && Date.now() >= (entry.retryAt ?? 0) && !this.disposed) {
      entry.status = "pending";
      this.queue.push({ id, entry, epoch: this.epoch });
      this.pump();
    }
    element.dataset.fontStatus = entry?.status || "limited";
    if (entry?.status === "ready") element.style.fontFamily = `"${entry.name}", Arial, sans-serif`;
  }

  private pump() {
    while (!this.disposed && this.active < 2 && this.queue.length) {
      const task = this.queue.shift()!;
      if (task.epoch !== this.epoch || this.entries.get(task.id) !== task.entry) continue;
      this.active++;
      void this.resolve(task).finally(() => {
        this.active--;
        this.pump();
      });
    }
  }

  private async resolve({ id, entry, epoch }: { id: string; entry: Entry; epoch: number }) {
    entry.attempts++;
    const current = () => !this.disposed && epoch === this.epoch && this.entries.get(id) === entry;
    try {
      if (typeof FontFace !== "function" || !document.fonts) throw Error("Browser font loading unavailable");
      const response = await this.load(entry.font.family, entry.font.weight, entry.font.style);
      if (!current()) return;
      const weight = response?.weight ?? entry.font.weight;
      const style = response?.style ?? entry.font.style;
      if (response?.ok === false || !["font/ttf", "font/otf"].includes(response?.mime ?? "") || typeof response.data !== "string" ||
        response.data.length > 12 * 1024 * 1024 || !Number.isInteger(weight) || weight < 100 || weight > 900 || weight % 100 || ![0, 1].includes(style))
        throw Error("Invalid font response");
      const bytes = Uint8Array.from(atob(response.data), (c) => c.charCodeAt(0));
      if (bytes.byteLength > 8 * 1024 * 1024 || this.bytes + bytes.byteLength > 32 * 1024 * 1024) throw Error("Font memory budget reached");
      const name = `RoveUiFont${++serial}`;
      const face = new FontFace(name, bytes, { weight: String(weight), style: style ? "italic" : "normal" });
      await face.load();
      if (!current()) return;
      if (this.bytes + bytes.byteLength > 32 * 1024 * 1024) throw Error("Font memory budget reached");
      document.fonts.add(face);
      this.bytes += bytes.byteLength;
      Object.assign(entry, { status: "ready", face, name, bytes: bytes.byteLength });
      this.onChange();
    } catch {
      if (current()) {
        Object.assign(entry, { status: "failed", retryAt: Date.now() + 1000 * 2 ** (entry.attempts - 1) });
        this.onChange();
      }
    }
  }

  clear() {
    this.epoch++;
    this.queue = [];
    for (const entry of this.entries.values()) if (entry.face) document.fonts.delete(entry.face);
    this.entries.clear();
    this.bytes = 0;
  }

  dispose() {
    this.clear();
    this.disposed = true;
  }
}
