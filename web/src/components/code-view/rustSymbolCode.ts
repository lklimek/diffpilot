import type { LinesResponse } from "../../api/generated/types";

const MAX_LINE = 4096;

// Mask trivia without moving UTF-16 indices. Strings interrupt a call suffix; comments act as whitespace.
function maskRust(text: string, partial: boolean) {
  const tokens =
    /(?<![\p{ID_Continue}])(?:br|cr|r)(#{0,255})"|"|'(?:\\(?:u\{[\da-fA-F_]+\}|x[\da-fA-F]{2}|.)|[^'\\])'|\/\/[^\n]*|\/\*/gu;
  const ordinaryEnd = /\\[\s\S]|"/g;
  const delimiters = /\/\*|\*\//g;
  let from = 0,
    code = "";
  for (let token; (token = tokens.exec(text));) {
    let start = token.index;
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
    } else if (token[0] === '"') {
      // A slice starting mid-literal can end with an identifier against its closing quote.
      const prefix =
        partial &&
        from === 0 &&
        /(?<![\p{ID_Continue}])[\p{ID_Start}_][\p{ID_Continue}]*$/u.exec(text.slice(0, start))?.[0];
      if (prefix && !["b", "c", "return", "break", "yield"].includes(prefix)) {
        while (text[tokens.lastIndex] === "#") tokens.lastIndex++;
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
    code += text.slice(from, start) + (comment ? " " : "~").repeat(tokens.lastIndex - start);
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
