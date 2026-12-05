import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { App } from "./App";
import "./styles/app.css";
import "./styles/pages.css";
import "./styles/tour.css";
import "./styles/ai-memory.css";
import "./styles/reports.css";

import { call, inApp, inWeb } from "./lib/ipc";
import { localizeShortcutLabels } from "./lib/platform";

// The window chrome differs by OS: on macOS the traffic lights sit over the
// top bar; elsewhere the system draws its own title bar above the app.
const ua = navigator.userAgent;
document.documentElement.dataset.os = /Mac/.test(ua) ? "mac" : /Windows/.test(ua) ? "windows" : "linux";
localizeShortcutLabels();

if (inApp) {
  void call<string>("demo_mode").then(async (mode) => {
    if (mode !== "off") (await import("./tour/demo")).installDemo(mode === "auto");
  });
  void call<boolean>("selftest_enabled").then(async (on) => {
    if (on) (await import("./lib/selftest")).selftest();
  });
}

// Back from Discord: take the sign-in out of the address before anything renders.
const discord = await import("./lib/discord");
discord.finishDiscord();
// From the Discord bot's "Link your account" button.
discord.linkFromBot();

// play.rove.wtf/reports (and /play/reports on the private site): the owner's
// reports page instead of the app.
const reportsPage = inWeb && /(^|\/)reports$/.test(location.pathname.replace(/\/+$/, ""));
// play.rove.wtf/report: the public bug report page.
const reportPage = inWeb && /(^|\/)report$/.test(location.pathname.replace(/\/+$/, ""));
const Root = reportsPage ? (await import("./pages/Reports")).Reports : reportPage ? (await import("./pages/Report")).Report : App;

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <Root />
  </StrictMode>,
);
