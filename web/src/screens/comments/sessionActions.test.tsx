import { QueryClient } from "@tanstack/react-query";
import { act, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import me from "../../../../fixtures/pr-482/api-seed/default/me.json";
import { FakeEventSource } from "../../__tests__/fake-event-source";
import { renderRoute, startMockServer } from "../../__tests__/screen";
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
    http.get("/api/v1/me", () => HttpResponse.json({ user: { ...me.user, login }, csrf_token: token() })),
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
