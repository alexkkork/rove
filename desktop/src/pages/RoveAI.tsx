// Rove AI: say what to join ("join doors", "play blox fruits") and Rove finds
// the game, picks your account, joins, and shows each step as it happens on
// the dot matrix: searching, finding a server, connecting, the world
// replicating, Luau starting, then a check. Every row is a real call.
import { AnimatePresence, motion } from "motion/react";
import { useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../components/Icon";
import { JoinPill, joinState, type JoinState } from "../components/JoinPill";
import { mb, shortJob } from "../lib/format";
import { call } from "../lib/ipc";
import { accountLabel, useStore } from "../lib/store";
import type { GameCard, Instance } from "../lib/types";

type Row = { id: number; call: string; res: string; state: "run" | "done" | "fail" | "hint" | "final" };
const SUGGEST = ["grow a garden", "blox fruits", "adopt me", "doors", "murder mystery 2", "steal a brainrot"];

const LEAD = /^(?:(?:hey|ok|yo)\s+)?(?:rove[,\s]+)?(?:(?:can|could) you\s+|please\s+|pls\s+)*(?:(?:get|put|take|drop|hop|send)\s+)?(?:me\s+)?(?:(?:join|play|launch|open|start)\s+)?(?:(?:into|in|to|on)\s+)?(?:(?:a|an|the)\s+)?/;
function parse(text: string): { type: "leave" } | { type: "join"; query: string } {
  const t = text.toLowerCase().trim();
  if (/^(leave|disconnect|quit|exit|stop)\b/.test(t)) return { type: "leave" };
  const query = t.replace(LEAD, "").replace(/[?.!]+$/, "").replace(/\s+(?:server|game|please|pls|for me)\b/g, "").trim();
  return { type: "join", query: query || t };
}

const IDLE: JoinState = { stage: "idle", tone: "violet", label: "Ready", progress: 0, still: true };
const fmt = (n: number) => n.toLocaleString("en-US");

export function RoveAI() {
  const accounts = useStore((s) => s.accounts);
  const settings = useStore((s) => s.settings);
  const instances = useStore((s) => s.instances);
  const launch = useStore((s) => s.launch);
  const stop = useStore((s) => s.stop);
  const go = useStore((s) => s.go);
  const setTargets = useStore((s) => s.setTargets);
  const [text, setText] = useState("");
  const [pill, setPill] = useState<JoinState>(IDLE);
  const [pillText, setPillText] = useState<string | undefined>();
  const [rows, setRows] = useState<Row[]>([]);
  const [busy, setBusy] = useState(false);
  const [watch, setWatch] = useState<{ id: number; game: GameCard } | null>(null);
  const run = useRef(0);
  const input = useRef<HTMLInputElement>(null);
  const account = useMemo(() => accounts.find((a) => a.status !== "expired") ?? accounts[0], [accounts]);

  const add = (call: string, state: Row["state"] = "run", res = "") => {
    const id = Math.random();
    setRows((r) => [...r, { id, call, res, state }]);
    return {
      note: (res: string) => setRows((r) => r.map((x) => (x.id === id ? { ...x, res } : x))),
      done: (res = "") => setRows((r) => r.map((x) => (x.id === id ? { ...x, res, state: "done" } : x))),
      fail: (res = "") => setRows((r) => r.map((x) => (x.id === id ? { ...x, res, state: "fail" } : x))),
    };
  };
  const say = (s: JoinState, t?: string) => { setPill(s); setPillText(t); };

  const reset = () => {
    run.current++;
    setBusy(false); setRows([]); setWatch(null); say(IDLE);
  };

  async function ask(raw: string) {
    const me = ++run.current;
    const alive = () => run.current === me;
    const intent = parse(raw);
    setRows([]); setWatch(null); setBusy(true);
    say({ stage: "thinking", tone: "violet", label: "Thinking", progress: 0 });
    await new Promise((r) => setTimeout(r, 650));
    if (!alive()) return;
    if (intent.type === "leave") {
      const mine = useStore.getState().instances.filter((i) => !i.ended_at && !i.sandbox).map((i) => i.id);
      if (mine.length) await stop(mine);
      add(mine.length ? `leave(${mine.join(", ")})` : "leave()", "done", mine.length ? "left" : "nothing running");
      setBusy(false); say(IDLE);
      return;
    }
    if (!account) {
      add("accounts.first()", "fail", "no account");
      add("add a Roblox account to join games", "hint");
      setBusy(false); say({ stage: "error", tone: "bad", label: "No account", progress: 0, still: true });
      return;
    }
    say({ stage: "searching", tone: "violet", label: "Searching", progress: 0 });
    const s = add(`search_games("${intent.query}")`);
    let game: GameCard | undefined;
    try {
      const found = await call<GameCard[]>("games_search", { query: intent.query });
      game = found[0];
    } catch (e) {
      if (!alive()) return;
      s.fail(String((e as Error)?.message ?? e).slice(0, 40));
      setBusy(false); say({ stage: "error", tone: "bad", label: "Search failed", progress: 0, still: true });
      return;
    }
    if (!alive()) return;
    if (!game) {
      s.fail("0 results");
      add(`try: ${SUGGEST.slice(0, 3).join(", ")}`, "hint");
      setBusy(false); say({ stage: "error", tone: "bad", label: "No game found", progress: 0, still: true });
      return;
    }
    s.done(`${game.name} · ${game.place_id}`);
    const before = Math.max(0, ...useStore.getState().instances.map((i) => i.id));
    const l = settings?.launch;
    const j = add(`launch(@${account.name} → ${game.place_id})`);
    const ok = await launch({
      accounts: [account.id], sandbox: 0, server_mode: "any", stagger_seconds: 0,
      target: { place_id: game.place_id, universe_id: game.universe_id, game_name: game.name, creator: game.creator, icon: game.icon },
      options: { lightweight: l?.lightweight ?? true, physics: l?.physics ?? true, lua_memory_mib: l?.lua_memory_mib ?? 256, minutes: l?.minutes ?? 0, endless: l?.endless, auto_rejoin: false },
    });
    if (!alive()) return;
    if (!ok) { j.fail("launch refused"); setBusy(false); say({ stage: "error", tone: "bad", label: "Join failed", progress: 0, still: true }); return; }
    j.done(accountLabel(account) || account.name);
    // the client shows up in the instance list within a moment
    const t0 = Date.now();
    while (alive() && Date.now() - t0 < 8000) {
      const inst = useStore.getState().instances.find((i) => i.id > before && !i.sandbox);
      if (inst) { setWatch({ id: inst.id, game }); return; }
      await new Promise((r) => setTimeout(r, 150));
    }
    if (alive()) { add("instances.wait()", "fail", "no client appeared"); setBusy(false); say({ stage: "error", tone: "bad", label: "Join failed", progress: 0, still: true }); }
  }

  // follow the client through its stages, one trace row per stage
  const inst = watch ? instances.find((i) => i.id === watch.id) : undefined;
  const lastStage = useRef<string>("");
  const rowFor = useRef<ReturnType<typeof add> | null>(null);
  const lastKey = useRef("");
  const [, tick] = useState(0);
  useEffect(() => {
    if (!watch) { lastStage.current = ""; lastKey.current = ""; rowFor.current = null; return; }
    const t = setInterval(() => tick((n) => n + 1), 120);
    return () => clearInterval(t);
  }, [watch]);
  useEffect(() => {
    if (!watch || !inst) return;
    const js = joinState(inst);
    if (js.stage !== lastStage.current) {
      rowFor.current?.done(doneNote(lastStage.current, inst));
      lastStage.current = js.stage;
      const label: Record<string, string> = {
        thinking: "auth · check the Roblox session",
        locating: `POST gamejoin · place ${watch.game.place_id}`,
        connecting: "QUIC handshake · login packets",
        replicating: "replicating world",
      };
      rowFor.current = label[js.stage] ? add(label[js.stage]) : null;
      if (js.stage === "joined") {
        add(`Joined ${watch.game.name}`, "final", "");
        setBusy(false);
      }
      if (js.stage === "error") {
        add(inst.end_reason ?? "the client stopped", "fail", "");
        setBusy(false);
      }
    }
    const key = `${js.stage}|${Math.round(js.progress * 100)}|${mb(inst.rss)}`;
    if (key === lastKey.current) return;
    lastKey.current = key;
    if (js.stage === "replicating") rowFor.current?.note(`${Math.round(js.progress * 100)}% · ${mb(inst.rss)} MB`);
    say(js, js.stage === "error" ? "Join failed" : undefined);
  });

  useEffect(() => { if (matchMedia("(pointer: fine)").matches) input.current?.focus(); }, []);

  const submit = () => {
    const t = text.trim();
    if (busy && !t) { if (inst && !inst.ended_at && !inst.luau_ready) void stop([inst.id]); reset(); return; }
    if (!t) return;
    setText("");
    void ask(t);
  };

  const final = rows.find((r) => r.state === "final");
  return (
    <div className="rai">
      <div className="rai-brand">rove <span>ai</span></div>
      <JoinPill state={pill} size="lg" text={pillText} />
      <ol className="rai-trace" aria-label="What Rove did">
        <AnimatePresence initial={false}>
          {rows.map((r) => (
            <motion.li key={r.id} className={r.state} initial={{ opacity: 0, y: 8 }} animate={{ opacity: 1, y: 0 }} transition={{ type: "spring", stiffness: 420, damping: 34 }}>
              <span className="dot" />
              <span className="call">{r.call}</span>
              <span className="res">
                {r === final && inst ? (
                  <>
                    {mb(inst.rss)} MB{inst.job_id ? ` · ${shortJob(inst.job_id)}` : ""}
                    <button type="button" className="rai-act" onClick={() => { setTargets([inst.id]); go("execute"); }}>run script</button>
                    <button type="button" className="rai-act" onClick={() => { void stop([inst.id]); reset(); }}>leave</button>
                  </>
                ) : r.res}
              </span>
            </motion.li>
          ))}
        </AnimatePresence>
      </ol>
      <form className={`rai-composer ${text.trim() ? "has-text" : ""} ${busy ? "busy" : ""}`} onSubmit={(e) => { e.preventDefault(); submit(); }} autoComplete="off">
        <input ref={input} value={text} onChange={(e) => setText(e.target.value)} placeholder="Tell Rove what to join…" aria-label="Tell Rove what to join" spellCheck={false}
          onKeyDown={(e) => { if (e.key === "Escape") reset(); }} />
        <button className="rai-go" type="submit" aria-label={busy && !text.trim() ? "Stop" : "Send"}>
          {busy && !text.trim() ? <svg width="12" height="12" viewBox="0 0 12 12"><rect width="12" height="12" rx="2.5" fill="currentColor" /></svg>
            : <svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round"><path d="M8 13V3M3.5 7.5 8 3l4.5 4.5" /></svg>}
        </button>
      </form>
      <div className="rai-chips">
        {SUGGEST.map((g) => <button key={g} type="button" onClick={() => void ask(`join ${g}`)}>{g}</button>)}
      </div>
      <p className="rai-note">
        {account ? <>Joins as <b>{accountLabel(account) || account.name}</b>. Say “leave” to leave.</>
          : <>Add a Roblox account first. <button type="button" className="rai-link" onClick={() => go("accounts")}><Icon name="users" size={12} /> accounts</button></>}
      </p>
    </div>
  );
}

function doneNote(stage: string, i: Instance): string {
  switch (stage) {
    case "thinking": return "signed in";
    case "locating": return "server found";
    case "connecting": return i.job_id ? `server ${shortJob(i.job_id)}` : "connected";
    case "replicating": return `${fmt(Math.round(i.rss / 1048576))} MB world`;
    default: return "";
  }
}
