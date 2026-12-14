// Code of the review screen: ranges fetched here and drawn by the code-view components (rule A7).
import type { UseQueryResult } from "@tanstack/react-query";
import { useMemo, useState, type ReactNode } from "react";
import type { CodeViewProps } from "../../components/code-view/CodeView";
import { api, errorText } from "../../api/client";
import type {
  AnalysisId,
  Annotation,
  AnnotationId,
  CommentTarget,
  Evidence,
  FragmentKind,
  GithubThread,
  LineRange,
  LineSide,
  LinesResponse,
  PendingComment,
  PrFile,
  RangeQuery,
  RelocationRecommendation,
  RiskBand,
} from "../../api/generated/types";
import { useDiff, useLines, useRevisionScope, type CodeRevision } from "../../api/queries";
import { highlight } from "../../app/highlight";
import { ClassicDiff } from "../../components/code-view/ClassicDiff";
import { CodeView } from "../../components/code-view/CodeView";
import type { MarkerTarget } from "../../components/code-view/markers";
import type { GithubThreadActions } from "../../components/comments/GithubThreadPreview";
import { RelocationMarker, relocationKey } from "../../components/deps/Relocations";
import { StatusMessage } from "../../components/status/StatusMessage";
import { pathOn } from "../../components/files/model";
import { githubLineUrls, type PrLinkBase } from "../../components/github/links";
import type { LineGithubLink } from "../../components/code-view/LineGithub";
import { lookupDefinition, symbolLinks } from "./symbols";
import type { SymbolLookup } from "../../components/code-view/Symbols";
import { Tooltip } from "../../components/tooltip/Tooltip";
import type { AskLineStatusLookup, AskStatusAtLine } from "../../components/ask/lineStatus";

function readHideContextChanges(key: string): boolean {
  try {
    return localStorage.getItem(key) !== "false";
  } catch {
    return true;
  }
}

/** "Hide comment and import changes" of the review views, remembered per user (default on). */
export function useHideContextChanges(login: string | null): [boolean, (hide: boolean) => void] {
  const key = `diffpilot.hide-context-changes.${login ?? "anonymous"}`;
  const [preference, setPreference] = useState(() => ({ key, hide: readHideContextChanges(key) }));
  if (preference.key !== key) setPreference({ key, hide: readHideContextChanges(key) });
  const change = (next: boolean) => {
    setPreference({ key, hide: next });
    try {
      localStorage.setItem(key, String(next));
    } catch {
      /* Storage unavailable; keep this view's preference. */
    }
  };
  return [preference.hide, change];
}

/** Most lines one range request may ask for (`RangeQuery::MAX_LINES`, http-api.md "Ranges"). */
export const MAX_RANGE_LINES = 2000;

/** Range requests of at most `MAX_RANGE_LINES` lines covering `ranges`, in order; disjoint ranges stay apart. */
export function rangeChunks(path: string, side: LineSide, ranges: readonly LineRange[]): RangeQuery[] {
  return ranges.flatMap((r) => {
    const chunks: RangeQuery[] = [];
    for (let from = r.start_line; from <= r.end_line; from += MAX_RANGE_LINES) {
      chunks.push({ path, side, from, to: Math.min(r.end_line, from + MAX_RANGE_LINES - 1) });
    }
    return chunks;
  });
}

/** What every code view of the screen shares: markers and the comment action. */
export interface CodeContext {
  hideContextChanges?: boolean;
  analysisId: AnalysisId;
  pr?: PrLinkBase;
  files?: readonly PrFile[];
  relocations?: readonly RelocationRecommendation[];
  threads: readonly GithubThread[];
  comments: readonly PendingComment[];
  /** The line a comment is being written on (its file only is marked). */
  activeLine: CommentTarget | null;
  /** A line number was activated: comment on it; `lines` are the displayed lines it belongs to. */
  onComment: (target: CommentTarget, lines: LinesResponse) => void;
  /** A line number was activated in the Files view: select it (`extend`: Shift or drag); else `onComment`. */
  onLineSelect?: (target: CommentTarget, how: { extend: boolean }, lines: LinesResponse) => void;
  /** "Ask about this line" (or the selected lines); not offered without it (no step open). */
  onAskLine?: (target: CommentTarget) => void;
  askStatus?: AskLineStatusLookup;
  /** A pending comment to show open where its line is displayed. */
  revealComment: string | null;
  /** Edit and delete of a pending comment, on GitHub. */
  onEditComment?: (commentId: string, body: string) => Promise<void>;
  onDeleteComment?: (commentId: string) => Promise<void>;
  /** The line an evidence link jumped to: highlighted briefly where it is displayed. */
  flash?: Evidence | null;
  /** "Show in Inspector" of a remark or GitHub thread popover. */
  onShowInInspector?: (target: MarkerTarget) => void;
  onAskRemark?: (annotation: Annotation) => void;
  /** "N.M" of a thread's step when it is not the step shown. */
  otherThreadStep?: (thread: GithubThread) => string | null;
  threadActions?: GithubThreadActions;
}

interface LinesCodeProps extends Pick<
  CodeViewProps,
  | "bandOf"
  | "remarkOwner"
  | "selection"
  | "hunkOf"
  | "selectedHunk"
  | "onSelectHunk"
  | "removedAnnotations"
  | "remarkStartOnly"
  | "removedMarkerLine"
  | "askLineHint"
  | "before"
  | "after"
  | "beforeControl"
  | "afterControl"
  | "leadingControl"
  | "lineAnnotations"
> {
  ctx: Omit<CodeContext, "analysisId">;
  revision: CodeRevision;
  revealLine?: number;
  lines: UseQueryResult<LinesResponse>;
  annotations?: readonly Annotation[];
  band?: RiskBand | null;
  kind?: FragmentKind;
  selectedAnnotation?: AnnotationId | null;
  onSelectAnnotation?: (ids: AnnotationId[]) => void;
}

function codeRelocations(ctx: Pick<CodeContext, "pr" | "relocations">, path: string) {
  const pr = ctx.pr;
  if (!pr || !ctx.relocations?.length) return;
  const byLine = new Map<string, ReactNode[]>();
  for (const move of ctx.relocations) {
    if (move.source.file !== path) continue;
    const key = `${move.source.side}:${move.source.line}`;
    byLine.set(key, [
      ...(byLine.get(key) ?? []),
      <RelocationMarker key={relocationKey(move)} pr={pr} move={move} />,
    ]);
  }
  return byLine;
}

function useSymbolLookup(
  ctx: Pick<CodeContext, "pr" | "files">,
  revision: CodeRevision,
  positionPath?: string,
  positionSide?: LineSide,
) {
  const scope = useRevisionScope(revision);
  return useMemo<SymbolLookup | undefined>(() => {
    const pr = ctx.pr;
    if (scope === undefined || !pr || !positionPath || !positionSide) return;
    const displayed = ctx.files?.find((f) => pathOn(f, positionSide) === positionPath);
    const pathAt = (side: LineSide) => (displayed ? pathOn(displayed, side) : positionPath);
    const supports = (side: LineSide) => pathAt(side).endsWith(".rs");
    if (!supports("base") && !supports("head")) return;
    const lookup: SymbolLookup = (side, line, column, open) =>
      lookupDefinition(
        open,
        async () => {
          const path = pathAt(side);
          const position = { path, side, line, column };
          const response =
            typeof revision === "string"
              ? await api.getSymbol(revision, position, scope)
              : await api.getPrSymbol(
                  revision.pr,
                  { ...position, ...revision.revision },
                  revision.sessionScope,
                );
          return symbolLinks(pr, revision, side, response);
        },
        async (navigating) => {
          if (navigating) await api.getBrowserSession();
          api.requireSessionScope(scope);
        },
      );
    lookup.supports = supports;
    return lookup;
  }, [ctx.pr, ctx.files, positionPath, positionSide, revision, scope]);
}

/** A code view of fetched lines, or their loading / error state; truncated removed blocks load on demand. */
export function LinesCode({ ctx, revision, lines, ...view }: LinesCodeProps) {
  // Removed blocks whose rest the user asked for, by their first base line.
  const [opened, setOpened] = useState<readonly number[]>([]);
  const githubLine = useGithubLines(ctx, lines.data?.path);
  const symbolLookup = useSymbolLookup(ctx, revision, lines.data?.path, lines.data?.side);
  if (lines.isPending) return <StatusMessage kind="loading">Loading the code…</StatusMessage>;
  if (lines.isError) {
    return <StatusMessage kind="error">Cannot show the code: {errorText(lines.error)}</StatusMessage>;
  }
  const data = lines.data;
  const active = ctx.activeLine?.path === data.path ? ctx.activeLine : null;
  const ask = askLineActions(ctx, data.path, data.side);
  const flash =
    ctx.flash?.file === data.path &&
    ctx.flash.side === data.side &&
    ctx.flash.line >= data.from &&
    ctx.flash.line <= data.to
      ? ctx.flash.line
      : undefined;
  return (
    <>
      <CodeView
        hideContextChanges={ctx.hideContextChanges}
        lines={data}
        flashLine={flash}
        githubLine={githubLine}
        symbolLookup={symbolLookup}
        {...view}
        threads={ctx.threads}
        relocations={codeRelocations(ctx, data.path)}
        comments={ctx.comments}
        revealComment={ctx.revealComment}
        onEditComment={ctx.onEditComment}
        onDeleteComment={ctx.onDeleteComment}
        activeLine={active && { side: active.side, line: active.line }}
        highlight={highlight}
        onLineAction={(target, how) => {
          const source =
            [...(view.before ?? []), ...(view.after ?? [])].find(
              ({ lines: context }) =>
                target.side === context.side && context.from <= target.line && target.line <= context.to,
            )?.lines ?? data;
          if (ctx.onLineSelect) ctx.onLineSelect(target, how, source);
          else ctx.onComment(target, source);
        }}
        {...ask}
        onLoadDeleted={(block) => setOpened((all) => [...all, block.base_start])}
        onShowInInspector={ctx.onShowInInspector}
        onAskRemark={ctx.onAskRemark}
        otherThreadStep={ctx.otherThreadStep}
        threadActions={ctx.threadActions}
      />
      {data.deleted
        .filter((block) => opened.includes(block.base_start))
        .map((block) => (
          <CodeChunks
            key={block.base_start}
            ctx={ctx}
            revision={revision}
            lineAnnotations={view.lineAnnotations}
            path={ctx.files?.find((file) => pathOn(file, data.side) === data.path)?.old_path ?? data.path}
            side="base"
            ranges={[
              {
                start_line: block.base_start + block.lines.length,
                end_line: block.base_start + block.total_lines - 1,
              },
            ]}
          />
        ))}
    </>
  );
}

/** Use the exact repository path on the row's commit, including the old path of a renamed file. */
function askLineActions(
  { files, onAskLine, askStatus }: Pick<CodeContext, "files" | "onAskLine" | "askStatus">,
  path: string,
  side: LineSide,
): { onAskLine?: CodeContext["onAskLine"]; askStatus?: AskStatusAtLine } {
  const file = files?.find((candidate) => pathOn(candidate, side) === path);
  const pathAt = (at: LineSide) => (file ? pathOn(file, at) : path);
  return {
    onAskLine: onAskLine && ((target) => onAskLine({ ...target, path: pathAt(target.side) })),
    askStatus: askStatus && ((at, line) => askStatus(pathAt(at), at, line)),
  };
}

function useGithubLines(
  { pr, files }: Pick<CodeContext, "pr" | "files">,
  path: string | undefined,
): LineGithubLink | undefined {
  return useMemo(() => {
    if (!pr || !path) return;
    const file = files?.find((f) => f.path === path) ?? files?.find((f) => f.old_path === path);
    const diffPath = file?.path ?? path;
    const head = githubLineUrls(pr, file ? pathOn(file, "head") : path, "head", false);
    const base = githubLineUrls(pr, file ? pathOn(file, "base") : path, "base", false);
    const headDiff = githubLineUrls(pr, diffPath, "head", true);
    const baseDiff = githubLineUrls(pr, diffPath, "base", true);
    return (side, line, inDiff) =>
      inDiff && !file?.not_rendered
        ? {
            url: (side === "head" ? headDiff : baseDiff)(line),
            tip: "GitHub shows the latest commits, which may differ from the analysed ones.",
          }
        : {
            url: (side === "head" ? head : base)(line),
            tip: `Open line ${line} on GitHub at the analysed commit (new tab)`,
          };
  }, [files, path, pr]);
}

/** Code view of one range of at most `MAX_RANGE_LINES` lines. */
export function RangeCode({ ctx, query }: { ctx: CodeContext; query: RangeQuery }) {
  return <CodeRange ctx={ctx} revision={ctx.analysisId} query={query} />;
}

function CodeRange({
  ctx,
  revision,
  query,
  lineAnnotations,
}: {
  ctx: Omit<CodeContext, "analysisId">;
  revision: CodeRevision;
  query: RangeQuery;
  lineAnnotations?: ReadonlyMap<string, string>;
}) {
  return (
    <LinesCode
      ctx={ctx}
      revision={revision}
      lines={useLines(revision, query)}
      lineAnnotations={lineAnnotations}
    />
  );
}

interface Chunks {
  path: string;
  side: LineSide;
  ranges: readonly LineRange[];
}

/** Code of line ranges of any length (impact, quiet rows, removed code): one request-sized part at a time. */
export function ChunkedCode({ ctx, ...chunks }: Chunks & { ctx: CodeContext }) {
  return <CodeChunks ctx={ctx} revision={ctx.analysisId} {...chunks} />;
}

function CodeChunks({
  ctx,
  revision,
  path,
  side,
  ranges,
  lineAnnotations,
}: Chunks & {
  ctx: Omit<CodeContext, "analysisId">;
  revision: CodeRevision;
  lineAnnotations?: ReadonlyMap<string, string>;
}) {
  const chunks = rangeChunks(path, side, ranges);
  const [shown, setShown] = useState(1);
  const next = chunks[shown];
  return (
    <div data-code-path={path} className="grid gap-1.5">
      {chunks.slice(0, shown).map((query) => (
        <CodeRange
          key={`${query.from}-${query.to}`}
          ctx={ctx}
          revision={revision}
          query={query}
          lineAnnotations={lineAnnotations}
        />
      ))}
      {next && (
        <Tooltip
          tip="Loads and shows the next part of these lines; long ranges load in parts."
          className="justify-self-start"
        >
          <button
            type="button"
            onClick={() => setShown((n) => n + 1)}
            className="cursor-pointer rounded border border-border bg-surface px-2 py-0.5 text-[12px] text-text hover:border-accent"
          >
            Show lines {next.from}–{next.to} of {path}
            {side === "base" ? " (base commit)" : ""}
          </button>
        </Tooltip>
      )}
    </div>
  );
}

/** A whole file's classic diff, loaded in bounded ranges on demand. */
export function FileDiffCode({ ctx, path, side }: { ctx: CodeContext; path: string; side: LineSide }) {
  const metadata = useLines(ctx.analysisId, { path, side, from: 1, to: 1 });
  const [shown, setShown] = useState(1);
  if (metadata.isPending) return <StatusMessage kind="loading">Loading the diff…</StatusMessage>;
  if (metadata.isError)
    return <StatusMessage kind="error">Cannot show the diff: {errorText(metadata.error)}</StatusMessage>;
  const chunks = rangeChunks(path, side, [
    { start_line: 1, end_line: Math.max(1, metadata.data.total_lines) },
  ]);
  const next = chunks[shown];
  return (
    <div data-code-path={path} className="grid gap-1.5">
      {chunks.slice(0, shown).map((query) => (
        <DiffCode key={query.from} revision={ctx.analysisId} query={query} comments={ctx} />
      ))}
      {next && (
        <Tooltip tip="Loads the next part of this file's classic diff; nothing is hidden by the comment/import switch.">
          <button
            type="button"
            className="cursor-pointer text-accent underline"
            onClick={() => setShown((n) => n + 1)}
          >
            Show diff lines {next.from}–{next.to}
          </button>
        </Tooltip>
      )}
    </div>
  );
}

/** Classic diff of a range ("Show old code", inspector section 1). */
export function DiffCode({
  revision,
  query,
  comments,
  lineAnnotations,
}: {
  revision: CodeRevision;
  lineAnnotations?: ReadonlyMap<string, string>;
  query: RangeQuery;
  /** The reviewer's pending comments with edit and delete, marked on their lines. */
  comments?: Pick<
    CodeContext,
    | "comments"
    | "onEditComment"
    | "onDeleteComment"
    | "onAskLine"
    | "askStatus"
    | "pr"
    | "files"
    | "relocations"
  >;
}) {
  const diff = useDiff(revision, query);
  const symbolLookup = useSymbolLookup(comments ?? {}, revision, diff.data?.path, diff.data?.side);
  const githubLine = useGithubLines(comments ?? {}, query.path);
  if (diff.isPending) return <StatusMessage kind="loading">Loading the diff…</StatusMessage>;
  if (diff.isError) {
    return <StatusMessage kind="error">Cannot show the diff: {errorText(diff.error)}</StatusMessage>;
  }
  return (
    <ClassicDiff
      diff={diff.data}
      symbolLookup={symbolLookup}
      relocations={codeRelocations(comments ?? {}, diff.data.path)}
      githubLine={githubLine}
      highlight={highlight}
      comments={comments?.comments}
      lineAnnotations={lineAnnotations}
      onEditComment={comments?.onEditComment}
      onDeleteComment={comments?.onDeleteComment}
      {...askLineActions(comments ?? {}, query.path, query.side)}
    />
  );
}
