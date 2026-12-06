// On-join scripts: a plugin's fixed Luau (reviewed at install) runs once in
// each client that gets into a game while the plugin is enabled and its
// "onjoin" permission stands. Clients already in a game when a plugin is
// turned on are left alone.
import { call } from "../lib/ipc";
import { useStore } from "../lib/store";
import type { Instance } from "../lib/types";
import { usePlugins, type InstalledPlugin } from "./registry";

const done = new Map<string, Set<string>>();
/** One run per client session: a rejoin (new generation) runs it again. */
const sessionKey = (i: Instance) => `${i.id}:${i.generation}:${i.connected_at ?? i.started_at}`;

const active = (p: InstalledPlugin) => p.enabled && !!p.manifest.onJoin && p.granted.includes("onjoin");

function wants(p: InstalledPlugin, i: Instance): boolean {
  const j = p.manifest.onJoin!;
  if (!i.luau_ready || i.ended_at) return false;
  if (i.sandbox && !j.sandbox) return false;
  if (j.places?.length && (!i.place_id || !j.places.includes(i.place_id))) return false;
  return true;
}

function sweep() {
  // Wait for the first client list: clients already in a game when Rove
  // (re)opens aren't "joining".
  if (!useStore.getState().info) return;
  const instances = useStore.getState().instances;
  for (const p of usePlugins.getState().plugins) {
    const id = p.manifest.id;
    if (!active(p)) {
      done.delete(id);
      continue;
    }
    let seen = done.get(id);
    if (!seen) {
      // Just turned on: only clients that join from now on.
      seen = new Set(instances.filter((i) => i.luau_ready && !i.ended_at).map(sessionKey));
      done.set(id, seen);
      continue;
    }
    for (const i of instances) {
      if (!wants(p, i) || seen.has(sessionKey(i))) continue;
      seen.add(sessionKey(i));
      const source = `-- Rove plugin "${p.manifest.name}" (${id}) on-join script\n${p.manifest.onJoin!.luau}`;
      call<{ id: number; state: string }[]>("execute", { ids: [i.id], source }).then(
        () => usePlugins.getState().note(id, `ran its on-join script in client ${i.id}`),
        (e) => usePlugins.getState().note(id, `on-join script failed in client ${i.id}: ${String(e).slice(0, 120)}`),
      );
    }
  }
}

let started = false;
export function startOnJoin() {
  if (started) return;
  started = true;
  sweep();
  useStore.subscribe((s, prev) => { if (s.instances !== prev.instances) sweep(); });
  usePlugins.subscribe((s, prev) => { if (s.plugins !== prev.plugins) sweep(); });
}
