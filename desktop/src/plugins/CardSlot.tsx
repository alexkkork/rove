// Plugins on a client card: buttons (drawn by Rove; clicks go to the
// plugin's background code) and panels (the plugin's own sandboxed frame,
// told which client it's on).
import { useState } from "react";
import { Icon } from "../components/Icon";
import { errorText } from "../lib/ipc";
import { useStore } from "../lib/store";
import type { Instance } from "../lib/types";
import { cardClick } from "./host";
import { PluginFrame } from "./PluginFrame";
import { usePlugins } from "./registry";

export function CardButtons({ inst }: { inst: Instance }) {
  const plugins = usePlugins((s) => s.plugins);
  const [busy, setBusy] = useState<string | null>(null);
  const buttons = plugins.filter((p) => p.enabled && p.manifest.card?.kind === "button");
  if (!buttons.length || inst.ended_at) return null;
  return (
    <>
      {buttons.map((p) => (
        <button key={p.manifest.id} className="btn sm ghost plugin-card-btn" disabled={busy === p.manifest.id} data-plugin={p.manifest.id}
          title={`${p.manifest.name} (plugin)`}
          onClick={() => {
            setBusy(p.manifest.id);
            cardClick(p.manifest.id, inst.id)
              .catch((e) => useStore.getState().toast("error", `${p.manifest.name} didn't respond`, errorText(e)))
              .finally(() => setTimeout(() => setBusy(null), 800));
          }}>
          <Icon name="bolt" size={13} /> {p.manifest.card!.label}
        </button>
      ))}
    </>
  );
}

export function CardPanels({ inst }: { inst: Instance }) {
  const plugins = usePlugins((s) => s.plugins);
  const panels = plugins.filter((p) => p.enabled && p.manifest.card?.kind === "panel");
  if (!panels.length || inst.ended_at) return null;
  return (
    <div className="plugin-card-panels">
      {panels.map((p) => (
        <div key={p.manifest.id} className="plugin-card-panel" title={`${p.manifest.name} (plugin)`}>
          {/* Always says whose panel this is, so a plugin can't pass for Rove. */}
          <div className="plugin-card-panel-head"><span>{p.manifest.card!.label}</span><span>plugin</span></div>
          <PluginFrame pluginId={p.manifest.id} entry="card" client={inst.id} height={p.manifest.card!.height ?? 120} />
        </div>
      ))}
    </div>
  );
}
