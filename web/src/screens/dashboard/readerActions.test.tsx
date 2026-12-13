import { QueryClient } from "@tanstack/react-query";
import { act, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import items from "../../../../fixtures/dashboard/api/items.json";
import summary from "../../../../fixtures/dashboard/api/summary.json";
import { resolvedPr } from "../../mocks/handlers/resolve-pr";
import { prPage, setWatched } from "../../mocks/review-loop";
import { FakeEventSource } from "../../__tests__/fake-event-source";
import { renderRoute, startMockServer } from "../../__tests__/screen";

const server = startMockServer();
beforeEach(() => vi.stubGlobal("EventSource", FakeEventSource));
afterEach(() => vi.unstubAllGlobals());
const row = items.items.find((item) => item.id === "NC-482")!;
const mention = {
  ...summary.mentions[0]!,
  kind: "pr",
  item_key: row.key,
  repo: row.repo,
  number: row.number,
};
const prPath = "/pr/acme/node-client/482";
const snooze = `/api/v1/dashboard/items/${row.key}/snooze`;
const watch = "/api/v1/prs/acme/node-client/482/watch";
const hide = `/api/v1/dashboard/mentions/${mention.id}/hide`;

function sessionResponse(login: string) {
  return HttpResponse.json(
    { user: { login, language: "en" }, csrf_token: login },
    { headers: { "X-Stream-Reader": `public-${login}` } },
  );
}

it.each([
  ["Snooze", "/", "put", snooze],
  ["Wake", "/", "delete", snooze],
  ["Watch", "/", "put", watch],
  ["Unwatch", "/", "delete", watch],
  ["Hide", "/", "post", hide],
  ["Hide", prPath, "post", hide],
  ["Restore P0", prPath, "delete", `/api/v1/dashboard/items/${row.key}/p0-suppression`],
  ["Watch", prPath, "put", watch],
  ["Watch", `${prPath}/comments`, "put", watch],
  ["Unwatch", "/prs", "delete", watch],
] as const)("keeps %s on %s bound to the reader who opened it", async (action, path, method, url) => {
  let login = "alice";
  const tokens: (string | null)[] = [];
  const applied: string[] = [];
  server.use(
    http.get("/api/v1/me", () => sessionResponse(login)),
    http.post("/api/v1/pr/resolve", ({ request }) =>
      request.headers.get("X-CSRF-Token") === login
        ? HttpResponse.json(resolvedPr())
        : HttpResponse.json({ code: "csrf_rejected", message: "Sign-in changed." }, { status: 403 }),
    ),
    http.post(
      "/api/v1/prs/acme/node-client/482/comments/visit",
      () => new HttpResponse(null, { status: 204 }),
    ),
    http.get("/api/v1/dashboard", () =>
      HttpResponse.json({
        ...summary,
        mentions: [mention],
        snapshot: {
          ...summary.snapshot,
          exclusions: {
            items: [
              {
                ...row,
                reason: "snoozed",
                p0_suppressed: action === "Restore P0",
                p0_target: "fixture-pr-482",
              },
            ],
            counts: [{ reason: "snoozed", count: 1 }],
            total: 1,
          },
        },
      }),
    ),
    http.get("/api/v1/dashboard/items", () =>
      HttpResponse.json({
        ...items,
        items: action === "Restore P0" ? [] : [{ ...row, watched: action === "Unwatch" }],
      }),
    ),
    http[method](url, ({ request }) => {
      if (action === "Restore P0")
        expect(new URL(request.url).searchParams.get("target")).toBe("fixture-pr-482");
      const token = request.headers.get("X-CSRF-Token");
      tokens.push(token);
      if (token !== login)
        return HttpResponse.json({ code: "csrf_rejected", message: "Sign-in changed." }, { status: 403 });
      applied.push(login);
      return new HttpResponse(null, { status: 204 });
    }),
  );
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  renderRoute(path, client);
  const user = userEvent.setup();
  async function control() {
    if (action === "Hide") {
      const hideButton = { name: /^Hide mention from/ };
      const toggle = await screen.findByRole("button", { name: "Mentions (1)" });
      if (toggle.getAttribute("aria-expanded") === "false") await user.click(toggle);
      return screen.findByRole("button", hideButton);
    }
    if (action === "Restore P0") return screen.findByRole("button", { name: `Restore P0 ${row.id}` });
    if (path === prPath || path === `${prPath}/comments`)
      return screen.findByRole("button", { name: path === prPath ? "Watch" : "Watch this PR" });
    if (path === "/prs") {
      await user.click(await screen.findByRole("button", { name: "More actions for acme/node-client #482" }));
      return screen.findByRole("menuitem", { name: "Stop watching" });
    }
    if (action === "Wake") {
      await user.click(await screen.findByRole("button", { name: /^Status:/ }));
      await user.click(await screen.findByRole("menuitemradio", { name: /^Excluded and snoozed/ }));
      return screen.findByRole("button", { name: `Wake now ${row.id}` });
    }
    await user.click(await screen.findByRole("button", { name: `More actions for ${row.id}` }));
    if (action === "Snooze") {
      await user.click(await screen.findByRole("menuitem", { name: "Snooze…" }));
      return screen.findByRole("button", { name: "3 days" });
    }
    const toggle = await screen.findByRole("menuitemcheckbox", { name: "Watch comments" });
    expect(toggle).toHaveAttribute("aria-checked", String(action === "Unwatch"));
    return toggle;
  }
  const stale = await control();
  login = "bob";
  await user.click(stale);
  await waitFor(() => expect(tokens.length).toBeGreaterThan(0));
  await waitFor(() => expect(client.isMutating()).toBe(0));
  expect(applied).toEqual([]);
  expect(tokens).toEqual(["alice"]);

  await user.click(await control());
  await waitFor(() => expect(applied).toEqual(["bob"]));
  expect(tokens).toEqual(["alice", "bob"]);
});

it("waits for the new reader's own Watch state on the same PR", async () => {
  let login = "alice";
  const reads: (string | null)[] = [];
  let release!: () => void;
  const waiting = new Promise<void>((resolve) => {
    release = resolve;
  });
  server.use(
    http.get("/api/v1/me", () => sessionResponse(login)),
    http.get("/api/v1/prs/acme/node-client/482", async ({ request }) => {
      reads.push(request.headers.get("X-CSRF-Token"));
      if (login === "bob") await waiting;
      return HttpResponse.json(prPage());
    }),
  );
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  renderRoute(prPath, client);
  await screen.findByRole("button", { name: "Watch" });
  login = "bob";
  setWatched(true);
  try {
    await act(async () => {
      await client.refetchQueries({ queryKey: ["me"], exact: true });
    });
    await waitFor(() => expect(reads).toEqual(["alice", "bob"]));
    expect(screen.queryByRole("button", { name: "Watch" })).toBeNull();
  } finally {
    release();
  }
  expect(await screen.findByRole("button", { name: "Watching" })).toHaveAttribute("aria-pressed", "true");
});

it.each([
  ["PR Watch", prPath, "put", watch],
  ["PR read", prPath, "post", "/api/v1/prs/acme/node-client/482/comments/read"],
  ["history Watch", "/prs", "put", watch],
] as const)(
  "isolates pending %s and its late failure on the same route",
  async (action, path, method, url) => {
    let login = "alice";
    const requests: (string | null)[] = [];
    let release!: () => void;
    const response = new Promise<void>((resolve) => {
      release = resolve;
    });
    server.use(
      http.get("/api/v1/me", () => sessionResponse(login)),
      http.get("/api/v1/prs/acme/node-client/482", () =>
        HttpResponse.json({ ...prPage(), title: `${login}'s PR` }),
      ),
      http.get("/api/v1/me/prs", () =>
        HttpResponse.json({
          prs: [{ pr: prPage().pr, title: `${login}'s PR`, last_activity_at: "2026-12-01T10:00:00Z" }],
          next_cursor: null,
        }),
      ),
      http[method](url, async ({ request }) => {
        const token = request.headers.get("X-CSRF-Token");
        requests.push(token);
        if (token === "alice") {
          await response;
          return HttpResponse.json({ code: "conflict", message: "Alice's action failed." }, { status: 409 });
        }
        return new HttpResponse(null, { status: 204 });
      }),
    );
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderRoute(path, client);
    const user = userEvent.setup();
    async function control() {
      if (action === "history Watch") {
        const menu = await screen.findByRole("button", { name: "More actions for acme/node-client #482" });
        if (menu.getAttribute("aria-expanded") !== "true") await user.click(menu);
        return screen.findByRole("menuitem", { name: "Watch" });
      }
      if (action === "PR read") {
        const badge = screen.getByRole("button", { name: "Questions waiting" });
        if (badge.getAttribute("aria-expanded") !== "true") await user.click(badge);
        return screen.findByRole("button", { name: /Read GitHub again|Reading GitHub/ });
      }
      return screen.findByRole("button", { name: "Watch" });
    }
    try {
      await screen.findByRole(path === "/prs" ? "link" : "heading", { name: /alice's PR/ });
      await user.click(await control());
      await waitFor(() => expect(requests).toEqual(["alice"]));
      expect(await control()).toHaveAttribute("aria-disabled", "true");
      login = "bob";
      await act(() => client.refetchQueries({ queryKey: ["me"], exact: true }));
      await screen.findByRole(path === "/prs" ? "link" : "heading", { name: /bob's PR/ });
      expect(await control()).not.toHaveAttribute("aria-disabled", "true");
      release();
      await waitFor(() => expect(client.isMutating()).toBe(0));
      expect(screen.queryByText(/Alice's action failed|Your sign-in changed/)).toBeNull();
      await user.click(await control());
      await waitFor(() => expect(requests).toEqual(["alice", "bob"]));
    } finally {
      release();
      await waitFor(() => expect(client.isMutating()).toBe(0));
    }
  },
);
