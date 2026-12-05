import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type * as Monaco from "monaco-editor";
import { followWidth, narrowOptions } from "../components/Editor";
import { Icon } from "../components/Icon";
import { call, errorText, inApp, inWeb } from "../lib/ipc";
import { modKey } from "../lib/platform";
import { useStore } from "../lib/store";

// The workspace your scripts read and write (writefile, readfile, listfiles,
// makefolder…). On the web it lives on Rove's server, linked to this
// browser's profile; in the app it is the data folder's `workspace`.

type Entry = { path: string; kind: "file" | "folder"; size: number; modified: number };
type Listing = { entries: Entry[]; used: number; limit: number; file_limit: number; keep_days: number };
type Opened = { path: string; size: number; text?: string; base64?: string; too_large?: boolean };
type Node = Entry & { name: string; depth: number; children: Node[] };

const TEXT_LIMIT = 4 * 1024 * 1024;

function tree(entries: Entry[]): Node[] {
  const root: Node[] = [];
  const byPath = new Map<string, Node>();
  const sorted = [...entries].sort((a, b) => a.path.split("/").length - b.path.split("/").length);
  for (const e of sorted) {
    const parts = e.path.split("/");
    const node: Node = { ...e, name: parts[parts.length - 1], depth: parts.length - 1, children: [] };
    byPath.set(e.path, node);
    const parent = byPath.get(parts.slice(0, -1).join("/"));
    (parent ? parent.children : root).push(node);
  }
  const order = (list: Node[]) => {
    list.sort((a, b) => (a.kind === b.kind ? a.name.localeCompare(b.name, undefined, { numeric: true }) : a.kind === "folder" ? -1 : 1));
    list.forEach((n) => order(n.children));
  };
  order(root);
  return root;
}

function language(path: string) {
  return /\.(luau|lua)$/i.test(path) ? "luau" : "plaintext";
}

function bytes(n: number) {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(n < 10240 ? 1 : 0)} KB`;
  return `${(n / 1024 / 1024).toFixed(n < 100 * 1024 * 1024 ? 1 : 0)} MB`;
}

function ago(ms: number) {
  const s = Math.max(0, (Date.now() - ms) / 1000);
  if (s < 60) return "just now";
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  if (s < 86400) return `${Math.floor(s / 3600)} h ago`;
  return `${Math.floor(s / 86400)} d ago`;
}

function saveBlob(name: string, blob: Blob) {
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = name;
  document.body.appendChild(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 2000);
}

async function download(path: string) {
  const name = path.split("/").pop() || "file";
  if (inWeb) {
    const { webDownload } = await import("../lib/web");
    saveBlob(name, await webDownload(path));
    return;
  }
  const b64 = await call<string>("file_bytes", { path });
  const raw = Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
  saveBlob(name, new Blob([raw]));
}

async function upload(path: string, file: File) {
  if (inWeb) {
    const { webUpload } = await import("../lib/web");
    return webUpload(path, file);
  }
  const buf = new Uint8Array(await file.arrayBuffer());
  let bin = "";
  for (let i = 0; i < buf.length; i += 0x8000) bin += String.fromCharCode(...buf.subarray(i, i + 0x8000));
  await call("file_write", { path, base64: btoa(bin) });
}

export function Files() {
  const toast = useStore((s) => s.toast);
  const [listing, setListing] = useState<Listing | null>(null);
  const [error, setError] = useState("");
  const [open, setOpen] = useState<Set<string>>(() => new Set());
  const [selected, setSelected] = useState<string>("");
  const [file, setFile] = useState<Opened | null>(null);
  const [dirty, setDirty] = useState(false);
  const [busy, setBusy] = useState(false);
  const [naming, setNaming] = useState<{ kind: "file" | "folder" | "rename"; at: string; value: string } | null>(null);
  const [drop, setDrop] = useState("");
  const [filter, setFilter] = useState("");
  /** Phones show the tree or the open file, not both. */
  const [view, setView] = useState<"tree" | "file">("tree");
  const host = useRef<HTMLDivElement>(null);
  const editor = useRef<Monaco.editor.IStandaloneCodeEditor | null>(null);
  const fileRef = useRef<Opened | null>(null);
  fileRef.current = file;
  const dirtyRef = useRef(false);
  dirtyRef.current = dirty;

  const refresh = useCallback(async () => {
    try {
      setListing(await call<Listing>("files_list"));
      setError("");
    } catch (e) {
      setError(errorText(e));
    }
  }, []);

  useEffect(() => {
    void refresh();
    // Scripts in your clients write here too: keep the tree current.
    const t = window.setInterval(() => {
      if (!document.hidden) void refresh();
    }, 4000);
    return () => window.clearInterval(t);
  }, [refresh]);

  const entries = listing?.entries ?? [];
  const nodes = useMemo(() => tree(entries), [entries]);
  const shown = useMemo(() => {
    const q = filter.trim().toLowerCase();
    if (!q) return null;
    return entries.filter((e) => e.kind === "file" && e.path.toLowerCase().includes(q));
  }, [entries, filter]);

  // The editor: created once, one model per opened file.
  useEffect(() => {
    let disposed = false;
    let unfollow = () => {};
    (async () => {
      const { setupLuau } = await import("../lib/luau");
      if (disposed || !host.current) return;
      const monaco = setupLuau() as unknown as typeof Monaco;
      const ed = monaco.editor.create(host.current, {
        theme: "rove",
        fontFamily: "RoveCode, ui-monospace, Menlo, monospace",
        fontSize: 13.5,
        lineHeight: 22,
        minimap: { enabled: false },
        scrollBeyondLastLine: false,
        smoothScrolling: true,
        automaticLayout: true,
        fixedOverflowWidgets: true,
        tabSize: 4,
        lineNumbersMinChars: 3,
        renderLineHighlight: "all",
        ...narrowOptions(14),
      });
      ed.onDidChangeModelContent(() => setDirty(true));
      editor.current = ed;
      unfollow = followWidth(ed, 14);
    })();
    return () => {
      disposed = true;
      unfollow();
      editor.current?.getModel()?.dispose();
      editor.current?.dispose();
      editor.current = null;
    };
  }, []);

  const showInEditor = async (opened: Opened) => {
    const { setupLuau } = await import("../lib/luau");
    const monaco = setupLuau() as unknown as typeof Monaco;
    const ed = editor.current;
    if (!ed) return;
    const old = ed.getModel();
    const text = opened.text ?? "";
    ed.setModel(monaco.editor.createModel(text, language(opened.path)));
    old?.dispose();
    ed.updateOptions({ readOnly: opened.text === undefined });
    setDirty(false);
  };

  const openFile = async (path: string, focus = false) => {
    if (dirtyRef.current && fileRef.current && !confirm(`Discard your changes to ${fileRef.current.path}?`)) return;
    setSelected(path);
    try {
      const opened = await call<Opened>("file_read", { path });
      setFile(opened);
      setView("file");
      await showInEditor(opened);
      if (focus) editor.current?.focus();
    } catch (e) {
      toast("error", "Could not open that file", errorText(e));
    }
  };

  const save = async () => {
    const f = fileRef.current;
    const ed = editor.current;
    if (!f || f.text === undefined || !ed) return;
    const text = ed.getValue();
    if (new Blob([text]).size > TEXT_LIMIT) return toast("error", "Too big to save here", "Download it, edit it, and upload it instead.");
    setBusy(true);
    try {
      await call("file_write", { path: f.path, text });
      setFile({ ...f, text, size: new Blob([text]).size });
      setDirty(false);
      void refresh();
    } catch (e) {
      toast("error", "Could not save", errorText(e));
    } finally {
      setBusy(false);
    }
  };

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (modKey(e) && e.key.toLowerCase() === "s") {
        e.preventDefault();
        void save();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  });

  const folderOf = (path: string) => {
    const e = entries.find((x) => x.path === path);
    if (!path) return "";
    return e?.kind === "folder" ? path : path.split("/").slice(0, -1).join("/");
  };

  const submitName = async () => {
    if (!naming) return;
    const value = naming.value.trim().replace(/^\/+|\/+$/g, "");
    setNaming(null);
    if (!value) return;
    try {
      if (naming.kind === "rename") {
        const to = [naming.at.split("/").slice(0, -1).join("/"), value].filter(Boolean).join("/");
        if (to === naming.at) return;
        await call("file_rename", { from: naming.at, to });
        if (fileRef.current?.path === naming.at) setFile({ ...fileRef.current, path: to });
        setSelected(to);
      } else {
        const path = [naming.at, value].filter(Boolean).join("/");
        if (naming.kind === "folder") {
          await call("folder_make", { path });
          setOpen((s) => new Set(s).add(path));
        } else {
          await call("file_write", { path, text: "" });
          await refresh();
          await openFile(path, true);
        }
        if (naming.at) setOpen((s) => new Set(s).add(naming.at));
      }
      await refresh();
    } catch (e) {
      toast("error", "Could not do that", errorText(e));
    }
  };

  const remove = async (path: string) => {
    const e = entries.find((x) => x.path === path);
    if (!e) return;
    const what = e.kind === "folder" ? `the folder ${path} and everything in it` : path;
    if (!confirm(`Delete ${what}? This can't be undone.`)) return;
    try {
      await call("file_delete", { path });
      if (fileRef.current && (fileRef.current.path === path || fileRef.current.path.startsWith(`${path}/`))) {
        setFile(null);
        setDirty(false);
        editor.current?.setValue("");
      }
      setSelected("");
      await refresh();
    } catch (err) {
      toast("error", "Could not delete it", errorText(err));
    }
  };

  const uploadInto = async (folder: string, list: FileList | File[]) => {
    const files = [...list];
    if (!files.length) return;
    const limit = listing?.file_limit ?? 100 * 1024 * 1024;
    setBusy(true);
    let done = 0;
    for (const f of files) {
      if (f.size > limit) {
        toast("error", `${f.name} is too big`, `Files can be up to ${bytes(limit)}.`);
        continue;
      }
      try {
        await upload([folder, f.name].filter(Boolean).join("/"), f);
        done++;
      } catch (e) {
        toast("error", `Could not upload ${f.name}`, errorText(e));
      }
    }
    setBusy(false);
    if (folder) setOpen((s) => new Set(s).add(folder));
    if (done) toast("ok", done === 1 ? "Uploaded" : `Uploaded ${done} files`);
    await refresh();
  };

  const pickUpload = (folder: string) => {
    const input = document.createElement("input");
    input.type = "file";
    input.multiple = true;
    input.onchange = () => input.files && void uploadInto(folder, input.files);
    input.click();
  };

  const startName = (kind: "file" | "folder") => {
    const at = folderOf(selected);
    setNaming({ kind, at, value: "" });
    if (at) setOpen((s) => new Set(s).add(at));
  };

  const row = (n: Node): React.ReactNode => {
    const isOpen = open.has(n.path);
    const renaming = naming?.kind === "rename" && naming.at === n.path;
    return (
      <div key={n.path}>
        <div
          className={`fx-row ${selected === n.path ? "on" : ""} ${drop === n.path ? "drop" : ""}`}
          style={{ ["--d" as string]: n.depth }}
          onClick={() => {
            if (n.kind === "folder") {
              setSelected(n.path);
              setOpen((s) => {
                const next = new Set(s);
                if (next.has(n.path)) next.delete(n.path);
                else next.add(n.path);
                return next;
              });
            } else void openFile(n.path);
          }}
          onDoubleClick={() => setNaming({ kind: "rename", at: n.path, value: n.name })}
          onDragOver={(e) => {
            if (n.kind !== "folder" || !e.dataTransfer.types.includes("Files")) return;
            e.preventDefault();
            e.stopPropagation();
            setDrop(n.path);
          }}
          onDragLeave={() => setDrop("")}
          onDrop={(e) => {
            if (n.kind !== "folder") return;
            e.preventDefault();
            e.stopPropagation();
            setDrop("");
            void uploadInto(n.path, e.dataTransfer.files);
          }}
        >
          <span className="fx-twist">{n.kind === "folder" ? <Icon name={isOpen ? "chevronDown" : "chevronRight"} size={13} /> : null}</span>
          <Icon name={n.kind === "folder" ? "folder" : "file"} size={14} />
          {renaming ? (
            <NameInput value={naming.value} onChange={(value) => setNaming({ ...naming, value })} onDone={submitName} onCancel={() => setNaming(null)} />
          ) : (
            <span className="fx-name">{n.name}</span>
          )}
          {n.kind === "file" && !renaming && <span className="fx-size">{bytes(n.size)}</span>}
          <span className="fx-row-actions" onClick={(e) => e.stopPropagation()}>
            {n.kind === "folder" ? (
              <button title="Upload into this folder" onClick={() => pickUpload(n.path)}><Icon name="upload" size={13} /></button>
            ) : (
              <button title="Download" onClick={() => void download(n.path).catch((e) => toast("error", "Could not download", errorText(e)))}><Icon name="external" size={13} /></button>
            )}
            <button title="Rename" onClick={() => setNaming({ kind: "rename", at: n.path, value: n.name })}><Icon name="edit" size={13} /></button>
            <button title="Delete" onClick={() => void remove(n.path)}><Icon name="trash" size={13} /></button>
          </span>
        </div>
        {n.kind === "folder" && isOpen && (
          <>
            {naming && naming.kind !== "rename" && naming.at === n.path && <NewRow depth={n.depth + 1} naming={naming} setNaming={setNaming} submit={submitName} />}
            {n.children.map(row)}
            {!n.children.length && !(naming && naming.at === n.path) && <div className="fx-empty" style={{ ["--d" as string]: n.depth + 1 }}>empty</div>}
          </>
        )}
      </div>
    );
  };

  const used = listing?.used ?? 0;
  const limit = listing?.limit ?? 256 * 1024 * 1024;
  const fileCount = entries.filter((e) => e.kind === "file").length;
  const where = inWeb
    ? `Kept on Rove's server for this browser's profile while you open Rove at least once every ${listing?.keep_days ?? 7} days.`
    : inApp
      ? "Saved in Rove's data folder, under workspace."
      : "A preview: files aren't saved.";

  return (
    <div className="page exec-page files-page">
      <div className="exec-head">
        <div>
          <h1 className="page-title">files<span className="accent">.</span></h1>
          <div className="page-sub">Everything your scripts save with writefile, shared by all your clients. <span className="faint">{where}</span></div>
        </div>
      </div>
      <div className="fx" data-view={view}>
        <aside
          className={`fx-side ${drop === "/" ? "drop-root" : ""}`}
          onDragOver={(e) => {
            if (!e.dataTransfer.types.includes("Files")) return;
            e.preventDefault();
            if (!drop) setDrop("/");
          }}
          onDragLeave={(e) => {
            if (!e.currentTarget.contains(e.relatedTarget as globalThis.Node | null)) setDrop("");
          }}
          onDrop={(e) => {
            e.preventDefault();
            setDrop("");
            void uploadInto("", e.dataTransfer.files);
          }}
        >
          <div className="fx-actions">
            <span className="fx-sect">workspace</span>
            <button title="New file" onClick={() => startName("file")}><Icon name="file" size={14} /></button>
            <button title="New folder" onClick={() => startName("folder")}><Icon name="folder" size={14} /></button>
            <button title="Upload files" onClick={() => pickUpload(folderOf(selected))}><Icon name="upload" size={14} /></button>
            <button title="Refresh" onClick={() => void refresh()}><Icon name="refresh" size={14} /></button>
            <button title="Collapse all" onClick={() => setOpen(new Set())}><Icon name="minus" size={14} /></button>
          </div>
          <div className="fx-filter">
            <Icon name="search" size={13} />
            <input placeholder="Find a file" value={filter} onChange={(e) => setFilter(e.target.value)} spellCheck={false} />
            {filter && <button onClick={() => setFilter("")}><Icon name="x" size={12} /></button>}
          </div>
          <div className="fx-tree" onClick={(e) => e.target === e.currentTarget && setSelected("")}>
            {error && <div className="fx-note bad">{error}</div>}
            {!listing && !error && <div className="fx-note">loading…</div>}
            {naming && naming.kind !== "rename" && naming.at === "" && <NewRow depth={0} naming={naming} setNaming={setNaming} submit={submitName} />}
            {shown
              ? shown.map((e) => (
                  <div key={e.path} className={`fx-row ${selected === e.path ? "on" : ""}`} style={{ ["--d" as string]: 0 }} onClick={() => void openFile(e.path)}>
                    <span className="fx-twist" />
                    <Icon name="file" size={14} />
                    <span className="fx-name">{e.path}</span>
                    <span className="fx-size">{bytes(e.size)}</span>
                  </div>
                ))
              : nodes.map(row)}
            {listing && !entries.length && !naming && (
              <div className="fx-note">
                Nothing here yet. Run <span className="mono">writefile("hello.txt", "hi")</span> in a client, or drop files here.
              </div>
            )}
          </div>
          <div className="fx-usage">
            <div className="fx-bar"><span style={{ width: `${Math.min(100, (used / limit) * 100)}%` }} /></div>
            <div className="fx-usage-text"><span>{fileCount} files · {bytes(used)}</span><span className="faint">of {bytes(limit)}</span></div>
          </div>
        </aside>
        <section className="fx-main">
          <div className="fx-tabbar">
            <button className="fx-back" onClick={() => setView("tree")} aria-label="Back to the files"><Icon name="chevronRight" size={16} /></button>
            {file ? (
              <>
                <Icon name="file" size={14} />
                <span className="fx-path mono">{file.path}{dirty && <span className="accent"> ●</span>}</span>
                <span className="faint fx-meta">{bytes(file.size)}{entries.find((e) => e.path === file.path) ? ` · saved ${ago(entries.find((e) => e.path === file.path)!.modified)}` : ""}</span>
                <span className="fx-tab-actions">
                  <button className="btn sm" aria-label="Download" onClick={() => void download(file.path).catch((e) => toast("error", "Could not download", errorText(e)))}><Icon name="external" size={13} /> <span className="fx-btn-text">download</span></button>
                  {file.text !== undefined && (
                    <button className="btn sm primary" disabled={!dirty || busy} onClick={() => void save()}><Icon name="check" size={13} /> save</button>
                  )}
                </span>
              </>
            ) : (
              <span className="faint">Pick a file to view or edit it.</span>
            )}
          </div>
          <div className="fx-editor">
            <div ref={host} className="fx-monaco" style={{ visibility: file && file.text !== undefined ? "visible" : "hidden" }} />
            {file && file.text === undefined && (
              <div className="fx-binary">
                <Icon name="file" size={28} />
                <div>{file.too_large ? "This file is too big to show here." : "This file isn't text."}</div>
                <button className="btn sm" onClick={() => void download(file.path).catch((e) => toast("error", "Could not download", errorText(e)))}><Icon name="external" size={13} /> download {bytes(file.size)}</button>
              </div>
            )}
            {!file && (
              <div className="fx-binary faint">
                <Icon name="folder" size={28} />
                <div>Your workspace</div>
              </div>
            )}
          </div>
        </section>
      </div>
    </div>
  );
}

function NameInput({ value, onChange, onDone, onCancel }: { value: string; onChange: (v: string) => void; onDone: () => void; onCancel: () => void }) {
  return (
    <input
      className="fx-input"
      autoFocus
      value={value}
      spellCheck={false}
      onClick={(e) => e.stopPropagation()}
      onChange={(e) => onChange(e.target.value)}
      onBlur={onDone}
      onKeyDown={(e) => {
        if (e.key === "Enter") onDone();
        if (e.key === "Escape") onCancel();
      }}
    />
  );
}

function NewRow({ depth, naming, setNaming, submit }: {
  depth: number;
  naming: { kind: "file" | "folder" | "rename"; at: string; value: string };
  setNaming: (n: { kind: "file" | "folder" | "rename"; at: string; value: string } | null) => void;
  submit: () => void;
}) {
  return (
    <div className="fx-row on" style={{ ["--d" as string]: depth }}>
      <span className="fx-twist" />
      <Icon name={naming.kind === "folder" ? "folder" : "file"} size={14} />
      <NameInput value={naming.value} onChange={(value) => setNaming({ ...naming, value })} onDone={submit} onCancel={() => setNaming(null)} />
    </div>
  );
}
