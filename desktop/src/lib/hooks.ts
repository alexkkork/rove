import { useEffect, useState } from "react";
import type { Series } from "../components/Charts";
import { tagColor } from "./format";
import type { Instance } from "./types";

/** Re-render every `ms` (for uptime counters), but not while the window is hidden; `null` stops it. */
export function useNow(ms: number | null = 1000): number {
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    if (ms == null) return;
    const tick = () => {
      if (!document.hidden) setNow(Date.now());
    };
    const t = setInterval(tick, ms);
    document.addEventListener("visibilitychange", tick);
    return () => {
      clearInterval(t);
      document.removeEventListener("visibilitychange", tick);
    };
  }, [ms]);
  return now;
}

/** Text that changes with the clock, re-rendered on its own every second. */
export function Ticking({ render, ms = 1000 }: { render: (now: number) => string; ms?: number }) {
  return render(useNow(ms));
}

/** Per-client RAM series from the 1 Hz samples carried by instance updates. */
export function ramSeries(instances: Instance[], label: (i: Instance) => string): Series[] {
  const now = Date.now();
  return instances
    .filter((i) => !i.ended_at && i.ram.length > 1)
    .map((i) => ({
      label: label(i),
      color: tagColor(i.id),
      points: i.ram.map((v, n) => [now - (i.ram.length - 1 - n) * 1000, v] as [number, number]),
    }));
}

export function useDebounced<T>(value: T, ms: number): T {
  const [v, setV] = useState(value);
  useEffect(() => {
    const t = setTimeout(() => setV(value), ms);
    return () => clearTimeout(t);
  }, [value, ms]);
  return v;
}
