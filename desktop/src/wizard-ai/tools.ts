// What the wizard can do inside Rove. Each tool maps onto the same actions the
// app's own buttons use; rove.wtf only decides which tool to call.
import { call, errorText } from "../lib/ipc";
import { live, useStore } from "../lib/store";
import type { Account, GameCard, GameDetails, Instance, LaunchRequest, LogLine, Page, ScriptMeta, Server } from "../lib/types";

export type Risk = "read" | "act" | "danger";
export type ToolInfo = { name: string; risk: Risk; group: string; example: string; description: string };

const MAX_RESULT = 12_000;
const clip = (value: unknown) => {
  const text = typeof value === "string" ? value : JSON.stringify(value, null, 1);
  return text.length > MAX_RESULT ? text.slice(0, MAX_RESULT) + `\n… ${text.length - MAX_RESULT} more characters` : text;
};
const num = (v: unknown, what: string) => {
  const n = typeof v === "string" ? Number(v) : v;
  if (typeof n !== "number" || !Number.isFinite(n) || n <= 0) throw new Error(`${what} is missing`);
  return Math.floor(n);
};
const ids = (v: unknown, what: string): number[] => {
  if (!Array.isArray(v) || !v.length) throw new Error(`${what} is missing`);
  return v.map((x) => num(x, what));
};

function account(a: Account) {
  return { id: a.id, username: a.name, display_name: a.display_name, alias: a.alias || undefined, status: a.status, user_id: a.user_id };
}
function client(i: Instance) {
  return {
    id: i.id, account: i.user_name || i.label, game: i.game_name, place_id: i.place_id, server: i.job_id, status: i.status,
    phase: i.phase, luau_ready: i.luau_ready, running: !i.ended_at, ended_reason: i.end_reason || undefined,
    ram_mb: Math.round(i.rss / 1048576), ping_ms: i.rtt_ms ? Math.round(i.rtt_ms) : undefined, sandbox: i.sandbox || undefined,
  };
}

/** Plain-language one-liner for the action card. */
export function describe(name: string, input: Record<string, any>): string {
  const s = useStore.getState();
  const acct = (id: string) => s.accounts.find((a) => a.id === id)?.name ?? id;
  switch (name) {
    case "search_games": return `Search games for “${input.query}”`;
    case "game_details": return `Look up place ${input.place_id}`;
    case "list_servers": return `List servers of place ${input.place_id}`;
    case "read_logs": return input.client_id ? `Read client ${input.client_id}'s console` : "Read the console";
    case "read_script": return `Read script ${s.scripts.find((x) => x.id === input.script_id)?.name ?? input.script_id}`;
    case "open_page": return `Open ${input.page}`;
    case "join_game": {
      const who = (input.account_ids?.length ? input.account_ids.map(acct).join(", ") : "your first account");
      return `Join ${input.game_name || `place ${input.place_id}`} with ${who}${input.job_id ? " on a chosen server" : input.private_link ? " (private server)" : ""}`;
    }
    case "run_script": return `Run a script in client${input.client_ids?.length > 1 ? "s" : ""} ${(input.client_ids ?? []).join(", ")}`;
    case "leave_clients": return `Leave client${input.client_ids?.length > 1 ? "s" : ""} ${(input.client_ids ?? []).join(", ")}`;
    case "save_script": return input.script_id ? "Overwrite a saved script" : `Save script “${input.name || "untitled"}”`;
    case "change_settings": return `Change settings: ${JSON.stringify(input.patch)}`;
    case "leave_all": return "Leave every running game";
    case "remove_accounts": return `Remove ${(input.account_ids ?? []).map(acct).join(", ")} from Rove`;
    case "delete_script": return `Delete script ${s.scripts.find((x) => x.id === input.script_id)?.name ?? input.script_id}`;
    default: return name.replace(/_/g, " ");
  }
}

export async function runTool(name: string, input: Record<string, any>): Promise<string> {
  const store = useStore.getState();
  switch (name) {
    case "list_accounts": {
      await store.refreshAccounts();
      return clip(useStore.getState().accounts.map(account));
    }
    case "list_clients":
      return clip(useStore.getState().instances.map(client));
    case "search_games": {
      if (typeof input.query !== "string" || !input.query.trim()) throw new Error("query is missing");
      const games = await call<GameCard[]>("games_search", { query: input.query.slice(0, 80) });
      return clip(games.slice(0, 10).map(({ place_id, name, creator, players, approval }) => ({ place_id, name, creator, players, approval })));
    }
    case "game_details": {
      const g = await call<GameDetails>("game_details", { placeId: num(input.place_id, "place_id") });
      return clip({ ...g, description: g.description.slice(0, 600), icon: undefined, thumbnail: undefined });
    }
    case "list_servers": {
      const r = await call<{ servers: Server[] }>("servers_list", { placeId: num(input.place_id, "place_id"), cursor: null });
      return clip(r.servers.slice(0, 25));
    }
    case "read_logs": {
      const limit = Math.min(300, Math.max(1, Number(input.limit) || 80));
      const lines = await call<LogLine[]>("logs_get", { instance: input.client_id ? num(input.client_id, "client_id") : null, limit });
      return clip(lines.map((l) => `[client ${l.instance}] ${l.level}: ${l.text}`).join("\n") || "(no output yet)");
    }
    case "list_scripts": {
      await store.refreshScripts();
      return clip(useStore.getState().scripts.map((s: ScriptMeta) => ({ id: s.id, name: s.name, autoexec: s.autoexec })));
    }
    case "read_script":
      return clip(await call<string>("script_read", { id: String(input.script_id) }));
    case "get_settings":
      return clip(useStore.getState().settings);
    case "open_page": {
      const pages: Page[] = ["home", "accounts", "play", "servers", "execute", "monitor", "settings"];
      if (!pages.includes(input.page)) throw new Error("unknown page");
      store.go(input.page);
      return `Opened ${input.page}.`;
    }
    case "join_game": {
      const s = useStore.getState();
      const valid = s.accounts.filter((a) => a.status !== "expired");
      const chosen: string[] = Array.isArray(input.account_ids) && input.account_ids.length ? input.account_ids.map(String) : valid.slice(0, 1).map((a) => a.id);
      if (!chosen.length) throw new Error("No usable account. Add one on the Accounts page first.");
      const unknown = chosen.filter((id) => !s.accounts.some((a) => a.id === id));
      if (unknown.length) throw new Error(`Unknown account id(s): ${unknown.join(", ")}. Use list_accounts.`);
      if (!input.place_id && !input.private_link) throw new Error("place_id or private_link is required");
      const launch = s.settings!.launch;
      const request: LaunchRequest = {
        accounts: chosen,
        sandbox: 0,
        target: { place_id: input.place_id ? num(input.place_id, "place_id") : null, job_id: input.job_id || null, private_link: input.private_link || null, game_name: input.game_name || null },
        server_mode: input.job_id ? "job" : (input.server_mode || launch.server_mode || "any"),
        options: { lightweight: launch.lightweight, physics: launch.physics, lua_memory_mib: launch.lua_memory_mib, minutes: launch.minutes, auto_rejoin: launch.auto_rejoin, endless: launch.endless },
        stagger_seconds: launch.stagger_seconds,
      };
      await call<string>("launch", { request });
      void store.refreshSaved();
      return `Launching ${chosen.length} client${chosen.length > 1 ? "s" : ""}. They take 10-60 seconds to join; check list_clients for progress.`;
    }
    case "run_script": {
      const targets = ids(input.client_ids, "client_ids");
      if (typeof input.source !== "string" || !input.source.trim()) throw new Error("source is missing");
      const results = await call<{ id: number; state: string }[]>("execute", { ids: targets, source: input.source });
      return clip(results);
    }
    case "leave_clients":
      await store.stop(ids(input.client_ids, "client_ids"));
      return "Leaving. Clients close within a few seconds.";
    case "save_script": {
      if (typeof input.source !== "string") throw new Error("source is missing");
      if (input.script_id) {
        await call("script_save", { id: String(input.script_id), source: input.source });
      } else {
        const meta = await call<ScriptMeta>("script_create", { name: String(input.name || "wizard script").slice(0, 60), source: input.source });
        await store.refreshScripts();
        return `Saved as “${meta.name}” (${meta.id}).`;
      }
      await store.refreshScripts();
      return "Saved.";
    }
    case "change_settings": {
      if (!input.patch || typeof input.patch !== "object") throw new Error("patch is missing");
      await store.saveSettings(input.patch);
      return "Settings saved.";
    }
    case "leave_all": {
      const n = useStore.getState().instances.filter(live).length;
      await store.stopAll();
      return `Leaving ${n} client${n === 1 ? "" : "s"}.`;
    }
    case "remove_accounts": {
      const list = (Array.isArray(input.account_ids) ? input.account_ids : []).map(String);
      if (!list.length) throw new Error("account_ids is missing");
      const left = await call<Account[]>("accounts_remove", { ids: list });
      store.setAccounts(left);
      return `Removed ${list.length} account${list.length > 1 ? "s" : ""}.`;
    }
    case "delete_script":
      await call("script_delete", { id: String(input.script_id) });
      await store.refreshScripts();
      return "Deleted.";
    default:
      throw new Error(`Rove doesn't know how to ${name.replace(/_/g, " ")}.`);
  }
}

export function toolError(e: unknown) {
  return errorText(e) || "It failed.";
}
