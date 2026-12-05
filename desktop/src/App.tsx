import { AnimatePresence, motion } from "motion/react";
import { useEffect } from "react";
import { Cursor } from "./components/Cursor";
import { MatrixPill } from "./components/DotMatrix";
import { Palette } from "./components/Palette";
import { inApp, inWeb } from "./lib/ipc";
import { DiscordWelcome } from "./components/DiscordWelcome";
import { ReportDialog } from "./components/ReportDialog";
import { Toasts } from "./components/Toasts";
import { NAV, TopBar } from "./components/TopBar";
import { useStore } from "./lib/store";
import { Accounts } from "./pages/Accounts";
import { Execute } from "./pages/Execute";
import { Files } from "./pages/Files";
import { Home } from "./pages/Home";
import { Monitor } from "./pages/Monitor";
import { Play } from "./pages/Play";
import { RoveAI } from "./pages/RoveAI";
import { Servers } from "./pages/Servers";
import { Settings } from "./pages/Settings";
import { UiPreview } from "./pages/UiPreview";
import { Tour } from "./tour/Tour";
import { registerAccounts } from "./wizard-ai/agent";
import { modKey } from "./lib/platform";

const PAGES = { ai: RoveAI, home: Home, accounts: Accounts, play: Play, servers: Servers, execute: Execute, files: Files, monitor: Monitor, uipreview: UiPreview, settings: Settings };

export function App() {
  const page = useStore((s) => s.page);
  const settings = useStore((s) => s.settings);
  const init = useStore((s) => s.init);
  const go = useStore((s) => s.go);
  const setPalette = useStore((s) => s.setPalette);

  useEffect(() => {
    void init();
  }, [init]);

  // A link can open a page: play.rove.wtf/#ai opens Rove AI, #monitor the monitor, and so on.
  useEffect(() => {
    const open = () => {
      const name = decodeURIComponent(location.hash.slice(1));
      if (name in PAGES) {
        go(name as keyof typeof PAGES);
        history.replaceState(null, "", location.pathname + location.search);
      }
    };
    open();
    addEventListener("hashchange", open);
    return () => removeEventListener("hashchange", open);
  }, [go]);

  // Rove lists the Roblox accounts that use it on rove.wtf (headshot and
  // name only) to stop abuse of the shared wizard.
  const accounts = useStore((s) => s.accounts);
  useEffect(() => {
    if (accounts.length) void registerAccounts();
  }, [accounts]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (!modKey(e)) return;
      if (e.key.toLowerCase() === "k") {
        e.preventDefault();
        setPalette(!useStore.getState().palette);
        return;
      }
      const nav = NAV.find((n) => n.key === e.key);
      if (nav) {
        e.preventDefault();
        go(nav.page);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [go, setPalette]);

  const Page = PAGES[page];
  const reduced = settings?.appearance.reduced_motion;
  return (
    <div className="app">
      <TopBar />
      <main className="page-scroll">
        <AnimatePresence mode="wait" initial={false}>
          <motion.div
            key={page}
            style={{ height: page === "execute" || page === "files" || page === "uipreview" || page === "ai" ? "100%" : undefined }}
            // No filter here: a lingering `filter` keeps the whole page in its
            // own GPU layer. Transforms are cleared once the entrance ends.
            initial={reduced ? { opacity: 0 } : { opacity: 0, y: 10 }}
            animate={{ opacity: 1, y: 0, transitionEnd: { transform: "none" } }}
            exit={reduced ? { opacity: 0 } : { opacity: 0, y: -6 }}
            transition={{ duration: 0.26, ease: [0.16, 1, 0.3, 1] }}
          >
            {settings ? <Page /> : <Boot />}
          </motion.div>
        </AnimatePresence>
      </main>
      <Palette />
      <Toasts />
      {(inWeb || inApp) && <ReportDialog />}
      {(inWeb || inApp) && <DiscordWelcome />}
      <Tour />
      {settings?.appearance.cursor !== false && <Cursor />}
    </div>
  );
}

function Boot() {
  return (
    <div className="page boot">
      <MatrixPill pattern="thinking" label="Starting" size="lg" />
    </div>
  );
}
