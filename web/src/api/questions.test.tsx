import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, renderHook, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";
import type { ReactNode } from "react";
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { FakeEventSource } from "../__tests__/fake-event-source";
import { seedFor } from "../mocks/fixtures";
import type { AnalysisSummary, AskQuestion, MeResponse, Tour } from "./generated/types";
import { api } from "./client";
import { QUESTIONS_POLL_MS } from "./questionHistory";
import { ANALYSIS_RECONNECT_MS, useAskInChat, useQuestionEvents, useQuestions, useTour } from "./queries";

const ID = (seedFor("default", "analysis") as AnalysisSummary).id;
const q = (id: string, state: AskQuestion["state"]): AskQuestion => ({
  id,
  anchor: { kind: "step", step_id: "f1.5", lines: null },
  step_id: "f1.5",
  text: "Twice?",
  state,
  answer: state === "answered" ? { answer: "No.", evidence: [] } : null,
  failure: null,
  created_at: "2026-11-17T10:00:00Z",
});

let listed: () => Promise<AskQuestion[]> = async () => [];
let asked: () => Promise<AskQuestion> = async () => q("new", "pending");
let lists = 0;
const server = setupServer(
  http.get("/api/v1/me", () =>
    HttpResponse.json(seedFor("default", "me") as MeResponse, {
      headers: { "X-Stream-Reader": "fixture-stream" },
    }),
  ),
  http.get(`/api/v1/analyses/${ID}/questions`, async () => {
    lists += 1;
    return HttpResponse.json(await listed());
  }),
  http.post(`/api/v1/analyses/${ID}/questions`, async () =>
    HttpResponse.json(await asked(), { status: 202 }),
  ),
);
beforeAll(() => server.listen({ onUnhandledFrame: "error" }));
beforeEach(() => {
  lists = 0;
  FakeEventSource.reset();
  vi.stubGlobal("EventSource", FakeEventSource);
});
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});
afterAll(() => server.close());

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => (resolve = r));
  return { promise, resolve };
}

function setup() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const wrapper = ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  );
  return renderHook(
    () => ({ list: useQuestions(ID), stream: useQuestionEvents(ID), ask: useAskInChat(ID) }),
    { wrapper },
  );
}

const emit = (question: AskQuestion) =>
  act(() => FakeEventSource.latest().emit({ event: "question", question }));

describe("question cache", () => {
  it("keeps a pending POST that completed during the initial history read", async () => {
    const reply = deferred<AskQuestion[]>();
    listed = () => reply.promise;
    asked = async () => q("new", "pending");
    const { result } = setup();
    await waitFor(() => expect(lists).toBe(1));
    await act(() => result.current.ask({ anchor: { kind: "pr" }, text: "Twice?" }));
    reply.resolve([q("prior", "answered")]);
    await waitFor(() => expect(result.current.list.data?.map((row) => row.id)).toEqual(["prior", "new"]));
  });

  it("an event during a history read triggers a fresh scoped read", async () => {
    const reply = deferred<AskQuestion[]>();
    listed = () => reply.promise;
    const { result } = setup();
    await waitFor(() => expect(lists).toBe(1));
    listed = async () => [q("a", "answered")];
    emit(q("a", "pending"));
    reply.resolve([q("a", "pending")]);
    await waitFor(() => expect(result.current.list.isSuccess).toBe(true));
    await waitFor(() => expect(result.current.list.data!.map((x) => x.state)).toEqual(["answered"]));
  });

  it("a slow POST response never replaces the snapshot the stream already delivered", async () => {
    listed = async () => [];
    const reply = deferred<AskQuestion>();
    asked = () => reply.promise;
    const { result } = setup();
    await waitFor(() => expect(result.current.list.isSuccess).toBe(true));
    const asking = result.current.ask({ anchor: { kind: "pr" }, text: "Twice?" });
    listed = async () => [q("new", "answered")];
    emit(q("new", "answered"));
    await waitFor(() => expect(result.current.list.data?.[0]?.state).toBe("answered"));
    reply.resolve(q("new", "pending"));
    await asking;
    expect(result.current.list.data!.map((x) => [x.id, x.state])).toEqual([["new", "answered"]]);
  });

  it("a stream retry (answered → answering) after the answer is applied in arrival order", async () => {
    listed = async () => [q("a", "answered")];
    const { result } = setup();
    await waitFor(() => expect(result.current.list.isSuccess).toBe(true));
    listed = async () => [q("a", "answering")];
    emit(q("a", "answering"));
    await waitFor(() => expect(result.current.list.data!.map((x) => x.state)).toEqual(["answering"]));
  });
});

describe("question stream", () => {
  it("when the browser gives up: says so, reads the list again and reopens the stream", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    listed = async () => [];
    const { result } = setup();
    await waitFor(() => expect(result.current.list.isSuccess).toBe(true));
    const before = lists;
    const streams = FakeEventSource.instances.length;
    act(() => FakeEventSource.latest().fail());
    expect(result.current.stream.lost).toBe(true);
    await waitFor(() => expect(lists).toBe(before + 1));
    await act(() => vi.advanceTimersByTimeAsync(ANALYSIS_RECONNECT_MS));
    expect(FakeEventSource.instances).toHaveLength(streams + 1);
    listed = async () => [q("a", "answered")];
    emit(q("a", "answered"));
    expect(result.current.stream.lost).toBe(false);
    await waitFor(() => expect(result.current.list.data!.map((x) => x.state)).toEqual(["answered"]));
  });

  it("recovers an unfinished step answer after the event's history read fails, then stops polling", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    listed = async () => [q("step", "answering")];
    const { result } = setup();
    await waitFor(() => expect(result.current.list.data?.[0]?.state).toBe("answering"));
    server.use(
      http.get(
        `/api/v1/analyses/${ID}/questions`,
        () => HttpResponse.json({ code: "internal", message: "Temporary read failure." }, { status: 500 }),
        { once: true },
      ),
    );
    emit(q("step", "answered"));
    await waitFor(() => expect(result.current.list.isRefetchError).toBe(true));
    listed = async () => [q("step", "answered")];
    await act(() => vi.advanceTimersByTimeAsync(QUESTIONS_POLL_MS));
    await waitFor(() => expect(result.current.list.data?.[0]?.state).toBe("answered"));
    const settled = lists;
    await act(() => vi.advanceTimersByTimeAsync(QUESTIONS_POLL_MS * 2));
    expect(lists).toBe(settled);
  });

  it("stops reconnecting after unmount", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const { unmount } = setup();
    await waitFor(() => expect(FakeEventSource.instances).toHaveLength(1));
    act(() => FakeEventSource.latest().fail());
    unmount();
    await act(() => vi.advanceTimersByTimeAsync(ANALYSIS_RECONNECT_MS * 2));
    expect(FakeEventSource.instances).toHaveLength(1);
  });
});

it("refreshes Tour usage from the existing Ask event stream", async () => {
  const client = new QueryClient();
  const wrapper = ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  );
  const tour = seedFor("default", "tour");
  const session = await api.getBrowserSession();
  client.setQueryData(["me"], session);
  const key = ["tour", ID, session.sessionScope];
  client.setQueryData(key, tour);
  renderHook(() => useQuestionEvents(ID), { wrapper });
  const usage = {
    input_tokens: 100,
    cached_input_tokens: 40,
    output_tokens: 12,
    reasoning_output_tokens: null,
    jobs: 1,
  };
  act(() =>
    FakeEventSource.latest().emit({
      event: "analysis",
      summary: { ...(seedFor("default", "analysis") as AnalysisSummary), usage },
    }),
  );
  expect(client.getQueryData<{ analysis: { usage: unknown } }>(key)?.analysis.usage).toEqual(usage);
});

it("stops showing partial results when Cancel removes review availability", async () => {
  let cancelled = false;
  server.use(
    http.get(`/api/v1/analyses/${ID}/tour`, () =>
      cancelled
        ? HttpResponse.json(
            { code: "analysis_not_finished", message: "The analysis was cancelled." },
            { status: 409 },
          )
        : HttpResponse.json(seedFor("default", "tour") as Tour),
    ),
  );
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const wrapper = ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  );
  const { result } = renderHook(
    () => {
      useQuestionEvents(ID);
      return useTour(ID);
    },
    { wrapper },
  );
  await waitFor(() => expect(result.current.isSuccess).toBe(true));
  cancelled = true;
  act(() =>
    FakeEventSource.latest().emit({
      event: "analysis",
      summary: {
        ...(seedFor("default", "analysis") as AnalysisSummary),
        review_ready: false,
        state: { state: "cancelled" },
      },
    }),
  );
  await waitFor(() => expect(result.current.isError).toBe(true));
  server.resetHandlers();
});
