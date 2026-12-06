import { useEffect, useState } from "react";
import { Icon } from "./Icon";

/** A code block in a reply: Luau coloured exactly like the script editor (Monaco's own
 *  highlighter and Rove's theme, loaded on first use), with a copy button in its top-right corner. */
export function CodeBlock({ code, className = "ai-code" }: { code: string; className?: string }) {
  const [copied, setCopied] = useState(false);
  const [html, setHtml] = useState<string | null>(null);

  useEffect(() => {
    let live = true;
    // While a reply streams in, wait for the text to settle a moment before colouring it.
    const t = setTimeout(() => {
      void import("../lib/luau").then(({ setupLuau }) => {
        const monaco = setupLuau();
        monaco.editor.setTheme("rove");
        return monaco.editor.colorize(code, "luau", { tabSize: 2 });
      }).then((out) => { if (live) setHtml(out); }).catch(() => { /* plain text stays */ });
    }, 120);
    return () => { live = false; clearTimeout(t); };
  }, [code]);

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
      {html
        // Monaco's colorizer escapes the code itself; the HTML is only its coloured spans.
        ? <pre className={`${className} monaco-colorized`} dangerouslySetInnerHTML={{ __html: html }} />
        : <pre className={className}>{code}</pre>}
    </div>
  );
}
