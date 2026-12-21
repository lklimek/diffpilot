// The only fetch layer of the web app: typed calls to the routes of crates/contracts.
import { routes, type RouteName } from "./generated/routes";
import type {
  GithubWebhook,
  LlmActivity,
  PrHistory,
  PrHistoryQuery,
  RankingUsage,
  RepositoryInstallations,
  StartRefreshRequest,
  AssessmentSettings,
  AssessmentSettingsUpdate,
  AssessmentComparison,
  AssessmentAdmissionFailure,
  CredentialStatus,
  DeviceLink,
  LlmTestResult,
  AccessToken,
  AnalysisEvent,
  CarryOverPage,
  CarryOverQuery,
  ChannelKind,
  ChannelTestResult,
  CodeContext,
  CommentItem,
  CommentLog,
  MarkedItems,
  CommentsOverview,
  ContextQuery,
  DecideRequest,
  DecideRest,
  Decision,
  DecisionBatchRequest,
  EffectsPreview,
  EffectsPreviewRequest,
  GateMarkRequest,
  GithubThreadDetail,
  ItemActionRequest,
  ItemsQuery,
  NotificationChannel,
  NotificationSettings,
  PrPage,
  PrAnalysisWork,
  SetPrAnalysisWork,
  PrRef,
  PutChannelRequest,
  UserEvent,
  UserStreamEvent,
  WatchList,
  AnalysisId,
  AnalysisSummary,
  AnchoredAskRequest,
  MyAnalyses,
  MyAnalysesQuery,
  ApiErrorCode,
  AskQuestion,
  AskRequest,
  CreateAccessToken,
  CreateAnalysisRequest,
  CreateCommentRequest,
  CreateCommentResponse,
  CreatedAccessToken,
  DashboardEvent,
  DashboardSettings,
  DashboardSettingsSection,
  DashboardSettingsView,
  DashboardSummary,
  DependencyView,
  DiffResponse,
  Feedback,
  FeedbackId,
  FeedbackRequest,
  FilesResponse,
  ItemPage,
  ItemQuery,
  LinesResponse,
  SymbolQuery,
  ManualSymbolQuery,
  SymbolResponse,
  LineAnnotations,
  LineAnnotationsQuery,
  SetLineAnnotationsRequest,
  ManualFilesResponse,
  ManualRangeQuery,
  LogoutRequest,
  MeResponse,
  PendingComment,
  PendingReview,
  RangeQuery,
  ReasoningEffort,
  RefreshId,
  RefreshStatus,
  ResolvePrRequest,
  ResolvePrResponse,
  ReviewRevision,
  RepoRef,
  RepoSettings,
  ReviewState,
  SetControlledOwnersRequest,
  SetLanguageRequest,
  SetTimeZoneRequest,
  SetViewedRequest,
  SetPrViewedRequest,
  Settings,
  SnoozeRequest,
  P0SuppressionQuery,
  StepId,
  Tour,
  TranslateCommentRequest,
  TranslateCommentResponse,
  UpdateCommentRequest,
} from "./generated/types";

/** A failed API call: `status` 0 when the server was not reached; `message` is plain text for the user. */
export class ApiError extends Error {
  constructor(
    readonly status: number,
    readonly code: ApiErrorCode,
    message: string,
  ) {
    super(message);
    this.name = "ApiError";
  }
}

/** User-facing API error text with a plain fallback for transport and unexpected failures. */
export function errorText(error: unknown, fallback = "Something went wrong. Try again."): string {
  return error instanceof ApiError || error instanceof AssessmentAdmissionError ? error.message : fallback;
}

/** Assessment admission uses a tagged response instead of ApiError's message envelope. */
export type AssessmentAdmissionIssue =
  AssessmentAdmissionFailure | { code: "assessment_daily_limit"; resets_at?: undefined };

export class AssessmentAdmissionError extends Error {
  constructor(readonly issue: AssessmentAdmissionIssue) {
    super(
      issue.code === "credential_missing"
        ? "Link a Codex account in Settings to assess comments."
        : "Daily comment assessment limit reached.",
    );
  }

  get code() {
    return this.issue.code;
  }
}

const CSRF_HEADER = "X-CSRF-Token";
/** Methods retried once when the server answers `unavailable`; a POST is never repeated. */
const IDEMPOTENT_METHODS: ReadonlySet<string> = new Set(["GET", "PUT", "DELETE"]);
/** Longest `Retry-After` wait honoured before that one retry. */
const MAX_RETRY_AFTER_MS = 10_000;

/** The wait an `unavailable` answer asks for (`Retry-After` seconds, 1 s when absent). */
function retryAfterMs(response: Response): number {
  const seconds = Number(response.headers.get("Retry-After") ?? "1");
  return Number.isFinite(seconds) && seconds >= 0 ? Math.min(seconds * 1000, MAX_RETRY_AFTER_MS) : 1000;
}

/** Path of a route with its `{param}` placeholders filled and encoded. */
export function routePath(name: RouteName, params: Record<string, string> = {}): string {
  return routes[name].path.replace(/\{(\w+)\}/g, (_, key: string) => {
    const value = params[key];
    if (value === undefined) throw new Error(`route ${name} needs the parameter ${key}`);
    return encodeURIComponent(value);
  });
}

interface CallOptions {
  params?: Record<string, string>;
  signal?: AbortSignal;
  query?: Record<string, string | number>;
  body?: unknown;
  headers?: Record<string, string>;
  sessionScope?: number;
}

/** A conditional read (`If-None-Match`): `unchanged` on 304, else the body with its `ETag`. */
export type Conditional<T> = { unchanged: true } | { unchanged: false; body: T; etag: string | null };

/** The defined filters of an item query as query-string values. */
const itemQueryParams = (query: ItemQuery): Record<string, string> =>
  Object.fromEntries(
    Object.entries(query)
      .filter(([, value]) => value !== undefined)
      .map(([key, value]) => [key, String(value)]),
  );

/**
 * Opens the SSE stream at `path` and passes on the JSON events of `names` whose `event` tag matches their SSE
 * name; anything else is dropped and the stream stays open. Returns the function that closes it.
 */
function openEventStream<E>(
  path: string | null,
  current: () => boolean,
  names: readonly string[],
  onEvent: (event: E) => void,
  onError: (closed: boolean) => void,
  onReconnect?: () => void,
): () => void {
  if (!path) {
    const timer = setTimeout(() => {
      if (current()) onError(true);
    }, 0);
    return () => clearTimeout(timer);
  }
  const source = new EventSource(path);
  const onMessage = (message: MessageEvent<string>) => {
    if (!current()) return;
    let event: unknown;
    try {
      event = JSON.parse(message.data);
    } catch {
      return;
    }
    if (
      typeof event !== "object" ||
      event === null ||
      (event as { event?: unknown }).event !== message.type
    ) {
      return;
    }
    onEvent(event as E);
  };
  // Named events only reach listeners of their name: any other type is ignored by the browser.
  for (const name of names) source.addEventListener(name, onMessage);
  let disconnected = false;
  source.onerror = () => {
    disconnected = true;
    if (current()) onError(source.readyState === EventSource.CLOSED);
  };
  source.onopen = () => {
    if (disconnected && current()) onReconnect?.();
    disconnected = false;
  };
  return () => source.close();
}

/** Callbacks of a dashboard refresh event stream (`sse-events.md` "Dashboard refresh events"). */
export interface DashboardStreamHandlers {
  /** One event: the full refresh status, or a heartbeat. */
  onEvent: (event: DashboardEvent) => void;
  /** The connection broke: `closed` when the browser gave up (HTTP error), else it is retrying. */
  onError: (closed: boolean) => void;
}

function isErrorBody(value: unknown): value is { code: ApiErrorCode; message: string } {
  return (
    typeof value === "object" &&
    value !== null &&
    typeof (value as { code?: unknown }).code === "string" &&
    typeof (value as { message?: unknown }).message === "string"
  );
}

/** Callbacks of the per-user event stream (RW3). */
export interface UserEventHandlers {
  onEvent: (event: UserEvent) => void;
  onActivity?: (activity: LlmActivity) => void;
  onReconnect?: () => void;
  onError?: (closed: boolean) => void;
}

/** SSE names of RW3 (`sse-events.md` "Review-loop events"): the `event` tag of `UserStreamEvent`. */
const USER_STREAM_NAMES = ["user_event", "llm_activity", "heartbeat"] satisfies UserStreamEvent["event"][];

/** Route parameters of a pull request (`{owner}/{name}/{number}`). */
const prParams = (pr: PrRef) => ({ owner: pr.repo.owner, name: pr.repo.name, number: String(pr.number) });

/** Route parameters of a review-loop item: the PR and the item's per-PR number `C<no>`. */
const itemParams = (pr: PrRef, no: number) => ({ ...prParams(pr), item: `C${no}` });

/** The defined values of a query object as query-string values. */
const definedParams = (query: object): Record<string, string> =>
  Object.fromEntries(
    Object.entries(query)
      .filter(([, value]) => value !== undefined && value !== null)
      .map(([key, value]) => [key, String(value)]),
  );

/** Callbacks of an analysis event stream. */
export interface AnalysisStreamHandlers {
  /** One event (a full snapshot of the analysis or of one question). */
  onEvent: (event: AnalysisEvent) => void;
  /** The connection broke: `closed` when the browser gave up (HTTP error), else it is retrying. */
  onError: (closed: boolean) => void;
}

/** Creates a client for the API at `baseUrl` (empty = same origin); holds the session's CSRF token. */
export function createApiClient(baseUrl = "") {
  let csrfToken: string | null | undefined;
  // Private forms and cache keys use this local identifier instead of the session token.
  let sessionScope = 0;
  let lastSignedInScope: number | undefined;
  let streamReader: string | null = null;
  let sessionRead = 0;
  let lastSessionRead = 0;
  const sessionListeners = new Set<() => void>();
  const changeSession = (token: string | null | undefined) => {
    if (csrfToken) lastSignedInScope = sessionScope;
    csrfToken = token;
    sessionScope++;
    for (const listener of sessionListeners) listener();
  };

  function requireSessionScope(scope: number | undefined): number {
    if (scope !== sessionScope || !csrfToken)
      throw new ApiError(403, "csrf_rejected", "Your sign-in changed. Reload this page and try again.");
    return scope;
  }

  async function send(name: RouteName, options: CallOptions, csrf: string | null): Promise<Response> {
    const route = routes[name];
    const path = routePath(name, options.params);
    const url = new URL(baseUrl + path, globalThis.location?.origin);
    for (const [key, value] of Object.entries(options.query ?? {})) url.searchParams.set(key, String(value));
    const headers = new Headers({ Accept: "application/json", ...options.headers });
    if (options.body !== undefined) headers.set("Content-Type", "application/json");
    if (csrf !== null) headers.set(CSRF_HEADER, csrf);
    try {
      return await fetch(url, {
        method: route.method,
        headers,
        credentials: "same-origin",
        signal: options.signal,
        body: options.body === undefined ? undefined : JSON.stringify(options.body),
      });
    } catch (error) {
      if (options.signal?.aborted) throw error;
      throw new ApiError(0, "internal", "Cannot reach the diffpilot server. Check the connection and retry.");
    }
  }

  async function errorOf(response: Response): Promise<ApiError | AssessmentAdmissionError> {
    const body: unknown = await response.json().catch(() => null);
    if (body && typeof body === "object" && "code" in body) {
      if (response.status === 409 && body.code === "credential_missing")
        return new AssessmentAdmissionError({ code: body.code });
      if (response.status === 429 && body.code === "assessment_daily_limit") {
        const resetsAt = "resets_at" in body ? body.resets_at : undefined;
        const resets_at =
          typeof resetsAt === "string" && Number.isFinite(Date.parse(resetsAt)) ? resetsAt : undefined;
        return new AssessmentAdmissionError({ code: body.code, resets_at });
      }
    }
    if (isErrorBody(body)) return new ApiError(response.status, body.code, body.message);
    return new ApiError(response.status, "internal", "The server gave an unexpected answer. Retry later.");
  }

  async function request(name: RouteName, options: CallOptions): Promise<Response> {
    const route = routes[name];
    const needsCsrf = route.auth === "session_csrf";
    const scoped = options.sessionScope !== undefined;
    const requestCsrf = () => {
      if (scoped) requireSessionScope(options.sessionScope);
      return needsCsrf || scoped ? (csrfToken ?? null) : null;
    };
    if (!scoped && needsCsrf && csrfToken === undefined) await getMe();
    let response = await send(name, options, requestCsrf());
    if ((needsCsrf || scoped) && response.status === 403) {
      const error = await errorOf(response);
      if (error.code !== "csrf_rejected") throw error;
      await getMe();
      response = await send(name, options, requestCsrf());
    }
    // A provider switch can succeed even if the subsequent status read fails.
    if (
      name !== "setSub2Api" &&
      name !== "deleteCodex" &&
      response.status === 503 &&
      IDEMPOTENT_METHODS.has(route.method)
    ) {
      const error = await errorOf(response.clone());
      if (error.code !== "unavailable") throw error;
      await new Promise((resolve) => setTimeout(resolve, retryAfterMs(response)));
      response = await send(name, options, requestCsrf());
    }
    // Logout interprets its own POST result, even if a replacement session arrived in the meantime.
    if (name === "authLogout" && (response.status === 204 || response.status === 401)) return response;
    if (scoped) {
      requestCsrf();
      if (response.status === 401) {
        const error = await errorOf(response);
        if (error.code === "unauthenticated") await getMe();
        throw error;
      }
    }
    return response;
  }

  function call<T>(name: RouteName, options?: CallOptions): Promise<T>;
  function call<T>(
    name: RouteName,
    options: CallOptions,
    allowAbsent: true,
    read?: (response: Response) => T,
  ): Promise<T | null>;
  async function call<T>(
    name: RouteName,
    options: CallOptions = {},
    allowAbsent = false,
    read?: (response: Response) => T,
  ): Promise<T | null> {
    const response = await request(name, options);
    if (allowAbsent && response.status === 501) return null;
    if (!response.ok) throw await errorOf(response);
    if (read) return read(response);
    // 204, and the 202 of RC3 and RC6, carry no body.
    const body = await response.text();
    if (options.sessionScope !== undefined) requireSessionScope(options.sessionScope);
    return (body ? JSON.parse(body) : undefined) as T;
  }

  const optional = <T>(name: RouteName, options: CallOptions = {}) => call<T>(name, options, true);

  /** A read with `If-None-Match: etag` (none when null): 304 is `unchanged`. */
  async function conditional<T>(
    name: RouteName,
    options: CallOptions & { sessionScope: number },
    etag: string | null,
  ): Promise<Conditional<T>> {
    const headers = etag === null ? undefined : { "If-None-Match": etag };
    const response = await request(name, { ...options, headers });
    if (response.status === 304) return { unchanged: true };
    if (!response.ok) throw await errorOf(response);
    const body = (await response.json()) as T;
    requireSessionScope(options.sessionScope);
    return { unchanged: false, body, etag: response.headers.get("ETag") };
  }

  async function getBrowserSession(signal?: AbortSignal) {
    const read = ++sessionRead;
    const response = await request("getMe", { signal });
    if (!response.ok) throw await errorOf(response);
    const me = (await response.json()) as MeResponse;
    signal?.throwIfAborted();
    const reader = response.headers.get("X-Stream-Reader");
    const changed = csrfToken !== me.csrf_token || streamReader !== reader;
    if (read < lastSessionRead && changed)
      throw new ApiError(403, "csrf_rejected", "Your sign-in changed. Reload this page and try again.");
    lastSessionRead = Math.max(lastSessionRead, read);
    streamReader = reader;
    if (changed) changeSession(me.csrf_token);
    return { ...me, sessionScope, streamReader: reader };
  }

  function streamPath(name: RouteName, scope: number, params?: Record<string, string>) {
    requireSessionScope(scope);
    // A server without a discriminator cannot safely serve personalized browser streams.
    if (!streamReader) return null;
    return baseUrl + routePath(name, params) + "?" + new URLSearchParams({ reader: streamReader });
  }

  async function getMe(): Promise<MeResponse> {
    const { user, csrf_token } = await getBrowserSession();
    return { user, csrf_token };
  }

  return {
    getMe,
    getBrowserSession,
    currentSessionScope: () => sessionScope,
    /** The confirmed signed-out browser immediately followed this signed-in session. */
    sessionEndedFrom: (scope: number) => csrfToken === null && lastSignedInScope === scope,
    requireSessionScope,
    subscribeSession(listener: () => void) {
      sessionListeners.add(listener);
      return () => {
        sessionListeners.delete(listener);
      };
    },
    listMyPrs: (query: PrHistoryQuery, sessionScope: number, signal?: AbortSignal) =>
      optional<PrHistory>("listMyPrs", { query: definedParams(query), signal, sessionScope }),
    /** Retires this reader on confirmed logout, before checking who is signed in next. */
    logout: async (body: LogoutRequest, scope: number, onRevoked: () => void) => {
      const response = await request("authLogout", { body, sessionScope: scope });
      if (response.status !== 204) {
        const error = await errorOf(response);
        if (response.status !== 401 || error.code !== "unauthenticated") throw error;
        // An already-ended session confirms only ordinary sign-out, never token revocation.
        if (body.everywhere) {
          if (sessionScope === scope) await getBrowserSession().catch(() => undefined);
          throw error;
        }
      }
      onRevoked();
      if (sessionScope !== scope) return;
      lastSessionRead = ++sessionRead;
      changeSession(undefined);
      // The POST already succeeded. Leave the reader unknown if the separate profile check fails.
      await getBrowserSession().catch(() => undefined);
    },
    resolvePr: (body: ResolvePrRequest, sessionScope: number) =>
      call<ResolvePrResponse>("resolvePr", { body, sessionScope }),
    createAnalysis: (body: CreateAnalysisRequest, sessionScope: number) =>
      call<AnalysisSummary>("createAnalysis", { body, sessionScope }),
    listMyAnalyses: (query: MyAnalysesQuery, sessionScope: number) =>
      call<MyAnalyses>("listMyAnalyses", { query: { ...query }, sessionScope }),
    getAnalysis: (id: AnalysisId, sessionScope: number) =>
      call<AnalysisSummary>("getAnalysis", { params: { id }, sessionScope }),
    getTour: (id: AnalysisId, sessionScope?: number) =>
      call<Tour>("getTour", { params: { id }, sessionScope }),
    getLines: (id: AnalysisId, query: RangeQuery, sessionScope: number) =>
      call<LinesResponse>("getLines", { sessionScope, params: { id }, query: { ...query } }),
    getDiff: (id: AnalysisId, query: RangeQuery, sessionScope: number) =>
      call<DiffResponse>("getDiff", { sessionScope, params: { id }, query: { ...query } }),
    getReviewState: (id: AnalysisId, sessionScope: number) =>
      call<ReviewState>("getReviewState", { sessionScope, params: { id } }),
    putReviewState: (id: AnalysisId, body: ReviewState, sessionScope: number) =>
      call<void>("putReviewState", { sessionScope, params: { id }, body }),
    listQuestions: (id: AnalysisId, sessionScope: number, signal?: AbortSignal) =>
      call<AskQuestion[]>("listQuestions", { params: { id }, sessionScope, signal }),
    askQuestion: (id: AnalysisId, stepId: StepId, body: AskRequest, sessionScope: number) =>
      call<AskQuestion>("askQuestion", { params: { id, step_id: stepId }, body, sessionScope }),
    askAnchored: (id: AnalysisId, body: AnchoredAskRequest, sessionScope: number) =>
      call<AskQuestion>("askAnchored", { params: { id }, body, sessionScope }),
    getFiles: (id: AnalysisId, sessionScope: number) =>
      call<FilesResponse>("getFiles", { params: { id }, sessionScope }),
    getPrFiles: (pr: PrRef, sessionScope: number, signal?: AbortSignal) =>
      call<ManualFilesResponse>("getPrFiles", { params: prParams(pr), sessionScope, signal }),
    getSymbol: (id: AnalysisId, query: SymbolQuery, sessionScope: number) =>
      call<SymbolResponse>("getSymbol", { sessionScope, params: { id }, query: { ...query } }),
    getPrSymbol: (pr: PrRef, query: ManualSymbolQuery, sessionScope: number) =>
      call<SymbolResponse>("getPrSymbol", { params: prParams(pr), query: { ...query }, sessionScope }),
    getPrFileLines: (pr: PrRef, query: ManualRangeQuery, sessionScope: number) =>
      call<LinesResponse>("getPrFileLines", { params: prParams(pr), query: { ...query }, sessionScope }),
    getPrFileDiff: (pr: PrRef, query: ManualRangeQuery, sessionScope: number) =>
      call<DiffResponse>("getPrFileDiff", { params: prParams(pr), query: { ...query }, sessionScope }),
    setPrFileViewed: (pr: PrRef, body: SetPrViewedRequest, sessionScope: number) =>
      call<void>("setPrFileViewed", { params: prParams(pr), body, sessionScope }),
    getLineAnnotations: (
      pr: PrRef,
      query: LineAnnotationsQuery,
      sessionScope: number,
      signal?: AbortSignal,
    ) =>
      call<LineAnnotations>("getLineAnnotations", {
        params: prParams(pr),
        query: definedParams(query),
        sessionScope,
        signal,
      }),
    setLineAnnotations: (pr: PrRef, body: SetLineAnnotationsRequest, sessionScope: number) =>
      call<LineAnnotations>("setLineAnnotations", { params: prParams(pr), body, sessionScope }),
    getPrAnalysisWork: (pr: PrRef, sessionScope: number, signal?: AbortSignal) =>
      call<PrAnalysisWork>("getPrAnalysisWork", { params: prParams(pr), sessionScope, signal }),
    setPrAnalysisWork: (pr: PrRef, body: SetPrAnalysisWork, sessionScope: number) =>
      call<PrAnalysisWork>("setPrAnalysisWork", { params: prParams(pr), body, sessionScope }),
    setFileViewed: (id: AnalysisId, body: SetViewedRequest, sessionScope: number) =>
      call<void>("setFileViewed", { params: { id }, body, sessionScope }),
    getDependencies: (id: AnalysisId, sessionScope: number) =>
      call<DependencyView>("getDependencies", { sessionScope, params: { id } }),
    listFeedback: (id: AnalysisId, sessionScope: number) =>
      call<Feedback[]>("listFeedback", { sessionScope, params: { id } }),
    postFeedback: (id: AnalysisId, body: FeedbackRequest, sessionScope: number) =>
      call<Feedback>("postFeedback", { sessionScope, params: { id }, body }),
    deleteFeedback: (id: AnalysisId, feedbackId: FeedbackId, sessionScope: number) =>
      call<void>("deleteFeedback", { sessionScope, params: { id, feedback_id: feedbackId } }),
    getPendingReview: (id: AnalysisId, sessionScope: number, signal?: AbortSignal) =>
      call<PendingReview>("getPendingReview", { params: { id }, sessionScope, signal }),
    translateComment: async (text: string, signal: AbortSignal, sessionScope: number) =>
      (
        await call<TranslateCommentResponse>("translateComment", {
          body: { text } satisfies TranslateCommentRequest,
          signal,
          sessionScope,
        })
      ).text,
    createComment: (id: AnalysisId, body: CreateCommentRequest, sessionScope: number) =>
      call<CreateCommentResponse>("createComment", { params: { id }, body, sessionScope }),
    updateComment: (id: AnalysisId, commentId: string, body: UpdateCommentRequest, sessionScope: number) =>
      call<PendingComment>("updateComment", { params: { id, comment_id: commentId }, body, sessionScope }),
    deleteComment: (id: AnalysisId, commentId: string, sessionScope: number) =>
      call<void>("deleteComment", { params: { id, comment_id: commentId }, sessionScope }),
    getPrPendingReview: (pr: PrRef, sessionScope: number) =>
      call<PendingReview>("getPrPendingReview", { params: prParams(pr), sessionScope }),
    createPrPendingComment: (
      pr: PrRef,
      query: ReviewRevision,
      body: CreateCommentRequest,
      sessionScope: number,
    ) =>
      call<CreateCommentResponse>("createPrPendingComment", {
        params: prParams(pr),
        query: { ...query },
        body,
        sessionScope,
      }),
    updatePrPendingComment: (
      pr: PrRef,
      query: ReviewRevision,
      commentId: string,
      body: UpdateCommentRequest,
      sessionScope: number,
    ) =>
      call<PendingComment>("updatePrPendingComment", {
        params: { ...prParams(pr), comment_id: commentId },
        query: { ...query },
        body,
        sessionScope,
      }),
    deletePrPendingComment: (pr: PrRef, query: ReviewRevision, commentId: string, sessionScope: number) =>
      call<void>("deletePrPendingComment", {
        params: { ...prParams(pr), comment_id: commentId },
        query: { ...query },
        sessionScope,
      }),
    cancelAnalysis: (id: AnalysisId, sessionScope: number) =>
      call<AnalysisSummary>("cancelAnalysis", { sessionScope, params: { id } }),
    retryAnalysis: (id: AnalysisId, sessionScope: number) =>
      call<AnalysisSummary>("retryAnalysis", { sessionScope, params: { id } }),
    getCodex: () => call<CredentialStatus>("getCodex"),
    getCodexLink: (sessionScope: number) => call<CredentialStatus>("getCodexLink", { sessionScope }),
    linkCodex: (sessionScope: number) =>
      call<DeviceLink>("linkCodex", { sessionScope, body: { mode: "chatgpt_plan" } }),
    setSub2Api: (
      sessionScope: number,
      config: Omit<import("./generated/types").Sub2ApiKey, "link_generation">,
      link_generation: number,
    ) =>
      call<void>("setSub2Api", {
        sessionScope,
        body: { ...config, link_generation } satisfies import("./generated/types").Sub2ApiKey,
      }),
    unlinkCodex: (sessionScope: number, link_generation?: number) =>
      call<void>("deleteCodex", {
        sessionScope,
        query: link_generation === undefined ? undefined : { link_generation },
      }),
    testLlm: (sessionScope: number) => call<LlmTestResult>("testLlm", { sessionScope }),
    getAssessmentSettings: (sessionScope: number) =>
      call<AssessmentSettings>("getAssessmentSettings", { sessionScope }),
    setAssessmentSettings: (body: AssessmentSettingsUpdate, sessionScope: number) =>
      call<AssessmentSettings>("setAssessmentSettings", { sessionScope, body }),
    getAssessmentComparison: async (pr: PrRef, sessionScope: number) => {
      try {
        return await call<AssessmentComparison>("getAssessmentComparison", {
          sessionScope,
          params: prParams(pr),
        });
      } catch (error) {
        if (error instanceof ApiError && error.status === 404) return null;
        throw error;
      }
    },
    getSettings: (sessionScope?: number, signal?: AbortSignal) =>
      call<Settings>("getSettings", { sessionScope, signal }),
    getGithubWebhook: (sessionScope: number, signal?: AbortSignal) =>
      optional<GithubWebhook>("getGithubWebhook", { sessionScope, signal }),
    getRepositoryInstallations: (sessionScope: number, signal?: AbortSignal) =>
      optional<RepositoryInstallations>("getRepositoryInstallations", { sessionScope, signal }),
    getLlmActivity: (sessionScope: number, signal?: AbortSignal) =>
      optional<LlmActivity>("getLlmActivity", { sessionScope, signal }),
    getRankingUsage: (sessionScope: number, signal?: AbortSignal) =>
      optional<RankingUsage>("getRankingUsage", { sessionScope, signal }),
    resetRankingUsage: (sessionScope: number) => call<RankingUsage>("resetRankingUsage", { sessionScope }),
    setLlm: (body: import("./generated/types").ModelChoice, sessionScope: number) =>
      call<import("./generated/types").LlmSelection>("setLlm", { body, sessionScope }),
    setLlmJobSlots: (slots: number, sessionScope: number) =>
      call<import("./generated/types").LlmJobSlots>("setLlmJobSlots", { body: { slots }, sessionScope }),
    requestFlow: (id: AnalysisId, flow: string, sessionScope: number) =>
      call<AnalysisSummary>("requestFlow", { sessionScope, params: { id, flow } }),
    setBackgroundAnalysis: (id: AnalysisId, enabled: boolean, sessionScope: number) =>
      call<AnalysisSummary>("setBackgroundAnalysis", { sessionScope, params: { id }, body: { enabled } }),
    pauseAnalysis: (id: AnalysisId, sessionScope: number) =>
      call<AnalysisSummary>("pauseAnalysis", { sessionScope, params: { id } }),
    resumeAnalysis: (id: AnalysisId, sessionScope: number) =>
      call<AnalysisSummary>("resumeAnalysis", { sessionScope, params: { id } }),
    setLanguage: (body: SetLanguageRequest, sessionScope: number) =>
      call<void>("setLanguage", { body, sessionScope }),
    setControlledOwners: (body: SetControlledOwnersRequest, sessionScope: number) =>
      call<import("./generated/types").ControlledOwners>("setControlledOwners", { sessionScope, body }),
    getRepoSettings: (repo: RepoRef, sessionScope: number) =>
      call<RepoSettings>("getRepoSettings", { sessionScope, params: { owner: repo.owner, name: repo.name } }),
    getDashboardSettings: (sessionScope: number) =>
      call<DashboardSettingsView>("getDashboardSettings", { sessionScope }),
    setDashboardSettings: (
      body: DashboardSettings,
      section: DashboardSettingsSection,
      sessionScope: number,
    ) => call<DashboardSettingsView>("setDashboardSettings", { sessionScope, body, query: { section } }),
    setAskEffort: (reasoning_effort: ReasoningEffort, sessionScope: number) =>
      call<import("./generated/types").LlmSelection>("setAskEffort", {
        body: { reasoning_effort },
        sessionScope,
      }),
    setJudgeEffort: (reasoning_effort: ReasoningEffort, sessionScope: number) =>
      call<import("./generated/types").LlmSelection>("setJudgeEffort", {
        body: { reasoning_effort },
        sessionScope,
      }),
    listAccessTokens: (sessionScope: number) => call<AccessToken[]>("listAccessTokens", { sessionScope }),
    /** The only call whose answer carries a token secret (ADR-019); callers must not cache or store it. */
    createAccessToken: (body: CreateAccessToken, sessionScope: number) =>
      call<CreatedAccessToken>("createAccessToken", { sessionScope, body }),
    revokeAccessToken: (id: string, sessionScope: number) =>
      call<void>("revokeAccessToken", { sessionScope, params: { id } }),
    /** Opens the analysis event stream (docs/contracts/sse-events.md); returns a function that closes it. */
    subscribeAnalysis(id: AnalysisId, scope: number, handlers: AnalysisStreamHandlers): () => void {
      const path = streamPath("analysisEvents", scope, { id });
      return openEventStream<AnalysisEvent>(
        path,
        () => scope === sessionScope,
        ["analysis", "question", "heartbeat"] satisfies AnalysisEvent["event"][],
        handlers.onEvent,
        handlers.onError,
      );
    },
    /** The summary with the excluded items listed (`?excluded=true`, B4). */
    getDashboard: (sessionScope: number, excludedCursor?: string) =>
      call<DashboardSummary>("getDashboard", {
        sessionScope,
        query: { excluded: "true", ...(excludedCursor && { excluded_cursor: excludedCursor }) },
      }),
    /** One page of ranked items; `etag` of the same request's previous answer makes a 304 `unchanged`. */
    listDashboardItems: (query: ItemQuery, sessionScope: number, etag: string | null = null) =>
      conditional<ItemPage>("listDashboardItems", { query: itemQueryParams(query), sessionScope }, etag),
    hideDashboardMention: (id: string, sessionScope: number) =>
      call<void>("hideDashboardMention", { params: { id }, sessionScope }),
    setP0Suppressed: (key: string, target: string, suppressed: boolean, sessionScope: number) =>
      call<void>(suppressed ? "suppressDashboardP0" : "restoreDashboardP0", {
        params: { key },
        query: { target } satisfies P0SuppressionQuery,
        sessionScope,
      }),
    /** Snoozes one ranked item for `days` (1–365, R12); a later snooze replaces it. */
    snoozeDashboardItem: (key: string, days: number, sessionScope: number) =>
      call<void>("snoozeDashboardItem", {
        params: { key },
        body: { days } satisfies SnoozeRequest,
        sessionScope,
      }),
    /** Ends an item's snooze now ("Wake now", R13). */
    wakeDashboardItem: (key: string, sessionScope: number) =>
      call<void>("wakeDashboardItem", { params: { key }, sessionScope }),
    startDashboardRefresh: (sessionScope: number, body?: StartRefreshRequest) =>
      call<RefreshStatus>("startDashboardRefresh", { body, sessionScope }),
    rejudgeDashboardItem: (key: string, localize: boolean, sessionScope: number) =>
      call<void>("rejudgeDashboardItem", {
        params: { key },
        sessionScope,
        query: localize ? { localize: "true" } : undefined,
      }),
    getDashboardRefresh: (id: RefreshId, sessionScope: number) =>
      call<RefreshStatus>("getDashboardRefresh", { sessionScope, params: { id } }),
    cancelDashboardRefresh: (id: RefreshId, sessionScope: number) =>
      call<RefreshStatus>("cancelDashboardRefresh", { params: { id }, sessionScope }),
    rankDashboardRefresh: (id: RefreshId, sessionScope: number) =>
      call<RefreshStatus>("rankDashboardRefresh", { params: { id }, sessionScope }),
    setDashboardTimeZone: (body: SetTimeZoneRequest, sessionScope: number) =>
      call<void>("setDashboardTimeZone", { body, sessionScope }),
    getPrPage: (pr: PrRef, sessionScope: number) =>
      call<PrPage>("getPrPage", { params: prParams(pr), sessionScope }),
    getComments: (pr: PrRef, sessionScope: number) =>
      call<CommentsOverview>("getComments", { params: prParams(pr), sessionScope }),
    getGithubThread: async (pr: PrRef, thread: string, sessionScope: number) => {
      // Dot segments are normalised by the browser to a different, stateful Comments endpoint.
      if (!thread || thread === "." || thread === "..")
        throw new ApiError(404, "not_found", "This GitHub thread was not found on this pull request.");
      return call<GithubThreadDetail>("getGithubThread", {
        params: { ...prParams(pr), thread },
        sessionScope,
      });
    },
    visitComments: (pr: PrRef, sessionScope: number) =>
      optional<void>("visitComments", { params: prParams(pr), sessionScope }),
    startCommentAssessment: (pr: PrRef, sessionScope: number, signal?: AbortSignal) =>
      call("startCommentAssessment", { params: prParams(pr), sessionScope, signal }, true, (response) =>
        response.status === 204 ? "skipped" : "queued",
      ),
    readComments: (pr: PrRef, sessionScope: number) =>
      call<void>("readComments", { params: prParams(pr), sessionScope }),
    listCommentItems: (pr: PrRef, query: ItemsQuery = { state: null, kind: null }, sessionScope: number) =>
      call<CommentItem[]>("listCommentItems", {
        params: prParams(pr),
        query: definedParams(query),
        sessionScope,
      }),
    getCommentContext: (
      pr: PrRef,
      no: number,
      query: ContextQuery = { from: null, to: null },
      sessionScope: number,
    ) =>
      call<CodeContext>("getCommentContext", {
        sessionScope,
        params: itemParams(pr, no),
        query: definedParams(query),
      }),
    assessComment: (pr: PrRef, no: number, sessionScope: number) =>
      call<void>("assessComment", { params: itemParams(pr, no), sessionScope }),
    decideComment: (pr: PrRef, no: number, body: DecideRequest, sessionScope: number) =>
      call<Decision>("decideComment", { sessionScope, params: itemParams(pr, no), body }),
    undoCommentDecision: (pr: PrRef, no: number, body: ItemActionRequest, sessionScope: number) =>
      call<CommentItem>("undoCommentDecision", { sessionScope, params: itemParams(pr, no), body }),
    reopenCommentItem: (pr: PrRef, no: number, body: ItemActionRequest, sessionScope: number) =>
      call<CommentItem>("reopenCommentItem", { sessionScope, params: itemParams(pr, no), body }),
    skipCommentItem: (pr: PrRef, no: number, body: ItemActionRequest, sessionScope: number) =>
      call<void>("skipCommentItem", { sessionScope, params: itemParams(pr, no), body }),
    markCommentGate: (pr: PrRef, no: number, body: GateMarkRequest, sessionScope: number) =>
      call<CommentItem>("markCommentGate", { sessionScope, params: itemParams(pr, no), body }),
    /** Asks about a review-comment item; with an analysis of the head its Ask session answers, else a question pass. */
    askPrQuestion: (pr: PrRef, body: AnchoredAskRequest, sessionScope: number) =>
      call<AskQuestion>("askPrQuestion", { params: prParams(pr), body, sessionScope }),
    /** The reader's own questions about the PR's review-comment items, oldest first. */
    listPrQuestions: (pr: PrRef, sessionScope: number, signal?: AbortSignal) =>
      call<AskQuestion[]>("listPrQuestions", { params: prParams(pr), sessionScope, signal }),
    decideCommentBatch: (pr: PrRef, body: DecisionBatchRequest, sessionScope: number) =>
      call<Decision[]>("decideCommentBatch", { sessionScope, params: prParams(pr), body }),
    /** The effects the server plans for the rows, with the reply texts it would post; nothing is stored (RC16). */
    previewCommentEffects: (pr: PrRef, body: EffectsPreviewRequest, sessionScope: number) =>
      call<EffectsPreview[]>("previewCommentEffects", { sessionScope, params: prParams(pr), body }),
    /** The server's "Decide the rest per recommendation" list and the items it leaves out (RC17). */
    getDecideRest: (pr: PrRef, sessionScope: number) =>
      call<DecideRest>("getDecideRest", { sessionScope, params: prParams(pr) }),
    getCommentLog: (pr: PrRef, sessionScope: number) =>
      call<CommentLog>("getCommentLog", { sessionScope, params: prParams(pr) }),
    listMarkedItems: (cursor: string | null, sessionScope: number) =>
      call<MarkedItems>("listMarkedItems", { sessionScope, query: definedParams({ cursor }) }),
    listCarryOvers: (query: CarryOverQuery, sessionScope: number) =>
      call<CarryOverPage>("listCarryOvers", { sessionScope, query: definedParams(query) }),
    watchPr: (pr: PrRef, sessionScope: number) =>
      call<void>("watchPr", { params: prParams(pr), sessionScope }),
    unwatchPr: (pr: PrRef, sessionScope: number) =>
      call<void>("unwatchPr", { params: prParams(pr), sessionScope }),
    listWatches: (sessionScope: number) => call<WatchList>("listWatches", { sessionScope }),
    getNotificationSettings: (sessionScope: number) =>
      call<NotificationSettings>("getNotificationSettings", { sessionScope }),
    putNotificationChannel: (kind: ChannelKind, body: PutChannelRequest, sessionScope: number) =>
      call<NotificationChannel>("putNotificationChannel", { sessionScope, params: { kind }, body }),
    deleteNotificationChannel: (kind: ChannelKind, sessionScope: number) =>
      call<void>("deleteNotificationChannel", { sessionScope, params: { kind } }),
    testNotificationChannel: (kind: ChannelKind, sessionScope: number) =>
      call<ChannelTestResult>("testNotificationChannel", { sessionScope, params: { kind } }),
    /** Opens the per-user event stream (RW3); returns a function that closes it. */
    subscribeUserEvents(scope: number, handlers: UserEventHandlers): () => void {
      const path = streamPath("userEvents", scope);
      return openEventStream<UserStreamEvent>(
        path,
        () => scope === sessionScope,
        USER_STREAM_NAMES,
        (event) => {
          if (event.event === "user_event") handlers.onEvent(event.user_event);
          if (event.event === "llm_activity") handlers.onActivity?.(event.activity);
        },
        handlers.onError ?? (() => {}),
        handlers.onReconnect,
      );
    },
    /** Opens a refresh's event stream; returns a function that closes it. */
    subscribeDashboardRefresh(id: RefreshId, scope: number, handlers: DashboardStreamHandlers): () => void {
      const path = streamPath("dashboardRefreshEvents", scope, { id });
      return openEventStream<DashboardEvent>(
        path,
        () => scope === sessionScope,
        ["refresh", "heartbeat"] satisfies DashboardEvent["event"][],
        handlers.onEvent,
        handlers.onError,
      );
    },
  };
}

/** The API client of the app (same origin). */
export type ApiClient = ReturnType<typeof createApiClient>;

/** The app's client instance. */
export const api = createApiClient();
