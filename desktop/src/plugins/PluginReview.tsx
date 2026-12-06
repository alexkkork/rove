// The install / update review: what the plugin adds, every permission it
// asks for (new ones marked on an update), its fingerprint and its full
// source. Nothing is installed or granted until the user clicks.
import { useState } from "react";
import { Modal } from "../components/Controls";
import { Icon } from "../components/Icon";
import { errorText } from "../lib/ipc";
import { useStore } from "../lib/store";
import { permissionInfo, sourceFiles, type Manifest } from "./manifest";
import { originText, usePlugins, type Pending, type PluginOrigin } from "./registry";

export function PluginReview() {
  const pending = usePlugins((s) => s.pending);
  const review = usePlugins((s) => s.review);
  const install = usePlugins((s) => s.install);
  const toast = useStore((s) => s.toast);
  if (!pending) return null;
  const m = pending.manifest;
  const update = !!pending.existing;
  const same = update && pending.existing!.hash === pending.hash;
  const risky = m.permissions.some((p) => permissionInfo(p).risk === "danger");
  const go = () => {
    try {
      install(pending);
      toast("ok", update ? `${m.name} updated` : `${m.name} installed`, m.page ? `Its page "${m.page.title}" is in the nav.` : undefined);
    } catch (e) {
      toast("error", "Not installed", errorText(e));
    }
  };
  return (
    <Modal open onClose={() => review(null)} width={720} className="plugin-review"
      title={<>{update ? "Update" : "Install"} {m.name}<span className="accent">?</span></>}
      subtitle={<>version {m.version}{update && ` (installed: ${pending.existing!.manifest.version})`}{m.author && ` · by ${m.author}`} · {originText(pending.origin)}</>}
      footer={
        <>
          <span className="mono faint plugin-hash" title="Fingerprint of everything this plugin runs">#{pending.hash}</span>
          <span className="grow" />
          <button className="btn" onClick={() => review(null)}>cancel</button>
          <button className="btn primary" data-testid="plugin-approve" onClick={go} disabled={same}>
            {same ? "already up to date" : update ? (pending.added.length ? "approve and update" : "update") : "install"}
          </button>
        </>
      }>
      <PluginSummary manifest={m} added={pending.added} origin={pending.origin} />
      {risky && (
        <div className="plugin-warn">
          <Icon name="shield" size={15} />
          <span>Only install this if you trust its author. It can run code in your clients, as your Roblox accounts.</span>
        </div>
      )}
      <SourceView manifest={m} />
    </Modal>
  );
}

/** What it adds and what it may do. */
export function PluginSummary({ manifest: m, added = [], origin }: { manifest: Manifest; added?: string[]; origin?: PluginOrigin }) {
  const adds: string[] = [];
  if (m.page) adds.push(`a page, "${m.page.title}"`);
  if (m.card) adds.push(m.card.kind === "button" ? `a "${m.card.label}" button on client cards` : `a "${m.card.label}" panel on client cards`);
  if (m.onJoin) adds.push("a Luau script that runs when a client joins");
  if (m.skills?.length) adds.push(`${m.skills.length} Rove AI skill${m.skills.length > 1 ? "s" : ""} (third-party: ${m.skills.map((s) => s.name).join(", ")})`);
  if (m.background) adds.push("background code (runs while it's on)");
  return (
    <div className="plugin-summary">
      {m.description && <p className="plugin-desc">{m.description}</p>}
      <div className="label">adds</div>
      <ul className="plugin-adds">{adds.map((a) => <li key={a}>{a}</li>)}</ul>
      <div className="label">permissions</div>
      {m.permissions.length === 0 ? (
        <p className="faint plugin-none">None. It can only show its own UI and keep its own data.</p>
      ) : (
        <ul className="plugin-perms">
          {m.permissions.map((p) => {
            const info = permissionInfo(p);
            return (
              <li key={p} className={`risk-${info.risk}`} data-perm={p}>
                <span className="plugin-perm-dot" />
                <div>
                  <b>{info.label}</b>{added.includes(p) && <span className="plugin-new">new</span>}
                  <small>{info.detail}</small>
                </div>
              </li>
            );
          })}
        </ul>
      )}
      <p className="plugin-never">
        <Icon name="lock" size={13} /> Plugins run in a sealed frame. They never see your Roblox cookies, sign-ins, Rove session or other plugins,
        and can't reach the internet{m.permissions.some((p) => p.startsWith("net:")) ? " except the domains above" : ""}.{origin?.kind === "url" ? " Updates only install when you approve them." : ""}
      </p>
    </div>
  );
}

export function SourceView({ manifest }: { manifest: Manifest }) {
  const files = sourceFiles(manifest);
  const [tab, setTab] = useState(files.length > 1 ? 1 : 0);
  const f = files[Math.min(tab, files.length - 1)];
  return (
    <div className="plugin-source">
      <div className="plugin-source-tabs" role="tablist">
        {files.map((x, i) => (
          <button key={x.name} role="tab" aria-selected={i === tab} onClick={() => setTab(i)} className="mono">{x.name}</button>
        ))}
        <span className="grow" />
        <span className="mono faint">{f.text.split("\n").length} line{f.text.includes("\n") ? "s" : ""}</span>
      </div>
      <pre className="plugin-code selectable mono">{f.text}</pre>
    </div>
  );
}

/** Opens the review for a pending install, or says why it can't. */
export async function startReview(load: () => Promise<Pending>) {
  try {
    usePlugins.getState().review(await load());
  } catch (e) {
    useStore.getState().toast("error", "Couldn't open that plugin", errorText(e));
  }
}
