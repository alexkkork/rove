// One sandboxed frame for a plugin entry (page, card panel or background),
// built and connected outside React so the sandbox attributes are in place
// before the frame loads anything.
import { useEffect, useRef, useState } from "react";
import type { EntryName } from "./manifest";
import { createFrame, frameDocument } from "./frame";
import { attach } from "./host";
import { usePlugins } from "./registry";

export function PluginFrame({ pluginId, entry, client = null, className, height }: {
  pluginId: string;
  entry: EntryName;
  client?: number | null;
  className?: string;
  /** Starting height; card panels can change it with rove.ui.resize. */
  height?: number;
}) {
  const box = useRef<HTMLDivElement>(null);
  const plugin = usePlugins((s) => s.plugins.find((p) => p.manifest.id === pluginId));
  const [h, setH] = useState(height);
  const [generation, setGeneration] = useState(0);
  // A new frame when the code or the network grants change (the CSP is fixed per frame).
  const nets = plugin?.granted.filter((g) => g.startsWith("net:")).join(",") ?? "";
  const live = !!plugin?.enabled;
  useEffect(() => {
    if (!plugin || !live || !box.current) return;
    const doc = frameDocument(plugin, entry);
    const frame = createFrame(plugin, entry, doc);
    const detach = attach(frame, pluginId, entry, doc, { client, onResize: setH, onReload: () => setGeneration((g) => g + 1) });
    box.current.appendChild(frame);
    return () => {
      detach();
      frame.remove();
    };
    // plugin.hash covers the code; nets the CSP.
  }, [pluginId, plugin?.hash, entry, client, nets, live, generation]); // eslint-disable-line react-hooks/exhaustive-deps
  return <div ref={box} className={`plugin-frame-box ${className ?? ""}`} style={h ? { height: h } : undefined} />;
}
