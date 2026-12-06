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
import { Network } from "./pages/Network";
import { LoadTest } from "./pages/LoadTest";
import { Tour } from "./tour/Tour";
import { registerAccounts } from "./wizard-ai/agent";
import { modKey } from "./lib/platform";
import { PluginHost } from "./plugins/PluginHost";
import { PluginPageView } from "./plugins/PluginPageView";
import { PluginsPage } from "./plugins/PluginsPage";

const PAGES = { ai: RoveAI, home: Home, accounts: Accounts, play: Play, servers: Servers, execute: Execute, files: Files, monitor: Monitor, uipreview: UiPreview, network: Network, loadtest: LoadTest, settings: Settings, plugins: PluginsPage, plugin: PluginPageView };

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
      // A shared load test report: the page reads it from the address.
      if (name.startsWith("loadtest-report=")) {
        go("loadtest");
        return;
      }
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

  useVisualViewport();
  const Page = PAGES[page];
  const reduced = settings?.appearance.reduced_motion;
  const fine = typeof matchMedia === "function" && matchMedia("(hover: hover) and (pointer: fine)").matches;
  return (
    <div className="app">
      <TopBar />
      <main className="page-scroll">
        <AnimatePresence mode="wait" initial={false}>
          <motion.div
            key={page}
            style={{ height: page === "execute" || page === "files" || page === "uipreview" || page === "ai" || page === "network" || page === "plugin" ? "100%" : undefined }}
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
      {settings && <PluginHost />}
      {(inWeb || inApp) && <ReportDialog />}
      {(inWeb || inApp) && <DiscordWelcome />}
      <Tour />
      {settings?.appearance.cursor !== false && fine && <Cursor />}
    </div>
  );
}

/** Phones: the app follows the visible part of the screen, so the on-screen
 *  keyboard never covers a composer or editor. Sets --vvh and data-kb. */
function useVisualViewport() {
  useEffect(() => {
    const vv = window.visualViewport;
    if (!vv) return;
    const root = document.documentElement;
    const sync = () => {
      // Pinch zoom also shrinks the visual viewport; only follow the keyboard.
      if (Math.abs(vv.scale - 1) > 0.01) return;
      const kb = window.innerHeight - vv.height > 120;
      root.style.setProperty("--vvh", `${Math.round(vv.height)}px`);
      root.style.setProperty("--vvtop", `${Math.round(vv.offsetTop)}px`);
      if (kb) root.dataset.kb = "open";
      else delete root.dataset.kb;
    };
    sync();
    vv.addEventListener("resize", sync);
    vv.addEventListener("scroll", sync);
    return () => {
      vv.removeEventListener("resize", sync);
      vv.removeEventListener("scroll", sync);
    };
  }, []);
}

function Boot() {
  return (
    <div className="page boot">
      <MatrixPill pattern="thinking" label="Starting" size="lg" />
    </div>
  );
}
