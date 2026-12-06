// Nav tabs for enabled plugins that add a page.
import { useShallow } from "zustand/react/shallow";
import { useStore } from "../lib/store";
import { usePlugins } from "./registry";

export interface PluginTab { id: string; title: string; name: string; current: boolean; open: () => void }

export function usePluginTabs(): PluginTab[] {
  const page = useStore((s) => s.page);
  const open = usePlugins((s) => s.open);
  const pages = usePlugins(useShallow((s) => s.plugins.filter((p) => p.enabled && p.manifest.page)));
  return pages.map((p) => ({
    id: p.manifest.id,
    title: p.manifest.page!.title,
    name: p.manifest.name,
    current: page === "plugin" && open === p.manifest.id,
    open: () => {
      usePlugins.getState().openPage(p.manifest.id);
      useStore.getState().go("plugin");
    },
  }));
}
