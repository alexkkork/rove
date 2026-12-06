// A scrolling list that puts only the rows in view (plus a few) in the DOM.
// Rows may wrap to any height: heights are measured as rows render and
// estimated until then. Used for the console, where tens of thousands of
// lines can pass through in a minute.
import { useLayoutEffect, useRef, useState, type ReactNode } from "react";

export interface ListControl {
  /** Scroll to the newest row and follow new rows again. */
  toBottom: () => void;
}

const OVERSCAN = 12;
/** Within this many pixels of the bottom counts as at the bottom. */
const STICK_PX = 40;

export function VirtualList<T extends object>({
  items, keyOf, render, version, follow = true, focus, className, children, control, onStuck, onScroll,
}: {
  items: T[];
  /** Increasing along `items` (log seqs): used to keep the view still when rows are added or dropped above it. */
  keyOf: (item: T) => number;
  render: (item: T) => ReactNode;
  /** Changes when rows changed in place (repeat counts), so visible rows re-render. */
  version?: number;
  /** Stick to the bottom while the view is at the bottom. */
  follow?: boolean;
  /** Scroll this row (by key) to the middle once, when it changes. */
  focus?: number | null;
  className?: string;
  /** Shown above the rows (empty state, notes). */
  children?: ReactNode;
  control?: React.MutableRefObject<ListControl | null>;
  /** The view left or came back to the bottom. */
  onStuck?: (stuck: boolean) => void;
  onScroll?: () => void;
}) {
  const box = useRef<HTMLDivElement>(null);
  const heights = useRef(new WeakMap<object, number>());
  const estimate = useRef(22);
  const view = useRef({ top: 0, height: 0, width: 0 });
  const stuck = useRef(follow);
  const anchor = useRef<{ key: number; delta: number } | null>(null);
  const focused = useRef<number | null | undefined>(undefined);
  /** Renders left to re-centre the focused row (heights settle as rows are measured). */
  const focusPasses = useRef(0);
  const [, rerender] = useState(0);
  const frame = useRef(0);
  const later = () => {
    if (frame.current) return;
    frame.current = requestAnimationFrame(() => {
      frame.current = 0;
      rerender((n) => n + 1);
    });
  };

  // Where each row starts (prefix sums of measured or estimated heights).
  const n = items.length;
  const offsets = new Float64Array(n + 1);
  for (let i = 0; i < n; i++) offsets[i + 1] = offsets[i] + (heights.current.get(items[i]) ?? estimate.current);
  const total = offsets[n];
  const vh = view.current.height || 800;
  let top = view.current.top;
  if (stuck.current && follow) top = Math.max(0, total - vh);
  // First row whose bottom is below the top of the view.
  let lo = 0;
  let hi = n;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (offsets[mid + 1] <= top) lo = mid + 1;
    else hi = mid;
  }
  const first = Math.max(0, lo - OVERSCAN);
  let last = lo;
  while (last < n && offsets[last] < top + vh) last++;
  last = Math.min(n, last + OVERSCAN);

  const indexOfKey = (key: number) => {
    let a = 0;
    let b = n - 1;
    while (a <= b) {
      const mid = (a + b) >> 1;
      const k = keyOf(items[mid]);
      if (k === key) return mid;
      if (k < key) a = mid + 1;
      else b = mid - 1;
    }
    return Math.min(a, n - 1);
  };

  if (control) {
    control.current = {
      toBottom: () => {
        stuck.current = true;
        onStuck?.(true);
        const el = box.current;
        if (el) el.scrollTop = el.scrollHeight;
        later();
      },
    };
  }

  useLayoutEffect(() => {
    const el = box.current;
    if (!el) return;
    // Measure the rows on screen; a changed height re-renders once more.
    let changed = false;
    const rows = el.querySelectorAll<HTMLElement>(":scope > [data-vi]");
    let sum = 0;
    rows.forEach((row) => {
      const item = items[Number(row.dataset.vi)];
      if (!item) return;
      const h = row.getBoundingClientRect().height;
      sum += h;
      if (Math.abs((heights.current.get(item) ?? -1) - h) > 0.5) {
        heights.current.set(item, h);
        changed = true;
      }
    });
    if (rows.length) estimate.current = estimate.current * 0.8 + (sum / rows.length) * 0.2;
    if (focus != null && focused.current !== focus) {
      focused.current = focus;
      focusPasses.current = 3;
    }
    if (focus != null && focusPasses.current > 0) {
      // Open at a row (a search match): put it in the middle.
      focusPasses.current--;
      stuck.current = false;
      const i = indexOfKey(focus);
      el.scrollTop = Math.max(0, offsets[i] - el.clientHeight / 2 + 12);
    } else if (stuck.current && follow) {
      el.scrollTop = el.scrollHeight;
    } else if (anchor.current && n) {
      // Rows were added or dropped above: keep what the reader is looking at still.
      const i = indexOfKey(anchor.current.key);
      if (keyOf(items[i]) === anchor.current.key) {
        const want = offsets[i] - anchor.current.delta;
        if (Math.abs(el.scrollTop - want) > 1) el.scrollTop = want;
      }
    }
    view.current.top = el.scrollTop;
    view.current.height = el.clientHeight;
    // Remember the first row in view.
    const t = el.scrollTop;
    let j = 0;
    let k = n;
    while (j < k) {
      const mid = (j + k) >> 1;
      if (offsets[mid + 1] <= t) j = mid + 1;
      else k = mid;
    }
    anchor.current = j < n ? { key: keyOf(items[j]), delta: offsets[j] - t } : null;
    if (changed) later();
  });

  // The view's size: a new width re-wraps rows, so heights are measured again.
  useLayoutEffect(() => {
    const el = box.current;
    if (!el) return;
    const ro = new ResizeObserver(() => {
      if (Math.abs(el.clientWidth - view.current.width) > 1) {
        view.current.width = el.clientWidth;
        heights.current = new WeakMap();
      }
      view.current.height = el.clientHeight;
      later();
    });
    ro.observe(el);
    return () => {
      ro.disconnect();
      cancelAnimationFrame(frame.current);
      frame.current = 0;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  return (
    <div className={className} ref={box} data-version={version}
      onScroll={(e) => {
        const el = e.currentTarget;
        view.current.top = el.scrollTop;
        const atBottom = el.scrollHeight - el.scrollTop - el.clientHeight < STICK_PX;
        if (follow && atBottom !== stuck.current) {
          stuck.current = atBottom;
          onStuck?.(atBottom);
        }
        onScroll?.();
        later();
      }}>
      {children}
      <div style={{ height: offsets[first] }} aria-hidden />
      {items.slice(first, last).map((item, i) => (
        <VRow key={keyOf(item)} index={first + i}>{render(item)}</VRow>
      ))}
      <div style={{ height: total - offsets[last] }} aria-hidden />
    </div>
  );
}

/** Rows carry their index for measuring; `render` returns the row element itself. */
function VRow({ index, children }: { index: number; children: ReactNode }) {
  return <div data-vi={index} className="vl-row">{children}</div>;
}
