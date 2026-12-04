import { AnimatePresence, motion } from "motion/react";
import { useEffect, useState } from "react";
import { justSignedIn, useDiscord } from "../lib/discord";
import { useReport } from "../lib/report";
import { useStore } from "../lib/store";
import { useTour } from "../tour/state";
import { Icon } from "./Icon";

const ASKED_KEY = "rove:discord-asked";

function asked(): boolean {
  try { return localStorage.getItem(ASKED_KEY) === "1"; } catch { return true; }
}

/** Shown once when the app opens, if the owner set Discord sign-in up: the
 *  choice to sign in for reports, or not. Either answer is remembered; the
 *  report window keeps the button for later. It waits for the first-run tour
 *  to be out of the way and never covers a dialog. */
export function DiscordWelcome() {
  const { enabled, required, loaded, user, code, error, load, signIn, cancel } = useDiscord();
  const tour = useTour((s) => s.stage);
  const ready = useStore((s) => !!s.settings);
  const toast = useStore((s) => s.toast);
  const reportOpen = useReport((s) => s.open);
  const [show, setShow] = useState(false);

  useEffect(() => { if (ready) void load(); }, [ready]);
  useEffect(() => {
    if (!ready || !loaded || !enabled || user || tour !== "off" || asked()) return;
    const timer = setTimeout(() => setShow(true), 2600);
    return () => clearTimeout(timer);
  }, [ready, loaded, enabled, user, tour]);
  // Back from Discord, or the desktop sign-in finished: say so once.
  useEffect(() => {
    if (!user || !ready) return;
    if (show || justSignedIn()) {
      toast("ok", `Signed in as ${user.name}`, "Your reports and Rove's replies now follow your Discord account.");
      try { localStorage.setItem(ASKED_KEY, "1"); } catch { /* fine */ }
    }
    setShow(false);
  }, [user, ready]);

  const later = () => {
    try { localStorage.setItem(ASKED_KEY, "1"); } catch { /* asks again next time */ }
    cancel();
    setShow(false);
  };
  const go = () => {
    // On the web the page leaves for Discord: remember the answer first.
    try { localStorage.setItem(ASKED_KEY, "1"); } catch { /* fine */ }
    void signIn();
  };
  return (
    <AnimatePresence>
      {show && !reportOpen && tour === "off" && (
        <motion.aside className="dw-card" role="dialog" aria-label="Sign in with Discord for reports"
          initial={{ opacity: 0, y: 24, scale: 0.96 }} animate={{ opacity: 1, y: 0, scale: 1 }} exit={{ opacity: 0, y: 16, scale: 0.98 }}
          transition={{ type: "spring", stiffness: 360, damping: 30 }}>
          <button className="iconbtn dw-x" onClick={later} aria-label="Not now"><Icon name="x" size={13} /></button>
          <div className="dw-top">
            <motion.span className="dw-mark" initial={{ rotate: -14, scale: 0.7 }} animate={{ rotate: 0, scale: 1 }} transition={{ type: "spring", stiffness: 260, damping: 14, delay: 0.15 }}>
              <Icon name="discord" size={20} />
            </motion.span>
            <div>
              <b>Sign in with Discord for reports?</b>
              <span>{required ? "It's needed to send a bug report." : "Up to you."}</span>
            </div>
          </div>
          {code ? (
            <p className="dw-body">Finish in your browser. It should show the code <b className="mono dw-code">{code}</b>.</p>
          ) : (
            <ul className="dw-list">
              <li><Icon name="check" size={13} /> Your bug reports and Rove's replies show up on every device</li>
              <li><Icon name="check" size={13} /> Rove only sees your Discord name, nothing else</li>
              <li><Icon name="check" size={13} /> Everything else in Rove works the same without it</li>
            </ul>
          )}
          {error && <p className="rp-error">{error}</p>}
          <div className="dw-actions">
            <button className="btn sm ghost" onClick={later}>{code ? "cancel" : "not now"}</button>
            {!code && <button className="btn sm discord" onClick={go}><Icon name="discord" size={14} /> sign in with Discord</button>}
          </div>
        </motion.aside>
      )}
    </AnimatePresence>
  );
}
