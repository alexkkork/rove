// The "let Rove look" part of the report page: a command to paste in a
// terminal (it writes rove-diagnostics-<date>.json and shows it in Finder or
// File Explorer), and a drop zone that reads that file and fills the report in.
// Everything here happens in the browser; the file goes out only with the report.
import { AnimatePresence, motion } from "motion/react";
import { useRef, useState } from "react";
import { looksLikeCookie } from "../lib/report";
import { Icon } from "./Icon";

export interface Diagnostics {
  rove_diagnostics: 1;
  created: string;
  platform: "macos" | "linux" | "windows";
  os: string;
  arch: string;
  cpu: string;
  memory_mb: number | null;
  disk_free_mb: number | null;
  app: { installed: boolean; version: string; running: boolean; workers_running: number | null; cli: string };
  files: Record<string, number>;
  network: { host: string; status: number | null; ms: number | null }[];
  crashes: { name: string; time: string; text: string }[];
}

type Os = "macos" | "windows" | "linux";

const ORIGIN = "https://play.rove.wtf";
const COMMANDS: Record<Os, { label: string; where: string; command: string; shows: string }> = {
  macos: { label: "Mac", where: "Open Terminal (Spotlight, type Terminal), paste this and press Return:", command: `curl -fsSL ${ORIGIN}/diag.sh | bash`, shows: "Finder opens with the file selected." },
  windows: { label: "Windows", where: "Open PowerShell (Start, type PowerShell), paste this and press Enter:", command: `irm ${ORIGIN}/diag.ps1 | iex`, shows: "File Explorer opens with the file selected." },
  linux: { label: "Linux", where: "Open a terminal, paste this and press Enter:", command: `curl -fsSL ${ORIGIN}/diag.sh | bash`, shows: "Your file manager opens on the folder." },
};

function guessOs(): Os {
  const ua = navigator.userAgent;
  if (/Windows/i.test(ua)) return "windows";
  if (/Mac|iPhone|iPad/i.test(ua)) return "macos";
  return "linux";
}

const MAX_FILE = 600 * 1024;
const MAX_CRASH_TEXT = 12_000;

/** The file as Rove's command wrote it, or an error saying what is wrong. */
export function parseDiagnostics(raw: string): Diagnostics | string {
  if (looksLikeCookie(raw)) return "That file has a Roblox sign-in cookie in it. Don't send it; run the command again to get a clean one.";
  let value: unknown;
  try {
    value = JSON.parse(raw.replace(/^﻿/, ""));
  } catch {
    return "That isn't the file the command makes. Look for rove-diagnostics-….json.";
  }
  const d = value as Partial<Diagnostics>;
  if (!d || typeof d !== "object" || d.rove_diagnostics !== 1 || typeof d.os !== "string" || !d.app || !Array.isArray(d.network)) {
    return "That isn't the file the command makes. Look for rove-diagnostics-….json.";
  }
  const crashes = (Array.isArray(d.crashes) ? d.crashes : []).slice(0, 5).map((c) => ({
    name: String(c?.name ?? "").slice(0, 200),
    time: String(c?.time ?? "").slice(0, 40),
    text: String(c?.text ?? "").slice(0, MAX_CRASH_TEXT),
  }));
  return {
    rove_diagnostics: 1,
    created: String(d.created ?? "").slice(0, 40),
    platform: d.platform === "windows" || d.platform === "linux" ? d.platform : "macos",
    os: d.os.slice(0, 200),
    arch: String(d.arch ?? "").slice(0, 40),
    cpu: String(d.cpu ?? "").slice(0, 200),
    memory_mb: typeof d.memory_mb === "number" ? d.memory_mb : null,
    disk_free_mb: typeof d.disk_free_mb === "number" ? d.disk_free_mb : null,
    app: {
      installed: !!d.app.installed,
      version: String(d.app.version ?? "").slice(0, 60),
      running: !!d.app.running,
      workers_running: typeof d.app.workers_running === "number" ? d.app.workers_running : null,
      cli: String(d.app.cli ?? "").slice(0, 120),
    },
    files: Object.fromEntries(Object.entries(d.files ?? {}).filter(([, v]) => typeof v === "number").slice(0, 10)) as Record<string, number>,
    network: d.network.slice(0, 10).map((n) => ({ host: String(n?.host ?? "").slice(0, 120), status: typeof n?.status === "number" ? n.status : null, ms: typeof n?.ms === "number" ? n.ms : null })),
    crashes,
  };
}

const reached = (n: Diagnostics["network"][number]) => n.status !== null && n.status > 0 && n.status < 500;

/** What the report should say, worked out from the file. */
export function draftFromDiagnostics(d: Diagnostics): { kind: "crash" | "join" | "site" | null; text: string; urgent: boolean } {
  const lines: string[] = [];
  const offline = d.network.filter((n) => !reached(n));
  const rove = offline.filter((n) => !/roblox\.com$/.test(n.host));
  const roblox = offline.filter((n) => /roblox\.com$/.test(n.host));
  let kind: "crash" | "join" | "site" | null = null;
  if (d.crashes.length) {
    kind = "crash";
    const latest = d.crashes[0];
    const what = /"type"\s*:\s*"(EXC_[A-Z_]+)"/.exec(latest.text)?.[1] ?? /Exception code: (0x[0-9a-f]+)/i.exec(latest.text)?.[1] ?? /Faulting module name: ([^,\r\n]+)/i.exec(latest.text)?.[1];
    const at = Date.parse(latest.time);
    const when = Number.isNaN(at) ? "recently" : new Date(at).toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
    lines.push(`Rove crashed (${d.crashes.length} crash report${d.crashes.length === 1 ? "" : "s"} on this computer, the latest ${when}${what ? `: ${what}` : ""}).`);
  }
  if (rove.length) {
    kind ??= "site";
    lines.push(`This computer can't reach Rove's servers (${rove.map((n) => n.host).join(", ")}).`);
  }
  if (roblox.length) {
    kind ??= "join";
    lines.push(`This computer can't reach Roblox (${roblox.map((n) => n.host).join(", ")}).`);
  }
  if (!d.app.installed && d.platform !== "linux") lines.push("The Rove app isn't installed on this computer (I use the web version).");
  else if (d.app.installed && !d.app.running) lines.push("The Rove app was not running when I made the file.");
  if (d.disk_free_mb !== null && d.disk_free_mb < 1024) lines.push(`The disk is almost full (${d.disk_free_mb} MB free).`);
  lines.push("", "What I was doing when it went wrong: ");
  return { kind, text: lines.join("\n"), urgent: d.crashes.length > 0 };
}

/** Keeps what goes out with a report small. */
export function trimForReport(d: Diagnostics): Diagnostics {
  return { ...d, crashes: d.crashes.map((c) => ({ ...c, text: c.text.slice(0, 8000) })) };
}

export function DiagnosticsCard({ value, onLoad, onClear }: { value: Diagnostics | null; onLoad: (d: Diagnostics) => void; onClear: () => void }) {
  const [os, setOs] = useState<Os>(guessOs);
  const [open, setOpen] = useState(false);
  const [copied, setCopied] = useState(false);
  const [drag, setDrag] = useState(false);
  const [error, setError] = useState("");
  const input = useRef<HTMLInputElement>(null);
  const cmd = COMMANDS[os];

  const read = async (file: File | undefined) => {
    setError("");
    if (!file) return;
    if (file.size > MAX_FILE) return setError("That file is too big to be the one the command makes.");
    const parsed = parseDiagnostics(await file.text());
    if (typeof parsed === "string") return setError(parsed);
    onLoad(parsed);
  };
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(cmd.command);
      setCopied(true);
      setTimeout(() => setCopied(false), 1600);
    } catch {
      // The command is selectable as text too.
    }
  };

  if (value) {
    const offline = value.network.filter((n) => !reached(n)).length;
    return (
      <motion.div className="dg-card dg-loaded" initial={{ opacity: 0, y: 6 }} animate={{ opacity: 1, y: 0 }}>
        <span className="dg-mark ok"><Icon name="check" size={16} /></span>
        <div className="dg-sum">
          <b>Your computer's details are attached</b>
          <div className="dg-chips">
            <span>{value.os}</span>
            <span>{value.app.installed ? `Rove ${value.app.version || "app"}` : "no Rove app"}</span>
            <span className={value.crashes.length ? "warn" : ""}>{value.crashes.length ? `${value.crashes.length} crash report${value.crashes.length === 1 ? "" : "s"}` : "no crashes"}</span>
            <span className={offline ? "warn" : ""}>{offline ? `${offline} server${offline === 1 ? "" : "s"} unreachable` : "servers reachable"}</span>
          </div>
        </div>
        <button className="iconbtn" onClick={onClear} aria-label="Remove the details"><Icon name="x" size={14} /></button>
      </motion.div>
    );
  }

  return (
    <div
      className={`dg-card ${drag ? "drag" : ""}`}
      onDragOver={(e) => { e.preventDefault(); setDrag(true); }}
      onDragLeave={() => setDrag(false)}
      onDrop={(e) => { e.preventDefault(); setDrag(false); void read(e.dataTransfer.files[0]); }}
    >
      <div className="dg-head">
        <span className="dg-mark"><Icon name="terminal" size={16} /></span>
        <div>
          <b>Let Rove fill this in</b>
          <span>One command collects what's needed (your system, Rove's version, crash reports) into a file you drop here.</span>
        </div>
        <button className="btn sm ghost" onClick={() => setOpen(!open)} aria-expanded={open}>{open ? "hide" : "show me"}</button>
      </div>
      <AnimatePresence initial={false}>
        {open && (
          <motion.div className="dg-body" initial={{ height: 0, opacity: 0 }} animate={{ height: "auto", opacity: 1 }} exit={{ height: 0, opacity: 0 }} transition={{ duration: 0.25 }}>
            <div className="dg-os" role="tablist">
              {(Object.keys(COMMANDS) as Os[]).map((o) => (
                <button key={o} role="tab" aria-selected={os === o} className={os === o ? "on" : ""} onClick={() => setOs(o)}>{COMMANDS[o].label}</button>
              ))}
            </div>
            <ol className="dg-steps">
              <li>{cmd.where}
                <div className="dg-cmd">
                  <code className="mono">{cmd.command}</code>
                  <button className="btn sm" onClick={() => void copy()}><Icon name={copied ? "check" : "copy"} size={13} /> {copied ? "copied" : "copy"}</button>
                </div>
              </li>
              <li>{cmd.shows} It's called <span className="mono">rove-diagnostics-….json</span>.</li>
              <li>Drag it here, or <button className="dg-link" onClick={() => input.current?.click()}>choose it</button>.</li>
            </ol>
            <p className="dg-fine">
              It reads only Rove's own details: no accounts, cookies, passwords or scripts, and your user name is blanked out.
              Nothing is sent until you send the report. <a href={os === "windows" ? "/diag.ps1" : "/diag.sh"} target="_blank" rel="noreferrer">Read the script</a>.
            </p>
          </motion.div>
        )}
      </AnimatePresence>
      <button className="dg-drop" onClick={() => input.current?.click()}>
        <Icon name="upload" size={15} /> {drag ? "drop it" : "drop rove-diagnostics.json here"}
      </button>
      <input ref={input} type="file" accept=".json,application/json" hidden onChange={(e) => { void read(e.target.files?.[0]); e.target.value = ""; }} />
      {error && <p className="rp-error" style={{ margin: 0 }}>{error}</p>}
    </div>
  );
}
