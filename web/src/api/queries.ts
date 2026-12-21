// TanStack Query hooks over the API client; used by screens only (components get props).
import { QueryClient, skipToken, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import type {
  AnalysisEvent,
  AnalysisId,
  AnalysisSummary,
  AnchoredAskRequest,
  AskQuestion,
  CreateAccessToken,
  CreateAnalysisRequest,
  CreateCommentRequest,
  DashboardSettings,
  DashboardSettingsSection,
  Feedback,
  FeedbackId,
  FeedbackRequest,
  FilesResponse,
  FlowId,
  LlmLanguage,
  LineAnnotations,
  LlmSelection,
  PendingReview,
  PrRef,
  SetPrAnalysisWork,
  RangeQuery,
  RepoRef,
  ReviewRevision,
  Settings,
  Tour,
} from "./generated/types";
import { ApiError, api } from "./client";
import { reviewStates } from "./review-state";
import { awaitsFinalAnswer, QUESTIONS_POLL_MS, withoutRetried } from "./questionHistory";

/** The signed-in user and CSRF token. */
export const useMe = () =>
  useQuery({
    queryKey: ["me"],
    queryFn: ({ signal }) => api.getBrowserSession(signal),
    refetchOnWindowFocus: "always",
  });

/** The reader's own analyses, the latest per PR, newest first (Recent reviews); disabled while signed out. */
export const useMyAnalyses = (enabled: boolean, limit: number, scope: number) =>
  useQuery({
    queryKey: ["my-analyses", limit, scope],
    queryFn: () => api.listMyAnalyses({ limit }, scope),
    enabled,
  });

/** The review-ready analysis's tour, including pending flow placeholders. */
export const useTour = (id: AnalysisId, enabled = true) => {
  const scope = useReviewSession().reader?.sessionScope;
  return useQuery({
    queryKey: ["tour", id, scope],
    queryFn: scope === undefined ? skipToken : () => api.getTour(id, scope),
    enabled,
  });
};

/** Pinned manual review code, scoped to the current browser session. */
export interface ManualCodeRevision {
  pr: PrRef;
  revision: ReviewRevision;
  sessionScope: number;
}

export type CodeRevision = AnalysisId | ManualCodeRevision;

export const manualFilesKey = (pr: PrRef, sessionScope: number | undefined) =>
  ["manual-files", sessionScope, pr.repo.owner, pr.repo.name, pr.number] as const;

/** Whole-PR annotation status and an optional file's explanations. Only setDemand queues work. */
export function useLineAnnotationWork(
  pr: PrRef,
  revision: ReviewRevision | undefined,
  file: string | null = null,
) {
  const client = useQueryClient();
  const { me, reader } = useReviewSession();
  const scope = reader?.sessionScope;
  const language = me.data?.user?.language;
  const prefix = [
    "line-annotations",
    scope,
    language,
    pr.repo.owner.toLowerCase(),
    pr.repo.name.toLowerCase(),
    pr.number,
    revision,
  ];
  const statusKey = [...prefix, "status"];
  const status = useQuery({
    queryKey: statusKey,
    queryFn:
      revision && scope !== undefined
        ? ({ signal }) => api.getLineAnnotations(pr, { ...revision, path: null }, scope, signal)
        : skipToken,
    refetchOnWindowFocus: "always",
    refetchInterval: ({ state }) => {
      if (state.error instanceof ApiError && state.error.code === "pr_head_changed") return false;
      switch (state.data?.state) {
        case "ready":
          return false;
        case "queued":
        case "running":
          return 1800;
        default:
          return 8000;
      }
    },
  });
  const completed = status.data?.completed_lines ?? 0;
  const lines = useQuery({
    queryKey: [...prefix, file, completed],
    queryFn:
      revision && scope !== undefined && file && completed > 0 && !status.isError
        ? ({ signal }) => api.getLineAnnotations(pr, { ...revision, path: file }, scope, signal)
        : skipToken,
  });
  const setDemand = useMutation({
    mutationFn: (requested: boolean) => {
      if (!revision || scope === undefined)
        throw new ApiError(403, "csrf_rejected", "Sign in and open the current revision first.");
      return api.setLineAnnotations(pr, { revision, requested }, scope);
    },
    onSuccess: (value: LineAnnotations) => {
      client.setQueryData(statusKey, value);
      void client.invalidateQueries({ queryKey: prefix });
    },
  });
  return { status, lines, setDemand };
}

function refreshManualFilesOnMoved<T>(client: QueryClient, id: ManualCodeRevision, read: Promise<T>) {
  return read.catch((error: unknown) => {
    if (error instanceof ApiError && error.code === "pr_head_changed")
      void client.invalidateQueries({ queryKey: manualFilesKey(id.pr, id.sessionScope) });
    throw error;
  });
}

/** All source ranges a single rendered review can use for display or comment context. */
export const linesKey = (id: CodeRevision, scope: number | undefined) => ["lines", id, scope] as const;

/** The query of a range's lines, shared by `useLines` and one-off reads of the same cache entry. */
export const linesQuery = (id: CodeRevision, query: RangeQuery, scope: number | undefined) => ({
  queryKey: [...linesKey(id, scope), query],
  queryFn: ({ client }: { client: QueryClient }) =>
    typeof id === "string"
      ? api.getLines(id, query, api.requireSessionScope(scope))
      : refreshManualFilesOnMoved(
          client,
          id,
          api.getPrFileLines(id.pr, { ...query, ...id.revision }, id.sessionScope),
        ),
  staleTime: Infinity,
});

/** Lines of a range; disabled while `query` is undefined. */
export const useLines = (id: CodeRevision, query: RangeQuery | undefined) => {
  const scope = useRevisionScope(id);
  return useQuery({ ...linesQuery(id, query!, scope), enabled: scope !== undefined && query !== undefined });
};

/** Classic diff of a range; disabled while `query` is undefined. */
export const useDiff = (id: CodeRevision, query: RangeQuery | undefined) => {
  const scope = useRevisionScope(id);
  return useQuery({
    queryKey: ["diff", id, query, scope],
    queryFn: ({ client }) =>
      typeof id === "string"
        ? api.getDiff(id, query!, api.requireSessionScope(scope))
        : refreshManualFilesOnMoved(
            client,
            id,
            api.getPrFileDiff(id.pr, { ...query!, ...id.revision }, id.sessionScope),
          ),
    enabled: scope !== undefined && query !== undefined,
    staleTime: Infinity,
  });
};

/** The private reader, including session changes learned by a CSRF retry outside the me query. */
export function useReviewSession() {
  const me = useMe();
  const client = useQueryClient();
  const current = useSyncExternalStore(api.subscribeSession, api.currentSessionScope);
  const scope = me.data?.sessionScope;
  useEffect(() => {
    if (scope !== undefined && scope !== current)
      void client.refetchQueries({ queryKey: ["me"], exact: true }, { cancelRefetch: false });
  }, [client, current, scope]);
  const reader =
    me.data?.user && scope === current
      ? { login: me.data.user.login, sessionScope: current, streamReader: me.data.streamReader }
      : undefined;
  return { me, reader, isPending: me.isPending || (scope !== current && me.isFetching), error: me.error };
}

const questionsKey = (id: AnalysisId, scope: number | undefined) => ["questions", id, scope] as const;

/** Private Ask history of this review. Standalone comments have no analysis stream. */
export const useQuestions = (id: AnalysisId) => {
  const client = useQueryClient();
  const scope = useReviewSession().reader?.sessionScope;
  const queryKey = questionsKey(id, scope);
  return useQuery({
    queryKey,
    queryFn:
      scope === undefined
        ? skipToken
        : async ({ signal }) => {
            const known = new Set(client.getQueryData<AskQuestion[]>(queryKey)?.map((q) => q.id));
            const fetched = await api.listQuestions(id, scope, signal);
            const cached = client.getQueryData<AskQuestion[]>(queryKey) ?? [];
            // POST may have added a pending question after this GET started.
            for (const q of fetched) known.add(q.id);
            return [...fetched, ...cached.filter((q) => !known.has(q.id))];
          },
    // Every view (chat, Inspector copy, menu counts) shows a failed question asked again once.
    select: withoutRetried,
    refetchInterval: (query) => (query.state.data?.some(awaitsFinalAnswer) ? QUESTIONS_POLL_MS : false),
  });
};

/** Sends under the session that supplied the draft and keeps a newer fetched answer. */
export const useAskInChat = (id: AnalysisId, pr?: PrRef) => {
  const client = useQueryClient();
  const scope = useReviewSession().reader?.sessionScope;
  return async (body: AnchoredAskRequest) => {
    const session = api.requireSessionScope(scope);
    const question =
      pr && body.parent_id && body.anchor.kind === "comment_item"
        ? await api.askPrQuestion(pr, body, session)
        : await api.askAnchored(id, body, session);
    api.requireSessionScope(session);
    client.setQueryData<AskQuestion[]>(questionsKey(id, session), (all = []) =>
      all.some((q) => q.id === question.id) ? all : [...all, question],
    );
    return question;
  };
};

/** The PR's files with their hunks and the user's GitHub Viewed marks; read again when the tab regains focus. */
export const useFiles = (id: AnalysisId, enabled = true) => {
  const scope = useReviewSession().reader?.sessionScope;
  return useQuery({
    queryKey: ["files", id, scope],
    queryFn: scope === undefined ? skipToken : () => api.getFiles(id, scope),
    refetchOnWindowFocus: true,
    enabled,
  });
};

/** The Cargo map of the head commit with conversion facts and crate notes (ADR-021). */
export const useDependencies = (id: AnalysisId) => {
  const scope = useReviewSession().reader?.sessionScope;
  return useQuery({
    queryKey: ["dependencies", id, scope],
    queryFn: scope === undefined ? skipToken : () => api.getDependencies(id, scope),
  });
};

/**
 * Marks or unmarks a file as viewed on GitHub. Nothing changes before GitHub confirmed; then the cached mark is
 * set and the list read again.
 */
export const useSetFileViewed = (id: AnalysisId, scope: number | undefined) => {
  const client = useQueryClient();
  return useMutation({
    mutationFn: ({ path, viewed }: { path: string; viewed: boolean }) =>
      api.setFileViewed(id, { path, viewed }, api.requireSessionScope(scope)),
    onSuccess: (_, { path, viewed }) => {
      client.setQueryData<FilesResponse>(
        ["files", id, scope],
        (files) =>
          files && {
            ...files,
            files: files.files.map((f) =>
              f.path === path ? { ...f, viewed: viewed ? "viewed" : "unviewed" } : f,
            ),
          },
      );
      return client.invalidateQueries({ queryKey: ["files", id, scope] });
    },
  });
};

/**
 * Keeps the questions current from the analysis event stream while mounted. When the browser gives up on the
 * stream, the list is read again and the stream reopened (its snapshot resyncs); `lost` meanwhile.
 */
export function useQuestionEvents(id: AnalysisId): { lost: boolean } {
  const client = useQueryClient();
  const scope = useReviewSession().reader?.sessionScope;
  const [lost, setLost] = useState(false);
  useEffect(() => {
    let active = true;
    const refresh = async () => {
      if (scope === undefined || scope !== api.currentSessionScope()) return;
      const filter = { queryKey: questionsKey(id, scope), exact: true, type: "active" as const };
      // A GET already in flight may predate this event. Read again once that GET settles.
      if (client.isFetching(filter)) await client.refetchQueries(filter, { cancelRefetch: false });
      if (active && scope === api.currentSessionScope())
        await client.refetchQueries(filter, { cancelRefetch: false });
    };
    if (scope === undefined) return;
    const close = followAnalysisEvents(id, scope, {
      onEvent: (event) => {
        setLost(false);
        if (
          event.event === "analysis" &&
          event.summary.id === id &&
          event.summary.review_ready !== undefined
        ) {
          // A flow accepted meanwhile changes who explains the lines of the Files view too.
          void client.invalidateQueries({ queryKey: ["tour", id, scope] });
          void client.invalidateQueries({ queryKey: ["files", id, scope] });
        }
        // Re-read private history to merge a concurrent submission with the stream update.
        if (event.event === "question") void refresh();
        if (event.event === "analysis" && event.summary.id === id && event.summary.usage !== undefined) {
          client.setQueryData<Tour>(
            ["tour", id, scope],
            (tour) =>
              tour && {
                ...tour,
                analysis: {
                  ...tour.analysis,
                  usage: event.summary.usage,
                  models_used: event.summary.models_used ?? tour.analysis.models_used,
                },
              },
          );
        }
      },
      // The stream ended and could not reopen: re-read the tour too, so a refusal (session over, analysis
      // gone) leads to its normal page instead of stale data.
      onClosed: () => {
        setLost(true);
        return refresh()
          .then(() => client.refetchQueries({ queryKey: ["tour", id, scope] }))
          .catch(() => {});
      },
    });
    return () => {
      active = false;
      close();
    };
  }, [client, id, scope]);
  return { lost };
}

/** Interval of re-reading feedback while a MemCan write is pending. */
export const FEEDBACK_POLL_MS = 2000;

/** Interval while a write failed: the server retries it (30 s retry, 60 s sweep), so read again slowly. */
export const FEEDBACK_RETRY_POLL_MS = 15_000;

/** How often to re-read feedback: until every MemCan write is `written`; never while all are. */
function feedbackPollInterval(entries: readonly Feedback[] | undefined): number | false {
  if (entries?.some((f) => f.memory === "pending")) return FEEDBACK_POLL_MS;
  if (entries?.some((f) => f.memory === "failed")) return FEEDBACK_RETRY_POLL_MS;
  return false;
}

/** Stored feedback of the analysis (user values and `missed_by_llm`). */
export const useFeedback = (id: AnalysisId) => {
  const scope = useReviewSession().reader?.sessionScope;
  return useQuery({
    queryKey: ["feedback", id, scope],
    queryFn: scope === undefined ? skipToken : () => api.listFeedback(id, scope),
    // MemCan writes run after the response and failed ones are retried by the server: read again until written.
    refetchInterval: (query) => feedbackPollInterval(query.state.data),
    // Paused while the tab is hidden; a returning tab reads again on focus.
    refetchIntervalInBackground: false,
  });
};

/** Feedback writes and their invalidations use the session that rendered the Inspector. */
export function useFeedbackActions(id: AnalysisId, scope: number | undefined) {
  const client = useQueryClient();
  const refresh = () => client.invalidateQueries({ queryKey: ["feedback", id, scope], exact: true });
  return {
    post: async (request: FeedbackRequest) => {
      const entry = await api.postFeedback(id, request, api.requireSessionScope(scope));
      await refresh();
      return entry;
    },
    remove: async (feedbackId: FeedbackId) => {
      await api.deleteFeedback(id, feedbackId, api.requireSessionScope(scope));
      await refresh();
    },
  };
}

export function useRevisionScope(id: CodeRevision) {
  const scope = useReviewSession().reader?.sessionScope;
  return typeof id === "string" || id.sessionScope === scope ? scope : undefined;
}

const pendingReviewKey = (id: CodeRevision, scope: number | undefined) =>
  ["pending-review", id, scope] as const;

/** The user's GitHub pending review of the PR. */
export const usePendingReview = (id: CodeRevision) => {
  const scope = useRevisionScope(id);
  return useQuery({
    queryKey: pendingReviewKey(id, scope),
    queryFn:
      scope === undefined
        ? skipToken
        : ({ signal }) =>
            typeof id === "string"
              ? api.getPendingReview(id, scope, signal)
              : api.getPrPendingReview(id.pr, scope),
  });
};

/** Comment writes into the pending review; each refreshes the review, a new comment also the feedback. */
export const useCommentActions = (id: CodeRevision, onError?: (error: unknown) => void) => {
  const client = useQueryClient();
  const scope = useRevisionScope(id);
  const key = pendingReviewKey(id, scope);
  const session = () => api.requireSessionScope(scope);
  const refresh = () => client.invalidateQueries({ queryKey: key });
  const setComments = (change: (review: PendingReview) => PendingReview) =>
    client.setQueryData<PendingReview>(key, (review) => review && change(review));
  const write = <T>(request: Promise<T>) =>
    request.catch((error: unknown) => {
      onError?.(error);
      throw error;
    });
  return {
    create: async (request: CreateCommentRequest) => {
      const response = await write(
        typeof id === "string"
          ? api.createComment(id, request, session())
          : api.createPrPendingComment(id.pr, id.revision, request, session()),
      );
      setComments((r) => ({
        ...r,
        comments: [...r.comments.filter((c) => c.id !== response.comment.id), response.comment],
      }));
      if (response.missed_by_llm_recorded && api.currentSessionScope() === scope)
        void client.invalidateQueries({ queryKey: ["feedback", id, scope] });
      void refresh();
      return response;
    },
    edit: async (commentId: string, body: string) => {
      const comment = await write(
        typeof id === "string"
          ? api.updateComment(id, commentId, { body }, session())
          : api.updatePrPendingComment(id.pr, id.revision, commentId, { body }, session()),
      );
      setComments((r) => ({ ...r, comments: r.comments.map((c) => (c.id === comment.id ? comment : c)) }));
      void refresh();
    },
    remove: async (commentId: string) => {
      await write(
        typeof id === "string"
          ? api.deleteComment(id, commentId, session())
          : api.deletePrPendingComment(id.pr, id.revision, commentId, session()),
      );
      setComments((r) => ({ ...r, comments: r.comments.filter((c) => c.id !== commentId) }));
      void refresh();
    },
  };
};

/** Resolves a PR URL: the PR now, its latest analysis, head moved, commenting available. */
export const prCheckKey = (url: string) => ["pr-check", url] as const;
export const useResolvePr = (url: string, scope: number | undefined) =>
  useQuery({
    queryKey: [...prCheckKey(url), scope],
    queryFn: scope === undefined ? skipToken : () => api.resolvePr({ url }, scope),
    retry: false,
  });

/** Requests a fresh analysis of a PR at the head the user saw. */
export const useCreateAnalysis = () =>
  useMutation({
    mutationFn: ({ body, scope }: { body: CreateAnalysisRequest; scope: number }) =>
      api.createAnalysis(body, scope),
  });

/** Reading the PR table only observes work requested by reviewers. */
export function usePrAnalysisWork(pr: PrRef, checkUrl: string) {
  const me = useMe();
  const scope = me.data?.user ? me.data.sessionScope : undefined;
  const language = me.data?.user?.language;
  const key = ["pr-analysis-work", scope, language, pr.repo.owner, pr.repo.name, pr.number];
  const client = useQueryClient();
  const read = useQuery({
    queryKey: key,
    queryFn: scope === undefined ? skipToken : ({ signal }) => api.getPrAnalysisWork(pr, scope, signal),
    refetchInterval: ({ state }) => {
      const work = state.data;
      return work &&
        [work.initial, work.flows, work.comments, work.annotations].some(
          ({ state }) => state === "queued" || state === "running" || state === "waiting",
        )
        ? 1800
        : 8000;
    },
  });
  const request = useMutation({
    mutationFn: (body: SetPrAnalysisWork) => {
      if (scope === undefined) throw new ApiError(403, "csrf_rejected", "Your sign-in changed.");
      return api.setPrAnalysisWork(pr, body, scope);
    },
    onSuccess: (work) => {
      client.setQueryData(key, work);
      void client.invalidateQueries({ queryKey: prCheckKey(checkUrl) });
      void client.invalidateQueries({ queryKey: ["pr-page", pr.repo.owner, pr.repo.name, pr.number] });
      if (work.analysis_id) void client.invalidateQueries({ queryKey: ["tour", work.analysis_id] });
    },
    onError: (error) => {
      if (error instanceof ApiError && (error.code === "conflict" || error.code === "pr_head_changed")) {
        void client.invalidateQueries({ queryKey: key });
        if (error.code === "pr_head_changed") {
          void client.invalidateQueries({ queryKey: prCheckKey(checkUrl) });
          void client.invalidateQueries({ queryKey: ["pr-page", pr.repo.owner, pr.repo.name, pr.number] });
        }
      }
    },
  });
  return { read, request };
}

const settingsSessionPrefix = ["settings", "session"] as const;
/** The settings document for one browser session. */
export const settingsKey = (sessionScope: number | undefined) => [...settingsSessionPrefix, sessionScope];

const sessionRejected = (error: unknown) =>
  error instanceof ApiError && (error.code === "csrf_rejected" || error.code === "unauthenticated");

/** Settings belong to the browser session that read them. */
export function useSettings() {
  const client = useQueryClient();
  const { me, reader } = useReviewSession();
  const sessionScope = reader?.sessionScope;
  const query = useQuery({
    queryKey: settingsKey(sessionScope),
    queryFn:
      sessionScope === undefined
        ? skipToken
        : async ({ signal }) => {
            try {
              return await api.getSettings(sessionScope, signal);
            } catch (error) {
              if (sessionRejected(error)) void client.invalidateQueries({ queryKey: ["me"] });
              throw error;
            }
          },
  });
  useEffect(() => {
    if (me.isSuccess) {
      client.removeQueries({
        queryKey: settingsSessionPrefix,
        predicate: (entry) => entry.queryKey[2] !== sessionScope,
      });
    }
  }, [client, me.isSuccess, sessionScope]);
  return { ...query, sessionScope, data: sessionRejected(query.error) ? undefined : query.data };
}

/** Ranking usage shared by My work and the LLM settings. */
export const rankingUsageQuery = (scope: number | undefined) =>
  ({
    queryKey: ["settings", "ranking-usage", scope] as const,
    queryFn:
      scope === undefined
        ? skipToken
        : ({ signal }: { signal: AbortSignal }) => api.getRankingUsage(scope, signal),
  }) as const;

/** Read-only settings of one repository; disabled while `repo` is undefined. */
export const useRepoSettings = (repo: RepoRef | undefined, scope: number) =>
  useQuery({
    queryKey: ["repo-settings", repo?.owner, repo?.name, scope],
    queryFn: () => api.getRepoSettings(repo!, scope),
    enabled: repo !== undefined,
  });

/** Saves the language and updates the initiating browser session's cached views. */
export const useSetLanguage = () => {
  const client = useQueryClient();
  return useMutation({
    mutationFn: ({ language, sessionScope }: { language: LlmLanguage; sessionScope: number }) =>
      api.setLanguage({ language }, sessionScope),
    onSuccess: async (_, { language, sessionScope }) => {
      const key = settingsKey(sessionScope);
      await client.cancelQueries({ queryKey: key, exact: true });
      client.setQueryData<Settings>(key, (settings) => settings && { ...settings, language });
      const meKey = ["me"];
      const me = client.getQueryData<Awaited<ReturnType<typeof api.getBrowserSession>>>(meKey);
      if (me?.sessionScope === sessionScope && me.user) {
        const profilePending = client.isFetching({ queryKey: meKey, exact: true }) > 0;
        client.setQueryData(meKey, { ...me, user: { ...me.user, language } });
        if (profilePending) {
          await client.refetchQueries({ queryKey: meKey, exact: true }, { cancelRefetch: true });
        }
      }
    },
    onError: (error) => {
      if (sessionRejected(error)) void client.invalidateQueries({ queryKey: ["me"] });
    },
  });
};

/** Delay before a new event stream when the browser gave up on the previous one. */
export const ANALYSIS_RECONNECT_MS = 5000;

/** Live state of an analysis from its event stream (sse-events.md). */
export interface AnalysisLive {
  /** The latest snapshot; undefined until the first one arrives. */
  summary?: AnalysisSummary;
  /** Why the analysis cannot be shown (the stream failed and the analysis could not be read). */
  error?: unknown;
  /** The connection broke and is being re-established; `summary` may be stale until the next snapshot. */
  reconnecting: boolean;
  /** Browser time when the last event of the stream arrived (heartbeats included), or the analysis was read. */
  lastSignalAt?: number;
  /** Browser minus server clock (ms) from the last heartbeat (`at` vs. arrival); null before the first one. */
  clockOffset?: number | null;
}

/** A stream without any event (heartbeats come every 15 s) for this long is reopened. */
export const ANALYSIS_SILENCE_MS = 45_000;

/** What to do with an analysis event stream (`followAnalysisEvents`). */
export interface FollowHandlers {
  /** One event of the stream. */
  onEvent: (event: AnalysisEvent) => void;
  /** The connection dropped; the browser retries on its own. */
  onDrop?: () => void;
  /** The browser gave up: resync; resolving reopens the stream after `ANALYSIS_RECONNECT_MS`, rejecting stops. */
  onClosed: () => Promise<unknown>;
}

/**
 * Opens the analysis event stream and reopens it after the browser gave up; with `silenceMs`, also when no event
 * (heartbeats included) arrived for that long (an open but dead connection). Returns the function that stops.
 */
export function followAnalysisEvents(
  id: AnalysisId,
  scope: number,
  handlers: FollowHandlers,
  silenceMs?: number,
): () => void {
  let active = true;
  let close = () => {};
  let timer: ReturnType<typeof setTimeout> | undefined;
  let watchdog: ReturnType<typeof setTimeout> | undefined;
  const watch = () => {
    if (silenceMs === undefined) return;
    clearTimeout(watchdog);
    watchdog = setTimeout(() => {
      if (!active) return;
      handlers.onDrop?.();
      close();
      connect();
    }, silenceMs);
  };
  const connect = () => {
    if (!active || scope !== api.currentSessionScope()) return;
    watch();
    close = api.subscribeAnalysis(id, scope, {
      onEvent: (event) => {
        if (!active) return;
        watch();
        handlers.onEvent(event);
      },
      onError: (closed) => {
        if (!active) return;
        if (!closed) {
          handlers.onDrop?.();
          return;
        }
        close();
        handlers.onClosed().then(
          () => {
            if (active) timer = setTimeout(connect, ANALYSIS_RECONNECT_MS);
          },
          () => {},
        );
      },
    });
  };
  connect();
  return () => {
    active = false;
    clearTimeout(timer);
    clearTimeout(watchdog);
    close();
  };
}

/**
 * Follows an analysis over SSE: every (re)connect starts with a snapshot, each event replaces the summary.
 * The browser retries dropped connections itself; when it gives up (HTTP error) the analysis is read once:
 * an API error is reported, otherwise a new stream opens after `ANALYSIS_RECONNECT_MS`.
 */
export function useAnalysisLive(id: AnalysisId, scope: number): AnalysisLive {
  // Tagged with its analysis so a changed `id` never shows the previous analysis's state.
  const [live, setLive] = useState<AnalysisLive & { id?: AnalysisId; scope?: number }>({
    reconnecting: false,
  });
  useEffect(() => {
    let active = true;
    // State kept across an error only when it is this analysis's own.
    const own = (current: AnalysisLive & { id?: AnalysisId; scope?: number }): Partial<AnalysisLive> =>
      current.id === id && current.scope === scope ? current : {};
    const arrived = (summary: AnalysisSummary, reconnecting: boolean) => {
      const now = Date.now();
      setLive((current) => ({
        clockOffset: null,
        ...own(current),
        id,
        scope,
        summary,
        reconnecting,
        lastSignalAt: now,
      }));
    };
    const stop = followAnalysisEvents(
      id,
      scope,
      {
        onEvent: (event) => {
          const now = Date.now();
          if (event.event === "analysis") {
            if (event.summary.id === id) arrived(event.summary, false);
          } else if (event.event === "heartbeat") {
            const at = Date.parse(event.at);
            setLive((current) => ({
              clockOffset: null,
              ...own(current),
              id,
              scope,
              reconnecting: false,
              lastSignalAt: now,
              ...(Number.isNaN(at) ? {} : { clockOffset: now - at }),
            }));
          } else {
            // Any other event (questions, or a type this client does not know) still shows the stream is alive.
            setLive((current) => ({ ...own(current), id, scope, reconnecting: false, lastSignalAt: now }));
          }
        },
        onDrop: () => setLive((current) => ({ ...own(current), id, scope, reconnecting: true })),
        onClosed: () =>
          api.getAnalysis(id, scope).then(
            (summary) => {
              if (active) arrived(summary, true);
            },
            (error: unknown) => {
              if (active) setLive((current) => ({ ...own(current), id, scope, error, reconnecting: false }));
              throw error;
            },
          ),
      },
      ANALYSIS_SILENCE_MS,
    );
    return () => {
      active = false;
      stop();
    };
  }, [id, scope]);
  return live.id === id && live.scope === scope ? live : { reconnecting: false };
}

function useLlmSetting<Value, Result>(
  write: (value: Value, sessionScope: number) => Promise<Result>,
  apply: (settings: Settings, saved: Result) => Settings,
) {
  const client = useQueryClient();
  return useMutation({
    mutationFn: ({ value, sessionScope }: { value: Value; sessionScope: number }) =>
      write(value, sessionScope),
    onSuccess: (saved, { sessionScope }) =>
      client.setQueryData<Settings>(settingsKey(sessionScope), (old) => old && apply(old, saved)),
    onError: (error) => {
      if (sessionRejected(error)) void client.invalidateQueries({ queryKey: ["me"] });
    },
  });
}

const applySelection = (settings: Settings, llm_selection: LlmSelection) => ({ ...settings, llm_selection });

/** Saves the payer's model and refreshes its audit details. */
export const useSetLlm = () => useLlmSetting(api.setLlm, applySelection);

/** The user's dashboard settings (R6). */
export const useDashboardSettings = () => {
  const scope = useReviewSession().reader?.sessionScope;
  return useQuery({
    queryKey: ["dashboard-settings", scope],
    queryFn: scope === undefined ? skipToken : () => api.getDashboardSettings(scope),
  });
};

/** Saves one settings section; the answer replaces the cached view. */
export function useSaveDashboardSettings(section: DashboardSettingsSection, scope: number) {
  const client = useQueryClient();
  return (settings: DashboardSettings) =>
    api.setDashboardSettings(settings, section, scope).then((view) => {
      client.setQueryData(["dashboard-settings", scope], view);
      return view;
    });
}

/** Saves the payer's Ask effort and refreshes its audit details. */
export const useSetAskEffort = () => useLlmSetting(api.setAskEffort, applySelection);

/** Saves the installation-wide controlled owners; Dependencies and Settings read them again. */
export function useSetControlledOwners(scope: number) {
  const client = useQueryClient();
  return useMutation({
    mutationFn: (owners: string[]) => api.setControlledOwners({ owners }, scope),
    onSuccess: () =>
      Promise.all([
        client.invalidateQueries({ queryKey: ["settings"] }),
        client.invalidateQueries({ queryKey: ["dependencies"] }),
      ]),
  });
}

/** Saves the payer's ranking effort and refreshes its audit details. */
export const useSetJudgeEffort = () => useLlmSetting(api.setJudgeEffort, applySelection);

/** Saves the payer's concurrent job limit. */
export const useSetLlmJobSlots = () =>
  useLlmSetting(api.setLlmJobSlots, (settings, { slots }) => ({ ...settings, llm_job_slots: slots }));

/** The user's access tokens (R8). */
export const useAccessTokens = (scope: number) =>
  useQuery({ queryKey: ["access-tokens", scope], queryFn: () => api.listAccessTokens(scope) });

/**
 * Create and revoke access tokens. Plain calls, no mutation cache: the created secret goes only to the caller
 * (ADR-019) and the list is refetched.
 */
export function useAccessTokenActions(scope: number) {
  const client = useQueryClient();
  const refetch = () => client.invalidateQueries({ queryKey: ["access-tokens", scope] });
  return {
    create: async (body: CreateAccessToken) => {
      const created = await api.createAccessToken(body, scope);
      void refetch();
      return created;
    },
    revoke: async (id: string) => {
      await api.revokeAccessToken(id, scope);
      await refetch();
    },
  };
}

/** `POST /auth/logout`; `everywhere` also ends the other sessions and revokes the personal access tokens. */
export const useSignOut = () =>
  useMutation({
    mutationFn: ({
      everywhere,
      scope,
      onRevoked,
    }: {
      everywhere: boolean;
      scope: number;
      onRevoked: () => void;
    }) => api.logout({ everywhere }, scope, onRevoked),
  });

/** Durable flow demand, background preference, resume and retry from the Tour, each refreshing the tour. */
/**
 * A flow analysed again loses its ticks (every user), questions and feedback on the server, and its new steps reuse
 * the step ids: forget its ticks here and read feedback and questions again.
 */
function forgetFlow(client: QueryClient, id: AnalysisId, flow: FlowId, scope: number | undefined): void {
  if (scope === undefined || scope !== api.currentSessionScope()) return;
  reviewStates.forgetFlow(id, scope, flow);
  void client.invalidateQueries({ queryKey: ["feedback", id, scope] });
  void client.invalidateQueries({ queryKey: questionsKey(id, scope) });
}

/** Forgets the flows of `tour` that stop being analysed (analysed again, by anyone) while it is shown. */
export function useForgetReanalysedFlows(
  id: AnalysisId,
  tour: Tour | undefined,
  scope: number | undefined,
): void {
  const client = useQueryClient();
  const analysed = useRef<{ id: AnalysisId; scope: number | undefined; flows: ReadonlySet<FlowId> } | null>(
    null,
  );
  useEffect(() => {
    if (!tour) return;
    const now = new Set(
      tour.flows.filter((f) => !f.analysis_status || f.analysis_status.state === "analysed").map((f) => f.id),
    );
    const before = analysed.current;
    analysed.current = { id, scope, flows: now };
    if (!before || before.id !== id || before.scope !== scope) return;
    for (const flow of before.flows) {
      if (!now.has(flow) && tour.flows.some((f) => f.id === flow)) forgetFlow(client, id, flow, scope);
    }
  }, [client, id, tour, scope]);
}

export function useFlowWork(id: AnalysisId, scope: number | undefined) {
  const client = useQueryClient();
  const refresh = () =>
    Promise.all([
      client.invalidateQueries({ queryKey: ["tour", id, scope] }),
      client.invalidateQueries({ queryKey: ["files", id, scope] }),
    ]);
  return {
    request: useMutation({
      mutationFn: (flow: string) => api.requestFlow(id, flow, api.requireSessionScope(scope)),
      onSuccess: (_, flow) => {
        forgetFlow(client, id, flow, scope);
        return refresh();
      },
    }),
    background: useMutation({
      mutationFn: (enabled: boolean) =>
        api.setBackgroundAnalysis(id, enabled, api.requireSessionScope(scope)),
      onSuccess: refresh,
    }),
    cancel: useMutation({ mutationFn: () => api.cancelAnalysis(id, api.requireSessionScope(scope)) }),
    resume: useMutation({
      mutationFn: () => api.resumeAnalysis(id, api.requireSessionScope(scope)),
      onSuccess: refresh,
    }),
    pause: useMutation({
      mutationFn: () => api.pauseAnalysis(id, api.requireSessionScope(scope)),
      onSuccess: refresh,
    }),
    retry: useMutation({
      mutationFn: () => api.retryAnalysis(id, api.requireSessionScope(scope)),
      onSuccess: refresh,
    }),
  };
}
