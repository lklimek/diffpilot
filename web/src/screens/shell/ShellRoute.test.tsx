import { QueryClient } from "@tanstack/react-query";
import { act, renderHook, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";
import { expect, it, vi } from "vitest";
import { FakeEventSource } from "../../__tests__/fake-event-source";
import { renderRoute, startMockServer } from "../../__tests__/screen";
import { api } from "../../api/client";
import { beginDraftLogout, useCommentDrafts, useUnresolvedPosts } from "../tour/drafts";
import { unlinkedCodex } from "../../mocks/assessment";
import dashboardItems from "../../../../fixtures/dashboard/api/items.json";
import type { ItemPage } from "../../api/generated/types";
import { failedActivity, idleActivity, pausedActivity } from "../../mocks/llm-activity";
import { SETTINGS } from "../../mocks/scenarios";

const server = startMockServer();
const renderShell = vi.hoisted(() => vi.fn());

vi.mock("./ShellLayout", async (importOriginal) => {
  const original = await importOriginal<typeof import("./ShellLayout")>();
  return {
    ShellLayout: (props: Parameters<typeof original.ShellLayout>[0]) => {
      renderShell();
      return <original.ShellLayout {...props} />;
    },
  };
});

const accountButton = () => screen.findByRole("button", { name: /^alice/ });

it.each(["/", "/review"])("signs out from %s using the existing session route", async (path) => {
  let requestBody: unknown;
  server.use(
    http.post("/auth/logout", async ({ request }) => {
      requestBody = await request.json();
      return HttpResponse.json(
        { code: "unauthenticated", message: "Session already ended." },
        { status: 401 },
      );
    }),
  );
  server.use(
    http.get("/api/v1/me", () =>
      HttpResponse.json(
        requestBody
          ? { user: null, csrf_token: null }
          : {
              user: { login: "alice" },
              csrf_token: "fake-csrf",
            },
      ),
    ),
  );
  const draft = "diffpilot.comment-drafts.alice.fixture";
  window.sessionStorage.setItem(draft, '{"comment":"draft"}');
  const router = renderRoute(path);
  const banner = screen.getByRole("banner");
  await userEvent.click(
    await within(banner).findByRole("button", { name: "alice: account and LLM activity" }),
  );
  await userEvent.click(within(banner).getByRole("button", { name: "Sign out" }));
  expect(await screen.findByRole("link", { name: "Sign in with GitHub" })).toBeVisible();
  await waitFor(() => expect(router.state.location.pathname).toBe("/"));
  expect(requestBody).toEqual({ everywhere: false });
  expect(window.sessionStorage.getItem(draft)).toBeNull();
});

it("finishes confirmed sign-out when the reader's Files view has already unmounted", async () => {
  let signedOut = false;
  let finish!: () => void;
  const gate = new Promise<void>((resolve) => {
    finish = resolve;
  });
  server.use(
    http.post("/auth/logout", () => {
      signedOut = true;
      return new HttpResponse(null, { status: 204 });
    }),
    http.get("/api/v1/me", async () => {
      if (!signedOut) return HttpResponse.json({ user: { login: "alice" }, csrf_token: "alice" });
      await gate;
      return HttpResponse.json({ user: null, csrf_token: null });
    }),
  );
  const router = renderRoute("/pr/acme/node-client/482/analyses/6d3a2f1e-0482-4c5e-9a7b-000000000482/files");
  await screen.findByRole("navigation", { name: "Files" });
  await userEvent.click(await accountButton());
  await userEvent.click(screen.getByRole("button", { name: "Sign out" }));
  await waitFor(() => expect(screen.queryByRole("navigation", { name: "Files" })).toBeNull());
  finish();
  await waitFor(() => expect(router.state.location.pathname).toBe("/"));
});

it.each(["/prs", "/settings/account"])("keeps the mention badge on %s only for its reader", async (path) => {
  let login = "alice";
  server.use(http.get("/api/v1/me", () => HttpResponse.json({ user: { login }, csrf_token: login })));
  const client = new QueryClient();
  const router = renderRoute("/", client);
  const badge = await screen.findByRole("link", { name: /^My work, \d+ unanswered/ });
  await act(() => router.navigate(path));
  expect(badge).toHaveAccessibleName(/^My work, \d+ unanswered/);
  login = "bob";
  await act(() => client.refetchQueries({ queryKey: ["me"], exact: true }));
  await screen.findByRole("button", { name: /^bob/ });
  expect(badge).toHaveAccessibleName("My work");
});

it.each(["recovery", "before response"])(
  "preserves the replacement reader when logout discovers them %s",
  async (timing) => {
    let login = "alice";
    let finish!: () => void;
    const gate = new Promise<void>((resolve) => {
      finish = resolve;
    });
    server.use(
      http.get("/api/v1/me", () => HttpResponse.json({ user: { login }, csrf_token: login })),
      http.post("/auth/logout", async () => {
        await gate;
        return HttpResponse.json(
          { code: "unauthenticated", message: "Session already ended." },
          { status: 401 },
        );
      }),
    );
    const client = new QueryClient();
    const router = renderRoute("/settings/memcan", client);
    const sentinel = ["replacement-cache"];
    const origin = "diffpilot.comment-drafts.alice.ended";
    sessionStorage.setItem(origin, '{"line":"original"}');
    await userEvent.click(await accountButton());
    await userEvent.click(screen.getByRole("button", { name: "Sign out" }));
    await waitFor(() => expect(client.isMutating()).toBe(1));
    login = "bob";
    if (timing === "before response") {
      await act(() => client.refetchQueries({ queryKey: ["me"], exact: true }));
      await userEvent.click(await screen.findByRole("button", { name: /^bob/ }));
      expect(screen.getByRole("button", { name: "Sign out" })).toBeEnabled();
      await userEvent.click(screen.getByRole("button", { name: /^bob/ }));
      await userEvent.click(await screen.findByRole("checkbox", { name: "Show my MemCan TODOs" }));
    }
    client.setQueryData(sentinel, "keep");
    finish();
    await waitFor(() => expect(client.isMutating()).toBe(0));
    await screen.findByRole("button", { name: /^bob/ });
    expect(client.getQueryData(sentinel)).toBe("keep");
    expect(sessionStorage.getItem(origin)).toBeNull();
    expect(router.state.location.pathname).toBe("/settings/memcan");
    if (timing === "before response") {
      await userEvent.click(screen.getByRole("link", { name: "GitHub sync" }));
      expect(await screen.findByRole("alertdialog", { name: "Unsaved settings" })).toBeVisible();
    }
  },
);

it.each([
  ["alice", 204],
  ["bob", 204],
  ["alice", 401],
  ["bob", 401],
] as const)(
  "retires only the originating drafts after %s signs in and a delayed logout returns %s",
  async (login, status) => {
    let token = "old";
    let release!: () => void;
    const pending = new Promise<void>((resolve) => {
      release = resolve;
    });
    server.use(
      http.get("/api/v1/me", () =>
        HttpResponse.json({ user: { login: token === "old" ? "alice" : login }, csrf_token: token }),
      ),
      http.post("/auth/logout", async () => {
        await pending;
        return status === 401
          ? HttpResponse.json({ code: "unauthenticated", message: "Session already ended." }, { status })
          : new HttpResponse(null, { status });
      }),
    );
    const client = new QueryClient();
    const router = renderRoute("/settings/memcan", client);
    const originKeys = ["comment-drafts", "comment-posts"].map((kind) => `diffpilot.${kind}.alice.origin`);
    sessionStorage.setItem(originKeys[0]!, JSON.stringify({ old: "old draft" }));
    sessionStorage.setItem(
      originKeys[1]!,
      JSON.stringify({
        old: {
          request: { body: "old post", idempotency_key: "old-key", target: { path: "old.rs" } },
          error: "Unconfirmed",
        },
      }),
    );
    await userEvent.click(await accountButton());
    await userEvent.click(screen.getByRole("button", { name: "Sign out" }));
    await waitFor(() => expect(client.isMutating()).toBe(1));
    token = "new";
    await act(() => client.refetchQueries({ queryKey: ["me"], exact: true }));
    const openDrafts = () =>
      renderHook(() => ({
        drafts: useCommentDrafts("origin", login),
        posts: useUnresolvedPosts("origin", login),
      }));
    const replacement = openDrafts();
    const request = {
      idempotency_key: "new-key",
      body: "new post",
      target: { path: "a.rs", side: "head" as const, start_line: null, line: 1 },
    };
    act(() => {
      replacement.result.current.drafts.set("new", "new draft");
      replacement.result.current.posts[1](() => ({ new: { request, error: "Unconfirmed" } }));
    });
    replacement.unmount();
    client.setQueryData(["preserved"], true);
    try {
      release();
      await waitFor(() => expect(client.isMutating()).toBe(0));
      for (const key of originKeys) expect(sessionStorage.getItem(key)).toBeNull();
      const restored = openDrafts();
      expect(restored.result.current.drafts.get("old")).toBe("");
      expect(restored.result.current.posts[0].old).toBeUndefined();
      expect(restored.result.current.drafts.get("new")).toBe("new draft");
      expect(restored.result.current.posts[0].new?.request).toEqual(request);
      restored.unmount();
      expect(client.getQueryData(["preserved"])).toBe(true);
      expect(router.state.location.pathname).toBe("/settings/memcan");
      expect(await screen.findByRole("button", { name: new RegExp("^" + login) })).toBeEnabled();
    } finally {
      beginDraftLogout(login, () => true).revoke();
      for (const key of originKeys) sessionStorage.removeItem(key);
    }
  },
);

it.each(["profile", "unexpected"])(
  "keeps the original drafts after a %s 401 without an ended-session response",
  async (failure) => {
    const origin = "diffpilot.comment-drafts.alice.untouched";
    sessionStorage.setItem(origin, '{"line":"keep"}');
    let recover = false;
    server.use(
      http.post("/auth/logout", () => {
        recover = true;
        return failure === "profile"
          ? HttpResponse.json({ code: "csrf_rejected", message: "Changed" }, { status: 403 })
          : HttpResponse.json({ code: "internal", message: "Unexpected" }, { status: 401 });
      }),
      http.get("/api/v1/me", () =>
        recover
          ? HttpResponse.json({ code: "unauthenticated", message: "Profile unavailable" }, { status: 401 })
          : HttpResponse.json({ user: { login: "alice" }, csrf_token: "alice" }),
      ),
    );
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderRoute("/settings/memcan", client);
    await userEvent.click(await accountButton());
    await userEvent.click(screen.getByRole("button", { name: "Sign out" }));
    await waitFor(() => expect(client.isMutating()).toBe(0));
    expect(sessionStorage.getItem(origin)).toContain("keep");
    sessionStorage.removeItem(origin);
  },
);

it("retires the signed-out reader's drafts even if the following profile read fails", async () => {
  let profile: "alice" | "offline" | "anonymous" | "bob" = "alice";
  server.use(
    http.post("/auth/logout", () => {
      profile = "offline";
      return new HttpResponse(null, { status: 204 });
    }),
    http.get("/api/v1/me", () =>
      profile === "offline"
        ? HttpResponse.error()
        : HttpResponse.json({
            user: profile === "anonymous" ? null : { login: profile },
            csrf_token: profile === "anonymous" ? null : profile,
          }),
    ),
  );
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const router = renderRoute("/settings/memcan", client);
  await userEvent.click(await accountButton());
  const keys = ["comment-drafts", "comment-posts"].map((kind) => `diffpilot.${kind}.alice.logout`);
  for (const key of keys) sessionStorage.setItem(key, '{"entry":"alice"}');
  const bobKey = "diffpilot.comment-drafts.bob.logout";
  sessionStorage.setItem(bobKey, '{"entry":"bob"}');
  try {
    client.setQueryData(["preserved"], true);
    await userEvent.click(screen.getByRole("button", { name: "Sign out" }));
    await waitFor(() => expect(client.getQueryState(["me"])?.status).toBe("error"));
    for (const key of keys) expect(sessionStorage.getItem(key)).toBeNull();
    expect(router.state.location.pathname).toBe("/settings/memcan");
    expect(client.getQueryData(["preserved"])).toBe(true);
    for (profile of ["anonymous", "bob", "alice"] as const) {
      await act(() => client.refetchQueries({ queryKey: ["me"], exact: true }));
      if (profile === "anonymous") await screen.findByRole("link", { name: "Sign in with GitHub" });
      else await screen.findByRole("button", { name: new RegExp("^" + profile) });
    }
    for (const key of keys) expect(sessionStorage.getItem(key)).toBeNull();
    expect(sessionStorage.getItem(bobKey)).toContain("bob");
  } finally {
    for (const key of [...keys, bobKey]) sessionStorage.removeItem(key);
  }
});

it("discards the previous Settings reader's open navigation prompt and destination", async () => {
  let login = "alice";
  server.use(http.get("/api/v1/me", () => HttpResponse.json({ user: { login }, csrf_token: login })));
  const client = new QueryClient();
  const router = renderRoute("/settings/memcan", client);
  await userEvent.click(await screen.findByRole("checkbox", { name: "Show my MemCan TODOs" }));
  await userEvent.click(screen.getByRole("link", { name: "GitHub sync" }));
  expect(await screen.findByRole("alertdialog", { name: "Unsaved settings" })).toBeVisible();
  login = "bob";
  await act(() => client.refetchQueries({ queryKey: ["me"], exact: true }));
  await screen.findByRole("button", { name: /^bob/ });
  expect(screen.queryByRole("alertdialog")).toBeNull();
  expect([...router.state.blockers.values()].some((b) => b.state === "blocked")).toBe(false);
  expect(router.state.location.pathname).toBe("/settings/memcan");
  await userEvent.click(await screen.findByRole("checkbox", { name: "Show my MemCan TODOs" }));
  await userEvent.click(screen.getByRole("link", { name: "Account" }));
  await userEvent.click(
    within(await screen.findByRole("alertdialog")).getByRole("button", { name: "Leave without saving" }),
  );
  expect(router.state.location.pathname).toBe("/settings/account");
});

it.each(["/pr/acme/node-client/482", "/pr/acme/node-client/482/comments"])(
  "hides the open account menu on %s while the replacement reader cannot be verified",
  async (path) => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderRoute(path, client);
    await screen.findByRole("button", { name: "Questions waiting" });
    await userEvent.click(await accountButton());
    expect(screen.getByRole("button", { name: "Sign out" })).toBeVisible();
    let first = true;
    let release!: () => void;
    const pending = new Promise<void>((resolve) => {
      release = resolve;
    });
    server.use(
      http.get("/api/v1/me", async () => {
        if (first) {
          first = false;
          return HttpResponse.json({ user: { login: "bob" }, csrf_token: "bob" });
        }
        await pending;
        return HttpResponse.error();
      }),
    );
    try {
      await act(() => api.getBrowserSession());
      expect(screen.queryByRole("button", { name: /^alice/ })).toBeNull();
      expect(screen.queryByRole("button", { name: "Sign out" })).toBeNull();
    } finally {
      release();
    }
    await waitFor(() => expect(client.getQueryState(["me"])?.status).toBe("error"));
    expect(screen.queryByRole("button", { name: /^alice/ })).toBeNull();
    server.use(
      http.get("/api/v1/me", () => HttpResponse.json({ user: { login: "bob" }, csrf_token: "bob" })),
    );
    await act(() => client.refetchQueries({ queryKey: ["me"], exact: true }));
    expect(await screen.findByRole("button", { name: /^bob/ })).toBeVisible();
  },
);

it("takes the activity route's last call and pause as authoritative without fetching Settings or Codex", async () => {
  const settings = vi.fn(() => HttpResponse.json(SETTINGS));
  const codex = vi.fn(() => HttpResponse.json(unlinkedCodex));
  server.use(
    http.get("/api/v1/llm/activity", () => HttpResponse.json(idleActivity)),
    http.get("/api/v1/settings", settings),
    http.get("/api/v1/settings/codex", codex),
  );
  renderRoute("/review");
  await userEvent.click(await accountButton());
  await userEvent.click(screen.getByRole("button", { name: /^LLM activity/ }));
  expect(await screen.findByText("Idle")).toBeVisible();
  expect(screen.getByText("Last LLM call outcome unknown.")).toBeVisible();
  expect(settings).not.toHaveBeenCalled();
  expect(codex).not.toHaveBeenCalled();
});

it("keeps a reserved job activity route absent without querying legacy sources", async () => {
  const activity = vi.fn(() => new HttpResponse(null, { status: 501 }));
  const settings = vi.fn(() => HttpResponse.json(SETTINGS));
  const codex = vi.fn(() => HttpResponse.json(unlinkedCodex));
  server.use(
    http.get("/api/v1/llm/activity", activity),
    http.get("/api/v1/settings", settings),
    http.get("/api/v1/settings/codex", codex),
  );
  renderRoute("/review");
  await userEvent.click(await accountButton());
  await userEvent.click(screen.getByRole("button", { name: /^LLM activity/ }));
  expect(await screen.findByText("Job activity unavailable.")).toBeVisible();
  expect(activity).toHaveBeenCalledOnce();
  expect(settings).not.toHaveBeenCalled();
  expect(codex).not.toHaveBeenCalled();
});

it("updates the activity in the menu without rendering the shell layout again", async () => {
  let answer!: () => void;
  const ready = new Promise<void>((resolve) => {
    answer = resolve;
  });
  const pausedUntil = new Date(Date.now() + 60 * 60_000).toISOString();
  server.use(
    http.get("/api/v1/llm/activity", async () => {
      await ready;
      return HttpResponse.json({ ...idleActivity, paused_until: pausedUntil });
    }),
  );
  renderRoute("/review");
  await accountButton();
  const renders = renderShell.mock.calls.length;

  answer();
  expect(await screen.findByRole("button", { name: /^alice — LLM paused until/ })).toBeVisible();
  expect(renderShell).toHaveBeenCalledTimes(renders);
});

it("updates import counts in an idle My work tab without a new revision", async () => {
  let imported = false;
  const items = dashboardItems as unknown as ItemPage;
  server.use(
    http.get("/api/v1/dashboard/items", ({ request }) => {
      const etag = imported ? '"imports"' : '"initial"';
      if (request.headers.get("If-None-Match") === etag) return new HttpResponse(null, { status: 304 });
      return HttpResponse.json(
        {
          ...items,
          items: items.items.map((item) => ({
            ...item,
            imported_unseen: imported && item.number === 482 && item.kind === "pr" ? 2 : 0,
          })),
        },
        { headers: { ETag: etag } },
      );
    }),
  );
  vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
  try {
    renderRoute("/");
    await screen.findByRole("link", { name: /acme.*node-client.*482/i });
    imported = true;
    await act(() => vi.advanceTimersByTimeAsync(61_000));
    expect(await screen.findByRole("link", { name: "2 new GitHub decisions" })).toHaveAttribute(
      "href",
      "/pr/acme/node-client/482/comments?imported_unseen=true",
    );
  } finally {
    vi.useRealTimers();
  }
});

it("uses LLM activity events without notification opt-in and refetches only on reconnect", async () => {
  FakeEventSource.reset();
  vi.stubGlobal("EventSource", FakeEventSource);
  vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
  let answer = idleActivity;
  const read = vi.fn(() => HttpResponse.json(answer));
  server.use(http.get("/api/v1/llm/activity", read));
  try {
    renderRoute("/review");
    await userEvent.click(await accountButton());
    await userEvent.click(screen.getByRole("button", { name: /^LLM activity/ }));
    expect(await screen.findByText("Idle")).toBeVisible();
    const source = FakeEventSource.instances.find(
      ({ url }) => url === "/api/v1/events?reader=fixture-stream",
    )!;
    expect(source).toBeDefined();
    act(() => source.open());
    act(() =>
      source.emit({
        event: "llm_activity",
        data: JSON.stringify({ event: "llm_activity", activity: failedActivity }),
      }),
    );
    expect(await screen.findByText("Codex sign-in expired.")).toBeVisible();
    await act(() => vi.advanceTimersByTimeAsync(61_000));
    expect(read).toHaveBeenCalledOnce();
    answer = pausedActivity;
    act(() => source.drop());
    act(() => source.open());
    expect(await screen.findByText(/^Paused at the usage limit until/)).toBeVisible();
    expect(read).toHaveBeenCalledTimes(2);
  } finally {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  }
});
