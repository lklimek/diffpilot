import { useMutationState } from "@tanstack/react-query";
// Data of the dashboard screen (plan §E, docs/contracts/http-api.md "Dashboard", sse-events.md): the summary (R1),
// every item of its revision (R1b, cursor paging, ETag), live refresh events (R5), Refresh (R2), Cancel (R3),
// re-judgement (v1.4 C2) and the browser's time zone on the first visit (R6b).
import { type QueryClient, skipToken, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef, useState } from "react";
import { judgementRunning } from "../../api/dashboard-judgement";
import { useReviewSession } from "../../api/queries";
import { ApiError, api } from "../../api/client";
import type {
  DashboardSummary,
  ItemPage,
  PrRef,
  RefreshId,
  RefreshStatus,
  WorkItem,
} from "../../api/generated/types";

/** Query key of the summary (R1). */
export const SUMMARY_KEY = ["dashboard"] as const;
export const summaryKey = (scope: number | undefined) => [...SUMMARY_KEY, scope] as const;
/** Query key of one refresh's status (R2b). */
export const refreshKey = (id: RefreshId | null, scope: number | undefined) =>
  ["dashboard-refresh", id, scope] as const;
/** Query key of the items of one revision (R1b). */
export const itemsKey = (scope: number | undefined, revision: string | null) =>
  ["dashboard-items", scope, revision] as const;

/** Page size of the item list: the server's maximum, so a list usually is one request. */
export const ITEM_PAGE_LIMIT = 500;
/** Restarts of the paging when the revision changes under it (409 `cursor_expired`). */
const CURSOR_RESTARTS = 2;
/** Delay before a new event stream when the browser gave up on the previous one. */
export const REFRESH_RECONNECT_MS = 5000;
/** A stream without any event (heartbeats come every 15 s) for this long is reopened. */
export const REFRESH_SILENCE_MS = 45_000;

const isLive = (refresh: RefreshStatus) => refresh.state === "scanning" || refresh.state === "ranking";

/** Order of a refresh's progress: scan, ranking, end; then scan percent, items judged, log lines. */
const progress = (status: RefreshStatus) => [
  status.state === "scanning" ? 0 : status.state === "ranking" ? 1 : 2,
  status.percent,
  status.ranking?.judged ?? 0,
  status.judged + status.reused,
  status.log.length,
];

/**
 * Whether `next` is older than `kept`, a status of the same live refresh: the wire carries no sequence, so the
 * progress orders them (a read started before a stream event can land after it). After an ended refresh any status
 * can be newer if ranking restarted.
 */
export function isOlderStatus(next: RefreshStatus, kept: RefreshStatus | null | undefined): boolean {
  if (!kept || next.id !== kept.id || !isLive(kept)) return false;
  const [a, b] = [progress(next), progress(kept)];
  const at = a.findIndex((value, i) => value !== b[i]);
  return at >= 0 && a[at]! < b[at]!;
}

/**
 * How often the summary is read again while the tab is visible: it picks up changes the server applied from GitHub
 * events and keeps plug-in statements current (ADR-022). Reading it starts no scan.
 */
export const SUMMARY_REFETCH_MS = 60_000;

/** The quicker re-read while a listed plug-in is not current (the server polls it once a reader is back). */
export const PLUGIN_RETRY_MS = 5_000;
/** Quick re-reads in a row before falling back to every minute (a source that stays down). */
export const PLUGIN_RETRY_READS = 6;

/** A listed plug-in's statements are not applied now (not read yet, or stale). */
const pluginNotCurrent = (summary: DashboardSummary | undefined): boolean =>
  summary?.plugins?.some((plugin) => plugin.state !== "current") ?? false;

/**
 * The summary's re-read interval: while a listed plug-in is not current, every `PLUGIN_RETRY_MS` for the first
 * `PLUGIN_RETRY_READS` such reads in a row (`notCurrentReads`); otherwise every minute.
 */
export const summaryRefetchInterval = (summary: DashboardSummary | undefined, notCurrentReads = 0): number =>
  pluginNotCurrent(summary) && notCurrentReads <= PLUGIN_RETRY_READS ? PLUGIN_RETRY_MS : SUMMARY_REFETCH_MS;

/**
 * The user's dashboard summary; disabled while signed out. A latest refresh older than the shown one is kept. It is
 * read again every minute in visible tabs to pick up snapshot and plug-in changes. While a plug-in is not current,
 * the summary is read sooner so a returning reader sees its statements within seconds (`summaryRefetchInterval`).
 */
export function useDashboardSummary(scope: number | undefined) {
  const client = useQueryClient();
  const [visible, setVisible] = useState(() => document.visibilityState === "visible");
  useEffect(() => {
    const changed = () => setVisible(document.visibilityState === "visible");
    document.addEventListener("visibilitychange", changed);
    return () => document.removeEventListener("visibilitychange", changed);
  }, []);
  const notCurrentReads = useRef(0);
  return useQuery({
    queryKey: summaryKey(scope),
    queryFn:
      scope === undefined
        ? skipToken
        : async () => {
            const summary = await api.getDashboard(scope);
            notCurrentReads.current = pluginNotCurrent(summary) ? notCurrentReads.current + 1 : 0;
            const kept = client.getQueryData<DashboardSummary>(summaryKey(scope))?.latest_refresh;
            return summary.latest_refresh && isOlderStatus(summary.latest_refresh, kept)
              ? { ...summary, latest_refresh: kept! }
              : summary;
          },
    enabled: scope !== undefined && visible,
    refetchInterval: (query) => summaryRefetchInterval(query.state.data, notCurrentReads.current),
  });
}

/** Reads one more page of exclusions. An expired cursor refreshes the dashboard's first page. */
export function useExcludedPage(cursor: string | undefined) {
  const scope = useReviewSession().reader?.sessionScope;
  const client = useQueryClient();
  return useQuery({
    queryKey: ["dashboard-exclusions", scope, cursor],
    enabled: scope !== undefined && cursor !== undefined,
    queryFn:
      scope === undefined
        ? skipToken
        : async () => {
            try {
              const summary = await api.getDashboard(scope, cursor);
              return summary.snapshot?.exclusions ?? null;
            } catch (error) {
              if (error instanceof ApiError && error.code === "cursor_expired")
                await client.invalidateQueries({ queryKey: SUMMARY_KEY });
              throw error;
            }
          },
    retry: false,
  });
}

/**
 * The refresh holding the shown snapshot when a newer refresh exists; provides the scan's counts.
 */
export function useSnapshotRefresh(summary: DashboardSummary | undefined, scope: number | undefined) {
  const client = useQueryClient();
  const snapshot = summary?.snapshot;
  const id = snapshot && summary.latest_refresh?.id !== snapshot.refresh_id ? snapshot.refresh_id : null;
  return useQuery({
    queryKey: refreshKey(id, scope),
    queryFn: async () => {
      const status = await api.getDashboardRefresh(id!, api.requireSessionScope(scope));
      const kept = client.getQueryData<RefreshStatus>(refreshKey(id, scope));
      return isOlderStatus(status, kept) ? kept! : status;
    },
    enabled: id !== null && scope !== undefined,
  });
}

interface CachedItemPage {
  cursor: string | null;
  etag: string | null;
  body: ItemPage;
}

/** Every ranked item and the pages used to validate the next read. */
export interface LoadedItems {
  revision: string;
  items: WorkItem[];
  pages: CachedItemPage[];
}

/** Revalidates each page independently. An expired cursor restarts the read at the current revision. */
export async function loadAllItems(previous: LoadedItems | undefined, scope: number): Promise<LoadedItems> {
  for (let attempt = 0; ; attempt += 1) {
    try {
      const pages: CachedItemPage[] = [];
      let cursor: string | null = null;
      do {
        const prior = previous?.pages[pages.length];
        const cached: CachedItemPage | undefined = prior?.cursor === cursor && prior.etag ? prior : undefined;
        const response = await api.listDashboardItems(
          { limit: ITEM_PAGE_LIMIT, cursor: cursor ?? undefined },
          scope,
          cached?.etag,
        );
        const page: CachedItemPage | undefined = response.unchanged
          ? cached
          : { cursor, etag: response.etag, body: response.body };
        if (!page) throw new ApiError(304, "internal", "The server gave an unexpected answer. Retry later.");
        pages.push(page);
        cursor = page.body.next_cursor;
      } while (cursor !== null);
      if (previous && pages.every((page, i) => page === previous.pages[i])) return previous;
      return { revision: pages[0]!.body.revision, items: pages.flatMap((page) => page.body.items), pages };
    } catch (error) {
      if (error instanceof ApiError && error.code === "cursor_expired" && attempt < CURSOR_RESTARTS) continue;
      throw error;
    }
  }
}

/** The items of `revision` (none to read without a snapshot); the previous list stays shown while a new loads. */
export function useDashboardItems(
  revision: string | undefined,
  hasSnapshot: boolean,
  scope: number | undefined,
) {
  const client = useQueryClient();
  return useQuery({
    queryKey: itemsKey(scope, revision ?? null),
    queryFn:
      scope === undefined
        ? skipToken
        : ({ queryKey }) => loadAllItems(client.getQueryData<LoadedItems>(queryKey), scope),
    enabled: scope !== undefined && revision !== undefined && hasSnapshot,
    placeholderData: (previous, query) => (query?.queryKey[1] === scope ? previous : undefined),
    refetchInterval: (query) =>
      query.state.data?.items.some(({ judgement }) => judgementRunning(judgement?.state))
        ? 5_000
        : SUMMARY_REFETCH_MS,
  });
}

/** Changes of a refresh that can change the stored snapshot or its ranking, so the summary's revision. */
const revisionMayChange = (before: RefreshStatus, after: RefreshStatus) =>
  before.state !== after.state ||
  before.scanned_at !== after.scanned_at ||
  before.ranking?.state !== after.ranking?.state ||
  before.ranking?.judged !== after.ranking?.judged;

/**
 * Applies a refresh status from the stream or a mutation to the cached summary and refresh unless it is older than
 * the cached one; the summary is read again when the change can move its revision (progress alone does not).
 */
export function applyRefreshStatus(
  client: QueryClient,
  scope: number | undefined,
  status: RefreshStatus,
): void {
  let reread = false;
  client.setQueryData<DashboardSummary>(summaryKey(scope), (summary) => {
    if (!summary || summary.latest_refresh?.id !== status.id) return summary;
    if (isOlderStatus(status, summary.latest_refresh)) return summary;
    reread = revisionMayChange(summary.latest_refresh, status);
    return { ...summary, latest_refresh: status };
  });
  const cached = client.getQueryData<RefreshStatus>(refreshKey(status.id, scope));
  if (cached && !isOlderStatus(status, cached)) {
    reread ||= revisionMayChange(cached, status);
    client.setQueryData(refreshKey(status.id, scope), status);
  }
  if (reread) void client.invalidateQueries({ queryKey: SUMMARY_KEY });
}

/**
 * Follows `refresh` over SSE while it is live: every `refresh` event updates the cache. The browser retries dropped
 * connections itself; when it gives up, or no event arrived for `REFRESH_SILENCE_MS`, the summary is read again
 * and a new stream opens after `REFRESH_RECONNECT_MS`. The stream closes when the refresh ends.
 */
export function useRefreshEvents(refresh: RefreshStatus | null | undefined, scope: number | undefined): void {
  const client = useQueryClient();
  const id = refresh && isLive(refresh) ? refresh.id : null;
  useEffect(() => {
    if (id === null || scope === undefined) return;
    let active = true;
    let close = () => {};
    let timer: ReturnType<typeof setTimeout> | undefined;
    let watchdog: ReturnType<typeof setTimeout> | undefined;
    const resync = () => {
      close();
      void Promise.all([
        client.invalidateQueries({ queryKey: SUMMARY_KEY }),
        client.invalidateQueries({ queryKey: refreshKey(id, scope) }),
      ]).finally(() => {
        if (active) timer = setTimeout(connect, REFRESH_RECONNECT_MS);
      });
    };
    const watch = () => {
      clearTimeout(watchdog);
      watchdog = setTimeout(resync, REFRESH_SILENCE_MS);
    };
    function connect() {
      if (!active || scope === undefined || scope !== api.currentSessionScope()) return;
      watch();
      close = api.subscribeDashboardRefresh(id!, scope, {
        onEvent: (event) => {
          watch();
          if (event.event === "refresh" && event.status.id === id)
            applyRefreshStatus(client, scope, event.status);
        },
        onError: (closed) => {
          if (closed) {
            clearTimeout(watchdog);
            resync();
          }
        },
      });
    }
    connect();
    return () => {
      active = false;
      clearTimeout(timer);
      clearTimeout(watchdog);
      close();
    };
  }, [client, id, scope]);
}

/** Starts a refresh (R2); the summary is read again whatever the answer (409 `refresh_running` shows the scan). */
export function useStartRefresh() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: ({ rejudgeOutdated, scope }: { rejudgeOutdated: boolean; scope: number | undefined }) =>
      api.startDashboardRefresh(
        api.requireSessionScope(scope),
        rejudgeOutdated ? { rejudge_outdated: true } : undefined,
      ),
    onSuccess: (status, { scope }) =>
      client.setQueryData<DashboardSummary>(summaryKey(scope), (s) => s && { ...s, latest_refresh: status }),
    onSettled: (_, _error, { scope }) => client.invalidateQueries({ queryKey: summaryKey(scope) }),
  });
}

/** Cancels a refresh (R3): a scan stops, a ranking ends; 409 `conflict` means it had ended already. */
export function useCancelRefresh() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: ({ id, scope }: { id: RefreshId; scope: number | undefined }) =>
      api.cancelDashboardRefresh(id, api.requireSessionScope(scope)),
    onSuccess: (status, { scope }) => applyRefreshStatus(client, scope, status),
    onSettled: (_, _error, { scope }) => client.invalidateQueries({ queryKey: summaryKey(scope) }),
  });
}

/** Retry ranking the current snapshot via R4. */
export function useRetryRanking() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: ({ id, scope }: { id: RefreshId; scope: number | undefined }) =>
      api.rankDashboardRefresh(id, api.requireSessionScope(scope)),
    onSuccess: (status, { scope }) => {
      applyRefreshStatus(client, scope, status);
      client.setQueryData<RefreshStatus>(refreshKey(status.id, scope), (kept) => kept ?? status);
    },
    onSettled: (_, error, { id, scope }) =>
      Promise.all([
        client.invalidateQueries({ queryKey: summaryKey(scope) }),
        error && client.invalidateQueries({ queryKey: refreshKey(id, scope) }),
      ]),
  });
}

type ScopedItem = { key: string; scope: number | undefined };

/** Requests a fresh LLM judgement; subsequent item pages carry the state and new judgement. */
export function useRejudgeItem(scope: number | undefined) {
  const mutationKey = ["rejudge-item", scope];
  const client = useQueryClient();
  const [error, setError] = useState<Error | null>(null);
  const pendingKeys = usePendingKeys(mutationKey);
  const mutation = useMutation({
    mutationKey,
    mutationFn: ({ key, localize, scope }: ScopedItem & { localize: boolean }) =>
      api.rejudgeDashboardItem(key, localize, api.requireSessionScope(scope)),
    onError: setError,
    onSuccess: () => {
      setError(null);
      return Promise.all([
        client.invalidateQueries({ queryKey: summaryKey(scope) }),
        client.invalidateQueries({ queryKey: ["dashboard-items", scope] }),
      ]);
    },
  });
  return { ...mutation, pendingKeys, error, dismissError: () => setError(null) };
}

/** The browser's IANA time zone, or null when it does not tell. */
export function browserTimeZone(): string | null {
  try {
    return Intl.DateTimeFormat().resolvedOptions().timeZone || null;
  } catch {
    return null;
  }
}

/** Session and zone pairs attempted during this page load. */
const sentZones = new Set<string>();
/** Failed saves, retained across dashboard remounts for the same reader and zone. */
const failedZones = new Set<string>();

/** Forgets the zones sent (tests). */
export function resetSentTimeZones(): void {
  sentZones.clear();
  failedZones.clear();
}

/**
 * Sends the browser's time zone once while the summary has none (R6b, plan §A.5); then reads the summary again.
 * `failed`: the browser gives no zone, or the server refused (422) or could not be reached.
 */
export function useSaveBrowserTimeZone(
  summary: DashboardSummary | undefined,
  scope: number | undefined,
): { failed: boolean } {
  const client = useQueryClient();
  const zone = browserTimeZone();
  const [failure, setFailure] = useState<string>();
  const key = `${scope}:${zone}`;
  const missing = summary !== undefined && summary.schedule.time_zone === null;
  useEffect(() => {
    if (!missing || scope === undefined || zone === null || sentZones.has(key)) return;
    sentZones.add(key);
    api.setDashboardTimeZone({ time_zone: zone }, scope).then(
      () => client.invalidateQueries({ queryKey: summaryKey(scope) }),
      () => {
        failedZones.add(key);
        setFailure(key);
      },
    );
  }, [client, key, missing, scope, zone]);
  return { failed: zone === null || failure === key || failedZones.has(key) };
}

/**
 * The user's Slack names (Settings › GitHub sync) for Copy for Slack (K19). A cache entry of its own: the Settings form
 * starts from its own read, never from this one.
 */
export const useSlackNames = (enabled: boolean) => {
  const scope = useReviewSession().reader?.sessionScope;
  return useQuery({
    queryKey: ["dashboard-slack-names", scope],
    queryFn: scope === undefined ? skipToken : () => api.getDashboardSettings(scope),
    select: (view) => view.settings.slack_names,
    enabled,
  });
};

/** Hide persists server-side; invalidation also refreshes the navigation count. */
export function useHideMention(scope: number | undefined) {
  const mutationKey = ["hide-mention", scope];
  const client = useQueryClient();
  const [error, setError] = useState<Error | null>(null);
  const pendingIds = useMutationState({
    filters: { mutationKey, status: "pending" },
    select: (m) => (m.state.variables as { id: string }).id,
  });
  const mutation = useMutation({
    mutationKey,
    mutationFn: async ({ id, scope }: { id: string; scope: number | undefined }) => {
      try {
        await api.hideDashboardMention(id, api.requireSessionScope(scope));
      } catch (error) {
        if (!(error instanceof ApiError && error.status === 404)) throw error;
      }
    },
    onError: setError,
    onSuccess: () => {
      setError(null);
      return client.invalidateQueries({ queryKey: summaryKey(scope) });
    },
  });
  return { ...mutation, pendingIds, error, isError: error !== null, dismissError: () => setError(null) };
}

/** Pending item keys for one action and reader, including requests started before a remount. */
function usePendingKeys(mutationKey: readonly unknown[]): string[] {
  return useMutationState({
    filters: { mutationKey, status: "pending" },
    select: (m) => (m.state.variables as { key: string }).key,
  });
}

/** Update Watch from a dashboard row, then read its comment counts and saved Watch state. */
export function useWatchItem(scope: number | undefined) {
  const mutationKey = ["watch-item", scope];
  const client = useQueryClient();
  const [failure, setFailure] = useState<{ key: string; error: Error; watching: boolean } | null>(null);
  const pendingKeys = usePendingKeys(mutationKey);
  const mutation = useMutation({
    mutationKey,
    mutationFn: async ({ pr, watching, scope }: ScopedItem & { pr: PrRef; watching: boolean }) => {
      const session = api.requireSessionScope(scope);
      if (watching) await api.watchPr(pr, session);
      else await api.unwatchPr(pr, session);
    },
    onError: (error, { key, watching }) => setFailure({ key, error, watching }),
    onSuccess: (_, { key }) => {
      setFailure((current) => (current?.key === key ? null : current));
      return Promise.all([
        client.invalidateQueries({ queryKey: ["dashboard-items", scope] }),
        client.invalidateQueries({ queryKey: ["watches", scope] }),
        client.invalidateQueries({ queryKey: ["pr-history", scope] }),
      ]);
    },
  });
  return { ...mutation, pendingKeys, failure, dismissError: () => setFailure(null) };
}

/** Changes the reader's P0 alarm preference and reloads the affected ordering and counts. */
export function useP0Suppression(scope: number | undefined) {
  const mutationKey = ["p0-suppression", scope];
  const client = useQueryClient();
  const [failures, setFailures] = useState<{ key: string; error: Error; scope: number | undefined }[]>([]);
  const dismissError = (key: string) =>
    setFailures((rows) => rows.filter((row) => row.key !== key || row.scope !== scope));
  const pendingKeys = usePendingKeys(mutationKey);
  const mutation = useMutation({
    mutationKey,
    mutationFn: async ({
      key,
      target,
      suppressed,
      scope,
    }: ScopedItem & { target: string; suppressed: boolean }) => {
      try {
        await api.setP0Suppressed(key, target, suppressed, api.requireSessionScope(scope));
        dismissError(key);
      } catch (error) {
        const failure = { key, scope, error: error instanceof Error ? error : new Error(String(error)) };
        setFailures((rows) => [...rows.filter((row) => row.key !== key || row.scope !== scope), failure]);
        throw error;
      }
    },
    onSettled: () =>
      Promise.all([
        client.invalidateQueries({ queryKey: summaryKey(scope) }),
        client.invalidateQueries({ queryKey: ["dashboard-items", scope] }),
      ]),
  });
  return { ...mutation, pendingKeys, failures: failures.filter((row) => row.scope === scope), dismissError };
}

/** Snooze of a ranked item (R12, owner SN1): persists server-side; the summary is read again. */
export function useSnoozeItem(scope: number | undefined) {
  const mutationKey = ["snooze-item", scope];
  const client = useQueryClient();
  const [error, setError] = useState<Error | null>(null);
  const pendingKeys = usePendingKeys(mutationKey);
  const mutation = useMutation({
    mutationKey,
    mutationFn: ({ key, days, scope }: ScopedItem & { days: number }) =>
      api.snoozeDashboardItem(key, days, api.requireSessionScope(scope)),
    onError: setError,
    onSuccess: () => {
      setError(null);
      return client.invalidateQueries({ queryKey: summaryKey(scope) });
    },
  });
  return { ...mutation, pendingKeys, error, isError: error !== null, dismissError: () => setError(null) };
}

/** "Wake now" of a snoozed item (R13): ends the snooze; the summary is read again. */
export function useWakeItem(scope: number | undefined) {
  const mutationKey = ["wake-item", scope];
  const client = useQueryClient();
  const [error, setError] = useState<Error | null>(null);
  const pendingKeys = usePendingKeys(mutationKey);
  const mutation = useMutation({
    mutationKey,
    mutationFn: ({ key, scope }: ScopedItem) => api.wakeDashboardItem(key, api.requireSessionScope(scope)),
    onError: setError,
    onSuccess: () => {
      setError(null);
      return client.invalidateQueries({ queryKey: summaryKey(scope) });
    },
  });
  return { ...mutation, pendingKeys, error, isError: error !== null, dismissError: () => setError(null) };
}
