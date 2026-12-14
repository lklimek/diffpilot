import { QueryClient } from "@tanstack/react-query";
import { act, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import me from "../../../../fixtures/pr-482/api-seed/default/me.json";
import { FakeEventSource } from "../../__tests__/fake-event-source";
import { renderRoute, startMockServer } from "../../__tests__/screen";
import { assessmentSettings, assessmentComparison, unlinkedCodex } from "../../mocks/assessment";
import { api } from "../../api/client";
import { listItems } from "../../mocks/review-loop";
import { resolvedPr } from "../../mocks/handlers/resolve-pr";
import { liveAnalysis } from "../../mocks/live-analysis";
import { setScenario } from "../../mocks/scenarios";

const server = startMockServer();
beforeEach(() => vi.stubGlobal("EventSource", FakeEventSource));
afterEach(() => vi.unstubAllGlobals());
const pr = "/pr/acme/node-client/482";
const comments = "/api/v1/prs/acme/node-client/482/comments";
const changed = () =>
  HttpResponse.json({ code: "csrf_rejected", message: "Sign-in changed." }, { status: 403 });

function twoReaders() {
  let login = "alice";
  const token = () => (login === "alice" ? me.csrf_token : "bob-session");
  server.use(
    http.get("/api/v1/me", () =>
      HttpResponse.json(
        { user: { ...me.user, login }, csrf_token: token() },
        { headers: { "X-Stream-Reader": login + "-stream" } },
      ),
    ),
    http.post("/api/v1/pr/resolve", ({ request }) =>
      request.headers.get("x-csrf-token") === token() ? HttpResponse.json(resolvedPr()) : changed(),
    ),
    http.post(comments + "/visit", ({ request }) =>
      request.headers.get("x-csrf-token") === token() ? new HttpResponse(null, { status: 204 }) : changed(),
    ),
  );
  return {
    switchAccount: () => {
      login = "bob";
    },
    token,
    login: () => login,
  };
}

it.each([
  ["Read GitHub again", pr, comments + "/read"],
  ["Read GitHub again", pr + "/comments", comments + "/read"],
  ["Start analysis", pr, "/api/v1/analyses"],
  ["Assess comments", pr + "/comments", comments + "/assess"],
  ["Assess again", pr + "/comments?item=C14", comments + "/items/C14/assess"],
])("binds %s on %s to the reader who opened the shared PR", async (label, path, endpoint) => {
  const reader = twoReaders();
  if (label === "Start analysis") setScenario("comments-no-analysis");
  const sends: (string | null)[] = [];
  server.use(
    http.post(endpoint, ({ request }) => {
      const sent = request.headers.get("x-csrf-token");
      sends.push(sent);
      if (sent !== reader.token()) return changed();
      return label === "Start analysis"
        ? HttpResponse.json(liveAnalysis(), { status: 201 })
        : new HttpResponse(null, { status: 202 });
    }),
  );
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  renderRoute(path, client);
  const user = userEvent.setup();
  async function control() {
    if (label === "Read GitHub again") {
      const status = await screen.findByRole("button", { name: "Questions waiting" });
      if (status.getAttribute("aria-expanded") !== "true") await user.click(status);
    }
    if (label === "Assess again") {
      const assessment = await screen.findByRole("button", { name: "LLM assessment" });
      if (assessment.getAttribute("aria-expanded") !== "true") await user.click(assessment);
    }
    return screen.findByRole("button", { name: label });
  }
  const button = await control();
  reader.switchAccount();
  await user.click(button);
  await waitFor(() => expect(sends.length).toBeGreaterThan(0));
  await waitFor(() => expect(client.isMutating()).toBe(0));
  expect(sends).toEqual([me.csrf_token]);
  await user.click(await control());
  await waitFor(() => expect(sends).toEqual([me.csrf_token, reader.token()]));
});

it("retains the GitHub read's session across the assessment conflict backoff", async () => {
  const reader = twoReaders();
  const sends: (string | null)[] = [];
  server.use(
    http.post(comments + "/read", () => {
      const items = listItems();
      items.push({ ...items[0]!, no: 90, id: "new-item" });
      return new HttpResponse(null, { status: 202 });
    }),
    http.post(comments + "/assess", ({ request }) => {
      const sent = request.headers.get("x-csrf-token");
      sends.push(sent);
      if (sends.length === 1) {
        reader.switchAccount();
        return HttpResponse.json({ code: "conflict", message: "Assessment is running." }, { status: 409 });
      }
      return sent === reader.token() ? new HttpResponse(null, { status: 202 }) : changed();
    }),
  );
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  renderRoute(pr + "/comments", client);
  await screen.findByRole("navigation", { name: "Queue" });
  await userEvent.click(screen.getByRole("button", { name: "Questions waiting" }));
  await userEvent.click(screen.getByRole("button", { name: "Read GitHub again" }));
  await waitFor(() => expect(sends).toHaveLength(2), { timeout: 5000 });
  await waitFor(() => expect(client.getQueryData(["me"])).toMatchObject({ user: { login: "bob" } }));
  expect(sends).toEqual([me.csrf_token, me.csrf_token]);
});

it.each([
  ["Start analysis", pr, "post", "/api/v1/pr/resolve"],
  ["LLM assessment", pr + "/comments?item=C14", "get", comments + "/items"],
] as const)(
  "waits for the new reader's own data before showing %s",
  async (label, path, method, endpoint) => {
    const reader = twoReaders();
    if (label === "Start analysis") setScenario("comments-no-analysis");
    let release!: () => void;
    const waiting = new Promise<void>((resolve) => {
      release = resolve;
    });
    const reads: (string | null)[] = [];
    server.use(
      http[method](endpoint, async ({ request }) => {
        const sent = request.headers.get("x-csrf-token");
        reads.push(sent);
        if (sent !== reader.token()) return changed();
        if (sent !== me.csrf_token) await waiting;
        return HttpResponse.json(method === "post" ? resolvedPr() : listItems());
      }),
    );
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderRoute(path, client);
    await screen.findByRole("button", { name: label });
    reader.switchAccount();
    try {
      await act(async () => {
        await client.refetchQueries({ queryKey: ["me"], exact: true });
      });
      await waitFor(() => expect(reads).toContain(reader.token()));
      expect(screen.queryByRole("button", { name: label })).toBeNull();
    } finally {
      release();
    }
    expect(await screen.findByRole("button", { name: label })).toBeVisible();
  },
);

it("records a Comments entry once even when its CSRF check learns about a sign-in change", async () => {
  const reader = twoReaders();
  const sends: (string | null)[] = [];
  server.use(
    http.post(comments + "/visit", ({ request }) => {
      reader.switchAccount();
      const sent = request.headers.get("x-csrf-token");
      sends.push(sent);
      return sent === reader.token() ? new HttpResponse(null, { status: 204 }) : changed();
    }),
  );
  renderRoute(pr + "/comments");
  expect(await screen.findByText(/Your sign-in changed/)).toBeVisible();
  expect(sends).toEqual([me.csrf_token]);
});

it("keeps Retry for an unconfirmed Comments entry bound to its original reader", async () => {
  const reader = twoReaders();
  const sends: (string | null)[] = [];
  server.use(
    http.post(comments + "/visit", ({ request }) => {
      sends.push(request.headers.get("x-csrf-token"));
      return new HttpResponse(null, { status: 503 });
    }),
  );
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  renderRoute(pr + "/comments", client);
  const oldRetry = await screen.findByRole("button", { name: "Retry" });
  reader.switchAccount();
  await act(async () => {
    await client.refetchQueries({ queryKey: ["me"], exact: true });
  });
  await waitFor(() => expect(oldRetry).not.toBeInTheDocument());
  await userEvent.click(await screen.findByRole("button", { name: "Retry" }));
  await screen.findByText(/Your sign-in changed/);
  expect(sends).toEqual([me.csrf_token]);
});

it.each([
  ["Decide", pr + "/comments?item=C14", "post", comments + "/items/C14/decisions"],
  ["Reject all 2", pr + "/comments?item=C18", "post", comments + "/decision-batches"],
  ["Compare both methods on this PR", pr + "/comments", "put", "/api/v1/settings/comment-assessment"],
  ["Retry", pr + "/analyses/" + liveAnalysis().id + "/progress", "post", "/api/v1/analyses/:id/retry"],
  [
    "Confirm cancel",
    pr + "/analyses/" + liveAnalysis().id + "/progress",
    "post",
    "/api/v1/analyses/:id/cancel",
  ],
  ["Confirm unlink", "/settings/llm", "delete", "/api/v1/settings/codex"],
  ["Link Codex account", "/settings/llm", "post", "/api/v1/settings/codex/link"],
  ["Reset today's count", "/settings/llm", "post", "/api/v1/settings/ranking-usage/reset"],
] as const)("keeps %s from modifying the replacement account", async (label, path, method, endpoint) => {
  const reader = twoReaders();
  const affectedReaders: string[] = [];
  if (label === "Retry") setScenario("failed-early");
  server.use(
    http.get("/api/v1/settings/codex/link", () =>
      HttpResponse.json(
        label === "Link Codex account" ? unlinkedCodex : { ...unlinkedCodex, state: "linked" },
      ),
    ),
    http[method](endpoint, ({ request }) => {
      if (request.headers.get("x-csrf-token") !== reader.token()) return changed();
      affectedReaders.push(reader.login());
      return HttpResponse.json({});
    }),
  );
  FakeEventSource.reset();
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  renderRoute(path, client);
  if (label === "Retry" || label === "Confirm cancel") {
    const url = "/api/v1/analyses/" + liveAnalysis().id + "/events?reader=alice-stream";
    await waitFor(() => expect(FakeEventSource.latest(url)).toBeDefined());
    act(() =>
      FakeEventSource.latest(url).emit({
        event: "analysis",
        summary: {
          ...liveAnalysis(),
          state: label === "Retry" ? liveAnalysis().state : { state: "running", done: 1, total: 3 },
        },
      }),
    );
  }
  const open =
    label === "Confirm unlink"
      ? "Unlink Codex account"
      : label === "Confirm cancel"
        ? "Cancel analysis"
        : label === "Reset today's count"
          ? "Reset my limits"
          : undefined;
  if (open) await userEvent.click(await screen.findByRole("button", { name: open }));
  const control = await screen.findByRole(
    label === "Compare both methods on this PR" ? "checkbox" : "button",
    { name: new RegExp(label) },
  );
  await waitFor(() => expect(control).not.toHaveAttribute("aria-disabled"));
  const scope = api.currentSessionScope();
  reader.switchAccount();
  await userEvent.click(control);
  await waitFor(() => expect(api.currentSessionScope()).not.toBe(scope));
  await waitFor(() => expect(client.isMutating()).toBe(0));
  expect(affectedReaders).toEqual([]);
});

it("hides the previous reader's comparison and quota while the new reader waits for a missing pass", async () => {
  const reader = twoReaders();
  let release!: () => void;
  const waiting = new Promise<void>((resolve) => {
    release = resolve;
  });
  server.use(
    http.get(comments + "/assessment-comparison", async ({ request }) => {
      if (request.headers.get("x-csrf-token") !== reader.token()) return changed();
      if (reader.token() === me.csrf_token) return HttpResponse.json(assessmentComparison);
      await waiting;
      return HttpResponse.json({ code: "not_found", message: "No pass" }, { status: 404 });
    }),
    http.get("/api/v1/settings/comment-assessment", async ({ request }) => {
      if (request.headers.get("x-csrf-token") !== reader.token()) return changed();
      if (reader.token() === me.csrf_token) return HttpResponse.json(assessmentSettings);
      await waiting;
      return HttpResponse.json({
        ...assessmentSettings,
        quota: { ...assessmentSettings.quota, remaining: 12 },
      });
    }),
  );
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  renderRoute(pr + "/comments", client);
  const title = "Assessment comparison (read-only)";
  await userEvent.click(await screen.findByText(title));
  await screen.findByText(/Pass pass-1/);
  await screen.findByText(/79 of 80 daily passes/);
  reader.switchAccount();
  try {
    await act(() => client.refetchQueries({ queryKey: ["me"], exact: true }));
    await userEvent.click(await screen.findByText(title));
    expect.soft(screen.queryByText(/Pass pass-1/)).toBeNull();
    expect(screen.queryByText(/79 of 80 daily passes/)).toBeNull();
  } finally {
    release();
  }
  expect(await screen.findByText("No assessment comparison yet.")).toBeVisible();
  expect(await screen.findByText(/12 of 80 daily passes/)).toBeVisible();
});

it("shows sign-in for all carry-overs and drops their data after sign-out", async () => {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const signIn = { name: "Sign in with GitHub" };
  const table = { name: "Carry-overs per pull request" };
  setScenario("signed-out");
  renderRoute("/comments/carry-overs", client);
  expect(await screen.findByRole("link", signIn)).toHaveAttribute("href", "/auth/github/login");
  expect(screen.queryByText("Loading the carry-overs…")).toBeNull();

  setScenario(null);
  await act(() => client.refetchQueries({ queryKey: ["me"], exact: true }));
  expect(await screen.findByRole("table", table)).toBeVisible();
  setScenario("signed-out");
  await act(() => client.refetchQueries({ queryKey: ["me"], exact: true }));
  expect(await screen.findByRole("link", signIn)).toBeVisible();
  expect(screen.queryByRole("table", table)).toBeNull();
  expect(screen.queryByText("Loading the carry-overs…")).toBeNull();
});

it.each(["/comments/carry-overs", pr + "/comments?thread=PRRT_example"])(
  "shows a failed session lookup on %s",
  async (path) => {
    server.use(
      http.get("/api/v1/me", () =>
        HttpResponse.json({ code: "internal", message: "Session lookup failed." }, { status: 500 }),
      ),
    );
    renderRoute(path);
    expect(await screen.findByText("Session lookup failed.")).toBeVisible();
    expect(screen.queryByText("Loading the carry-overs…")).toBeNull();
    expect(screen.queryByText(/Sign in with GitHub/)).toBeNull();
  },
);

it("asks a signed-out reader to sign in for a GitHub conversation", async () => {
  setScenario("signed-out");
  renderRoute(pr + "/comments?thread=PRRT_example");
  expect(await screen.findByText("Sign in with GitHub to read this conversation.")).toBeVisible();
  expect(screen.queryByText("Reading the GitHub thread…")).toBeNull();
});

it("waits for the replacement reader before showing a GitHub conversation", async () => {
  const reader = twoReaders();
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  server.use(
    http.get(comments + "/threads/PRRT_example", () =>
      HttpResponse.json({
        item_no: null,
        title: "Retry RPC calls",
        path: "src/rpc/client.rs",
        complete: true,
        comments: [
          { author: "dev", body: reader.login() + " reply", url: null, created_at: "2026-11-27T10:00:00Z" },
        ],
      }),
    ),
  );
  renderRoute(pr + "/comments?thread=PRRT_example", client);
  await screen.findByText("alice reply");
  reader.switchAccount();
  let release!: () => void;
  const waiting = new Promise<void>((resolve) => {
    release = resolve;
  });
  let reads = 0;
  server.use(
    http.get("/api/v1/me", async () => {
      if (++reads > 1) await waiting;
      return HttpResponse.json({ user: { ...me.user, login: "bob" }, csrf_token: reader.token() });
    }),
  );
  try {
    await act(async () => {
      await api.getBrowserSession();
    });
    await waitFor(() => expect(reads).toBeGreaterThan(1));
    expect(screen.queryByText("alice reply")).toBeNull();
    expect(screen.queryByText("Sign in with GitHub to read this conversation.")).toBeNull();
    expect(screen.getByText("Reading the GitHub thread…")).toBeVisible();
  } finally {
    release();
  }
  expect(await screen.findByText("bob reply")).toBeVisible();
});

it("hides an unconfirmed Comments visit and Retry when the reader signs out", async () => {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  server.use(http.post(comments + "/visit", () => new HttpResponse(null, { status: 503 })));
  renderRoute(pr + "/comments", client);
  await screen.findByRole("button", { name: "Retry" });
  setScenario("signed-out");
  await act(() => client.refetchQueries({ queryKey: ["me"], exact: true }));
  expect(await screen.findByText("Sign in to read comments.")).toBeVisible();
  expect(screen.queryByText("Could not confirm this Comments visit.")).toBeNull();
  expect(screen.queryByRole("button", { name: "Retry" })).toBeNull();
});
