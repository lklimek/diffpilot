import type { LinesResponse } from "../../api/generated/types";

const MAX_LINE = 4096;

// A partial range may begin inside a literal. Recognize a possible closing delimiter before resuming code.
function closesPartialLiteral(text: string, quote: number) {
  const start = text.lastIndexOf("\n", quote - 1) + 1;
  const prefix = text.slice(start, quote);
  const word = /(?<![\p{ID_Continue}])[\p{ID_Start}_][\p{ID_Continue}]*$/u.exec(prefix)?.[0];
  if (word && !["b", "c", "return", "break", "yield"].includes(word)) return true;
  if (prefix.trim() || /(?:[=(:,[!{]|=>|\b(?:return|break|yield))$/.test(text.slice(0, start).trimEnd()))
    return false;
  return /^(?:#+|[ \t]*(?:[,;.)}\]=]|\r?\n|$))/.test(text.slice(quote + 1));
}

// A leading line comment may instead finish a block opened before the range.
// Both readings start in known lexical states, so neither needs further recovery.
function ambiguousCommentTail(text: string, lineEnd: number): string {
  const carried = maskRust(text, false);
  if (lineEnd === text.length) return carried;
  const later = text.slice(lineEnd);
  const ordinary = maskRust(later, false);
  if (carried.endsWith(ordinary)) return carried;
  let code = carried.slice(0, lineEnd);
  for (let i = 0; i < later.length; i++) {
    const ordinaryChar = ordinary.charAt(i);
    const carriedChar = carried.charAt(lineEnd + i);
    const sourceChar = later.charAt(i);
    // Either reading can expose code or separate a name from its call parentheses.
    if (ordinaryChar === sourceChar || carriedChar === sourceChar) code += sourceChar;
    else code += ordinaryChar === " " || carriedChar === " " ? " " : "~";
  }
  return code;
}

// Mask trivia without moving UTF-16 indices. Strings interrupt a call suffix; comments act as whitespace.
function maskRust(text: string, partial: boolean): string {
  const tokens =
    /(?<![\p{ID_Continue}])(?:br|cr|r)(#{0,255})"|"|'(?:\\(?:u\{[\da-fA-F_]+\}|x[\da-fA-F]{2}|.)|[^'\\])'|\/\/[^\n]*|\/\*/gu;
  const ordinaryEnd = /\\[\s\S]|"/g;
  const delimiters = /\/\*|\*\//g;
  let from = 0,
    code = "",
    hasCode = false;
  for (let token; (token = tokens.exec(text));) {
    let start = token.index;
    let gap = text.slice(from, start);
    const comment = token[0].startsWith("/");
    if (token[1] !== undefined) {
      const end = '"' + token[1];
      const at = text.indexOf(end, tokens.lastIndex);
      tokens.lastIndex = at < 0 ? text.length : at + end.length;
    } else if (token[0] === "/*") {
      let depth = 1;
      delimiters.lastIndex = tokens.lastIndex;
      let mark;
      while (depth && (mark = delimiters.exec(text))) depth += mark[0] === "/*" ? 1 : -1;
      tokens.lastIndex = depth ? text.length : delimiters.lastIndex;
    } else if (partial && token[0].startsWith("//") && !hasCode && !gap.trim()) {
      const close = token[0].indexOf("*/");
      if (close >= 0) {
        const tail = start + close + 2;
        return (
          code + gap + " ".repeat(close + 2) + ambiguousCommentTail(text.slice(tail), tokens.lastIndex - tail)
        );
      }
    } else if (token[0] === '"') {
      if (partial && !hasCode && closesPartialLiteral(text, start)) {
        while (text[tokens.lastIndex] === "#") tokens.lastIndex++;
        code = "";
        gap = "";
        start = 0;
      } else {
        ordinaryEnd.lastIndex = tokens.lastIndex;
        let mark;
        do {
          mark = ordinaryEnd.exec(text);
        } while (mark && mark[0] !== '"');
        tokens.lastIndex = mark ? ordinaryEnd.lastIndex : text.length;
      }
    }
    hasCode ||= !comment || /\S/.test(gap);
    code += gap + (comment ? " " : "~").repeat(tokens.lastIndex - start);
    from = tokens.lastIndex;
  }
  return code + text.slice(from);
}

export const rustSymbolCode = (text: string, line: number) =>
  text.length <= MAX_LINE ? maskRust(text, line > 1) : "";

type Range = Pick<LinesResponse, "from" | "side" | "lines">;

export function rustSymbolRows(ranges: Range[]) {
  const rows = new Map<string, string>();
  let side: Range["side"] | undefined,
    next = 0;
  let run: string[] = [];
  const flush = () => {
    if (!run.length) return;
    const first = next - run.length;
    const code = maskRust(run.join("\n"), first > 1);
    let at = 0;
    run.forEach((text, i) => {
      rows.set(`${side}:${first + i}`, code.slice(at, at + text.length));
      at += text.length + 1;
    });
    run = [];
  };
  for (const range of ranges.sort((a, b) => a.side.localeCompare(b.side) || a.from - b.from)) {
    if (side !== range.side || range.from > next) {
      flush();
      side = range.side;
      next = range.from;
    }
    while (next < range.from + range.lines.length) {
      const text = range.lines[next - range.from]!;
      if (text.length <= MAX_LINE) run.push(text);
      else {
        flush();
        rows.set(`${side}:${next}`, "");
      }
      next++;
    }
  }
  flush();
  return rows;
}
