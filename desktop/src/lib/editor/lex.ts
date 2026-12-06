// A small Luau tokenizer for the editor's own needs: reading the expression
// before the cursor (completion, hover, parameter hints) and re-indenting
// when the formatter isn't available. Syntax errors come from Luau's real
// parser (luau-check.wasm); this only has to split text into tokens.

export type TokKind = "name" | "keyword" | "number" | "string" | "comment" | "op" | "open" | "close";

export interface Tok {
  kind: TokKind;
  /** The text, except for strings, where it is the decoded contents of simple quoted strings. */
  value: string;
  start: number;
  end: number;
  /** Strings and comments that reach the end of the text without closing. */
  open?: boolean;
}

export const KEYWORDS = new Set([
  "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "if", "in", "local", "nil",
  "not", "or", "repeat", "return", "then", "true", "until", "while",
]);

const isNameStart = (c: number) => (c >= 97 && c <= 122) || (c >= 65 && c <= 90) || c === 95;
const isNameChar = (c: number) => isNameStart(c) || (c >= 48 && c <= 57);
const isDigit = (c: number) => c >= 48 && c <= 57;

/** The level of a long bracket opening at i ("[[" is 0, "[==[" is 2), or -1. */
function longBracket(text: string, i: number): number {
  if (text[i] !== "[") return -1;
  let j = i + 1;
  while (text[j] === "=") j++;
  return text[j] === "[" ? j - i - 1 : -1;
}

function closeLong(text: string, from: number, level: number): number {
  const close = `]${"=".repeat(level)}]`;
  const at = text.indexOf(close, from);
  return at === -1 ? -1 : at + close.length;
}

const OPS3 = ["...", "//=", "..="];
const OPS2 = ["==", "~=", "<=", ">=", "..", "::", "->", "+=", "-=", "*=", "/=", "%=", "^=", "//"];

export function lex(text: string, from = 0, to = text.length): Tok[] {
  const out: Tok[] = [];
  let i = from;
  while (i < to) {
    const c = text.charCodeAt(i);
    if (c === 32 || c === 9 || c === 10 || c === 13) { i++; continue; }
    const start = i;
    if (c === 45 && text.charCodeAt(i + 1) === 45) {
      const level = longBracket(text, i + 2);
      if (level >= 0) {
        const end = closeLong(text, i + 4 + level, level);
        out.push({ kind: "comment", value: "", start, end: end === -1 ? to : end, open: end === -1 });
        i = end === -1 ? to : end;
      } else {
        const nl = text.indexOf("\n", i);
        i = nl === -1 || nl > to ? to : nl;
        out.push({ kind: "comment", value: "", start, end: i });
      }
      continue;
    }
    if (isNameStart(c)) {
      while (i < to && isNameChar(text.charCodeAt(i))) i++;
      const word = text.slice(start, i);
      out.push({ kind: KEYWORDS.has(word) ? "keyword" : "name", value: word, start, end: i });
      continue;
    }
    if (isDigit(c) || (c === 46 && isDigit(text.charCodeAt(i + 1)))) {
      while (i < to && /[\w.]/.test(text[i])) {
        if ((text[i] === "e" || text[i] === "E") && (text[i + 1] === "+" || text[i + 1] === "-") && !/^0[xX]/.test(text.slice(start, i))) i++;
        i++;
      }
      out.push({ kind: "number", value: text.slice(start, i), start, end: i });
      continue;
    }
    if (c === 34 || c === 39 || c === 96) {
      const q = text[i];
      let value = "";
      i++;
      let closed = false;
      while (i < to) {
        const ch = text[i];
        if (ch === "\\") { value += text[i + 1] ?? ""; i += 2; continue; }
        if (ch === q) { i++; closed = true; break; }
        if (ch === "\n" && q !== "`") break;
        value += ch;
        i++;
      }
      out.push({ kind: "string", value, start, end: Math.min(i, to), open: !closed });
      continue;
    }
    if (c === 91) {
      const level = longBracket(text, i);
      if (level >= 0) {
        const end = closeLong(text, i + 2 + level, level);
        const stop = end === -1 ? to : end;
        out.push({ kind: "string", value: text.slice(i + 2 + level, end === -1 ? to : end - 2 - level), start, end: stop, open: end === -1 });
        i = stop;
        continue;
      }
    }
    if (c === 40 || c === 91 || c === 123) { out.push({ kind: "open", value: text[i], start, end: ++i }); continue; }
    if (c === 41 || c === 93 || c === 125) { out.push({ kind: "close", value: text[i], start, end: ++i }); continue; }
    const three = text.slice(i, i + 3);
    const two = text.slice(i, i + 2);
    const op = OPS3.includes(three) ? three : OPS2.includes(two) ? two : text[i];
    i += op.length;
    out.push({ kind: "op", value: op, start, end: i });
  }
  return out;
}
