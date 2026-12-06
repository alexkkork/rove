import { useEffect, useRef, useState } from "react";

export interface LineSeries {
  label: string;
  color: string;
  /** [seconds into the run, value]; null leaves a gap */
  points: [number, number | null][];
  dashed?: boolean;
}

/** A line chart over a run's timeline, in the look of the app's charts:
 *  quiet grid, values on the right, a hover readout. */
export function LoadChart({ series, height = 180, unit = "", xMax, step }: {
  series: LineSeries[];
  height?: number;
  unit?: string;
  /** Right edge in seconds (the run's length), so the chart fills as it goes. */
  xMax?: number;
  /** A reference line drawn behind the series (e.g. the ramp's target). */
  step?: LineSeries;
}) {
  const wrap = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(600);
  const [hover, setHover] = useState<number | null>(null);
  useEffect(() => {
    const ro = new ResizeObserver(([e]) => setWidth(Math.max(220, Math.floor(e.contentRect.width))));
    ro.observe(wrap.current!);
    return () => ro.disconnect();
  }, []);
  const all = step ? [step, ...series] : series;
  const tMax = Math.max(xMax ?? 0, ...all.flatMap((s) => s.points.map((p) => p[0])), 10);
  let vMax = 0;
  for (const s of all) for (const [, v] of s.points) if (v != null) vMax = Math.max(vMax, v);
  const top = nice(vMax);
  const padR = 48, padT = 8, padB = 22;
  const w = width - padR, h = height - padT - padB;
  const x = (t: number) => (t / tMax) * w;
  const y = (v: number) => padT + h - (v / top) * h;
  const path = (s: LineSeries) => {
    let d = "", pen = false;
    for (const [t, v] of s.points) {
      if (v == null) { pen = false; continue; }
      d += `${pen ? "L" : "M"}${x(t).toFixed(1)},${y(v).toFixed(1)}`;
      pen = true;
    }
    return d;
  };
  const fmtT = (t: number) => (tMax >= 120 ? `${Math.round(t / 60)} min` : `${Math.round(t)} s`);
  const hoverT = hover != null ? (hover / w) * tMax : null;
  const readout = hoverT == null ? [] : series.map((s) => {
    let best: [number, number | null] | null = null;
    for (const p of s.points) if (p[1] != null && (!best || Math.abs(p[0] - hoverT) < Math.abs(best[0] - hoverT))) best = p;
    return best && Math.abs(best[0] - hoverT) <= Math.max(6, tMax / 40) ? { label: s.label, color: s.color, value: best[1]! } : null;
  }).filter((r): r is { label: string; color: string; value: number } => !!r);
  return (
    <div ref={wrap} className="lt-chart" onPointerMove={(e) => setHover(e.nativeEvent.offsetX)} onPointerLeave={() => setHover(null)}>
      <svg width={width} height={height} role="img">
        {[0, 1, 2, 3, 4].map((i) => {
          const yy = Math.round(padT + (h * i) / 4) + 0.5;
          return (
            <g key={i}>
              <line x1={0} x2={w} y1={yy} y2={yy} stroke="rgba(255,255,255,0.06)" />
              <text x={w + 10} y={yy + 4} className="lt-axis">{fmtV(top * (1 - i / 4))}{unit}</text>
            </g>
          );
        })}
        {[0, 1, 2, 3, 4].map((i) => (
          <text key={i} x={(w * i) / 4} y={height - 6} className="lt-axis" textAnchor={i === 0 ? "start" : i === 4 ? "end" : "middle"}>{fmtT((tMax * i) / 4)}</text>
        ))}
        {step && <path d={path(step)} fill="none" stroke={step.color} strokeWidth={1.2} strokeDasharray="3 4" />}
        {series.map((s) => (
          <g key={s.label}>
            <path d={`${path(s)}`} fill="none" stroke={s.color} strokeWidth={1.7} strokeLinejoin="round" strokeDasharray={s.dashed ? "5 4" : undefined} />
          </g>
        ))}
        {hover != null && hover <= w && <line x1={hover + 0.5} x2={hover + 0.5} y1={padT} y2={padT + h} stroke="rgba(255,243,226,0.3)" strokeDasharray="3 4" />}
      </svg>
      {readout.length > 0 && hover != null && (
        <div className="chart-tip" style={{ left: Math.min(hover + 12, width - 190) }}>
          <div className="faint mono" style={{ fontSize: 11 }}>{fmtClock(hoverT!)}</div>
          {readout.map((r) => (
            <div key={r.label} className="row" style={{ gap: 8 }}>
              <i style={{ width: 8, height: 8, borderRadius: 2, background: r.color }} />
              <span className="grow ellipsis">{r.label}</span>
              <b className="num">{fmtV(r.value)}{unit}</b>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

export function fmtClock(t: number) {
  const s = Math.max(0, Math.round(t));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
}

function fmtV(v: number) {
  if (v >= 10000) return `${(v / 1000).toFixed(0)}k`;
  if (v >= 1000) return `${(v / 1000).toFixed(1)}k`;
  if (v >= 100 || Number.isInteger(v)) return `${Math.round(v)}`;
  return `${Math.round(v * 10) / 10}`;
}

function nice(v: number) {
  if (v <= 0) return 4;
  const mag = 10 ** Math.floor(Math.log10(v));
  for (const m of [1, 1.2, 1.6, 2, 2.4, 3.2, 4, 6, 8, 10]) if (m * mag >= v * 1.08) return m * mag;
  return 10 * mag;
}
