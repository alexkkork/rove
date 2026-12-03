// Design-preview stand-in for a client's GUI (ui_render / ui_gui / ui_asset /
// ui_display), used only by the plain-browser mock (mock.ts). Frames captured
// from a real client (src/lib/mock-ui-frames/*.json, the `data` of a
// ui_render reply) are replayed when present (?ui=captured); otherwise a small
// shop screen is generated in the same JSON shape so clicks, typing and
// scrolling can be tried. Every action lands in window.__uiMockActions.
import type { GuiNode, RenderFrame } from "./uipreview/types";

type Rec = Record<string, any>;
const captured = import.meta.glob("./mock-ui-frames/render-*.json", { import: "default" });
const capturedAssets = import.meta.glob("./mock-ui-frames/asset-*.json", { import: "default" });
const params = new URLSearchParams(location.search);

interface Client {
  viewport: [number, number];
  sample: number;
  coins: number;
  owned: Set<string>;
  settings: boolean;
  music: boolean;
  search: string;
  scroll: number;
  focus: { id: string; revision: number };
  editor: { revision: number; cursor: number; anchor: number };
  pointer: string | null;
  pressed: string | null;
  started: number;
  lastClock: number;
  replay: RenderFrame[] | null;
  replayIndex: number;
}
const clients = new Map<number, Client>();
const actions: Rec[] = [];
(window as unknown as { __uiMockActions: Rec[] }).__uiMockActions = actions;

function client(instance: number): Client {
  let c = clients.get(instance);
  if (!c) {
    c = {
      viewport: [1920, 1080], sample: 1, coins: 250, owned: new Set(), settings: false, music: true, search: "", scroll: 0,
      focus: { id: "", revision: 0 }, editor: { revision: 0, cursor: 1, anchor: -1 }, pointer: null, pressed: null,
      started: Date.now(), lastClock: 0, replay: null, replayIndex: 0,
    };
    clients.set(instance, c);
  }
  return c;
}

async function replayFrames(c: Client) {
  if (c.replay || params.get("ui") !== "captured") return c.replay;
  const loaded: RenderFrame[] = [];
  for (const key of Object.keys(captured).sort()) {
    const data = (await captured[key]()) as Rec;
    const frame = (data?.frame ?? data?.data?.frame ?? data) as RenderFrame;
    if (frame && Array.isArray(frame.gui)) loaded.push(frame);
  }
  c.replay = loaded.length ? loaded : null;
  return c.replay;
}

const ITEMS = [
  ["Rocket Boots", 120, 101], ["Grapple Hook", 300, 102], ["Speed Coil", 75, 103], ["Gravity Coil", 90, 104],
  ["Magic Carpet", 450, 105], ["Pet Dragon", 999, 106], ["Ice Sword", 210, 107], ["Bubble Gun", 60, 108], ["Night Vision", 150, 109],
] as const;

const color = (r: number, g: number, b: number) => ({ $color3: [r / 255, g / 255, b / 255] as [number, number, number] });
const FONT = { family: "rbxasset://fonts/families/GothamSSm.json", weight: 400, style: 0 };
const BOLD = { ...FONT, weight: 700 };

function node(id: string, cls: string, box: number[], extra: Partial<GuiNode> = {}): GuiNode {
  const button = cls.endsWith("Button");
  const text = cls.startsWith("Text");
  return {
    id, class: cls, name: extra.name ?? id, box: [box[0], box[1], box[2], box[3], box[4] ?? 0] as GuiNode["box"],
    background: color(255, 255, 255), backgroundTransparency: 0, z: 1, displayOrder: 0,
    text: "", textColor: color(0, 0, 0), textSize: 14, textScaled: false, textTransparency: 0, image: "", imageTransparency: 0,
    interactive: button || cls === "TextBox", ...(button ? { pointerTarget: id } : {}),
    ...(text ? { fontFace: FONT, textXAlignment: 2, textYAlignment: 1, lineHeight: 1, textScale: 1, textWrapped: false, textTruncate: 0, maxVisibleGraphemes: -1 } : {}),
    ...extra,
  };
}

function build(c: Client): RenderFrame {
  const [W, H] = c.viewport;
  const s = Math.min(W / 1920, H / 1080) * 1.0;
  const gui: GuiNode[] = [];
  const inset = 58;
  const corner = (r: number) => r * s;
  const stroke = (rgb: [number, number, number], thickness: number, transparency = 0) => ({ color: color(...rgb), thickness: thickness * s, transparency });

  // Top bar: coins and a round clock.
  const left = Math.round((Date.now() - c.started) / 1000);
  const clock = Math.max(0, 180 - (left % 180));
  gui.push(node("hud.coins", "TextLabel", [24 * s, inset + 16 * s, 220 * s, 48 * s], {
    name: "Coins", background: color(20, 20, 28), backgroundTransparency: 0.25, cornerRadius: corner(12), stroke: stroke([255, 210, 90], 2, 0.2),
    text: `${c.coins.toLocaleString()} coins`, textColor: color(255, 222, 120), textSize: 24 * s, fontFace: BOLD,
  }));
  gui.push(node("hud.clock", "TextLabel", [W / 2 - 130 * s, inset + 16 * s, 260 * s, 48 * s], {
    name: "Clock", backgroundTransparency: 1, text: `Round ends in ${Math.floor(clock / 60)}:${String(clock % 60).padStart(2, "0")}`,
    textColor: color(255, 255, 255), textSize: 22 * s, fontFace: BOLD, textOutline: { color: color(0, 0, 0), thickness: 2, transparency: 0.3 },
  }));
  gui.push(node("hud.settings", "TextButton", [W - 164 * s, inset + 16 * s, 140 * s, 48 * s], {
    name: "SettingsButton", background: color(46, 44, 62), cornerRadius: corner(12), text: "⚙ Settings", textColor: color(240, 238, 248), textSize: 20 * s,
  }));

  // Shop panel with a gradient header, a search TextBox and a ScrollingFrame.
  const px = 24 * s, py = inset + 88 * s, pw = 460 * s, ph = Math.min(H - py - 140 * s, 640 * s);
  gui.push(node("shop", "Frame", [px, py, pw, ph], {
    name: "Shop", background: color(24, 23, 34), backgroundTransparency: 0.08, cornerRadius: corner(16), stroke: stroke([120, 104, 200], 2, 0.4),
  }));
  gui.push(node("shop.header", "Frame", [px, py, pw, 64 * s], {
    name: "Header", z: 2, cornerRadius: corner(16),
    backgroundGradient: { type: 0, offset: [0, 0], rotation: 0, scale: 1, tile: 0, colors: [[0, 0.55, 0.42, 1], [1, 0.2, 0.62, 0.9]], alpha: [[0, 1], [1, 1]] },
  }));
  gui.push(node("shop.title", "TextLabel", [px + 20 * s, py, pw - 40 * s, 64 * s], {
    name: "Title", z: 3, backgroundTransparency: 1, text: "ITEM SHOP", textColor: color(255, 255, 255), textSize: 26 * s, fontFace: BOLD, textXAlignment: 0,
    legacyTextStroke: { color: color(40, 20, 90), transparency: 0.6 },
  }));
  const focused = c.focus.id === "shop.search";
  gui.push(node("shop.search", "TextBox", [px + 16 * s, py + 80 * s, pw - 32 * s, 40 * s], {
    name: "Search", z: 2, background: color(12, 12, 18), cornerRadius: corner(8), stroke: stroke(focused ? [188, 160, 255] : [70, 68, 90], 1.5),
    text: c.search, placeholderText: "Search items…", placeholderColor: color(130, 126, 150), textColor: color(240, 240, 248), textSize: 18 * s,
    textXAlignment: 0, clearTextOnFocus: false, textEditable: true, multiLine: false,
  }));
  const listY = py + 136 * s, listH = ph - 152 * s, rowH = 76 * s;
  const items = ITEMS.filter(([name]) => name.toLowerCase().includes(c.search.toLowerCase()));
  const canvas = items.length * (rowH + 8 * s);
  const maxScroll = Math.max(0, canvas - listH);
  c.scroll = Math.max(0, Math.min(maxScroll, c.scroll));
  const clip: [number, number, number, number] = [px + 16 * s, listY, pw - 32 * s, listH];
  gui.push(node("shop.list", "ScrollingFrame", [px + 16 * s, listY, pw - 32 * s, listH], {
    name: "Items", z: 2, backgroundTransparency: 1,
  }));
  // Like the engine: descendants of a ScrollingFrame name it as their scrollTarget.
  const scrolls = { scrollTarget: "shop.list", scrollViewport: [pw - 32 * s, listH] as [number, number] };
  items.forEach(([name, price, asset], i) => {
    const y = listY + i * (rowH + 8 * s) - c.scroll;
    const id = `shop.item${asset}`;
    const owned = c.owned.has(id);
    gui.push(node(`${id}.row`, "Frame", [px + 16 * s, y, pw - 48 * s, rowH], { name: "Row", z: 3, background: color(38, 36, 52), cornerRadius: corner(10), clip, ...scrolls }));
    gui.push(node(`${id}.icon`, "ImageLabel", [px + 26 * s, y + 10 * s, 56 * s, 56 * s], { name: "Icon", z: 4, backgroundTransparency: 1, image: `rbxassetid://${asset}`, imageMode: 3, clip }));
    gui.push(node(`${id}.name`, "TextLabel", [px + 94 * s, y + 10 * s, 200 * s, 30 * s], { name: "ItemName", z: 4, backgroundTransparency: 1, text: name, textColor: color(245, 244, 250), textSize: 19 * s, textXAlignment: 0, fontFace: BOLD, clip }));
    gui.push(node(`${id}.price`, "TextLabel", [px + 94 * s, y + 40 * s, 200 * s, 24 * s], { name: "Price", z: 4, backgroundTransparency: 1, text: `${price} coins`, textColor: color(255, 210, 110), textSize: 16 * s, textXAlignment: 0, clip }));
    gui.push(node(id, "TextButton", [px + pw - 156 * s, y + 18 * s, 96 * s, 40 * s], {
      name: "Buy", z: 4, background: owned ? color(60, 70, 64) : c.pressed === id ? color(80, 170, 110) : color(98, 204, 130), cornerRadius: corner(8),
      text: owned ? "Owned" : "Buy", textColor: owned ? color(170, 190, 176) : color(14, 30, 20), textSize: 18 * s, fontFace: BOLD, clip, ...scrolls,
    }));
  });

  // Hotbar of ImageButtons.
  const slots = 5, size = 72 * s, gap = 12 * s, total = slots * size + (slots - 1) * gap;
  for (let i = 0; i < slots; i++) {
    const id = `hotbar.slot${i + 1}`;
    gui.push(node(id, "ImageButton", [W / 2 - total / 2 + i * (size + gap), H - size - 28 * s, size, size], {
      name: `Slot${i + 1}`, background: color(18, 18, 26), backgroundTransparency: 0.2, cornerRadius: corner(12),
      stroke: stroke(i === 0 ? [255, 255, 255] : [90, 88, 110], i === 0 ? 3 : 1.5, i === 0 ? 0 : 0.3), image: `rbxassetid://${101 + i}`, imageMode: 3,
    }));
    gui.push(node(`${id}.key`, "TextLabel", [W / 2 - total / 2 + i * (size + gap) + 6 * s, H - size - 24 * s, 20 * s, 20 * s], {
      name: "Key", z: 2, backgroundTransparency: 1, text: String(i + 1), textColor: color(220, 220, 230), textSize: 14 * s, textXAlignment: 0,
    }));
  }

  // Settings modal (higher DisplayOrder).
  if (c.settings) {
    const mw = 420 * s, mh = 260 * s, mx = W / 2 - mw / 2, my = H / 2 - mh / 2;
    gui.push(node("settings.dim", "Frame", [0, 0, W, H], { name: "Dim", displayOrder: 10, background: color(0, 0, 0), backgroundTransparency: 0.45 }));
    gui.push(node("settings", "Frame", [mx, my, mw, mh], { name: "Settings", displayOrder: 10, z: 2, background: color(30, 29, 42), cornerRadius: corner(16), stroke: stroke([188, 160, 255], 2, 0.3) }));
    gui.push(node("settings.title", "TextLabel", [mx + 24 * s, my + 18 * s, mw - 48 * s, 36 * s], { name: "Title", displayOrder: 10, z: 3, backgroundTransparency: 1, text: "Settings", textColor: color(255, 255, 255), textSize: 26 * s, textXAlignment: 0, fontFace: BOLD }));
    gui.push(node("settings.music.label", "TextLabel", [mx + 24 * s, my + 84 * s, 200 * s, 40 * s], { name: "MusicLabel", displayOrder: 10, z: 3, backgroundTransparency: 1, text: "Music", textColor: color(220, 218, 232), textSize: 20 * s, textXAlignment: 0 }));
    gui.push(node("settings.music", "TextButton", [mx + mw - 144 * s, my + 84 * s, 120 * s, 40 * s], { name: "MusicToggle", displayOrder: 10, z: 3, background: c.music ? color(98, 204, 130) : color(70, 68, 90), cornerRadius: corner(20), text: c.music ? "On" : "Off", textColor: color(14, 20, 18), textSize: 18 * s, fontFace: BOLD }));
    gui.push(node("settings.close", "TextButton", [mx + 24 * s, my + mh - 64 * s, mw - 48 * s, 44 * s], { name: "Close", displayOrder: 10, z: 3, background: color(188, 160, 255), cornerRadius: corner(10), text: "Close", textColor: color(19, 16, 29), textSize: 19 * s, fontFace: BOLD }));
  }

  return {
    version: 2, sequence: c.sample, viewport: [W, H], gui, parts: [], players: [{ name: "orbitfox", displayName: "Orbit", local: true }],
    textFocus: { ...c.focus }, textEditor: { ...c.editor }, skippedParts: 0, skippedGui: 0,
  } as RenderFrame;
}

function activate(c: Client, id: string) {
  if (id.startsWith("shop.item") && !c.owned.has(id)) {
    const price = ITEMS.find(([, , asset]) => id === `shop.item${asset}`)?.[1] ?? 0;
    if (c.coins >= price) {
      c.coins -= price;
      c.owned.add(id);
    }
  } else if (id === "hud.settings") c.settings = !c.settings;
  else if (id === "settings.close") c.settings = false;
  else if (id === "settings.music") c.music = !c.music;
  else if (id.startsWith("hotbar.")) c.coins += 5;
}

const fail = (message: string) => Promise.reject(message);

export async function mockUi(cmd: string, a: Rec): Promise<unknown> {
  const instance = Number(a.instance);
  const c = client(instance);
  switch (cmd) {
    case "ui_render": {
      (window as unknown as { __uiRenders: number }).__uiRenders = ((window as unknown as { __uiRenders?: number }).__uiRenders ?? 0) + 1;
      const replay = await replayFrames(c);
      if (replay) {
        // Step through the captured frames, a new one every 3 s.
        const index = Math.floor((Date.now() - c.started) / 3000) % replay.length;
        if (a.after && index === c.replayIndex && a.after === c.sample) return { ok: true, unchanged: true, sample: c.sample, age_ms: 20 };
        if (index !== c.replayIndex) c.sample++;
        c.replayIndex = index;
        return { ok: true, sample: c.sample, age_ms: 18, frame: replay[index] };
      }
      const second = Math.floor(Date.now() / 1000);
      if (second !== c.lastClock) {
        c.lastClock = second;
        c.sample++;
      }
      if (a.after && a.after === c.sample) return { ok: true, unchanged: true, sample: c.sample, age_ms: 12 };
      return { ok: true, sample: c.sample, age_ms: 12, frame: build(c) };
    }
    case "ui_display": {
      const size = a.display?.size;
      if (!Array.isArray(size) || size.length !== 2 || size.some((n: unknown) => !Number.isInteger(n) || (n as number) < 1 || (n as number) > 8192))
        return fail("Invalid display profile");
      actions.push({ instance, display: a.display });
      c.viewport = [size[0], size[1]];
      c.sample++;
      return { ok: true, display: a.display, state: "applied_local" };
    }
    case "ui_gui": {
      const action = a.action as Rec;
      actions.push({ instance, ...action });
      const id = String(action.id);
      c.sample++;
      switch (action.kind) {
        case "pointer_down":
          if (c.pointer) return fail("GUI target is unavailable for pointer input");
          c.pointer = id;
          c.pressed = id;
          return { ok: true, values: [] };
        case "pointer_up":
          if (c.pointer !== id) return fail("GUI pointer must begin on this target");
          c.pointer = null;
          c.pressed = null;
          activate(c, id);
          return { ok: true, values: [] };
        case "click":
          activate(c, id);
          return { ok: true, values: [] };
        case "text_focus":
          c.focus = { id, revision: c.focus.revision + 1 };
          c.editor = { revision: c.editor.revision + 1, cursor: new TextEncoder().encode(c.search).length + 1, anchor: -1 };
          return { ok: true, values: [], textFocus: { ...c.focus } };
        case "text_edit":
        case "text_select":
          if (action.revision !== c.focus.revision || c.focus.id !== id) return { ok: true, values: [], textFocus: { ...c.focus } };
          if (action.kind === "text_edit") c.search = String(action.text).slice(0, 40);
          if (action.cursor) c.editor = { revision: c.editor.revision, cursor: action.cursor, anchor: action.anchor };
          return { ok: true, values: [], textFocus: { ...c.focus } };
        case "text_blur":
          if (c.focus.id === id) c.focus = { id: "", revision: c.focus.revision + 1 };
          return { ok: true, values: [], textFocus: { ...c.focus } };
        case "text":
          c.search = String(action.text).slice(0, 40);
          return { ok: true, values: [] };
        case "wheel":
        case "scroll":
          if (id.startsWith("shop.item") || id === "shop.list") c.scroll += Number(action.delta?.[1]) || 0;
          return { ok: true, values: [] };
        default:
          return fail("Invalid GUI action");
      }
    }
    case "ui_asset": {
      const request = a.request as Rec;
      if (request.kind === "font") return fail("installed local visual asset is unavailable");
      if (params.get("ui") === "captured") {
        for (const load of Object.values(capturedAssets)) {
          const saved = (await load()) as Rec;
          if (saved?.request?.reference === request.reference) return saved.data;
        }
        return fail("asset is not referenced by the displayed frame");
      }
      if (request.kind !== "image") return fail("asset is not referenced by the displayed frame");
      return { ok: true, mime: "image/png", data: icon(String(request.reference)), width: 64, height: 64 };
    }
  }
  return null;
}

/** A small generated icon per asset id. */
function icon(reference: string): string {
  const n = Number(reference.match(/[0-9]+$/)?.[0] ?? 0);
  const canvas = document.createElement("canvas");
  canvas.width = canvas.height = 64;
  const g = canvas.getContext("2d")!;
  const hue = (n * 47) % 360;
  const grad = g.createLinearGradient(0, 0, 64, 64);
  grad.addColorStop(0, `hsl(${hue} 80% 70%)`);
  grad.addColorStop(1, `hsl(${(hue + 40) % 360} 70% 45%)`);
  g.fillStyle = grad;
  const shape = n % 3;
  g.beginPath();
  if (shape === 0) g.arc(32, 32, 26, 0, Math.PI * 2);
  else if (shape === 1) g.roundRect(8, 8, 48, 48, 12);
  else {
    g.moveTo(32, 5);
    g.lineTo(59, 56);
    g.lineTo(5, 56);
    g.closePath();
  }
  g.fill();
  g.fillStyle = "#ffffffcc";
  g.beginPath();
  g.arc(24, 24, 7, 0, Math.PI * 2);
  g.fill();
  return canvas.toDataURL("image/png").split(",")[1];
}
