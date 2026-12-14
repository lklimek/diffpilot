import { skipToken, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { Navigate, useLocation, useNavigate, useParams } from "react-router";
import { ApiError, api, errorText } from "../../api/client";
import { routes } from "../../api/generated/routes";
import type {
  CommentTarget,
  LineSide,
  LinesResponse,
  ManualFilesResponse,
  PrFile,
} from "../../api/generated/types";
import {
  manualFilesKey,
  useCommentActions,
  useReviewSession,
  usePendingReview,
  type ManualCodeRevision,
} from "../../api/queries";
import { usePrTabSubject } from "../../app/tabStatus";
import { Banner } from "../../components/banner/Banner";
import { buttonClass } from "../../components/button/button";
import { CommentComposer, type CommentLine } from "../../components/comment/CommentComposer";
import { commentPlacement } from "../../components/comment/placement";
import { FileHeader, type ViewedState } from "../../components/files/FileHeader";
import { FileTree } from "../../components/files/FileTree";
import {
  displaySide,
  filesHash,
  nextFile,
  parseFilesHash,
  pathOn,
  treeOrder,
} from "../../components/files/model";
import { githubLineUrl } from "../../components/github/links";
import { HelpDialog } from "../../components/help/HelpDialog";
import { FILES_SHORTCUTS, shortcutAction } from "../../components/help/shortcuts";
import { PendingReviewBlock } from "../../components/quiet/PendingReviewBlock";
import { StatusMessage } from "../../components/status/StatusMessage";
import { Tooltip } from "../../components/tooltip/Tooltip";
import { analysisPath, commentsPath, prFilesPath, prOfParams, prPath } from "../pr/paths";
import { ReviewTopBar } from "../shell/ReviewTopBar";
import { useHideContextChanges, type CodeContext } from "../tour/code";
import { useCommentDrafts, useUnresolvedPosts } from "../tour/drafts";
import { loadLayout, saveLayout, showColumn } from "../tour/layout";
import { isTyping, openGithubLine, pendingCountOf, useNoPageScroll } from "../tour/review";
import { Workspace } from "../tour/Workspace";
import { FileCode } from "./FileCode";
import { LineAnnotationsControls, useFileLineAnnotations } from "./LineAnnotations";

const revisionKey = ({ pr }: ManualFilesResponse) => JSON.stringify([pr.base_sha, pr.head_sha]);
const MANUAL_SHORTCUTS = FILES_SHORTCUTS.filter(({ key }) => ["n", "p", "v", "d", "g", "?"].includes(key));

/** Files from the PR landing page, available while analysis is absent or not ready. */
export function ManualFilesScreen() {
  const pr = prOfParams(useParams());
  const { reader, error: sessionError, isPending } = useReviewSession();
  const scope = reader?.sessionScope;
  usePrTabSubject(pr);
  const files = useQuery({
    queryKey: manualFilesKey(pr, scope),
    queryFn: scope === undefined ? skipToken : ({ signal }) => api.getPrFiles(pr, scope, signal),
    retry: false,
  });
  if (reader && scope !== undefined && files.data) {
    return (
      <Admission
        key={`${scope}:${prFilesPath(pr)}`}
        reply={files.data}
        checkFailed={files.isRefetchError}
        login={reader.login}
        scope={scope}
        reload={async () => {
          const result = await files.refetch();
          return result.isSuccess ? result.data : undefined;
        }}
      />
    );
  }
  const error = files.error ?? sessionError;
  return (
    <div className="flex min-h-screen flex-col">
      <ReviewTopBar login={reader?.login ?? null} />
      <main id="main" className="px-5 py-4">
        {error ? (
          <StatusMessage kind="error">{errorText(error)}</StatusMessage>
        ) : isPending || reader ? (
          <StatusMessage kind="loading">Loading the files…</StatusMessage>
        ) : (
          <a href={routes.authLogin.path}>Sign in to review the files</a>
        )}
      </main>
    </div>
  );
}

function Admission({
  reply,
  checkFailed,
  login,
  scope,
  reload,
}: {
  reply: ManualFilesResponse;
  checkFailed: boolean;
  login: string;
  scope: number;
  reload: () => Promise<ManualFilesResponse | undefined>;
}) {
  const location = useLocation();
  const navigate = useNavigate();
  const [analysed] = useState(reply.analysis_id);
  const [opened, setOpened] = useState(reply);
  const pin = new URLSearchParams(location.search);
  if (
    (pin.has("head_sha") && pin.get("head_sha") !== opened.pr.head_sha) ||
    (pin.has("base_sha") && pin.get("base_sha") !== opened.pr.base_sha)
  ) {
    return (
      <StatusMessage kind="error">This link points to an earlier revision of the pull request.</StatusMessage>
    );
  }
  if (analysed && !pin.has("manual")) {
    return (
      <Navigate to={{ pathname: analysisPath(reply.pr, analysed, "files"), hash: location.hash }} replace />
    );
  }
  const stale = revisionKey(opened) !== revisionKey(reply);
  return (
    <ManualReview
      key={revisionKey(opened)}
      reply={stale ? opened : reply}
      login={login}
      scope={scope}
      checkFailed={checkFailed}
      outdated={stale || Boolean(reply.files.current_head && reply.files.current_head !== opened.pr.head_sha)}
      reload={reload}
      onReloaded={(fresh) => {
        if ((pin.has("head_sha") || pin.has("base_sha")) && revisionKey(fresh) !== revisionKey(opened)) {
          pin.set("head_sha", fresh.pr.head_sha);
          pin.set("base_sha", fresh.pr.base_sha);
          void navigate({ pathname: location.pathname, search: pin.toString(), hash: "" }, { replace: true });
        }
        setOpened(fresh);
      }}
    />
  );
}

function ManualReview({
  reply,
  login,
  scope,
  outdated,
  checkFailed,
  reload: readLatest,
  onReloaded,
}: {
  reply: ManualFilesResponse;
  login: string;
  scope: number;
  outdated: boolean;
  checkFailed: boolean;
  reload: () => Promise<ManualFilesResponse | undefined>;
  onReloaded: (fresh: ManualFilesResponse) => void;
}) {
  const { pr, files, threads, threads_status: threadsStatus, analysis_id: analysis } = reply;
  const location = useLocation();
  const { owner, repo, number } = useParams();
  const subject = useMemo(() => prOfParams({ owner, repo, number }), [owner, repo, number]);
  const openHash = useRef(location.hash);
  useEffect(() => {
    openHash.current = location.hash;
  }, [location.hash]);
  const navigate = useNavigate();
  const client = useQueryClient();
  const key = manualFilesKey(subject, scope);
  // Progress updates must not replace the lookup for an unchanged reader and revision.
  const source = useMemo<ManualCodeRevision>(
    () => ({
      pr: subject,
      revision: { base_sha: pr.base_sha, head_sha: pr.head_sha },
      sessionScope: scope,
    }),
    [subject, pr.base_sha, pr.head_sha, scope],
  );
  const { revision } = source;
  const [layout, setLayout] = useState(loadLayout);
  const [filter, setFilter] = useState("");
  const [oldCode, setOldCode] = useState(false);
  const [comment, setComment] = useState<CommentLine | null>(null);
  const [inlineLink, setInlineLink] = useState<{ hash: string; side: LineSide } | null>(null);
  const [showPending, setShowPending] = useState(false);
  const [helpOpen, setHelpOpen] = useState(false);
  const [writeRejected, setWriteRejected] = useState(false);
  const reload = useMutation({ mutationFn: readLatest });
  const moved = outdated || writeRejected;
  const writesBlocked = moved || checkFailed;
  const [hideContextChanges, changeContextVisibility] = useHideContextChanges(login);
  const mainRef = useRef<HTMLDivElement>(null);
  const draftScope = `pr:${prFilesPath(pr)}:${pr.head_sha}:${pr.base_sha}`;
  const drafts = useCommentDrafts(draftScope, login);
  const [unresolved, setUnresolved] = useUnresolvedPosts(draftScope, login);
  const pending = usePendingReview(source);
  const writeError = (error: unknown) => {
    if (!(error instanceof ApiError)) return;
    if (error.code === "pr_head_changed") setWriteRejected(true);
    if (error.code === "pr_head_changed" || error.code === "github_unavailable")
      void client.invalidateQueries({ queryKey: key });
  };
  const actions = useCommentActions(source, writeError);
  const parsed = parseFilesHash(location.hash);
  const linked =
    parsed &&
    files.files.find((f) => f.path === parsed.file || (parsed.side === "base" && f.old_path === parsed.file));
  const link = linked ? parsed : undefined;
  const file = linked ?? treeOrder(files.files)[0];
  const lineAnnotations = useFileLineAnnotations(pr, file?.path, !writesBlocked);
  const active =
    file && comment && comment.target.path === pathOn(file, comment.target.side) ? comment : null;
  const side =
    file &&
    (inlineLink?.hash === location.hash
      ? inlineLink.side
      : link?.side === "base" && file.status !== "added"
        ? "base"
        : displaySide(file));
  const open = (path: string) => {
    const next = files.files.find((f) => f.path === path);
    if (!next) return;
    setComment(null);
    setInlineLink(null);
    setShowPending(false);
    void navigate({ hash: filesHash({ file: path, side: displaySide(next) }), search: location.search });
  };
  useNoPageScroll();
  useEffect(() => {
    mainRef.current?.scrollTo({ top: 0 });
  }, [file?.path]);

  const mark = useMutation({
    mutationFn: ({ file, viewed }: { file: PrFile; viewed: boolean }) =>
      api.setPrFileViewed(subject, { revision, change: { path: file.path, viewed } }, scope),
    onSuccess: (_, { file, viewed }) => {
      client.setQueryData<ManualFilesResponse>(key, (data) => {
        if (!data || revisionKey(data) !== revisionKey(reply)) return data;
        return {
          ...data,
          files: {
            ...data.files,
            files: data.files.files.map((current) =>
              current.path === file.path ? { ...current, viewed: viewed ? "viewed" : "unviewed" } : current,
            ),
          },
        };
      });
      return client.invalidateQueries({ queryKey: key });
    },
    onError: writeError,
  });
  const disabled = (file: PrFile) =>
    writesBlocked
      ? "Reload Files to verify the current revision before marking it."
      : file.viewed === null
        ? "GitHub did not report the Viewed mark for this file."
        : mark.isPending && mark.variables.file.path !== file.path
          ? "Another Viewed change is being saved."
          : null;
  const viewedFor = (file: PrFile): ViewedState => ({
    state: file.viewed,
    saving: mark.isPending && mark.variables.file.path === file.path,
    disabledReason: disabled(file),
    error:
      mark.isError &&
      mark.variables?.file.path === file.path &&
      (file.viewed === null || (file.viewed === "viewed") !== mark.variables.viewed)
        ? {
            message: errorText(mark.error),
            signIn:
              mark.error instanceof ApiError && mark.error.code === "unauthenticated"
                ? routes.authLogin.path
                : undefined,
          }
        : null,
  });
  const toggle = (file: PrFile, advance: boolean) => {
    if (mark.isPending || disabled(file)) return;
    const viewed = file.viewed !== "viewed";
    const hash = location.hash;
    mark.mutate(
      { file, viewed },
      {
        onSuccess: () => {
          const next = advance && viewed && hash === openHash.current && nextFile(files.files, file.path);
          if (next) open(next.path);
        },
      },
    );
  };
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.defaultPrevented || helpOpen || isTyping(event)) return;
      switch (shortcutAction(event.key, MANUAL_SHORTCUTS)) {
        case "next_flow":
        case "previous_flow": {
          const next = file && nextFile(files.files, file.path, event.key === "n" ? 1 : -1);
          if (next) open(next.path);
          return;
        }
        case "toggle_viewed":
          if (file) toggle(file, true);
          return;
        case "toggle_old_code":
          if (file && !file.not_rendered) setOldCode((shown) => !shown);
          return;
        case "github_line":
          event.preventDefault();
          return openGithubLine(
            mainRef.current,
            link?.line === undefined ? undefined : { side: link.side, line: link.line },
          );
        case "help":
          return setHelpOpen(true);
      }
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  });

  const chooseLine = (target: CommentTarget, lines: LinesResponse, extend = false) => {
    if (!file || !side) return;
    const path = pathOn(file, target.side);
    const previous = active?.target;
    const anchor =
      extend && previous?.path === path && previous.side === target.side
        ? (previous.start_line ?? previous.line)
        : target.line;
    const start = Math.min(anchor, target.line);
    const end = Math.max(anchor, target.line);
    const selection = { ...target, path, start_line: start === end ? null : start, line: end };
    const hash = filesHash({ file: file.path, side: target.side, line: start, end });
    setShowPending(false);
    setLayout((current) => showColumn(current, "inspector"));
    setComment({
      target: selection,
      placement: commentPlacement(lines, selection),
      permalink: githubLineUrl(pr, { path, side: target.side, start, end }, false),
    });
    setInlineLink({ hash, side });
    void navigate({ hash, search: location.search }, { replace: true });
  };
  const ctx: Omit<CodeContext, "analysisId"> = {
    hideContextChanges,
    pr,
    files: files.files,
    threads,
    comments: pending.data?.comments ?? [],
    activeLine: active?.target ?? null,
    onComment: chooseLine,
    onLineSelect: (target, how, lines) => chooseLine(target, lines, how.extend),
    revealComment: null,
    onEditComment: writesBlocked ? undefined : actions.edit,
    onDeleteComment: writesBlocked ? undefined : actions.remove,
  };
  let main: ReactNode = <StatusMessage kind="empty">This pull request has no files to show.</StatusMessage>;
  if (file && side) {
    const shown =
      link && side === link.side && link.line !== undefined
        ? {
            start_line: Math.min(link.line, link.end ?? link.line),
            end_line: Math.max(link.line, link.end ?? link.line),
          }
        : file.hunks.length === 0
          ? { start_line: 1, end_line: 1 }
          : undefined;
    main = (
      <div className="grid gap-2">
        <FileHeader
          file={file}
          pr={pr}
          viewed={{ ...viewedFor(file), onToggle: () => toggle(file, true) }}
          oldCode={file.not_rendered ? undefined : { shown: oldCode, onToggle: () => setOldCode(!oldCode) }}
        />
        <LineAnnotationsControls work={lineAnnotations} />
        {file.not_rendered ? (
          <StatusMessage kind="empty">
            This file cannot be shown ({file.not_rendered.replaceAll("_", " ")}).
          </StatusMessage>
        ) : (
          <FileCode
            key={`${file.path}:${side}`}
            file={file}
            side={side}
            revision={source}
            lineAnnotations={lineAnnotations.annotations}
            ctx={ctx}
            annotations={[]}
            removedAnnotations={[]}
            selection={
              active
                ? {
                    side: active.target.side,
                    from: active.target.start_line ?? active.target.line,
                    to: active.target.line,
                  }
                : shown
                  ? { side, from: shown.start_line, to: shown.end_line }
                  : null
            }
            show={shown}
            revealLine={shown?.start_line}
            oldCode={oldCode}
          />
        )}
      </div>
    );
  }
  return (
    <div className="flex h-dvh min-h-0 flex-col">
      <ReviewTopBar
        login={login}
        onHelp={() => setHelpOpen(true)}
        pr={pr}
        currentPath={file?.path}
        hideContextChanges={hideContextChanges}
        onHideContextChanges={changeContextVisibility}
        pendingCount={pendingCountOf(pending)}
        onOpenPending={() => {
          setShowPending(true);
          setLayout((current) => showColumn(current, "inspector"));
        }}
        view={{
          current: "files",
          flowsHref: analysis ? analysisPath(pr, analysis) : null,
          depsHref: analysis ? analysisPath(pr, analysis, "deps") : null,
          filesHref: prFilesPath(pr),
          commentsHref: commentsPath(pr),
          prPageHref: prPath(pr),
          onNavigate: (href) => void navigate(href),
        }}
      />
      {writesBlocked && (
        <Banner
          tone="warn"
          title={moved ? "The pull request changed." : "Could not check the current revision."}
          actions={
            <Tooltip tip="Reads the latest revision and disables writes to the old one.">
              <button
                type="button"
                className={buttonClass("plain", true)}
                aria-disabled={reload.isPending || undefined}
                onClick={() => {
                  if (reload.isPending) return;
                  reload.mutate(undefined, {
                    onSuccess: (fresh) => {
                      if (fresh) {
                        setWriteRejected(false);
                        onReloaded(fresh);
                      }
                    },
                  });
                }}
              >
                {reload.isPending ? "Reloading Files…" : "Reload Files"}
              </button>
            </Tooltip>
          }
        >
          {reload.isSuccess && !reload.data && <p>Could not load the current revision. Try again.</p>}
        </Banner>
      )}
      <Workspace
        layout={layout}
        onChange={(next) => {
          setLayout(next);
          saveLayout(next);
        }}
        mainRef={mainRef}
        titles={{ nav: "Files", main: "File" }}
        navLabel="Files"
        nav={
          <FileTree
            files={files.files}
            current={file?.path ?? null}
            viewedStatus={files.viewed_status}
            filter={filter}
            onFilter={setFilter}
            onSelect={open}
            viewedFor={viewedFor}
            onToggleViewed={(file) => toggle(file, false)}
          />
        }
        main={main}
        inspector={
          showPending && pending.data ? (
            <PendingReviewBlock
              review={pending.data}
              prUrl={pr.html_url}
              onEdit={writesBlocked ? undefined : actions.edit}
              onDelete={writesBlocked ? undefined : actions.remove}
            />
          ) : (
            <section aria-label="Manual review" className="grid gap-2">
              {threadsStatus !== "checked" && (
                <p className="m-0 text-xs text-muted">Some GitHub threads may be unavailable.</p>
              )}
              {pending.isError && <StatusMessage kind="error">{errorText(pending.error)}</StatusMessage>}
              {pending.isPending && (
                <StatusMessage kind="loading">Loading your pending review…</StatusMessage>
              )}
              {!writesBlocked && pending.data && (
                <CommentComposer
                  available={pending.data.commenting_available}
                  line={active}
                  emptyHint="Select a line number to write a pending GitHub review comment."
                  comments={ctx.comments}
                  onCreate={actions.create}
                  onTranslate={(text, signal) => api.translateComment(text, signal, scope)}
                  onEdit={actions.edit}
                  onDelete={actions.remove}
                  onCancel={() => setComment(null)}
                  unresolved={unresolved}
                  onUnresolvedChange={setUnresolved}
                  drafts={drafts}
                />
              )}
            </section>
          )
        }
      />
      <HelpDialog open={helpOpen} onClose={() => setHelpOpen(false)} shortcuts={MANUAL_SHORTCUTS} />
    </div>
  );
}
