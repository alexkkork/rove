// Play page, owner-vault mode: who launches is a selection the server
// resolves (a filter and "the first N", or what the Accounts page picked),
// never a list of a million ids.
import { useEffect, useState } from "react";
import { Switch } from "../components/Controls";
import { useDebounced } from "../lib/hooks";
import { useStore } from "../lib/store";
import { type VaultSelection, type VaultStats, vaultCount, vaultInfo } from "../lib/vault";

export interface OwnerPick {
  selection: VaultSelection;
  count: number;
}

const COUNT_KEY = "rove:launch-count";

export function OwnerLaunchPicker({ onChange }: { onChange: (pick: OwnerPick | null) => void }) {
  const go = useStore((s) => s.go);
  const [preset, setPreset] = useState<OwnerPick | null>(() => {
    try {
      const v = JSON.parse(sessionStorage.getItem("rove:launch-selection") ?? "null");
      sessionStorage.removeItem("rove:launch-selection");
      return v && v.selection ? (v as OwnerPick) : null;
    } catch {
      return null;
    }
  });
  const [stats, setStats] = useState<VaultStats | null>(null);
  const [group, setGroup] = useState("");
  const [favorites, setFavorites] = useState(false);
  const [first, setFirst] = useState(() => {
    const v = Number(localStorage.getItem(COUNT_KEY));
    return Number.isFinite(v) && v >= 1 ? Math.floor(v) : 20;
  });
  const [count, setCount] = useState<number | null>(null);
  useEffect(() => {
    vaultInfo().then((i) => setStats(i.stats)).catch(() => {});
  }, []);

  const firstD = useDebounced(first, 250);
  useEffect(() => {
    if (preset) {
      onChange(preset);
      return;
    }
    const selection: VaultSelection = {
      filter: { status: "usable", group: group || undefined, favorite: favorites || undefined },
      first: firstD,
    };
    let live = true;
    setCount(null);
    vaultCount(selection)
      .then((k) => {
        if (!live) return;
        setCount(k);
        onChange(k > 0 ? { selection, count: k } : null);
      })
      .catch(() => live && onChange(null));
    return () => { live = false; };
  }, [preset, group, favorites, firstD]); // eslint-disable-line react-hooks/exhaustive-deps

  const setN = (v: number) => {
    const k = Math.max(1, Math.floor(v) || 1);
    setFirst(k);
    localStorage.setItem(COUNT_KEY, String(k));
  };
  const usable = stats ? stats.total - stats.expired : 0;

  return (
    <div className="lp-section">
      <div className="lp-head">
        <span className="label">accounts</span>
        <button className="link-btn" onClick={() => go("accounts")}>open list</button>
      </div>
      {preset ? (
        <div className="opt">
          <span>{preset.count.toLocaleString()} picked on the accounts page<small>expired sign-ins are skipped</small></span>
          <button className="link-btn" onClick={() => setPreset(null)}>change</button>
        </div>
      ) : (
        <>
          <div className="opt lp-count">
            <span>Launch the first<small>{count == null ? "counting…" : `${count.toLocaleString()} of ${usable.toLocaleString()} usable`}</small></span>
            <div className="stepper sm">
              <button onClick={() => setN(first - 1)}>−</button>
              <input className="mono" type="number" min={1} value={first} onChange={(e) => setN(Number(e.target.value))} onFocus={(e) => e.target.select()} />
              <button onClick={() => setN(first + 1)}>+</button>
            </div>
          </div>
          <div className="opt">
            <span>From group</span>
            <select className="input sm-select" value={group} onChange={(e) => setGroup(e.target.value)}>
              <option value="">every group</option>
              {(stats?.groups ?? []).map((g) => <option key={g.name} value={g.name}>{g.name} ({g.count.toLocaleString()})</option>)}
            </select>
          </div>
          <div className="opt"><span>Favorites only</span><Switch on={favorites} onChange={setFavorites} /></div>
          {stats && stats.total === 0 && <div className="faint" style={{ fontSize: 13 }}>No accounts yet. <button className="link-btn" onClick={() => go("accounts")}>Import some</button> or open a sandbox below.</div>}
        </>
      )}
    </div>
  );
}
