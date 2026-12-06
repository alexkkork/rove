import { useState } from "react";
import { Icon } from "./Icon";

/** A code block in a reply, with a copy button in its top-right corner. */
export function CodeBlock({ code, className = "ai-code" }: { code: string; className?: string }) {
  const [copied, setCopied] = useState(false);
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(code);
    } catch {
      // Older or locked-down browsers: copy through a hidden text box.
      const box = document.createElement("textarea");
      box.value = code; box.style.position = "fixed"; box.style.opacity = "0";
      document.body.appendChild(box); box.select();
      try { document.execCommand("copy"); } finally { box.remove(); }
    }
    setCopied(true);
    setTimeout(() => setCopied(false), 1500);
  };
  return (
    <div className="ai-code-wrap">
      <button type="button" className="ai-code-copy" onClick={() => void copy()} aria-label="Copy code" title="Copy code">
        <Icon name={copied ? "check" : "copy"} size={13} /> {copied ? "copied" : "copy"}
      </button>
      <pre className={className}>{code}</pre>
    </div>
  );
}
