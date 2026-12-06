// Client output in the app, kept outside React state: a combined ring and one
// ring per client, each a fixed size, so a client printing thousands of lines
// a second costs a few array writes per line and no copies. Views read the
// rings directly and re-render on `version`, which changes at most once per
// animation frame (less often under load).
import { useMemo, useSyncExternalStore } from "react";
import type { LogLine } from "./types";

/** Every client together. */
const ALL_LINES = 5000;
/** Each client on its own (so a quiet client keeps its lines while another floods). */
const CLIENT_LINES = 2000;
/** Characters kept, so 4 KB lines can't add up to hundreds of MB. */
const ALL_CHARS = 6_000_000;
const CLIENT_CHARS = 2_000_000;

/** A fixed-size ring with absolute positions: line `p` is valid for start <= p < end. */
export class Ring {
  private buf: (LogLine | undefined)[];
  start = 0;
  end = 0;
  private chars = 0;
  constructor(private cap: number, private charCap: number, private onEvict?: (line: LogLine) => void) {
    this.buf = new Array(cap);
  }
  get size() {
    return this.end - this.start;
  }
  at(p: number): LogLine {
    return this.buf[p % this.cap]!;
  }
  last(): LogLine | undefined {
    return this.size ? this.at(this.end - 1) : undefined;
  }
  push(line: LogLine) {
    if (this.size >= this.cap) this.evict();
    this.buf[this.end % this.cap] = line;
    this.end++;
    this.chars += line.text.length;
    while (this.chars > this.charCap && this.size > 1) this.evict();
  }
  private evict() {
    const i = this.start % this.cap;
    const line = this.buf[i]!;
    this.buf[i] = undefined;
    this.start++;
    this.chars -= line.text.length;
    this.onEvict?.(line);
  }
  /** The line with this seq, if it's still here (lines are in seq order). */
  find(seq: number): LogLine | undefined {
    // Repeats almost always update one of the newest lines.
    for (let p = this.end - 1; p >= Math.max(this.start, this.end - 8); p--) if (this.at(p).seq === seq) return this.at(p);
    let lo = this.start;
    let hi = this.end - 1;
    while (lo <= hi) {
      const mid = (lo + hi) >> 1;
      const s = this.at(mid).seq;
      if (s === seq) return this.at(mid);
      if (s < seq) lo = mid + 1;
      else hi = mid - 1;
    }
    return undefined;
  }
  clear() {
    for (let p = this.start; p < this.end; p++) this.buf[p % this.cap] = undefined;
    this.start = this.end;
    this.chars = 0;
  }
  toArray(): LogLine[] {
    const out = new Array<LogLine>(this.size);
    for (let p = this.start; p < this.end; p++) out[p - this.start] = this.at(p);
    return out;
  }
}

type Listener = () => void;

class LogStore {
  errors = 0;
  readonly all = new Ring(ALL_LINES, ALL_CHARS, (l) => { if (l.level === "error") this.errors--; });
  readonly clients = new Map<number, Ring>();
  /** Changes when anything changed (read by views). */
  version = 0;
  /** Changes on clear (views start over). */
  epoch = 0;
  private listeners = new Set<Listener>();
  private pending = false;
  private lastNotify = 0;
  private recent = 0;
  private localSeq = 0;

  client(id: number): Ring | undefined {
    return this.clients.get(id);
  }

  lastSeq(): number {
    return this.all.last()?.seq ?? 0;
  }

  /** New lines from the server, in seq order. A line it already has came
   *  again with a higher repeat count: update it in place. */
  ingest(lines: LogLine[]) {
    if (!lines.length) return;
    let last = this.lastSeq();
    for (const line of lines) {
      if (line.seq <= last) {
        const known = this.clients.get(line.instance)?.find(line.seq) ?? this.all.find(line.seq);
        if (known) {
          known.repeat = line.repeat;
          known.ts = line.ts;
        }
        continue;
      }
      this.add(line);
      last = line.seq;
    }
    this.recent += lines.length;
    this.changed();
  }

  private add(line: LogLine) {
    this.all.push(line);
    if (line.level === "error") this.errors++;
    let ring = this.clients.get(line.instance);
    if (!ring) this.clients.set(line.instance, (ring = new Ring(CLIENT_LINES, CLIENT_CHARS)));
    ring.push(line);
  }

  /** History from logs_get (first load, or after the socket missed events):
   *  adds what's newer than what's here. With `replace`, starts over with it. */
  merge(lines: LogLine[], replace = false) {
    if (replace) {
      const live = this.all.toArray();
      this.reset();
      const seen = new Set(lines.map((l) => l.seq));
      const merged = [...lines, ...live.filter((l) => !seen.has(l.seq))].sort((a, b) => a.seq - b.seq);
      for (const l of merged) this.add(l);
    } else {
      const last = this.lastSeq();
      for (const l of lines) if (l.seq > last) this.add(l);
    }
    this.changed();
  }

  /** A line the app adds itself (no client), e.g. "the connection fell behind". */
  note(text: string) {
    const seq = this.lastSeq() + ++this.localSeq / 1e6;
    this.add({ seq, instance: 0, ts: Date.now(), level: "skipped", text });
    this.changed();
  }

  private reset() {
    this.all.clear();
    this.clients.clear();
    this.errors = 0;
    this.epoch++;
  }

  clear() {
    this.reset();
    this.changed();
  }

  /** Every line in the combined ring, oldest first (a copy: for occasional readers). */
  snapshot(): LogLine[] {
    return this.all.toArray();
  }

  subscribe = (fn: Listener) => {
    this.listeners.add(fn);
    return () => void this.listeners.delete(fn);
  };
  getVersion = () => this.version;

  /** One notification per frame at most; under load (hundreds of lines a
   *  second) one every 80 ms, so a flood re-renders ~12 times a second. */
  private changed() {
    if (this.pending) return;
    this.pending = true;
    const busy = this.recent > 40;
    const wait = busy ? Math.max(0, this.lastNotify + 80 - performance.now()) : 0;
    const fire = () => {
      this.pending = false;
      this.lastNotify = performance.now();
      this.recent = 0;
      this.version++;
      for (const fn of this.listeners) fn();
    };
    const frame = () => (typeof requestAnimationFrame === "function" && typeof document !== "undefined" && !document.hidden ? requestAnimationFrame(fire) : setTimeout(fire, 100));
    if (wait > 0) setTimeout(frame, wait);
    else frame();
  }
}

export const logStore = new LogStore();

/** Re-renders when the logs change (throttled; see `changed`). */
export function useLogVersion(): number {
  return useSyncExternalStore(logStore.subscribe, logStore.getVersion);
}

/** The combined lines as an array, for components that want one (the tour).
 *  Only copies while `enabled`. */
export function useLogLines(enabled: boolean): LogLine[] {
  const version = useSyncExternalStore(enabled ? logStore.subscribe : noSubscribe, enabled ? logStore.getVersion : zero);
  // eslint-disable-next-line react-hooks/exhaustive-deps
  return useMemo(() => (enabled ? logStore.snapshot() : EMPTY), [enabled, version]);
}
const EMPTY: LogLine[] = [];
const noSubscribe = () => () => {};
const zero = () => 0;

// For tests and the stress harness.
if (typeof window !== "undefined") (window as unknown as { __roveLogs: LogStore }).__roveLogs = logStore;
