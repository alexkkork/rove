export type Page = "ai" | "home" | "accounts" | "play" | "servers" | "execute" | "files" | "monitor" | "uipreview" | "settings";

export interface AppInfo {
  version: string;
  worker: string;
  worker_found: boolean;
  data_dir: string;
  vault_error: string | null;
  platform: string;
  arch: string;
  /** Rove on the web only. */
  web?: { idle_minutes: number; max_clients: number; owner?: boolean };
}

export interface Account {
  id: string;
  user_id: number;
  name: string;
  display_name: string;
  alias: string;
  note: string;
  group: string;
  color: string;
  favorite: boolean;
  order: number;
  added_at: number;
  checked_at: number;
  status: "valid" | "expired" | "unchecked" | string;
  robux: number | null;
}

export interface Presence {
  user_id: number;
  kind: number;
  location: string;
  place_id: number | null;
  job_id: string | null;
  universe_id?: number | null;
}

export interface Instance {
  id: number;
  account_id: string | null;
  label: string;
  sandbox: boolean;
  user_name: string | null;
  display_name: string | null;
  user_id: number | null;
  place_id: number | null;
  job_id: string | null;
  private: boolean;
  game_name: string | null;
  phase: string;
  status: string;
  luau_ready: boolean;
  rss: number;
  peak: number;
  cpu: number;
  rtt_ms: number | null;
  active_jobs: number;
  started_at: number;
  connected_at: number | null;
  ended_at: number | null;
  end_reason: string | null;
  failed: boolean;
  rejoin_at: number | null;
  generation: number;
  pending: number;
  ram: number[];
}

export interface LogLine {
  seq: number;
  instance: number;
  ts: number;
  level: "print" | "warn" | "error" | "result" | "input" | "notice" | "debug" | "job" | string;
  text: string;
}

export interface GameCard {
  place_id: number;
  universe_id: number | null;
  name: string;
  creator: string;
  verified: boolean;
  players: number | null;
  approval: number | null;
  icon: string | null;
}

export interface GameDetails {
  place_id: number;
  universe_id: number;
  name: string;
  description: string;
  creator: string;
  verified: boolean;
  playing: number;
  visits: number;
  max_players: number;
  favorites: number;
  approval: number | null;
  genre: string;
  updated: string;
  icon: string | null;
  thumbnail: string | null;
}

export interface GameRef {
  place_id: number;
  universe_id: number | null;
  name: string;
  creator: string;
  icon: string | null;
  last_played: number;
}

export interface Server {
  id: string;
  playing: number;
  max_players: number;
  fps: number | null;
  ping: number | null;
}

export interface ScriptMeta {
  id: string;
  name: string;
  autoexec: boolean;
  created: number;
  updated: number;
}

export interface Batch {
  id: string;
  total: number;
  launched: number;
  failed: number;
  done: boolean;
  cancelled: boolean;
  current: string;
  note: string;
}

export interface Settings {
  launch: {
    lightweight: boolean;
    physics: boolean;
    lua_memory_mib: number;
    minutes: number;
    stagger_seconds: number;
    auto_rejoin: boolean;
    endless: boolean;
    server_mode: ServerMode;
  };
  execution: { autoexec: boolean; clear_on_run: boolean };
  appearance: { accent: Accent; cursor: boolean; grain: boolean; reduced_motion: boolean; sounds: boolean };
  onboarding: { completed: boolean; skipped: boolean };
  /** hwid: what clients send as Rove-Fingerprint. */
  identity: { hwid: string };
}

export type ServerMode = "any" | "same" | "spread" | "job";
export type Accent = "lavender" | "teal" | "rose" | "amber" | "ice";

export interface LaunchRequest {
  accounts: string[];
  /** Rove on the web, owner vault: launch by filter / first N instead of ids. */
  selection?: { ids?: string[]; filter?: object; first?: number; exclude?: string[] };
  sandbox: number;
  target: {
    place_id?: number | null;
    universe_id?: number | null;
    job_id?: string | null;
    private_link?: string | null;
    game_name?: string | null;
    creator?: string | null;
    icon?: string | null;
  };
  server_mode: ServerMode;
  options: { lightweight: boolean; physics: boolean; lua_memory_mib: number; minutes: number; auto_rejoin: boolean; endless?: boolean };
  stagger_seconds: number;
}

/** joinable: game and server visible; game: game only; hidden: in a game, nothing visible. */
export type FriendStatus = "joinable" | "game" | "hidden" | "online" | "studio" | "offline";

export interface Friend {
  user_id: number;
  name: string;
  display_name: string;
  avatar: string | null;
  presence: Presence | null;
  game: string | null;
  status: FriendStatus;
}

export interface FriendsPage {
  total: number;
  in_game: number;
  online: number;
  offset: number;
  next: number | null;
  friends: Friend[];
}

export interface PrivateServerInfo {
  universe_id: number;
  root_place_id: number;
  available: boolean;
  /** Robux per month; 0 is free. */
  price: number;
  limit: number;
  owned: { id: number; name: string; playing: number; max_players: number }[];
  robux: number | null;
}

export interface PrivateServerLink {
  id: number;
  name: string;
  place_id: number;
  /** Secret: anyone with it can join. Never log it. */
  link: string;
}

// ---------- UI preview (ui_render / ui_gui / ui_asset / ui_display) ----------
// Payloads are the same as the `rove` CLI's local session UI
// (/api/runtime/render, /gui, /render-asset, /display), so the renderer and
// input code from ui/local-session.js port unchanged.

/** ui_render args: `{instance, after?, parts?}`; `parts` (default false) keeps the 3D parts. */

/** One GUI object in a frame, in screen pixels. Extra fields vary by class. */
export interface UiGuiObject {
  id: string;
  class: string;
  name: string;
  /** [x, y, width, height, rotation] */
  box: [number, number, number, number, number];
  z: number;
  displayOrder?: number;
  text: string;
  image: string;
  interactive: boolean;
  /** The GuiButton a pointer on this object goes to ("" for none). */
  pointerTarget: string;
  [key: string]: unknown;
}

export interface UiFrame {
  version: number;
  sequence: number;
  /** The client's screen size [width, height]. */
  viewport: [number, number];
  gui: UiGuiObject[];
  parts: unknown[];
  players: { name: string; displayName: string; local: boolean }[];
  drawings?: unknown;
  /** The focused TextBox, if any (id null when none). */
  textFocus?: { id: string | null; revision: number };
  textEditor?: { revision: number; cursor: number; anchor: number };
  skippedGui: number;
  skippedParts: number;
  [key: string]: unknown;
}

/** ui_render: a new frame, or `unchanged` when it is still sample `after`. */
export type UiRenderReply =
  | { ok: true; frame: UiFrame; sample: number; age_ms: number; unchanged?: undefined }
  | { ok: true; unchanged: true; sample: number; age_ms: number; frame?: undefined };

/** ui_gui actions (validated like the local session UI's validate_gui). */
export type UiGuiAction =
  | { kind: "click" | "pointer_down" | "pointer_up" | "text_focus"; id: string }
  | { kind: "text"; id: string; text: string }
  | { kind: "text_edit"; id: string; revision: number; text: string; editorRevision?: number; cursor?: number; anchor?: number }
  | { kind: "text_select"; id: string; revision: number; editorRevision: number; cursor: number; anchor: number }
  | { kind: "text_blur"; id: string; revision: number; submitted: boolean }
  | { kind: "scroll"; id: string; delta: [number, number] }
  | { kind: "wheel"; id: string; delta: [number, number]; position: [number, number]; steps: number };

/** ui_asset request: an image or mesh by reference, or a font face. At most 2 KiB. */
export type UiAssetRequest =
  | { kind: "image" | "texture" | "mesh"; reference: string }
  | { kind: "font"; reference: string; weight: number; style: number };

/** ui_asset reply: for images/textures `{ok, mime, data}` with `data` base64 (images add width/height when known). */
export interface UiAssetReply {
  ok: boolean;
  mime?: string;
  data?: string;
  width?: number;
  height?: number;
  [key: string]: unknown;
}

/** ui_display: the viewer's stage size in pixels (each 1..8192). */
export interface UiDisplay {
  size: [number, number];
}
