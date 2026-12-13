import { useAnchoredPanel } from "../popover/useAnchoredPanel";
import { Tooltip } from "../tooltip/Tooltip";
import { Fragment, useEffect, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import type { LineSide, SymbolCandidate } from "../../api/generated/types";
import { rustSymbolRows, type RustSymbolMask } from "./rustSymbolCode";
import { CodeText } from "./tokens";
import { MAX_HIGHLIGHT_CHARS, type Token } from "./highlight";

export type SymbolResult = {
  precise: boolean;
  candidates: (SymbolCandidate & { open: (() => Promise<void>) | null; viaBase?: boolean })[];
};
export interface SymbolLookup {
  (side: LineSide, line: number, column: number, open?: boolean): Promise<SymbolResult>;
  supports?: (side: LineSide) => boolean;
}

// Rustdoc is repository content. Emit only React text and these formatting elements.
function inline(text: string) {
  return text
    .split(/(`[^`\n]+`|\*\*[^*\n]+\*\*|\*[^*\n]+\*)/u)
    .map((part, i) =>
      part.startsWith("`") && part.endsWith("`") ? (
        <code key={i}>{part.slice(1, -1)}</code>
      ) : part.startsWith("**") && part.endsWith("**") ? (
        <strong key={i}>{part.slice(2, -2)}</strong>
      ) : part.startsWith("*") && part.endsWith("*") ? (
        <em key={i}>{part.slice(1, -1)}</em>
      ) : (
        part
      ),
    );
}
function Rustdoc({ text }: { text: string }) {
  const blocks: ReactNode[] = [];
  let fence: string[] | null = null;
  let paragraph: string[] = [];
  const flush = () => {
    if (paragraph.length) blocks.push(<p key={blocks.length}>{inline(paragraph.join("\n"))}</p>);
    paragraph = [];
  };
  for (const line of text.split("\n")) {
    if (line.startsWith("```")) {
      flush();
      if (fence !== null) {
        blocks.push(
          <pre key={blocks.length}>
            <code>{fence.join("\n")}</code>
          </pre>,
        );
        fence = null;
      } else fence = [];
    } else if (fence !== null) fence.push(line);
    else if (!line.trim()) flush();
    else if (/^#{1,6}\s/.test(line)) {
      flush();
      blocks.push(<strong key={blocks.length}>{inline(line.replace(/^#{1,6}\s+/, ""))}</strong>);
    } else paragraph.push(line);
  }
  flush();
  if (fence !== null) blocks.push(<pre key={blocks.length}>{fence.join("\n")}</pre>);
  return <div className="space-y-1 whitespace-pre-wrap">{blocks}</div>;
}

type Active = {
  lookup: SymbolLookup;
  source: string;
  line: number;
  side: LineSide;
  anchor: HTMLElement;
  result?: SymbolResult;
  failed?: boolean;
};

// Syntax colouring is optional. Slice only tokens that exactly reconstruct the displayed source.
function colored(text: string, tokens: Token[] | undefined, from: number, to: number) {
  const piece = text.slice(from, to);
  if (!tokens) return piece;
  const clipped: Token[] = [];
  let at = 0;
  for (const token of tokens) {
    const end = at + token.content.length;
    if (end > from && at < to)
      clipped.push({ ...token, content: text.slice(Math.max(from, at), Math.min(to, end)) });
    if (end >= to) break;
    at = end;
  }
  return <CodeText text={piece} tokens={clipped} />;
}

export function symbolMasks(
  lookup: SymbolLookup | undefined,
  visit: (add: (side: LineSide, line: number, text: string) => void) => void,
) {
  const ranges: { side: LineSide; from: number; lines: string[] }[] = [];
  if (lookup) {
    let remaining = MAX_HIGHLIGHT_CHARS;
    visit((side, line, text) => {
      if (remaining <= 0 || lookup.supports?.(side) === false) return;
      remaining -= text.length + 1;
      if (remaining >= 0) ranges.push({ side, from: line, lines: [text] });
    });
  }
  return rustSymbolRows(ranges);
}

function* callableWords(text: string, lexical: RustSymbolMask) {
  const suffix = /\s*(?:\(|::\s*(?:<|$)|<|$)/y;
  const code = typeof lexical === "string" ? lexical : text;
  for (const word of code.matchAll(/(?:r#)?[\p{ID_Start}_][\p{ID_Continue}]*/gu)) {
    const callable = (mask: string) => {
      suffix.lastIndex = word.index + word[0].length;
      return mask.startsWith(word[0], word.index) && suffix.test(mask);
    };
    if (typeof lexical === "string" ? callable(lexical) : lexical.some(callable)) yield word;
  }
}

export function SymbolText({
  text,
  lexical,
  tokens,
  side,
  line,
  lookup,
}: {
  text: string;
  lexical: RustSymbolMask | undefined;
  tokens: Token[] | undefined;
  side: LineSide;
  line: number;
  lookup: SymbolLookup;
}) {
  const [stored, setActive] = useState<Active | null>(null);
  const active =
    stored?.lookup === lookup && stored.source === text && stored.line === line && stored.side === side
      ? stored
      : null;
  const seq = useRef(0);
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const { panel } = useAnchoredPanel<HTMLDivElement>({ floatingAnchor: active?.anchor });
  const clear = () => clearTimeout(timer.current);
  useEffect(
    () => () => {
      clearTimeout(timer.current);
      seq.current++;
    },
    [lookup, side, line, text],
  );
  // A missing mask means the side is unsupported or the shared scan budget was exhausted.
  if (lexical === undefined) return <CodeText text={text} tokens={tokens} />;
  const close = () => {
    clear();
    seq.current++;
    setActive(null);
  };
  const leave = () => {
    clear();
    timer.current = setTimeout(() => {
      if (!panel.current?.contains(document.activeElement)) close();
    }, 250);
  };
  const inspect = async (anchor: HTMLElement, column: number, open = false) => {
    clear();
    const id = ++seq.current;
    const position = { lookup, source: text, line, side, anchor };
    setActive(position);
    try {
      const result = await lookup(side, line, column, open);
      if (id === seq.current) setActive({ ...position, result });
    } catch {
      if (id === seq.current) setActive({ ...position, failed: true });
    }
  };
  const openCandidate = async (button: HTMLButtonElement, candidate: SymbolResult["candidates"][number]) => {
    const id = ++seq.current;
    try {
      await candidate.open?.();
    } catch {
      if (!active || id !== seq.current) return;
      if (document.activeElement === button) {
        active.anchor.focus();
        clear(); // Moving focus out of the panel schedules dismissal on blur.
      }
      setActive((current) => (current === active ? { ...active, result: undefined, failed: true } : current));
    }
  };
  const rendered: ReactNode[] = [];
  let from = 0;
  const exact = tokens?.map((t) => t.content).join("") === text ? tokens : undefined;
  for (const word of callableWords(text, lexical)) {
    if (rendered.length >= 96) break;
    const at = word.index!;
    const name = word[0];
    if (["if", "while", "for", "match", "return", "fn", "let", "else", "loop"].includes(name)) continue;
    if (from < at) rendered.push(<Fragment key={`t${from}`}>{colored(text, exact, from, at)}</Fragment>);
    const column = () => new TextEncoder().encode(text.slice(0, at)).length;
    rendered.push(
      <span
        key={at}
        role="button"
        data-rust-symbol=""
        tabIndex={-1}
        aria-label={`Inspect ${name}`}
        aria-haspopup="dialog"
        className="cursor-help rounded-sm hover:underline focus-visible:outline"
        onMouseEnter={(e) => {
          clear();
          const el = e.currentTarget;
          timer.current = setTimeout(() => void inspect(el, column()), 180);
        }}
        onMouseLeave={leave}
        onBlur={leave}
        onClick={(e) => {
          if (e.ctrlKey || e.metaKey) {
            e.preventDefault();
            e.stopPropagation();
            void inspect(e.currentTarget, column(), true);
          } else if (e.detail === 0) {
            // Assistive technology may activate a button with a click and no pointer gesture.
            void inspect(e.currentTarget, column());
          }
        }}
        onKeyDown={(e) => {
          if (e.key === "Escape") {
            e.stopPropagation();
            close();
          } else if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            e.stopPropagation();
            if (active?.anchor === e.currentTarget && active.result && !(e.ctrlKey || e.metaKey))
              panel.current?.querySelector("button")?.focus();
            else void inspect(e.currentTarget, column(), e.ctrlKey || e.metaKey);
          }
        }}
      >
        {colored(text, exact, at, at + name.length)}
      </span>,
    );
    from = at + name.length;
  }
  if (from < text.length)
    rendered.push(<Fragment key={`t${from}`}>{colored(text, exact, from, text.length)}</Fragment>);
  return (
    <>
      {rendered}
      {active &&
        createPortal(
          <div
            role="dialog"
            aria-label="Rust definition"
            ref={panel}
            onMouseEnter={clear}
            onMouseLeave={leave}
            onFocus={clear}
            onBlur={leave}
            onKeyDown={(e) => {
              if (e.key === "Escape") {
                e.stopPropagation();
                active.anchor.focus();
                close();
              }
            }}
            className="fixed z-50 w-max max-w-[min(34rem,95vw)] overflow-auto rounded border border-border bg-surface p-3 font-sans text-sm whitespace-normal shadow-lg"
          >
            {active.failed ? (
              "Source lookup unavailable."
            ) : !active.result ? (
              "Looking up the definition…"
            ) : !active.result.candidates.length ? (
              "No source-confirmed definition."
            ) : (
              <>
                {!active.result.precise && <p>Possible definitions</p>}
                {active.result.candidates.map((c) => (
                  <section key={`${c.path}:${c.line}:${c.column}`} className="space-y-1">
                    <pre className="whitespace-pre-wrap">{c.signature}</pre>
                    {c.documentation ? <Rustdoc text={c.documentation} /> : <p>No source Rustdoc.</p>}
                    {c.open ? (
                      <Tooltip tip="Opens this definition in a new tab.">
                        <button
                          type="button"
                          role="link"
                          onClick={(event) => void openCandidate(event.currentTarget, c)}
                          onAuxClick={(event) => {
                            if (event.button === 1) {
                              event.preventDefault();
                              event.currentTarget.click();
                            }
                          }}
                          className="cursor-pointer text-left text-accent underline"
                        >
                          Open {c.label} · {c.path}:{c.line}
                          {c.viaBase ? " · via base repository" : ""}
                        </button>
                      </Tooltip>
                    ) : (
                      <p>
                        {c.label} · {c.path}:{c.line} · Repository unavailable
                      </p>
                    )}
                  </section>
                ))}
              </>
            )}
          </div>,
          document.body,
        )}
    </>
  );
}
