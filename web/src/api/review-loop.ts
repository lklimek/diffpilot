// Queries and mutations of the review loop (docs/review-workflow-plan.md §6: RC1–RC17, RW1–RW2, RN1–RN3) and the
// Ask questions about its items (RC7).
import { useEffect, useRef, useState } from "react";
import {
  keepPreviousData,
  skipToken,
  useInfiniteQuery,
  useMutation,
  useQuery,
  useQueryClient,
  type QueryClient,
} from "@tanstack/react-query";
import { api, ApiError, AssessmentAdmissionError, errorText, type AssessmentAdmissionIssue } from "./client";
import { useReviewSession } from "./queries";
import { awaitsFinalAnswer, QUESTIONS_POLL_MS, withoutRetried } from "./questionHistory";
import type {
  CommentItem,
  CommentsOverview,
  AnalysisId,
  AnchoredAskRequest,
  AskQuestion,
  ChannelKind,
  ContextQuery,
  CarryOverPage,
  DecideRequest,
  DecisionBatchRequest,
  DecisionBatchRow,
  DecisionId,
  Gate,
  PrRef,
  PutChannelRequest,
} from "./generated/types";

/** How often Comments reads the overview and items while a page shows them (plan §4.1). */
export const COMMENTS_POLL_MS = 60_000;

const prKey = (pr: PrRef) => [pr.repo.owner, pr.repo.name, pr.number] as const;

const overviewKey = (pr: PrRef) => ["comments", ...prKey(pr)] as const;
const itemsKey = (pr: PrRef | null) => ["comment-items", ...(pr ? prKey(pr) : [])] as const;

export const cachedCommentsOverview = (client: QueryClient, pr: PrRef, scope: number) =>
  client.getQueryData<CommentsOverview>([...overviewKey(pr), scope]);

/** One authorized read of an analysis to identify its pull request. */
export const useAnalysisOnce = (id: AnalysisId, enabled = true) => {
  const { reader } = useReviewSession();
  const scope = reader?.sessionScope;
  return useQuery({
    queryKey: ["analysis-once", id, scope],
    queryFn: scope === undefined ? skipToken : () => api.getAnalysis(id, scope),
    enabled,
  });
};

/** The PR page (RC1). */
export const usePrPage = (pr: PrRef, scope: number | undefined) =>
  useQuery({
    queryKey: ["pr-page", ...prKey(pr), scope],
    queryFn: scope === undefined ? skipToken : () => api.getPrPage(pr, scope),
  });

/** Comments overview: header, counts, rounds, queue (RC2); read again every minute. */
export const useCommentsOverview = (pr: PrRef, enabled: boolean, scope: number | undefined) =>
  useQuery({
    queryKey: [...overviewKey(pr), scope],
    queryFn: scope === undefined ? skipToken : () => api.getComments(pr, scope),
    enabled: enabled && scope !== undefined,
    refetchInterval: COMMENTS_POLL_MS,
  });

/** Every item with its assessment, decisions and effects (RC4); none without a PR or while not `enabled`. */
export const useCommentItems = (pr: PrRef | null, enabled: boolean, scope: number | undefined) =>
  useQuery({
    queryKey: [...itemsKey(pr), scope],
    queryFn: !pr || scope === undefined ? skipToken : () => api.listCommentItems(pr, undefined, scope),
    refetchInterval: COMMENTS_POLL_MS,
    enabled: pr !== null && scope !== undefined && enabled,
  });

/** Standing GitHub imports since the visit preceding this one. */
export const useImportedCommentItems = (pr: PrRef, enabled: boolean, scope: number | undefined) =>
  useQuery({
    queryKey: [...itemsKey(pr), "imported-unseen", scope],
    queryFn:
      scope === undefined
        ? skipToken
        : () => api.listCommentItems(pr, { state: null, kind: null, imported_unseen: true }, scope),
    refetchInterval: enabled ? COMMENTS_POLL_MS : false,
    enabled,
  });

/** The code an item (`C<no>`) discusses, its flows and notes elsewhere (RC5); none without an item. */
export const useCommentContext = (
  pr: PrRef,
  item: Pick<CommentItem, "no" | "revision"> | null,
  head: string,
  relocationRevision: string | undefined,
  query: ContextQuery,
  scope: number,
) =>
  useQuery({
    queryKey: [
      "comment-context",
      ...prKey(pr),
      item?.no,
      item?.revision,
      head,
      relocationRevision ?? null,
      query.from,
      query.to,
      scope,
    ],
    queryFn: () => api.getCommentContext(pr, item!.no, query, scope),
    enabled: item !== null,
  });

/** Decision log and feed state (RC10). */
export const useCommentLog = (pr: PrRef, scope: number) =>
  useQuery({ queryKey: ["comment-log", ...prKey(pr), scope], queryFn: () => api.getCommentLog(pr, scope) });

const MARKED_ITEMS_KEY = ["marked-items"] as const;

export function useMarkedItems(scope: number) {
  return useInfiniteQuery({
    queryKey: [...MARKED_ITEMS_KEY, scope],
    queryFn: ({ pageParam }) => api.listMarkedItems(pageParam, scope),
    initialPageParam: null as string | null,
    getNextPageParam: (last) => last.next_cursor,
  });
}

/** Carry-overs of one PR (`owner/name/number`) or of all (RC11): the newest page, then older ones on request. */
export function useCarryOvers(pr: string | null, scope: number | undefined) {
  const query = useInfiniteQuery({
    queryKey: ["carry-overs", pr, scope],
    queryFn:
      scope === undefined
        ? skipToken
        : ({ pageParam }) => api.listCarryOvers({ pr, cursor: pageParam }, scope),
    initialPageParam: null as string | null,
    getNextPageParam: (last: CarryOverPage) => last.next_cursor,
  });
  const pages = query.data?.pages;
  // Counts come with every page; the events of the pages read so far are listed in order.
  const data: CarryOverPage | undefined = pages && {
    ...pages[0]!,
    events: pages.flatMap((page) => page.events),
    next_cursor: pages.at(-1)!.next_cursor,
  };
  return { ...query, data };
}

/** How long a draft waits for more typing before its effects are planned (RC16). */
export const PREVIEW_DEBOUNCE_MS = 250;

/** A preview failure worth trying again: no answer (status 0), a server failure (5xx), 408 or 429; other 4xx are
 * the input's. */
export const transientFailure = (error: unknown) =>
  !(error instanceof ApiError) ||
  error.status === 0 ||
  (error.status >= 500 && error.status !== 501) ||
  error.status === 408 ||
  error.status === 429;

/** The wait before try `attempt + 1` of a failed preview: doubling from 1 s, at most 30 s. */
export const previewRetryDelay = (attempt: number) => Math.min(1000 * 2 ** attempt, 30_000);

/**
 * The effects the server plans for `rows` (RC16), the reply texts it would post included; read again shortly after
 * the rows stop changing, the previous answer kept meanwhile. Each answer names the rows it was planned for
 * (`data.rows`, their JSON); `current` is true once the answer is for `rows` and nothing is being planned. `inputs`
 * is what else the plan depends on (a PR-level question: the PR's items); when it changes, the rows are planned
 * again. Nothing without rows. `planAgain` plans at once, also while a failed try waits for the next one.
 */
export function useEffectsPreview(
  pr: PrRef,
  scope: number,
  rows: DecisionBatchRow[] | null,
  inputs: string | null = null,
) {
  const client = useQueryClient();
  const draft = JSON.stringify(rows);
  const [settled, setSettled] = useState(draft);
  useEffect(() => {
    const timer = setTimeout(() => setSettled(draft), PREVIEW_DEBOUNCE_MS);
    return () => clearTimeout(timer);
  }, [draft]);
  const planned = JSON.parse(settled) as DecisionBatchRow[] | null;
  const queryKey = ["effects-preview", ...prKey(pr), scope, settled, inputs];
  const query = useQuery({
    queryKey,
    queryFn: async () => ({
      rows: settled,
      items: await api.previewCommentEffects(pr, { rows: planned! }, scope),
    }),
    enabled: planned !== null && planned.length > 0,
    placeholderData: keepPreviousData,
    // A row's plan depends only on its item (its revision is in the row); a PR-level plan also on other items.
    staleTime: inputs === null ? Infinity : 0,
    // Transient failures are tried again for as long as the card is open (no observer, no retry); a refusal is not.
    retry: (_, error) => transientFailure(error),
    retryDelay: previewRetryDelay,
  });
  // A refetch would wait out the backoff of a try still pending; the pending try is dropped instead.
  const planAgain = async () => {
    await client.cancelQueries({ queryKey, exact: true });
    await query.refetch();
  };
  return {
    ...query,
    current: query.data?.rows === draft && !query.isPlaceholderData && !query.isFetching,
    planAgain,
  };
}

/** The server's "Decide the rest per recommendation" list (RC17); read again with the items. */
export const useDecideRest = (pr: PrRef, scope: number) =>
  useQuery({
    queryKey: ["decide-rest", ...prKey(pr), scope],
    queryFn: () => api.getDecideRest(pr, scope),
    refetchInterval: COMMENTS_POLL_MS,
  });

/** The reader's watched PRs (RW2). */
export const useWatches = (scope: number) =>
  useQuery({ queryKey: ["watches", scope], queryFn: () => api.listWatches(scope) });

/** Everything that shows the review-loop state of `pr` is read again. */
function useInvalidatePr(pr: PrRef) {
  const client = useQueryClient();
  return () =>
    Promise.all([
      ...["pr-page", "comments", "comment-items", "comment-log", "decide-rest", "effects-preview"].map(
        (key) => client.invalidateQueries({ queryKey: [key, ...prKey(pr)] }),
      ),
      client.invalidateQueries({ queryKey: MARKED_ITEMS_KEY }),
    ]);
}

/** Records one entry so the import notice stays stable on later reads. */
export function useVisitComments(pr: PrRef) {
  const client = useQueryClient();
  return useMutation({
    mutationFn: (scope: number) => api.visitComments(pr, scope),
    // A lost response can follow a committed write. Replaying it would advance the import cutoff.
    retry: false,
    onSuccess: (_, scope) =>
      Promise.all([
        client.invalidateQueries({ queryKey: [...overviewKey(pr), scope] }),
        client.invalidateQueries({ queryKey: [...itemsKey(pr), "imported-unseen", scope], exact: true }),
        client.invalidateQueries({ queryKey: ["dashboard-items"] }),
      ]),
  });
}

export type AssessmentStartIssue =
  AssessmentAdmissionIssue | { code: "failed"; message: string } | { code: "busy" } | { code: "skipped" };

const ASSESSMENT_CONFLICT_BACKOFF_MS = [2_000, 8_000];

async function startCommentAssessment(
  pr: PrRef,
  scope: number,
  signal?: AbortSignal,
): Promise<AssessmentStartIssue | null> {
  for (let attempt = 0; !signal?.aborted; attempt += 1) {
    try {
      const outcome = await api.startCommentAssessment(pr, scope, signal);
      if (outcome === "skipped") return { code: "skipped" };
      if (outcome === null) return { code: "failed", message: "Assessment is unavailable on this server." };
      return null;
    } catch (error) {
      if (error instanceof AssessmentAdmissionError) return error.issue;
      if (!(error instanceof ApiError && error.status === 409 && error.code === "conflict")) {
        return { code: "failed", message: errorText(error, "Try again later.") };
      }
      if (!signal) return { code: "busy" };
    }
    const delay = ASSESSMENT_CONFLICT_BACKOFF_MS[attempt];
    if (delay === undefined) return { code: "busy" };
    await new Promise((resolve) => setTimeout(resolve, delay));
  }
  return null;
}

/** Starts a PR-wide assessment in response to the reviewer's request. */
export function useStartCommentAssessment(pr: PrRef) {
  const invalidate = useInvalidatePr(pr);
  return useMutation({
    mutationFn: (scope: number) => startCommentAssessment(pr, scope),
    onSuccess: (issue) =>
      !issue || issue.code === "busy" || issue.code === "skipped" ? invalidate() : undefined,
  });
}

/** Read GitHub again (RC3). A follow-up assessment has its own lifetime, separate from the read. */
export function useReadComments(pr: PrRef, onAssessment?: (issue: AssessmentStartIssue | null) => void) {
  const client = useQueryClient();
  const invalidate = useInvalidatePr(pr);
  const visit = useRef<{ controller: AbortController; assessing: boolean } | null>(null);
  useEffect(() => {
    const controller = new AbortController();
    visit.current = { controller, assessing: false };
    return () => controller.abort();
  }, []);
  return useMutation({
    mutationFn: async (scope: number) => {
      const key = [...itemsKey(pr), scope];
      const before = onAssessment ? client.getQueryData<CommentItem[]>(key) : undefined;
      const known = before && new Set(before.map(({ no }) => no));
      await api.readComments(pr, scope);
      await invalidate();
      const fresh = client.getQueryState<CommentItem[]>(key);
      return known && fresh?.status === "success" && fresh.data?.some(({ no }) => !known.has(no));
    },
    onSuccess: (newItems, scope) => {
      const current = visit.current;
      if (!newItems || !onAssessment || !current || current.assessing || current.controller.signal.aborted)
        return;
      current.assessing = true;
      onAssessment(null);
      void startCommentAssessment(pr, scope, current.controller.signal).then((issue) => {
        current.assessing = false;
        if (current.controller.signal.aborted) return;
        onAssessment(issue);
        if (!issue || issue.code === "skipped") void invalidate();
      });
    },
  });
}

/** One decision on item `C<no>` (RC8). */
export function useDecide(pr: PrRef, scope: number) {
  const invalidate = useInvalidatePr(pr);
  return useMutation({
    mutationFn: ({ no, body }: { no: number; body: DecideRequest }) => api.decideComment(pr, no, body, scope),
    onSettled: invalidate,
  });
}

/** An owner action on item `C<no>` at the revision the reader saw: Undo (RC12), Reopen (RC13), Skip for now (RC14). */
export type ItemAction = "undo" | "reopen" | "skip";

/** Undo, Reopen or Skip for now, then everything of the PR is read again. */
export function useItemAction(pr: PrRef, scope: number) {
  const invalidate = useInvalidatePr(pr);
  const client = useQueryClient();
  return useMutation({
    mutationFn: async ({ action, no, revision }: { action: ItemAction; no: number; revision: number }) => {
      const body = { item_revision: revision };
      if (action === "undo") await api.undoCommentDecision(pr, no, body, scope);
      else if (action === "reopen") await api.reopenCommentItem(pr, no, body, scope);
      else await api.skipCommentItem(pr, no, body, scope);
    },
    onSettled: () => Promise.all([invalidate(), client.invalidateQueries({ queryKey: ["carry-overs"] })]),
  });
}

/** Skip every item of a question at its displayed revision, then refresh the reader's queue. */
export function useSkipCommentItems(pr: PrRef, scope: number) {
  const invalidate = useInvalidatePr(pr);
  return useMutation({
    mutationFn: async (items: Pick<CommentItem, "no" | "revision">[]) => {
      const results = await Promise.allSettled(
        items.map(({ no, revision }) => api.skipCommentItem(pr, no, { item_revision: revision }, scope)),
      );
      const failure = results.find((result) => result.status === "rejected");
      if (failure) throw failure.reason;
    },
    onSettled: invalidate,
  });
}

/**
 * Undo of the reader's decision `decision` on item `C<no>` (RC12) at the item's current revision: the items are
 * read again first, so an Undo right after deciding never sends the revision from before that decision. When the
 * item's latest decision is no longer that one (another tab or reader decided since), nothing is sent.
 */
export type UndoTarget = { no: number; decision: DecisionId; mark?: boolean };

export function useUndoDecision(pr: PrRef, scope: number) {
  const invalidate = useInvalidatePr(pr);
  const client = useQueryClient();
  return useMutation({
    mutationFn: async ({ no, decision, mark }: UndoTarget) => {
      const item = (await api.listCommentItems(pr, undefined, scope)).find((i) => i.no === no);
      // The item exposes the active mark but its ID comes from the log. Read the revision before checking the ID.
      const matches = mark
        ? item?.not_a_review_point &&
          (await api.getCommentLog(pr, scope)).marks?.some(
            (entry) => entry.id === decision && !entry.undone_at,
          )
        : !item?.not_a_review_point && item?.decisions.at(-1)?.id === decision;
      if (!item || !matches)
        throw new ApiError(409, "item_changed", `C${no} changed since your decision. Read it again.`);
      return api.undoCommentDecision(pr, no, { item_revision: item.revision }, scope);
    },
    onSettled: () => Promise.all([invalidate(), client.invalidateQueries({ queryKey: ["carry-overs"] })]),
  });
}

/** "Assess again" of item `C<no>` (RC6): 202 when asked; 409 `conflict` while a pass of the PR is queued or running. */
export function useAssessAgain(pr: PrRef) {
  const invalidate = useInvalidatePr(pr);
  return useMutation({
    mutationFn: ({ no, scope }: { no: number; scope: number }) => api.assessComment(pr, no, scope),
    onSettled: invalidate,
  });
}

/** The owner marks or clears a gate on item `C<no>` (RC15). */
export function useMarkGate(pr: PrRef, scope: number) {
  const invalidate = useInvalidatePr(pr);
  return useMutation({
    mutationFn: ({
      no,
      gate,
      marked,
      revision,
    }: {
      no: number;
      gate: Gate;
      marked: boolean;
      revision: number;
    }) => api.markCommentGate(pr, no, { gate, marked, item_revision: revision }, scope),
    onSettled: invalidate,
  });
}

/** The reader's shared review history and standalone comments, read again while one is open. */
const prQuestionsKey = (pr: PrRef, analysisId: AnalysisId | null, scope: number | undefined) => [
  "pr-questions",
  ...prKey(pr),
  analysisId,
  scope,
];

export function usePrQuestions(pr: PrRef, analysisId: AnalysisId | null | undefined) {
  const scope = useReviewSession().reader?.sessionScope;
  return useQuery({
    queryKey: prQuestionsKey(pr, analysisId ?? null, scope),
    queryFn:
      scope === undefined || analysisId === undefined
        ? skipToken
        : ({ signal }) => api.listPrQuestions(pr, scope, signal),
    select: withoutRetried,
    refetchInterval: (query) => (query.state.data?.some(awaitsFinalAnswer) ? QUESTIONS_POLL_MS : false),
  });
}

/** Asks about a comment item (RC7) or continues an analysis thread from Comments. */
export function useAskPrQuestion(pr: PrRef, analysisId: AnalysisId | null) {
  const client = useQueryClient();
  const scope = useReviewSession().reader?.sessionScope;
  return async (body: AnchoredAskRequest) => {
    const session = api.requireSessionScope(scope);
    const question =
      analysisId && body.anchor.kind !== "comment_item"
        ? await api.askAnchored(analysisId, body, session)
        : await api.askPrQuestion(pr, body, session);
    api.requireSessionScope(session);
    const queryKey = prQuestionsKey(pr, analysisId, session);
    client.setQueryData<AskQuestion[]>(queryKey, (all = []) =>
      all.some((q) => q.id === question.id) ? all : [...all, question],
    );
    void client.invalidateQueries({ queryKey });
    return question;
  };
}

/** A group, "Decide the rest" or table batch (RC9). */
export function useDecideBatch(pr: PrRef, scope: number) {
  const invalidate = useInvalidatePr(pr);
  return useMutation({
    mutationFn: (body: DecisionBatchRequest) => api.decideCommentBatch(pr, body, scope),
    onSettled: invalidate,
  });
}

/** Watch or unwatch `pr` (RW1). */
export function useWatchPr(pr: PrRef) {
  const client = useQueryClient();
  const invalidate = useInvalidatePr(pr);
  return useMutation({
    mutationFn: ({ watch, scope }: { watch: boolean; scope: number | undefined }) => {
      const session = api.requireSessionScope(scope);
      return watch ? api.watchPr(pr, session) : api.unwatchPr(pr, session);
    },
    onSettled: () =>
      Promise.all([
        invalidate(),
        client.invalidateQueries({ queryKey: ["watches"] }),
        client.invalidateQueries({ queryKey: ["pr-history"] }),
      ]),
  });
}

/** Notification channels (RN1). */
export const useNotificationSettings = (scope: number) =>
  useQuery({ queryKey: ["notification-settings", scope], queryFn: () => api.getNotificationSettings(scope) });

/** Save, remove and test a channel (RN2, RN3). */
export function useChannelActions(scope: number) {
  const client = useQueryClient();
  const refresh = () => client.invalidateQueries({ queryKey: ["notification-settings"] });
  return {
    save: useMutation({
      mutationFn: ({ kind, body }: { kind: ChannelKind; body: PutChannelRequest }) =>
        api.putNotificationChannel(kind, body, scope),
      onSuccess: refresh,
    }),
    remove: useMutation({
      mutationFn: (kind: ChannelKind) => api.deleteNotificationChannel(kind, scope),
      onSuccess: refresh,
    }),
    test: useMutation({
      mutationFn: (kind: ChannelKind) => api.testNotificationChannel(kind, scope),
      onSettled: refresh,
    }),
  };
}
