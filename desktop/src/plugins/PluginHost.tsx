// Mounted once in the app: plugins' background frames (hidden), their
// on-join scripts, sharing links (#plugin=...) and the install review.
import { useEffect } from "react";
import { PluginFrame } from "./PluginFrame";
import { PluginReview, startReview } from "./PluginReview";
import { startOnJoin } from "./onjoin";
import { prepare, prepareUrl, usePlugins } from "./registry";
import { linkTarget } from "./share";
import "../styles/plugins.css";

export function PluginHost() {
  const plugins = usePlugins((s) => s.plugins);
  useEffect(() => startOnJoin(), []);
  useEffect(() => {
    const open = () => {
      const target = linkTarget(location.hash);
      if (!target) return;
      history.replaceState(null, "", location.pathname + location.search);
      void startReview(() => ("url" in target ? prepareUrl(target.url) : prepare(target.file, { kind: "file", name: "a shared link" }, null)));
    };
    open();
    addEventListener("hashchange", open);
    return () => removeEventListener("hashchange", open);
  }, []);
  const background = plugins.filter((p) => p.enabled && p.manifest.background);
  return (
    <>
      <div className="plugin-background" aria-hidden>
        {background.map((p) => <PluginFrame key={p.manifest.id} pluginId={p.manifest.id} entry="background" />)}
      </div>
      <PluginReview />
    </>
  );
}
