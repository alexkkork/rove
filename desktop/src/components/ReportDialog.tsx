import { useEffect, useState } from "react";
import { buildReportContext, recentErrors, sendReport, useReport } from "../lib/report";
import { useStore } from "../lib/store";
import { Modal } from "./Controls";
import { Icon } from "./Icon";

/** "Report a problem": a description plus the recent errors, sent at low priority. */
export function ReportDialog() {
  const { open, prefill, hide } = useReport();
  const toast = useStore((s) => s.toast);
  const page = useStore((s) => s.page);
  const instances = useStore((s) => s.instances);
  const [text, setText] = useState("");
  const [include, setInclude] = useState(true);
  const [sending, setSending] = useState(false);
  const errors = open ? recentErrors() : [];
  useEffect(() => {
    if (open) setText(prefill ? `It said: ${prefill}\n\n` : "");
  }, [open, prefill]);
  const send = async () => {
    setSending(true);
    try {
      await sendReport(text.trim(), include ? errors : [], include ? buildReportContext() : { page, url: location.href });
      hide();
      toast("ok", "Report sent", "Thanks. It's queued to be fixed.");
    } catch (e) {
      toast("error", "The report wasn't sent", String((e as Error).message ?? e));
    } finally {
      setSending(false);
    }
  };
  return (
    <Modal open={open} onClose={hide} width={560} title="Report a problem"
      subtitle="Say what you were doing and what went wrong. It's sent to be fixed, with the errors below if you keep them."
      footer={
        <>
          <button className="btn" onClick={hide}>cancel</button>
          <button className="btn primary" disabled={sending || (!text.trim() && !(include && errors.length))} onClick={send}>
            <Icon name="upload" size={14} /> {sending ? "sending…" : "send report"}
          </button>
        </>
      }>
      <textarea className="textarea" rows={6} value={text} onChange={(e) => setText(e.target.value)} autoFocus
        placeholder="e.g. I pressed run in Execute and the client stopped with …" />
      <label className="row" style={{ gap: 8, fontSize: 13, cursor: "pointer" }}>
        <input type="checkbox" checked={include} onChange={(e) => setInclude(e.target.checked)} />
        include details: the last {errors.length} error{errors.length === 1 ? "" : "s"}, your {instances.length} client{instances.length === 1 ? "" : "s"} (game, server id, status), every client's console log, settings and browser
      </label>
      {include && errors.length > 0 && (
        <div className="report-errors mono">
          {errors.slice(0, 12).map((e, i) => (
            <div key={i}><span className="faint">{e.source}</span> {e.text}</div>
          ))}
          {errors.length > 12 && <div className="faint">…and {errors.length - 12} more</div>}
        </div>
      )}
    </Modal>
  );
}
