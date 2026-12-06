// The editor's background worker: checks scripts with luau-check.wasm (so
// typing never waits for the parser) and formats them with StyLua, which it
// only downloads the first time someone formats.
import { LuauChecker, pack, type PackedAnalysis } from "./analyzer.ts";
import { reindent } from "./indent.ts";
import checkWasm from "./luau-check.wasm?url";

export type WorkerRequest =
  | { type: "globals"; names: string[] }
  | { type: "check"; id: string; version: number; text: string }
  | { type: "format"; id: number; text: string; tabSize: number; insertSpaces: boolean };
export type WorkerResponse =
  | { type: "checked"; id: string; version: number; analysis: PackedAnalysis }
  | { type: "formatted"; id: number; text?: string; error?: string; fallback?: boolean; ms: number };

let checker: Promise<LuauChecker> | null = null;
let globals: string[] = [];
const getChecker = () => (checker ??= fetch(checkWasm).then((r) => r.arrayBuffer()).then(LuauChecker.load).then((c) => (c.setGlobals(globals), c)));

type StyLua = typeof import("@johnnymorganz/stylua/web");
let stylua: Promise<StyLua> | null = null;
const getStylua = () => (stylua ??= (async () => {
  const [mod, url] = await Promise.all([import("@johnnymorganz/stylua/web"), import("@johnnymorganz/stylua/stylua_lib_bg.wasm?url")]);
  await mod.default({ module_or_path: url.default });
  return mod;
})());

const post = (m: WorkerResponse, transfer: Transferable[] = []) => (self as unknown as Worker).postMessage(m, transfer);

async function format(m: Extract<WorkerRequest, { type: "format" }>) {
  const t0 = performance.now();
  let s: StyLua;
  try {
    s = await getStylua();
  } catch {
    // No WebAssembly formatter: re-indent only.
    stylua = null;
    return post({ type: "formatted", id: m.id, text: reindent(m.text, m.insertSpaces ? " ".repeat(m.tabSize) : "\t"), fallback: true, ms: performance.now() - t0 });
  }
  const config = s.Config.new();
  config.syntax = s.LuaVersion.Luau;
  config.indent_type = m.insertSpaces ? s.IndentType.Spaces : s.IndentType.Tabs;
  config.indent_width = m.tabSize;
  config.column_width = 120;
  // formatCode takes the config (wasm-bindgen moves it), so it isn't freed here.
  try {
    const text = s.formatCode(m.text, config, undefined, s.OutputVerification.None);
    post({ type: "formatted", id: m.id, text, ms: performance.now() - t0 });
  } catch (e) {
    post({ type: "formatted", id: m.id, error: String((e as Error)?.message ?? e), ms: performance.now() - t0 });
  }
}

self.onmessage = async (e: MessageEvent<WorkerRequest>) => {
  const m = e.data;
  if (m.type === "globals") {
    globals = m.names;
    if (checker) (await checker).setGlobals(globals);
  } else if (m.type === "check") {
    const analysis = pack(await (await getChecker()).check(m.text));
    post({ type: "checked", id: m.id, version: m.version, analysis }, [analysis.ints.buffer]);
  } else if (m.type === "format") {
    await format(m);
  }
};
