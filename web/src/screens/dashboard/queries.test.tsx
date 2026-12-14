import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, renderHook, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";
import type { ReactNode } from "react";
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import { api } from "../../api/client";
import { FakeEventSource } from "../../__tests__/fake-event-source";
import type { DashboardSummary, ItemPage, RefreshStatus, WorkItem } from "../../api/generated/types";
import { handlers } from "../../mocks/handlers";
import { resetDashboard, setDashboardScenario } from "../../mocks/handlers/dashboard";
import { resetDashboardSettings } from "../../mocks/handlers/dashboard-settings";
import itemsJson from "../../../../fixtures/dashboard/api/items.json";
import scanningJson from "../../../../fixtures/dashboard/api/refresh-scanning.json";
import summaryJson from "../../../../fixtures/dashboard/api/summary.json";
import {
  applyRefreshStatus,
  REFRESH_RECONNECT_MS,
  REFRESH_SILENCE_MS,
  SUMMARY_KEY,
  summaryKey,
  refreshKey,
  loadAllItems,
  PLUGIN_RETRY_MS,
  PLUGIN_RETRY_READS,
  SUMMARY_REFETCH_MS,
  summaryRefetchInterval,
  resetSentTimeZones,
  useDashboardSummary,
  useRefreshEvents,
  useSaveBrowserTimeZone,
  useStartRefresh,
  useHideMention,
  useP0Suppression,
} from "./queries";

const ITEMS = (itemsJson as unknown as ItemPage).items;
const SCANNING = scanningJson as unknown as RefreshStatus;
const SUMMARY_FIXTURE = summaryJson as unknown as DashboardSummary;
const server = setupServer(...handlers);
beforeAll(() => server.listen({ onUnhandledFrame: "error" }));
let scope: number;
beforeEach(async () => {
  scope = (await api.getBrowserSession()).sessionScope;
  FakeEventSource.reset();
  vi.stubGlobal("EventSource", FakeEventSource);
});
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  server.resetHandlers();
  setDashboardScenario("normal");
  resetDashboard();
  resetDashboardSettings();
  resetSentTimeZones();
});
afterAll(() => server.close());

function wrapper() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  return {
    client,
    wrapper: ({ children }: { children: ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    ),
  };
}

const page = (items: WorkItem[], revision: string, next: string | null): ItemPage => ({
  mentions: [],
  mention_coverage: { unchecked_items: 0, unchecked_logins: [], timed_out_logins: [] },
  revision,
  items,
  next_cursor: next,
});

describe("loadAllItems (R1b: cursor paging, ETag)", () => {
  it("follows next_cursor to the last page", async () => {
    const queries: string[] = [];
    server.use(
      http.get("/api/v1/dashboard/items", ({ request }) => {
        const url = new URL(request.url);
        queries.push(url.search);
        return url.searchParams.get("cursor") === "r1:2"
          ? HttpResponse.json(page(ITEMS.slice(2, 3), "r1", null))
          : HttpResponse.json(page(ITEMS.slice(0, 2), "r1", "r1:2"), { headers: { ETag: 'W/"a"' } });
      }),
    );
    const loaded = await loadAllItems(undefined, scope);
    expect(loaded).toMatchObject({ revision: "r1", items: ITEMS.slice(0, 3) });
    expect(loaded.pages[0]?.etag).toBe('W/"a"');
    expect(queries).toEqual(["?limit=500", "?limit=500&cursor=r1%3A2"]);
  });

  it("removes catalogue points and release text from row 501 when only the last page changes", async () => {
    const rows = Array.from({ length: 501 }, (_, i) => ({
      ...ITEMS[0]!,
      id: `PLAT-${i + 1}`,
      key: `acme~platform~issue~${i + 1}`,
      number: i + 1,
    }));
    const last = rows[500]!;
    const release = "highest stable release 3.2.1";
    let admitted = true;
    server.use(
      http.get("/api/v1/dashboard/items", ({ request }) => {
        const first = !new URL(request.url).searchParams.has("cursor");
        const tag = first ? '"first"' : admitted ? '"admitted"' : '"expired"';
        if (request.headers.get("If-None-Match") === tag) return new HttpResponse(null, { status: 304 });
        const score: WorkItem["score"] = {
          ...last.score,
          tier: "p3",
          state: "unjudged",
          total_tenths: admitted ? 200 : 0,
          parts: [
            {
              component: "milestone_bonus",
              source: admitted ? "computed" : "llm",
              status: admitted ? "computed" : "pending",
              points_tenths: admitted ? 200 : null,
              basis: admitted ? release : "milestone mapping unknown",
            },
          ],
        };
        return HttpResponse.json(
          page(first ? rows.slice(0, 500) : [{ ...last, score }], "r1", first ? "last" : null),
          { headers: { ETag: tag } },
        );
      }),
    );
    const before = await loadAllItems(undefined, scope);
    expect(before.items[500]?.score.parts[0]?.basis).toBe(release);
    admitted = false;
    const after = await loadAllItems(before, scope);
    expect(after.items.map((row) => row.key)).toEqual(rows.map((row) => row.key));
    expect(after.items[500]?.score).toMatchObject({
      total_tenths: 0,
      parts: [{ points_tenths: null, status: "pending", basis: "milestone mapping unknown" }],
    });
    expect(await loadAllItems(after, scope)).toBe(after);
  });

  it("starts again from the first page when the revision changed under the cursor", async () => {
    let calls = 0;
    server.use(
      http.get("/api/v1/dashboard/items", ({ request }) => {
        calls += 1;
        const cursor = new URL(request.url).searchParams.get("cursor");
        if (cursor === "r1:1") {
          return HttpResponse.json({ code: "cursor_expired", message: "The list changed." }, { status: 409 });
        }
        return calls === 1
          ? HttpResponse.json(page(ITEMS.slice(0, 1), "r1", "r1:1"))
          : HttpResponse.json(page(ITEMS.slice(0, 4), "r2", null));
      }),
    );
    expect(await loadAllItems(undefined, scope)).toMatchObject({ revision: "r2", items: ITEMS.slice(0, 4) });
  });

  it("keeps the previous list on 304 for its ETag (the mock's weak ETag)", async () => {
    const first = await loadAllItems(undefined, scope);
    expect(first.items).toHaveLength(ITEMS.length);
    expect(first.pages[0]?.etag).toMatch(/^W\//);
    let status = 0;
    server.events.on("response:mocked", ({ response }) => {
      status = response.status;
    });
    expect(await loadAllItems(first, scope)).toBe(first);
    expect(status).toBe(304);
    server.events.removeAllListeners();
  });
});

describe("useRefreshEvents (R5)", () => {
  const summaryWith = (latest: RefreshStatus | null): DashboardSummary =>
    ({ revision: "r", latest_refresh: latest, snapshot: null }) as DashboardSummary;

  it("opens the live refresh's stream, applies its events and closes when it ends", async () => {
    const { client, wrapper: w } = wrapper();
    client.setQueryData(summaryKey(scope), summaryWith(SCANNING));
    const invalidate = vi.spyOn(client, "invalidateQueries");
    const { rerender } = renderHook(({ refresh }) => useRefreshEvents(refresh, scope), {
      wrapper: w,
      initialProps: { refresh: SCANNING as RefreshStatus | null },
    });
    const source = FakeEventSource.latest();
    expect(source.url).toBe(`/api/v1/dashboard/refreshes/${SCANNING.id}/events?reader=fixture-stream`);

    const progress = { ...SCANNING, percent: 60 };
    act(() =>
      source.emit({ event: "refresh", data: JSON.stringify({ event: "refresh", status: progress }) }),
    );
    expect(client.getQueryData<DashboardSummary>(summaryKey(scope))?.latest_refresh?.percent).toBe(60);
    // Progress alone keeps the revision: no re-read.
    expect(invalidate).not.toHaveBeenCalled();

    const other = { ...progress, id: "other", percent: 99 };
    act(() => source.emit({ event: "refresh", data: JSON.stringify({ event: "refresh", status: other }) }));
    expect(client.getQueryData<DashboardSummary>(summaryKey(scope))?.latest_refresh?.percent).toBe(60);

    const ranking = { ...progress, state: "ranking" as const, scanned_at: "2026-11-18T09:24:00Z" };
    act(() => source.emit({ event: "refresh", data: JSON.stringify({ event: "refresh", status: ranking }) }));
    expect(invalidate).toHaveBeenCalledWith({ queryKey: SUMMARY_KEY });

    rerender({ refresh: { ...ranking, state: "finished" } });
    expect(source.readyState).toBe(FakeEventSource.CLOSED);
    expect(FakeEventSource.instances).toHaveLength(1);
  });

  it("opens nothing for an ended refresh", () => {
    renderHook(() => useRefreshEvents({ ...SCANNING, state: "failed" }, scope), {
      wrapper: wrapper().wrapper,
    });
    expect(FakeEventSource.instances).toHaveLength(0);
  });

  it("re-reads the summary and reopens the stream after the browser gave up", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const { client, wrapper: w } = wrapper();
    const invalidate = vi.spyOn(client, "invalidateQueries");
    renderHook(() => useRefreshEvents(SCANNING, scope), { wrapper: w });
    act(() => FakeEventSource.latest().fail());
    expect(invalidate).toHaveBeenCalledWith({ queryKey: SUMMARY_KEY });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(REFRESH_RECONNECT_MS);
    });
    expect(FakeEventSource.instances).toHaveLength(2);
  });
});

describe("useRefreshEvents silence watchdog", () => {
  it("reopens a stream that stays silent for REFRESH_SILENCE_MS; any event restarts the wait", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const { client, wrapper: w } = wrapper();
    const invalidate = vi.spyOn(client, "invalidateQueries");
    renderHook(() => useRefreshEvents(SCANNING, scope), { wrapper: w });
    const first = FakeEventSource.latest();

    // A heartbeat before the deadline keeps the stream.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(REFRESH_SILENCE_MS - 1000);
    });
    act(() =>
      first.emit({
        event: "heartbeat",
        data: JSON.stringify({ event: "heartbeat", at: "2026-11-18T09:27:00Z" }),
      }),
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(REFRESH_SILENCE_MS - 1000);
    });
    expect(invalidate).not.toHaveBeenCalled();
    expect(first.readyState).not.toBe(FakeEventSource.CLOSED);

    // Silence for the whole window: close, re-read summary and refresh, reopen after the delay.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1000);
    });
    expect(first.readyState).toBe(FakeEventSource.CLOSED);
    expect(invalidate).toHaveBeenCalledWith({ queryKey: SUMMARY_KEY });
    expect(invalidate).toHaveBeenCalledWith({ queryKey: refreshKey(SCANNING.id, scope) });
    expect(FakeEventSource.instances).toHaveLength(1);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(REFRESH_RECONNECT_MS);
    });
    expect(FakeEventSource.instances).toHaveLength(2);
    expect(FakeEventSource.latest().url).toBe(first.url);
  });
});

describe("useStartRefresh (R2)", () => {
  it("shows the started scan at once", async () => {
    const { client, wrapper: w } = wrapper();
    const { result } = renderHook(() => ({ summary: useDashboardSummary(scope), start: useStartRefresh() }), {
      wrapper: w,
    });
    await waitFor(() => expect(result.current.summary.data).toBeDefined());
    act(() => result.current.start.mutate({ rejudgeOutdated: false, scope }));
    await waitFor(() => expect(result.current.start.isSuccess).toBe(true));
    expect(client.getQueryData<DashboardSummary>(summaryKey(scope))?.latest_refresh?.state).toBe("scanning");
  });

  it("409 refresh_running: the error is kept and the summary shows the running scan", async () => {
    setDashboardScenario("refreshing");
    const { client, wrapper: w } = wrapper();
    client.setQueryData(summaryKey(scope), {
      revision: "old",
      latest_refresh: null,
    } as unknown as DashboardSummary);
    const { result } = renderHook(() => ({ summary: useDashboardSummary(scope), start: useStartRefresh() }), {
      wrapper: w,
    });
    act(() => result.current.start.mutate({ rejudgeOutdated: false, scope }));
    await waitFor(() => expect(result.current.start.isError).toBe(true));
    expect(result.current.start.error).toMatchObject({ status: 409, code: "refresh_running" });
    await waitFor(() => expect(result.current.summary.data?.latest_refresh?.state).toBe("scanning"));
  });
});

describe("summaryRefetchInterval (ADR-022)", () => {
  const summary = { revision: "r", latest_refresh: null } as unknown as DashboardSummary;
  const plugin = {
    plugin: "pr-hygiene",
    source: "PR Hygiene",
    url: "https://pr-hygiene.example.test/",
    state: "current" as const,
    as_of: "2026-11-18T10:00:00Z",
  };
  it("reads the summary again every minute, with or without a dashboard plug-in (My work stays open)", () => {
    expect(summaryRefetchInterval(undefined)).toBe(SUMMARY_REFETCH_MS);
    expect(summaryRefetchInterval(summary)).toBe(SUMMARY_REFETCH_MS);
    expect(summaryRefetchInterval({ ...summary, plugins: [] })).toBe(SUMMARY_REFETCH_MS);
    expect(summaryRefetchInterval({ ...summary, plugins: [plugin] })).toBe(SUMMARY_REFETCH_MS);
    expect(SUMMARY_REFETCH_MS).toBe(60_000);
  });

  it("reads it within seconds while a plug-in is not current, for a bounded number of reads", () => {
    for (const state of ["waiting", "stale"] as const) {
      const off = { ...summary, plugins: [{ ...plugin, state }] };
      expect(summaryRefetchInterval(off, 1)).toBe(PLUGIN_RETRY_MS);
      expect(summaryRefetchInterval(off, PLUGIN_RETRY_READS)).toBe(PLUGIN_RETRY_MS);
      expect(summaryRefetchInterval(off, PLUGIN_RETRY_READS + 1)).toBe(SUMMARY_REFETCH_MS);
    }
    expect(PLUGIN_RETRY_MS).toBe(5_000);
  });

  it("a returning reader's summary is read again within seconds until the plug-in is current", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    let reads = 0;
    server.use(
      http.get("/api/v1/dashboard", () => {
        reads += 1;
        const state = reads < 3 ? "stale" : "current";
        return HttpResponse.json({
          ...SUMMARY_FIXTURE,
          revision: String(reads),
          plugins: [{ ...plugin, state }],
        });
      }),
    );
    const { result } = renderHook(() => useDashboardSummary(scope), { wrapper: wrapper().wrapper });
    const waitForSummary = (revision: number) =>
      waitFor(() => expect(result.current.data?.revision).toBe(String(revision)));
    await waitForSummary(1);
    for (const revision of [2, 3]) {
      await act(() => vi.advanceTimersByTimeAsync(PLUGIN_RETRY_MS));
      await waitForSummary(revision);
    }
    await act(() => vi.advanceTimersByTimeAsync(PLUGIN_RETRY_MS * 3));
    expect(reads).toBe(3);
    await act(() => vi.advanceTimersByTimeAsync(SUMMARY_REFETCH_MS - PLUGIN_RETRY_MS * 3));
    await waitForSummary(4);
  });
});

describe("useSaveBrowserTimeZone (R6b)", () => {
  it("sends the browser's zone once while none is stored, then reads the summary again", async () => {
    setDashboardScenario("no-time-zone");
    const zone = Intl.DateTimeFormat().resolvedOptions().timeZone;
    const sent: unknown[] = [];
    server.events.on("request:start", async ({ request }) => {
      if (request.method === "PUT" && request.url.endsWith("/settings/dashboard/time-zone")) {
        sent.push(await request.clone().json());
      }
    });
    const useHook = () => {
      const summary = useDashboardSummary(scope);
      useSaveBrowserTimeZone(summary.data, scope);
      return summary;
    };
    const first = renderHook(useHook, { wrapper: wrapper().wrapper });
    await waitFor(() => expect(first.result.current.data?.schedule.time_zone).toBe(zone));
    expect(sent).toEqual([{ time_zone: zone }]);

    // Another visit in the same page load with the zone still missing sends nothing again.
    resetDashboard();
    const second = renderHook(useHook, { wrapper: wrapper().wrapper });
    await waitFor(() => expect(second.result.current.data?.schedule.time_zone).toBeNull());
    expect(sent).toHaveLength(1);
    server.events.removeAllListeners();
  });

  it("keeps an automatic zone save and its failure with the initiating reader", async () => {
    let login = "alice";
    const seen: (string | null)[] = [];
    const saved: string[] = [];
    server.use(
      http.get("/api/v1/me", () => HttpResponse.json({ user: { login }, csrf_token: login })),
      http.put("/api/v1/settings/dashboard/time-zone", ({ request }) => {
        const token = request.headers.get("X-CSRF-Token");
        seen.push(token);
        if (token !== login)
          return HttpResponse.json({ code: "csrf_rejected", message: "Reload." }, { status: 403 });
        saved.push(login);
        return new HttpResponse(null, { status: 204 });
      }),
    );
    const alice = (await api.getBrowserSession()).sessionScope;
    const summary = { ...SUMMARY_FIXTURE, schedule: { ...SUMMARY_FIXTURE.schedule, time_zone: null } };
    login = "bob";
    const hook = renderHook(({ reader }) => useSaveBrowserTimeZone(summary, reader), {
      wrapper: wrapper().wrapper,
      initialProps: { reader: alice },
    });
    await waitFor(() => expect(saved.length || hook.result.current.failed).toBeTruthy());
    expect(saved).toEqual([]);
    expect(seen).toEqual(["alice"]);
    hook.rerender({ reader: (await api.getBrowserSession()).sessionScope });
    expect(hook.result.current.failed).toBe(false);
    await waitFor(() => expect(saved).toEqual(["bob"]));
    expect(seen).toEqual(["alice", "bob"]);
  });

  it("reports a refused zone (422), so the note can point to Settings", async () => {
    setDashboardScenario("no-time-zone-refused");
    const { result } = renderHook(
      () => {
        const summary = useDashboardSummary(scope);
        return useSaveBrowserTimeZone(summary.data, scope);
      },
      { wrapper: wrapper().wrapper },
    );
    expect(result.current).toEqual({ failed: false });
    await waitFor(() => expect(result.current).toEqual({ failed: true }));
    // A later visit in the same page load knows it failed without sending again.
    const again = renderHook(
      () => {
        const summary = useDashboardSummary(scope);
        const savedZone = useSaveBrowserTimeZone(summary.data, scope);
        return { summary: summary.data, savedZone };
      },
      { wrapper: wrapper().wrapper },
    );
    expect(again.result.current.savedZone).toEqual({ failed: true });
    await waitFor(() => expect(again.result.current.summary?.schedule.time_zone).toBeNull());
  });

  it("sends nothing when a zone is stored", async () => {
    let puts = 0;
    server.events.on("request:start", ({ request }) => {
      if (request.method === "PUT") puts += 1;
    });
    const { result } = renderHook(
      () => {
        const summary = useDashboardSummary(scope);
        useSaveBrowserTimeZone(summary.data, scope);
        return summary;
      },
      { wrapper: wrapper().wrapper },
    );
    await waitFor(() => expect(result.current.data?.schedule.time_zone).toBe("Europe/Warsaw"));
    expect(puts).toBe(0);
    server.events.removeAllListeners();
  });
});

describe("refresh statuses are applied in order (never an older one over a newer)", () => {
  const summaryWith = (latest: RefreshStatus | null): DashboardSummary =>
    ({ revision: "r", latest_refresh: latest, snapshot: null }) as DashboardSummary;
  const RANKING_0: RefreshStatus = {
    ...SCANNING,
    state: "ranking",
    percent: 100,
    scanned_at: "2026-11-18T09:24:00Z",
    ranking: { state: "running", judged: 0, total: 18, resumes_at: null, message: null },
  };
  const FAILED_RANKING: RefreshStatus = {
    ...RANKING_0,
    state: "finished",
    ranking: { ...RANKING_0.ranking!, state: "failed", judged: 7, message: "The LLM stopped answering" },
  };
  const latest = (client: QueryClient) =>
    client.getQueryData<DashboardSummary>(summaryKey(scope))?.latest_refresh;

  /** Holds the response until the test applies the stream event. */
  function heldSummary(body: DashboardSummary) {
    let release!: () => void;
    const ready = new Promise<void>((resolve) => {
      release = resolve;
    });
    onTestFinished(release);
    const requested = vi.fn();
    server.use(
      http.get("/api/v1/dashboard", async () => {
        requested();
        await ready;
        return HttpResponse.json(body);
      }),
    );
    return { requested, release };
  }

  it("a summary read before a stream event lands after it: the event's status stays", async () => {
    const { client, wrapper: w } = wrapper();
    const scanning = summaryWith({ ...SCANNING, percent: 40 });
    client.setQueryData(summaryKey(scope), scanning);
    const held = heldSummary({ ...scanning, revision: "r2" });
    renderHook(() => useDashboardSummary(scope), { wrapper: w });
    await waitFor(() => expect(held.requested).toHaveBeenCalledOnce());
    act(() => applyRefreshStatus(client, scope, { ...SCANNING, percent: 60 }));
    held.release();
    await waitFor(() =>
      expect(client.getQueryData(summaryKey(scope))).toMatchObject({
        revision: "r2",
        latest_refresh: { percent: 60 },
      }),
    );
  });

  it("the server still answering scanning after the first ranking event does not undo the ranking", async () => {
    const { client, wrapper: w } = wrapper();
    server.use(http.get("/api/v1/dashboard", () => HttpResponse.json(summaryWith(SCANNING))));
    renderHook(() => useDashboardSummary(scope), { wrapper: w });
    await waitFor(() => expect(latest(client)?.state).toBe("scanning"));
    // The event moves to ranking and re-reads the summary; that answer still has the scan.
    const held = heldSummary({ ...summaryWith({ ...SCANNING, percent: 100 }), revision: "r2" });
    act(() => applyRefreshStatus(client, scope, RANKING_0));
    expect(latest(client)?.ranking?.judged).toBe(0);
    await waitFor(() => expect(held.requested).toHaveBeenCalledOnce());
    held.release();
    await waitFor(() => expect(client.getQueryData(summaryKey(scope))).toMatchObject({ revision: "r2" }));
    expect(latest(client)?.state).toBe("ranking");
    expect(latest(client)?.ranking?.judged).toBe(0);
    // A later event and a later answer move on.
    act(() =>
      applyRefreshStatus(client, scope, { ...RANKING_0, ranking: { ...RANKING_0.ranking!, judged: 3 } }),
    );
    expect(latest(client)?.ranking?.judged).toBe(3);
  });

  it("an older stream status after a newer one is ignored", () => {
    const { client } = wrapper();
    client.setQueryData(summaryKey(scope), summaryWith(RANKING_0));
    applyRefreshStatus(client, scope, { ...SCANNING, percent: 90 });
    expect(latest(client)?.state).toBe("ranking");
  });

  it("Rank again restarts an ended ranking of the same refresh", () => {
    const { client } = wrapper();
    client.setQueryData(summaryKey(scope), summaryWith(FAILED_RANKING));
    applyRefreshStatus(client, scope, RANKING_0);
    expect(latest(client)?.state).toBe("ranking");
    expect(latest(client)?.ranking?.judged).toBe(0);
  });

  it("a ranking restarted elsewhere (another tab) is taken from the summary", async () => {
    const { client, wrapper: w } = wrapper();
    client.setQueryData(summaryKey(scope), summaryWith(FAILED_RANKING));
    server.use(http.get("/api/v1/dashboard", () => HttpResponse.json(summaryWith(RANKING_0))));
    renderHook(() => useDashboardSummary(scope), { wrapper: w });
    await waitFor(() => expect(latest(client)?.state).toBe("ranking"));
  });
});

it("treats an already gone mention as a successful hide and refreshes the summary", async () => {
  const { client, wrapper: w } = wrapper();
  const invalidate = vi.spyOn(client, "invalidateQueries");
  server.use(
    http.post("/api/v1/dashboard/mentions/:id/hide", () =>
      HttpResponse.json({ code: "not_found", message: "Gone" }, { status: 404 }),
    ),
  );
  const hook = renderHook(() => useHideMention(scope), { wrapper: w });
  act(() => hook.result.current.mutate({ id: "gone", scope }));
  await waitFor(() => expect(hook.result.current.isSuccess).toBe(true));
  expect(hook.result.current.error).toBeNull();
  expect(invalidate).toHaveBeenCalledWith({ queryKey: summaryKey(scope) });
});

it("keeps real hide failures and clears them after another hide succeeds", async () => {
  const { wrapper: w } = wrapper();
  server.use(
    http.post("/api/v1/dashboard/mentions/:id/hide", () =>
      HttpResponse.json({ code: "internal_error", message: "Failed" }, { status: 500 }),
    ),
  );
  const hook = renderHook(() => useHideMention(scope), { wrapper: w });
  act(() => hook.result.current.mutate({ id: "one", scope }));
  await waitFor(() => expect(hook.result.current.error).not.toBeNull());
  server.use(http.post("/api/v1/dashboard/mentions/:id/hide", () => new HttpResponse(null, { status: 204 })));
  act(() => hook.result.current.mutate({ id: "two", scope }));
  await waitFor(() => expect(hook.result.current.isSuccess).toBe(true));
  expect(hook.result.current.error).toBeNull();
});

it("keeps a P0 failure when a later update of another row succeeds first", async () => {
  const { wrapper: w } = wrapper();
  const targets = new Map<string, string[]>();
  const replies = new Map<string, (response: Response) => void>();
  server.use(
    http.put("/api/v1/dashboard/items/:key/p0-suppression", ({ params, request }) => {
      const key = String(params.key);
      targets.set(key, new URL(request.url).searchParams.getAll("target"));
      return new Promise<Response>((resolve) => replies.set(key, resolve));
    }),
  );
  const hook = renderHook(() => useP0Suppression(scope), { wrapper: w });
  const first = hook.result.current.mutateAsync({
    key: "first",
    target: "first-target",
    suppressed: true,
    scope,
  });
  await waitFor(() => expect(replies.has("first")).toBe(true));
  const second = hook.result.current.mutateAsync({
    key: "second",
    target: "second-target",
    suppressed: true,
    scope,
  });
  await waitFor(() => expect(replies.size).toBe(2));
  expect(targets.get("first")).toEqual(["first-target"]);
  expect(targets.get("second")).toEqual(["second-target"]);
  await act(async () => {
    replies.get("second")!(new HttpResponse(null, { status: 204 }));
    await second;
  });
  await act(async () => {
    replies.get("first")!(HttpResponse.json({ code: "internal", message: "Try again" }, { status: 500 }));
    await expect(first).rejects.toMatchObject({ status: 500 });
  });
  const failed = () => hook.result.current.failures.map((row) => row.key);
  await waitFor(() => expect(failed()).toEqual(["first"]));
  const updateSecond = async (response: Response) => {
    replies.delete("second");
    const request = hook.result.current.mutateAsync({
      key: "second",
      target: "second-target",
      suppressed: true,
      scope,
    });
    await waitFor(() => expect(replies.has("second")).toBe(true));
    await act(async () => {
      replies.get("second")!(response);
      if (response.ok) await request;
      else await expect(request).rejects.toMatchObject({ status: 500 });
    });
  };
  await updateSecond(new HttpResponse(null, { status: 500 }));
  await waitFor(() => expect(failed()).toEqual(["first", "second"]));
  await updateSecond(new HttpResponse(null, { status: 204 }));
  await waitFor(() => expect(failed()).toEqual(["first"]));
  act(() => hook.result.current.dismissError("first"));
  expect(failed()).toEqual([]);
});

describe("hidden My work presence", () => {
  it("does not read the summary for ranking SSE or its watchdog while hidden, and resyncs on return", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const { client, wrapper: w } = wrapper();
    let reads = 0;
    server.use(
      http.get("/api/v1/dashboard", () => {
        reads += 1;
        return HttpResponse.json({ ...SUMMARY_FIXTURE, revision: String(reads), latest_refresh: SCANNING });
      }),
    );
    const tab = vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
    const hook = renderHook(
      () => {
        const summary = useDashboardSummary(scope);
        useRefreshEvents(summary.data?.latest_refresh, scope);
        return summary;
      },
      { wrapper: w },
    );
    await waitFor(() => expect(hook.result.current.isSuccess).toBe(true));
    expect(reads).toBe(1);
    act(() => {
      tab.mockReturnValue("hidden");
      document.dispatchEvent(new Event("visibilitychange"));
    });
    const ranking = { ...SCANNING, state: "ranking", scanned_at: "2026-11-18T09:24:00Z" };
    act(() =>
      FakeEventSource.latest().emit({
        event: "refresh",
        data: JSON.stringify({ event: "refresh", status: ranking }),
      }),
    );
    await act(async () => {
      await client.invalidateQueries({ queryKey: SUMMARY_KEY });
    });
    expect(reads).toBe(1);
    const silent = FakeEventSource.latest();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(REFRESH_SILENCE_MS + REFRESH_RECONNECT_MS);
    });
    expect(silent.readyState).toBe(FakeEventSource.CLOSED);
    expect(FakeEventSource.latest()).not.toBe(silent);
    expect(reads).toBe(1);
    act(() => FakeEventSource.latest().fail());
    await act(async () => {
      await vi.advanceTimersByTimeAsync(REFRESH_RECONNECT_MS);
    });
    expect(reads).toBe(1);
    act(() => {
      tab.mockReturnValue("visible");
      document.dispatchEvent(new Event("visibilitychange"));
    });
    await waitFor(() => expect(hook.result.current.data?.revision).toBe("2"));
    expect(reads).toBe(2);
    hook.unmount();
    tab.mockRestore();
  });
});
