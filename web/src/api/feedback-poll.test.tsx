import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, renderHook, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";
import type { ReactNode } from "react";
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import type { Feedback, FeedbackMemory } from "./generated/types";
import { api } from "./client";
import { linesKey, linesQuery, FEEDBACK_POLL_MS, FEEDBACK_RETRY_POLL_MS, useFeedback } from "./queries";

const ID = "6d3a2f1e-0482-4c5e-9a7b-000000000482";
const entry = (memory: FeedbackMemory): Feedback => ({
  id: "fb1",
  target: { target: "step", step_id: "f1.5" },
  value: "overrated",
  note: null,
  created_at: "2026-11-17T08:00:00Z",
  memory,
});

let stored: Feedback[] = [];
let reads = 0;
const server = setupServer(
  http.get("/api/v1/me", () => HttpResponse.json({ user: { login: "reader" }, csrf_token: "fixture" })),
  http.get(`/api/v1/analyses/${ID}/feedback`, ({ request }) => {
    expect(request.headers.get("X-CSRF-Token")).toBe("fixture");
    reads += 1;
    return HttpResponse.json(stored);
  }),
);
beforeAll(() => server.listen({ onUnhandledFrame: "error" }));
afterEach(() => {
  vi.useRealTimers();
  reads = 0;
  server.resetHandlers();
});
afterAll(() => server.close());

function render(client = new QueryClient({ defaultOptions: { queries: { retry: false } } })) {
  const wrapper = ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  );
  return renderHook(() => useFeedback(ID), { wrapper });
}

it("starts a separate feedback read and source cache entry for each reader of one analysis", async () => {
  let reader = "first";
  let release!: () => void;
  const waiting = new Promise<void>((resolve) => {
    release = resolve;
  });
  let readingSecond = false;
  server.use(
    http.get("/api/v1/me", () => HttpResponse.json({ user: { login: reader }, csrf_token: reader })),
    http.get(`/api/v1/analyses/${ID}/feedback`, async ({ request }) => {
      const session = request.headers.get("X-CSRF-Token");
      if (session === "second") {
        readingSecond = true;
        await waiting;
      }
      return HttpResponse.json([{ ...entry("written"), note: session }]);
    }),
    http.get(`/api/v1/analyses/${ID}/lines`, ({ request }) =>
      HttpResponse.json({ lines: [request.headers.get("X-CSRF-Token")] }),
    ),
  );
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const { result } = render(client);
  const range = { path: "lib.rs", side: "head" as const, from: 1, to: 1 };
  await waitFor(() => expect(result.current.data?.[0]?.note).toBe("first"));
  const source = () => client.fetchQuery(linesQuery(ID, range, api.currentSessionScope()));
  expect((await source()).lines).toEqual(["first"]);
  reader = "second";
  await act(() => client.refetchQueries({ queryKey: ["me"], exact: true }));
  await waitFor(() => expect(readingSecond).toBe(true));
  expect(result.current.data).toBeUndefined();
  expect((await source()).lines).toEqual(["second"]);
  expect(
    client.getQueriesData({ queryKey: linesKey(ID, api.currentSessionScope()) }).map(([, value]) => value),
  ).toEqual([{ lines: ["second"] }]);
  release();
  await waitFor(() => expect(result.current.data?.[0]?.note).toBe("second"));
});

describe("useFeedback polling of the MemCan write", () => {
  it("re-reads a failed write until the server reports it written, then stops", async () => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval"],
      shouldAdvanceTime: true,
    });
    stored = [entry("failed")];
    const { result } = render();
    await waitFor(() => expect(result.current.data?.[0]?.memory).toBe("failed"));
    // A failed write is retried by the server on its schedule; the page reads again, slower than for pending.
    expect(FEEDBACK_RETRY_POLL_MS).toBeGreaterThan(FEEDBACK_POLL_MS);
    stored = [entry("written")];
    await act(() => vi.advanceTimersByTimeAsync(FEEDBACK_RETRY_POLL_MS));
    await waitFor(() => expect(result.current.data?.[0]?.memory).toBe("written"));
    const settled = reads;
    await act(() => vi.advanceTimersByTimeAsync(5 * FEEDBACK_RETRY_POLL_MS));
    expect(reads).toBe(settled);
  });

  it("does not poll when every entry is written", async () => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval"],
      shouldAdvanceTime: true,
    });
    stored = [entry("written")];
    const { result } = render();
    await waitFor(() => expect(result.current.data).toHaveLength(1));
    const first = reads;
    await act(() => vi.advanceTimersByTimeAsync(5 * FEEDBACK_RETRY_POLL_MS));
    expect(reads).toBe(first);
  });

  it("re-reads a pending write at the faster interval", async () => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval"],
      shouldAdvanceTime: true,
    });
    stored = [entry("pending")];
    const { result } = render();
    await waitFor(() => expect(result.current.data?.[0]?.memory).toBe("pending"));
    stored = [entry("written")];
    await act(() => vi.advanceTimersByTimeAsync(FEEDBACK_POLL_MS));
    await waitFor(() => expect(result.current.data?.[0]?.memory).toBe("written"));
  });
});
