import { useEffect, useMemo, useRef, useState } from "react";
import { call } from "../lib/ipc";
import { useStore } from "../lib/store";
import "../styles/chat-feed.css";

// The in-game chat Rove keeps for each account and place (every message a
// client saw or sent, the last 2,000 per place), read from the profile's chat
// folder. Live clients come first; places with kept history follow, so the
// chat of a game you left stays readable.

type Entry = {
  kind?: string; time?: number; channel?: string; from?: string | null; display_name?: string | null; user_id?: number | null;
  text?: string; prefix?: string; status?: string; message_id?: string; place_id?: number | null; job_id?: string | null;
};
type Place = { user_id: number; place_id: number; messages: number; last_time: number };
type History = { places: Place[]; messages: Entry[] };

const key = (user: number, place: number) => `${user}:${place}`;
const clock = (t?: number) => (t ? new Date(t * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }) : "");
const day = (t?: number) => (t ? new Date(t * 1000).toLocaleDateString([], { month: "short", day: "numeric" }) : "");

export function ChatFeed() {
  const instances = useStore((s) => s.instances);
  const accounts = useStore((s) => s.accounts);
  const [data, setData] = useState<History>({ places: [], messages: [] });
  const [chosen, setChosen] = useState<string>("");
  const feed = useRef<HTMLDivElement>(null);
  const pinned = useRef(true);

  const live = instances.filter((i) => !i.ended_at && !i.sandbox && i.user_id && i.place_id);
  const nameOf = (user: number) => {
    const i = instances.find((x) => x.user_id === user);
    const a = accounts.find((x) => x.user_id === user);
    return i?.display_name ?? a?.display_name ?? a?.name ?? i?.user_name ?? `user ${user}`;
  };
  const gameOf = (place: number) => instances.find((x) => x.place_id === place && x.game_name)?.game_name ?? `place ${place}`;

  const options = useMemo(() => {
    const seen = new Set<string>();
    const out: { value: string; label: string }[] = [];
    for (const i of live) {
      const k = key(i.user_id!, i.place_id!);
      if (seen.has(k)) continue;
      seen.add(k);
      out.push({ value: k, label: `client #${i.id} · ${nameOf(i.user_id!)} · ${i.game_name ?? `place ${i.place_id}`}` });
    }
    for (const p of data.places) {
      const k = key(p.user_id, p.place_id);
      if (seen.has(k)) continue;
      seen.add(k);
      out.push({ value: k, label: `${nameOf(p.user_id)} · ${gameOf(p.place_id)} · ${p.messages} kept, ${day(p.last_time)}` });
    }
    return out;
  }, [live.map((i) => i.id).join(","), data.places, accounts]); // eslint-disable-line react-hooks/exhaustive-deps

  const selected = chosen && options.some((o) => o.value === chosen) ? chosen : options[0]?.value ?? "";

  useEffect(() => {
    let stop = false;
    const pull = async () => {
      const [user, place] = selected ? selected.split(":").map(Number) : [undefined, undefined];
      try {
        const h = await call<History>("chat_history", { userId: user ?? null, placeId: place ?? null, since: null, limit: 400 });
        if (!stop && h) setData({ places: h.places ?? [], messages: h.messages ?? [] });
      } catch {
        /* an older backend has no chat history */
      }
    };
    void pull();
    const t = setInterval(pull, 3000);
    return () => { stop = true; clearInterval(t); };
  }, [selected]);

  // our own message shows once: the server's copy replaces the one we sent
  const messages = useMemo(() => {
    const delivered = new Set(data.messages.filter((m) => m.kind === "received" && m.message_id).map((m) => m.message_id));
    return data.messages.filter((m) => !(m.kind === "sent" && m.message_id && delivered.has(m.message_id)));
  }, [data.messages]);
  const me = selected ? Number(selected.split(":")[0]) : 0;

  useEffect(() => {
    const el = feed.current;
    if (el && pinned.current) el.scrollTop = el.scrollHeight;
  }, [messages.length, selected]);

  return (
    <div className="card chat-feed" style={{ marginTop: 18 }}>
      <div className="chat-feed-head">
        <div>
          <div className="chat-feed-title">chat<span className="accent">.</span></div>
          <div className="chat-feed-sub">Everything your clients saw and said in chat, kept per account and game (the last 2,000 messages each).</div>
        </div>
        {options.length > 0 && (
          <select className="chat-feed-pick" value={selected} onChange={(e) => { pinned.current = true; setChosen(e.target.value); }}>
            {options.map((o) => <option key={o.value} value={o.value}>{o.label}</option>)}
          </select>
        )}
      </div>
      <div
        className="chat-feed-list"
        ref={feed}
        onScroll={(e) => { const el = e.currentTarget; pinned.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24; }}
      >
        {!options.length && <div className="chat-feed-empty">No chat yet. Join a game and what players say shows up here, and stays after you leave.</div>}
        {options.length > 0 && !messages.length && <div className="chat-feed-empty">Nothing said here yet.</div>}
        {messages.map((m, n) => {
          const prev = messages[n - 1];
          const newServer = prev && m.job_id && prev.job_id && m.job_id !== prev.job_id;
          const mine = m.user_id === me && me > 0;
          const who = m.from ? (m.display_name && m.display_name !== m.from ? `${m.display_name} @${m.from}` : m.from) : "system";
          return (
            <div key={`${m.message_id ?? ""}${n}`}>
              {newServer && <div className="chat-feed-sep">new server · {day(m.time)} {clock(m.time)}</div>}
              <div className={`chat-line${mine ? " mine" : ""}${m.from ? "" : " system"}`}>
                <span className="chat-time">{clock(m.time)}</span>
                <span className="chat-who">{who}</span>
                <span className="chat-text">
                  {m.text}
                  {m.status && m.status !== "Success" && <em className="chat-status"> {m.status}</em>}
                  {m.channel && m.channel !== "RBXGeneral" && <em className="chat-status"> {m.channel}</em>}
                </span>
              </div>
            </div>
          );
        })}
      </div>
    </div>
  );
}
