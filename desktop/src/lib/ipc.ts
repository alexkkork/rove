// Bridge to the Rust backend. Inside the app this is Tauri IPC. The web build
// (play.rove.wtf, VITE_ROVE_WEB=1) talks to rove-web on the Rove cloud server;
// a plain browser preview falls back to an in-memory simulation.
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

export const inApp = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
export const inWeb = !inApp && import.meta.env.VITE_ROVE_WEB === "1";

export async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  if (inApp) return invoke<T>(cmd, args);
  if (inWeb) return (await import("./web")).webCall<T>(cmd, args ?? {});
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
