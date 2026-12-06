// Bridge to the Rust backend. Inside the app this is Tauri IPC. The web build
// (play.rove.wtf, VITE_ROVE_WEB=1) talks to rove-web on the Rove cloud server;
// a plain browser preview falls back to an in-memory simulation.
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

export const inApp = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
export const inWeb = !inApp && import.meta.env.VITE_ROVE_WEB === "1";

/** A command the server doesn't know yet: on the web, this session began before an update and
 *  is still served by the older copy of Rove's server; in the app, the app is older than the page. */
function olderServer(e: unknown, cmd: string): Error | null {
  const text = errorText(e);
  if (!/^Unknown command\b/i.test(text)) return null;
  return new Error(inWeb
    ? `This needs Rove's newest server, and your session started before the last update. Stop your clients and close play.rove.wtf for about 10 minutes; your next session gets the new server. (${cmd})`
    : `This needs a newer Rove. Update the app to use it. (${cmd})`);
}

export async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  if (inApp) return invoke<T>(cmd, args).catch((e) => { throw olderServer(e, cmd) ?? e; });
  if (inWeb) return (await import("./web")).webCall<T>(cmd, args ?? {}).catch((e) => { throw olderServer(e, cmd) ?? e; });
  const { mockCall } = await import("./mock");
  return (await mockCall(cmd, args ?? {})) as T;
}

export async function on<T>(event: string, cb: (payload: T) => void): Promise<() => void> {
  if (inApp) return listen<T>(event, (e) => cb(e.payload));
  if (inWeb) return (await import("./web")).webOn(event, cb as (p: unknown) => void);
  const { mockListen } = await import("./mock");
  return mockListen(event, cb as (p: unknown) => void);
}

export function errorText(e: unknown): string {
  if (typeof e === "string") return e;
  if (e && typeof e === "object" && "message" in e) return String((e as { message: unknown }).message);
  return "Something went wrong";
}
