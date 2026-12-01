// Keyboard conventions differ by OS: ⌘ on macOS, Ctrl on Linux and Windows.
export const isMac = /Mac/.test(navigator.userAgent);

/** The platform's command modifier is held (⌘ on macOS, Ctrl elsewhere). */
export function modKey(e: { metaKey: boolean; ctrlKey: boolean }): boolean {
  return isMac ? e.metaKey : e.ctrlKey;
}

/** Outside macOS, show Ctrl/Alt wherever the interface says ⌘/⌥. The labels
 *  live in many components and tour scripts; rewriting the rendered text
 *  keeps them all consistent from one place. */
export function localizeShortcutLabels(root: Node = document.body) {
  if (isMac) return;
  const fix = (text: string) => text.replace(/⌥⌘/g, "Ctrl+Shift+").replace(/⌘\s?/g, "Ctrl+").replace(/⌥/g, "Alt+");
  const visit = (node: Node) => {
    if (node.nodeType === Node.TEXT_NODE) {
      if (node.nodeValue && /[⌘⌥]/.test(node.nodeValue)) node.nodeValue = fix(node.nodeValue);
      return;
    }
    if (node instanceof Element) {
      for (const attr of ["title", "aria-label", "placeholder"]) {
        const v = node.getAttribute(attr);
        if (v && /[⌘⌥]/.test(v)) node.setAttribute(attr, fix(v));
      }
    }
    node.childNodes.forEach(visit);
  };
  visit(root);
  new MutationObserver((records) => {
    for (const r of records) {
      if (r.type === "characterData") visit(r.target);
      else if (r.type === "attributes") visit(r.target);
      else r.addedNodes.forEach(visit);
    }
  }).observe(root, { subtree: true, childList: true, characterData: true, attributes: true, attributeFilter: ["title", "aria-label", "placeholder"] });
}
