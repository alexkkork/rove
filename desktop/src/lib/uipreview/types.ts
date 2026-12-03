// Shapes of the render frame the client sends for its GUI (the same JSON the
// `rove` CLI's /api/runtime/render returns; see rust-client/src/rust_host/gui.rs).
// Only the fields the UI preview reads are typed; anything else passes through.

export interface Color3 { $color3: [number, number, number] }
export interface Vector2 { $vector2: [number, number] }

export interface FontFace { family?: string; weight?: number; style?: number }

export interface Gradient {
  type?: number;
  offset: [number, number];
  rotation: number;
  scale: number;
  tile?: number;
  colors: number[][];
  alpha: number[][];
}

export interface Stroke {
  color?: Color3;
  thickness?: number;
  transparency?: number;
  position?: number;
  offset?: number;
  join?: number;
  gradient?: Gradient;
  scaled?: boolean;
}

export interface RichRun {
  text: string;
  style: {
    weight?: number; style?: number; size?: number; sizeScale?: number; underline?: boolean; strike?: boolean;
    color?: number[]; transparency?: number; mark?: number[]; markTransparency?: number;
    stroke?: { color: number[]; thickness: number; transparency: number; sizing?: string };
  };
  fontFace?: FontFace;
  marker?: boolean;
}

export interface GuiNode {
  id: string;
  class: string;
  name: string;
  /** [x, y, width, height, rotation°] in client screen pixels. */
  box: [number, number, number, number, number];
  /** Visible rectangle after ancestor clipping (ScrollingFrame, ClipsDescendants). */
  clip?: [number, number, number, number] | null;
  interactive?: boolean;
  pointerTarget?: string | null;
  background?: Color3;
  backgroundTransparency?: number;
  backgroundGradient?: Gradient | null;
  cornerRadius?: number;
  stroke?: Stroke;
  borderStrokes?: Stroke[];
  textOutline?: Stroke;
  legacyTextStroke?: Stroke;
  z?: number;
  displayOrder?: number;
  text?: string;
  contentText?: string;
  richRuns?: RichRun[] | null;
  textColor?: Color3;
  textTransparency?: number;
  textSize?: number;
  textScale?: number;
  textScaled?: boolean;
  textWrapped?: boolean;
  textXAlignment?: number;
  textYAlignment?: number;
  textDirection?: number;
  textTruncate?: number;
  textSizeConstraint?: [number, number];
  maxVisibleGraphemes?: number;
  lineHeight?: number;
  fontFace?: FontFace;
  placeholderText?: string;
  placeholderColor?: Color3;
  clearTextOnFocus?: boolean;
  textEditable?: boolean;
  multiLine?: boolean;
  image?: string;
  imageHover?: string;
  imagePressed?: string;
  imageColor?: Color3;
  imageTransparency?: number;
  imageMode?: number;
  imageRect?: Vector2;
  imageOffset?: Vector2;
  imageTile?: [number, number];
  imageSlice?: { $rect: [Vector2, Vector2] };
  imageSliceScale?: number;
  imagePixelated?: boolean;
  imageLoadToken?: string;
  imageLoaded?: boolean;
  imageButtonEnabled?: boolean;
  scrollTarget?: unknown;
  wheelTarget?: unknown;
  scrollViewport?: [number, number];
  [extra: string]: unknown;
}

export interface TextFocus { id: string | null; revision: number }
export interface TextEditor { revision: number; cursor: number; anchor: number }

export interface RenderFrame {
  version?: number;
  sequence?: number;
  viewport?: [number, number];
  gui: GuiNode[];
  parts?: unknown[];
  players?: { name: string; displayName: string; local: boolean }[];
  textFocus?: TextFocus;
  textEditor?: TextEditor;
  [extra: string]: unknown;
}

export interface RenderReply {
  ok?: boolean;
  frame?: RenderFrame;
  sample?: number | null;
  unchanged?: boolean;
  pending?: boolean;
  message?: string;
  age_ms?: number;
  error?: string;
}

export type GuiAction = Record<string, unknown> & { id: string; kind: string };
