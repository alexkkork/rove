// A plugin's page (its tab in the nav): a thin Rove bar saying whose page
// this is and what it may do, then the plugin's sandboxed frame.
import { Icon } from "../components/Icon";
import { useStore } from "../lib/store";
import { permissionInfo } from "./manifest";
import { PluginFrame } from "./PluginFrame";
import { usePlugins } from "./registry";
import "../styles/plugins.css";

export function PluginPageView() {
  const open = usePlugins((s) => s.open);
  const plugin = usePlugins((s) => s.plugins.find((p) => p.manifest.id === s.open));
  const go = useStore((s) => s.go);
  if (!plugin || !plugin.manifest.page || !plugin.enabled) {
    return (
      <div className="page">
        <div className="card plugin-empty">
          {open ? "That plugin is off or was removed." : "No plugin page is open."} <button className="btn sm" onClick={() => go("plugins")}>plugins</button>
        </div>
      </div>
    );
  }
  const m = plugin.manifest;
  return (
    <div className="plugin-page">
      <div className="plugin-page-bar">
        <span className="plugin-badge sm">{m.name.slice(0, 1).toUpperCase()}</span>
        <b>{m.name}</b>
        <span className="plugin-kind">third-party plugin</span>
        <span className="plugin-page-perms">
          {plugin.granted.map((p) => <span key={p} className={`plugin-chip risk-${permissionInfo(p).risk}`} title={permissionInfo(p).detail}>{permissionInfo(p).label.toLowerCase()}</span>)}
        </span>
        <span className="grow" />
        <button className="btn sm ghost" onClick={() => go("plugins")}><Icon name="settings" size={13} /> manage</button>
      </div>
      <PluginFrame pluginId={m.id} entry="page" className="plugin-page-frame" />
    </div>
  );
}
