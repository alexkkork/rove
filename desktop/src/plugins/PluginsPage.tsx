// The Plugins page: install from a link, a file or pasted text; the
// installed plugins with their permissions (revocable one by one), on/off,
// update, share, source and remove; what they did lately; the examples.
import { AnimatePresence, motion } from "motion/react";
import { useRef, useState } from "react";
import { Modal, Switch } from "../components/Controls";
import { Icon } from "../components/Icon";
import { inApp } from "../lib/ipc";
import { useStore } from "../lib/store";
import { EXAMPLES, STARTER } from "./examples";
import { permissionInfo } from "./manifest";
import { PluginSummary, SourceView, startReview } from "./PluginReview";
import { originText, prepare, prepareUrl, usePlugins, type InstalledPlugin } from "./registry";
import { shareLink } from "./share";
import "../styles/plugins.css";

export function PluginsPage() {
  const plugins = usePlugins((s) => s.plugins);
  const [url, setUrl] = useState("");
  const [paste, setPaste] = useState<string | null>(null);
  const file = useRef<HTMLInputElement>(null);
  const installed = new Set(plugins.map((p) => p.manifest.id));
  const fromUrl = () => {
    const u = url.trim();
    if (!u) return;
    void startReview(() => prepareUrl(u)).then(() => setUrl(""));
  };
  const fromFile = async (f: File | undefined) => {
    if (!f) return;
    const text = f.size > 1_000_000 ? "" : await f.text();
    void startReview(() => (text ? prepare(text, { kind: "file", name: f.name }, null) : Promise.reject(new Error("That file is too big for a plugin"))));
    if (file.current) file.current.value = "";
  };
  return (
    <div className="page plugins-page">
      <div className="page-head">
        <div>
          <h1 className="page-title">plugins<span className="accent">.</span></h1>
          <div className="page-sub">Pages, client-card buttons, on-join scripts and Rove AI skills, made by anyone. Each runs sealed off from Rove and gets only the permissions you approve.</div>
        </div>
      </div>

      <section className="card plugin-install">
        <div className="plugin-install-row">
          <Icon name="link" size={15} />
          <input className="input mono" placeholder="https://… link to a plugin file (.json)" value={url} onChange={(e) => setUrl(e.target.value)}
            onKeyDown={(e) => e.key === "Enter" && fromUrl()} aria-label="Plugin link" />
          <button className="btn primary" onClick={fromUrl} disabled={!url.trim()}>open</button>
        </div>
        <div className="plugin-install-alt">
          <button className="btn sm ghost" onClick={() => file.current?.click()}><Icon name="file" size={14} /> open a file</button>
          <button className="btn sm ghost" onClick={() => setPaste("")}><Icon name="edit" size={14} /> paste</button>
          <button className="btn sm ghost" onClick={() => setPaste(JSON.stringify(STARTER, null, 2))}><Icon name="plus" size={14} /> starter template</button>
          <span className="grow" />
          <a className="plugin-docs" href="https://docs.rove.wtf/plugins" target="_blank" rel="noopener noreferrer">writing plugins <Icon name="external" size={11} /></a>
        </div>
        <input ref={file} type="file" accept=".json,application/json" hidden onChange={(e) => void fromFile(e.target.files?.[0])} />
        {inApp && <p className="faint plugin-note">The desktop app installs plugins from files; links work on Rove on the web.</p>}
      </section>

      <div className="section-head"><span className="label">installed · {plugins.length}</span></div>
      {plugins.length === 0 ? (
        <div className="card plugin-empty">No plugins yet. Try one of the examples below, or open a plugin someone shared.</div>
      ) : (
        <div className="plugin-list">
          <AnimatePresence initial={false}>
            {plugins.map((p) => <Installed key={p.manifest.id} plugin={p} />)}
          </AnimatePresence>
        </div>
      )}

      <div className="section-head"><span className="label">examples</span></div>
      <div className="plugin-examples">
        {EXAMPLES.map((x) => (
          <div key={x.id} className="card plugin-example">
            <div className="plugin-example-top">
              <span className="plugin-kind">{x.kind}</span>
              {installed.has(x.id) && <span className="plugin-kind on">installed</span>}
            </div>
            <b>{String(x.manifest.name)}</b>
            <p>{x.blurb}</p>
            <div className="plugin-perm-chips">
              {(x.manifest.permissions as string[]).map((p) => <span key={p} className={`plugin-chip risk-${permissionInfo(p).risk}`}>{p}</span>)}
            </div>
            <button className="btn sm" data-example={x.id} onClick={() => void startReview(() => prepare(JSON.stringify(x.manifest), { kind: "builtin" }, null))}>
              <Icon name={installed.has(x.id) ? "refresh" : "plus"} size={13} /> {installed.has(x.id) ? "reinstall" : "review and install"}
            </button>
          </div>
        ))}
      </div>

      <Activity />

      <Modal open={paste != null} onClose={() => setPaste(null)} width={680} title="Paste a plugin file" subtitle="The whole JSON file. You'll see what it asks for before anything is installed."
        footer={<><span className="grow" /><button className="btn" onClick={() => setPaste(null)}>cancel</button>
          <button className="btn primary" disabled={!paste?.trim()} onClick={() => { const text = paste ?? ""; setPaste(null); void startReview(() => prepare(text, { kind: "file", name: "pasted text" }, null)); }}>review</button></>}>
        <textarea className="textarea mono plugin-paste" spellCheck={false} value={paste ?? ""} onChange={(e) => setPaste(e.target.value)} placeholder='{ "rove_plugin": 1, "id": "…" }' />
      </Modal>
    </div>
  );
}

function Installed({ plugin: p }: { plugin: InstalledPlugin }) {
  const m = p.manifest;
  const { setEnabled, setGranted, remove, openPage } = usePlugins.getState();
  const go = useStore((s) => s.go);
  const toast = useStore((s) => s.toast);
  const [source, setSource] = useState(false);
  const [removing, setRemoving] = useState(false);
  const share = () => {
    const link = shareLink(p);
    if (!link) return toast("info", "Too big to share as a link", "Host the plugin file somewhere (a gist works) and share that link.");
    navigator.clipboard.writeText(link).then(() => toast("ok", "Link copied", "It opens this plugin's install screen."), () => toast("info", "Sharing link", link));
  };
  const update = () => p.origin.kind === "url" && void startReview(() => prepareUrl((p.origin as { url: string }).url));
  return (
    <motion.article layout className={`card plugin-item ${p.enabled ? "" : "off"}`} data-plugin={m.id}
      initial={{ opacity: 0, y: 8 }} animate={{ opacity: 1, y: 0 }} exit={{ opacity: 0, scale: 0.98 }}>
      <div className="plugin-item-head">
        <span className="plugin-badge">{m.name.slice(0, 1).toUpperCase()}</span>
        <div className="grow plugin-item-title">
          <b>{m.name}</b> <span className="mono faint">v{m.version}</span>
          <div className="plugin-item-sub">{m.author ? `by ${m.author} · ` : ""}{originText(p.origin)}</div>
        </div>
        <Switch on={p.enabled} onChange={(on) => setEnabled(m.id, on)} label={p.enabled ? "on" : "off"} />
      </div>
      {p.stopped && <div className="plugin-stopped"><Icon name="shield" size={13} /> {p.stopped}</div>}
      {m.description && <p className="plugin-item-desc">{m.description}</p>}
      {m.permissions.length > 0 && (
        <div className="plugin-grants">
          {m.permissions.map((perm) => {
            const info = permissionInfo(perm);
            const on = p.granted.includes(perm);
            return (
              <button key={perm} className={`plugin-grant risk-${info.risk} ${on ? "on" : ""}`} data-perm={perm} aria-pressed={on}
                title={`${info.detail} Click to ${on ? "revoke" : "grant again"}.`} onClick={() => setGranted(m.id, perm, !on)}>
                <span className="plugin-perm-dot" />{info.label}{!on && <em>revoked</em>}
              </button>
            );
          })}
        </div>
      )}
      <div className="plugin-item-actions">
        {m.page && <button className="btn sm" disabled={!p.enabled} onClick={() => { openPage(m.id); go("plugin"); }}><Icon name="arrowUpRight" size={13} /> open</button>}
        <button className="btn sm ghost" onClick={() => setSource(true)}><Icon name="code" size={13} /> source</button>
        {p.origin.kind === "url" && <button className="btn sm ghost" onClick={update}><Icon name="refresh" size={13} /> check for update</button>}
        <button className="btn sm ghost" onClick={share}><Icon name="link" size={13} /> share</button>
        <span className="grow" />
        <button className="btn sm ghost danger" onClick={() => setRemoving(true)}><Icon name="trash" size={13} /> remove</button>
      </div>
      <Modal open={source} onClose={() => setSource(false)} width={760} title={`${m.name} · source`} subtitle={<>v{m.version} · {originText(p.origin)} · <span className="mono">#{p.hash}</span></>}>
        <PluginSummary manifest={m} origin={p.origin} />
        <SourceView manifest={m} />
      </Modal>
      <Modal open={removing} onClose={() => setRemoving(false)} width={460} title={`Remove ${m.name}?`} subtitle="Its data on this device goes too."
        footer={<><span className="grow" /><button className="btn" onClick={() => setRemoving(false)}>cancel</button>
          <button className="btn danger primary" onClick={() => { setRemoving(false); remove(m.id); toast("ok", `${m.name} removed`); }}>remove</button></>}>
        <p className="faint" style={{ margin: 0 }}>You can install it again later from {originText(p.origin).replace(/^from /, "")}.</p>
      </Modal>
    </motion.article>
  );
}

function Activity() {
  const activity = usePlugins((s) => s.activity);
  const plugins = usePlugins((s) => s.plugins);
  if (!activity.length) return null;
  const name = (id: string) => plugins.find((p) => p.manifest.id === id)?.manifest.name ?? id;
  return (
    <>
      <div className="section-head"><span className="label">what plugins did · this session</span></div>
      <div className="card plugin-activity">
        {activity.slice(0, 30).map((a, i) => (
          <div key={`${a.at}-${i}`} className="plugin-activity-row">
            <span className="mono faint">{new Date(a.at).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" })}</span>
            <b>{name(a.plugin)}</b>
            <span className="muted">{a.text}</span>
          </div>
        ))}
      </div>
    </>
  );
}
