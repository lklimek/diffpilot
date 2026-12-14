// @vitest-environment node
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";
import { afterAll, afterEach, beforeAll, describe, expect, it } from "vitest";
import { ApiError, createApiClient, routePath } from "./client";

const BASE = "http://api.test";
const server = setupServer();
beforeAll(() => server.listen({ onUnhandledFrame: "error" }));
afterEach(() => server.resetHandlers());
afterAll(() => server.close());

const me = (token: string | null) =>
  http.get(`${BASE}/api/v1/me`, () =>
    HttpResponse.json({
      user: token ? { login: "alice", name: null, avatar_url: null, language: "en" } : null,
      csrf_token: token,
    }),
  );

describe("routePath", () => {
  it("fills and encodes path parameters", () => {
    expect(routePath("askQuestion", { id: "a 1", step_id: "f1.2" })).toBe(
      "/api/v1/analyses/a%201/steps/f1.2/questions",
    );
  });

  it("rejects a missing parameter", () => {
    expect(() => routePath("getTour", {})).toThrow(/id/);
  });
});

describe("api client", () => {
  it.each(["profile", "everywhere", "other failure"])(
    "does not confirm ordinary logout from a %s 401",
    async (failure) => {
      const client = createApiClient(BASE);
      server.use(me("current"));
      const { sessionScope } = await client.getBrowserSession();
      const ended = () => HttpResponse.json({ code: "unauthenticated", message: "Ended" }, { status: 401 });
      server.use(
        http.post(`${BASE}/auth/logout`, () => {
          if (failure === "profile")
            return HttpResponse.json({ code: "csrf_rejected", message: "Changed" }, { status: 403 });
          if (failure === "other failure")
            return HttpResponse.json({ code: "internal", message: "Unexpected" }, { status: 401 });
          return ended();
        }),
        http.get(`${BASE}/api/v1/me`, ended),
      );
      let revoked = false;
      await expect(
        client.logout({ everywhere: failure === "everywhere" }, sessionScope, () => {
          revoked = true;
        }),
      ).rejects.toMatchObject({ status: 401 });
      expect(revoked).toBe(false);
    },
  );

  it("sends the CSRF token from /api/v1/me on mutating routes", async () => {
    let header: string | null = "unset";
    server.use(
      me("tok-1"),
      http.post(`${BASE}/api/v1/pr/resolve`, ({ request }) => {
        header = request.headers.get("X-CSRF-Token");
        return HttpResponse.json({ pr: {}, commenting_available: true, analysis: null, head_moved: false });
      }),
    );
    const api = createApiClient(BASE);
    await api.resolvePr(
      { url: "https://github.com/acme/node-client/pull/482" },
      (await api.getBrowserSession()).sessionScope,
    );
    expect(header).toBe("tok-1");
  });

  it("removes a feedback value with DELETE …/feedback/{feedback_id} and the CSRF token", async () => {
    let seen: { method: string; path: string; csrf: string | null } | null = null;
    server.use(
      me("tok-1"),
      http.delete(`${BASE}/api/v1/analyses/:id/feedback/:feedback_id`, ({ request }) => {
        seen = {
          method: request.method,
          path: new URL(request.url).pathname,
          csrf: request.headers.get("X-CSRF-Token"),
        };
        return new HttpResponse(null, { status: 204 });
      }),
    );
    const api = createApiClient(BASE);
    await expect(
      api.deleteFeedback("a1", "fb 1", (await api.getBrowserSession()).sessionScope),
    ).resolves.toBeUndefined();
    expect(seen).toEqual({ method: "DELETE", path: "/api/v1/analyses/a1/feedback/fb%201", csrf: "tok-1" });
  });

  it("names a review-loop item by its per-PR number C<no> in the path, as the server reads it", async () => {
    const paths: string[] = [];
    server.use(
      me("tok-1"),
      http.post(`${BASE}/api/v1/prs/acme/node-client/482/comments/items/:item/:action`, ({ request }) => {
        paths.push(new URL(request.url).pathname);
        return HttpResponse.json({});
      }),
      http.get(`${BASE}/api/v1/prs/acme/node-client/482/comments/items/:item/context`, ({ request }) => {
        paths.push(new URL(request.url).pathname);
        return HttpResponse.json({});
      }),
    );
    const api = createApiClient(BASE);
    const pr = { repo: { owner: "acme", name: "node-client" }, number: 482 };
    const { sessionScope } = await api.getBrowserSession();
    await api.getCommentContext(pr, 14, undefined, sessionScope);
    await api.undoCommentDecision(pr, 14, { item_revision: 3 }, sessionScope);
    await api.reopenCommentItem(pr, 15, { item_revision: 1 }, sessionScope);
    await api.markCommentGate(pr, 16, { gate: "G-FUNDS", marked: true, item_revision: 2 }, sessionScope);
    expect(paths.map((path) => path.replace("/api/v1/prs/acme/node-client/482/comments/items/", ""))).toEqual(
      ["C14/context", "C14/undo", "C15/reopen", "C16/gates"],
    );
  });

  it("a 202 Accepted without a body is a success (RC3 read again, RC6 assess again)", async () => {
    server.use(
      me("tok-1"),
      http.post(
        `${BASE}/api/v1/prs/acme/node-client/482/comments/read`,
        () => new HttpResponse(null, { status: 202 }),
      ),
      http.post(
        `${BASE}/api/v1/prs/acme/node-client/482/comments/items/:item/assess`,
        () => new HttpResponse(null, { status: 202 }),
      ),
    );
    const api = createApiClient(BASE);
    const pr = { repo: { owner: "acme", name: "node-client" }, number: 482 };
    const { sessionScope } = await api.getBrowserSession();
    await expect(api.readComments(pr, sessionScope)).resolves.toBeUndefined();
    await expect(api.assessComment(pr, 14, sessionScope)).resolves.toBeUndefined();
  });

  it("distinguishes unscoped and session-scoped Tour reads", async () => {
    let header: string | null = "unset";
    server.use(
      me("tour-session"),
      http.get(`${BASE}/api/v1/analyses/:id/tour`, ({ request }) => {
        header = request.headers.get("X-CSRF-Token");
        return HttpResponse.json({});
      }),
    );
    const client = createApiClient(BASE);
    await client.getTour("a1");
    expect(header).toBeNull();
    const { sessionScope } = await client.getBrowserSession();
    await client.getTour("a1", sessionScope);
    expect(header).toBe("tour-session");
  });

  it("refreshes the CSRF token once when the server rejects it", async () => {
    const seen: (string | null)[] = [];
    const token = "same-session";
    server.use(
      http.get(`${BASE}/api/v1/me`, () => HttpResponse.json({ user: null, csrf_token: token })),
      http.post(`${BASE}/api/v1/analyses`, ({ request }) => {
        seen.push(request.headers.get("X-CSRF-Token"));
        if (seen.length === 1) {
          return HttpResponse.json({ code: "csrf_rejected", message: "Reload the page." }, { status: 403 });
        }
        return HttpResponse.json({ id: "a1" }, { status: 201 });
      }),
    );
    const api = createApiClient(BASE);
    const { sessionScope } = await api.getBrowserSession();
    const result = await api.createAnalysis(
      {
        pr: { repo: { owner: "acme", name: "node-client" }, number: 482 },
        head_sha: "0".repeat(40),
      },
      sessionScope,
    );
    expect(result.id).toBe("a1");
    expect(seen).toEqual([token, token]);
  });

  it.each([
    ["llm", (api, scope) => api.setLlm({ model: "gpt-6-sol", reasoning_effort: "low" }, scope)],
    ["llm/ask-effort", (api, scope) => api.setAskEffort("low", scope)],
    ["llm/judge-effort", (api, scope) => api.setJudgeEffort("low", scope)],
    ["llm/job-slots", (api, scope) => api.setLlmJobSlots(3, scope)],
    ["language", (api, scope) => api.setLanguage({ language: "pl" }, scope)],
  ] satisfies [string, (api: ReturnType<typeof createApiClient>, scope: number) => Promise<unknown>][])(
    "keeps an open %s form bound to its original session",
    async (route, save) => {
      let actor = { login: "alice", token: "alice-session" };
      const seen: (string | null)[] = [];
      server.use(
        http.get(`${BASE}/api/v1/me`, () =>
          HttpResponse.json({
            user: { login: actor.login, name: null, avatar_url: null, language: "en" },
            csrf_token: actor.token,
          }),
        ),
        http.put(`${BASE}/api/v1/settings/${route}`, ({ request }) => {
          const token = request.headers.get("X-CSRF-Token");
          seen.push(token);
          if (token !== actor.token) {
            return HttpResponse.json({ code: "csrf_rejected", message: "Reload." }, { status: 403 });
          }
          return HttpResponse.json({ saved: true });
        }),
      );
      const api = createApiClient(BASE);
      const { sessionScope } = await api.getBrowserSession();
      expect((await api.getBrowserSession()).sessionScope).toBe(sessionScope);

      actor = { login: "bob", token: "bob-session" };
      await expect(save(api, sessionScope)).rejects.toMatchObject({ code: "csrf_rejected" });
      await expect(save(api, sessionScope)).rejects.toMatchObject({ code: "csrf_rejected" });
      expect(seen).toEqual(["alice-session"]);

      const current = await api.getBrowserSession();
      expect(current.sessionScope).not.toBe(sessionScope);
      await expect(save(api, current.sessionScope)).resolves.toEqual({ saved: true });
      expect(seen).toEqual(["alice-session", "bob-session"]);
    },
  );

  it("retires the submitting reader before retrying private feedback", async () => {
    let actor = "first";
    const seen: (string | null)[] = [];
    let release!: () => void;
    let started!: () => void;
    const pending = new Promise<void>((resolve) => {
      release = resolve;
    });
    const sending = new Promise<void>((resolve) => {
      started = resolve;
    });
    server.use(
      http.get(`${BASE}/api/v1/me`, () => HttpResponse.json({ user: { login: actor }, csrf_token: actor })),
      http.post(`${BASE}/api/v1/analyses/a1/feedback`, async ({ request }) => {
        seen.push(request.headers.get("X-CSRF-Token"));
        started();
        await pending;
        return HttpResponse.json({ code: "csrf_rejected", message: "Reload." }, { status: 403 });
      }),
    );
    const api = createApiClient(BASE);
    const { sessionScope } = await api.getBrowserSession();
    const writing = api.postFeedback(
      "a1",
      { target: { target: "step", step_id: "s1" }, value: "correct", note: "fixture" },
      sessionScope,
    );
    await sending;
    actor = "second";
    release();
    await expect(writing).rejects.toMatchObject({ code: "csrf_rejected" });
    expect(seen).toEqual(["first"]);
  });

  it("rejects stale dashboard and PR actions before sending when the new session is already known", async () => {
    const api = createApiClient(BASE);
    server.use(me("alice"));
    const { sessionScope } = await api.getBrowserSession();
    server.use(me("bob"));
    await api.getBrowserSession();
    let writes = 0;
    server.use(
      http.all(`${BASE}/api/v1/*`, () => {
        writes++;
        return new HttpResponse(null, { status: 204 });
      }),
    );
    const pr = { repo: { owner: "acme", name: "shared" }, number: 42 };
    const key = "acme~shared~pr~42";
    for (const send of [
      () => api.resolvePr({ url: "https://github.com/acme/shared/pull/42" }, sessionScope),
      () => api.createAnalysis({ pr, head_sha: "0".repeat(40) }, sessionScope),
      () => api.readComments(pr, sessionScope),
      () => api.visitComments(pr, sessionScope),
      () => api.listCommentItems(pr, undefined, sessionScope),
      () => api.startCommentAssessment(pr, sessionScope),
      () => api.assessComment(pr, 1, sessionScope),
      () => api.undoCommentDecision(pr, 1, { item_revision: 1 }, sessionScope),
      () => api.reopenCommentItem(pr, 1, { item_revision: 1 }, sessionScope),
      () => api.skipCommentItem(pr, 1, { item_revision: 1 }, sessionScope),
      () => api.markCommentGate(pr, 1, { gate: "G-FUNDS", marked: true, item_revision: 1 }, sessionScope),
      () => api.pauseAnalysis("analysis", sessionScope),
      () => api.resumeAnalysis("analysis", sessionScope),
      () => api.setBackgroundAnalysis("analysis", false, sessionScope),
      () => api.linkCodex(sessionScope),
      () => api.snoozeDashboardItem(key, 3, sessionScope),
      () => api.wakeDashboardItem(key, sessionScope),
      () => api.watchPr(pr, sessionScope),
      () => api.unwatchPr(pr, sessionScope),
      () => api.hideDashboardMention("shared-mention", sessionScope),
      () => api.setDashboardTimeZone({ time_zone: "UTC" }, sessionScope),
    ]) {
      await expect(send()).rejects.toMatchObject({ code: "csrf_rejected" });
    }
    expect(writes).toBe(0);
  });

  it("uses the initiating session for analysis pending-review reads and writes", async () => {
    const seen: [string, string | null][] = [];
    server.use(
      http.get(`${BASE}/api/v1/me`, () =>
        HttpResponse.json({ user: { login: "alice" }, csrf_token: "synthetic-session" }),
      ),
      http.all(`${BASE}/api/v1/analyses/a1/pending-review*`, ({ request }) => {
        seen.push([request.method, request.headers.get("X-CSRF-Token")]);
        return HttpResponse.json({});
      }),
    );
    const api = createApiClient(BASE);
    const { sessionScope } = await api.getBrowserSession();
    await api.getPendingReview("a1", sessionScope);
    await api.createComment(
      "a1",
      {
        idempotency_key: "synthetic",
        target: { path: "a.ts", side: "head", start_line: null, line: 1 },
        body: "Review",
      },
      sessionScope,
    );
    await api.updateComment("a1", "comment", { body: "Edited" }, sessionScope);
    await api.deleteComment("a1", "comment", sessionScope);
    expect(seen).toEqual(["GET", "POST", "PATCH", "DELETE"].map((method) => [method, "synthetic-session"]));
  });

  it.each(["analysis", "pr"] as const)("keeps %s Ask submissions bound across CSRF refresh", async (kind) => {
    const pr = { repo: { owner: "acme", name: "node-client" }, number: 482 };
    let token = "first-session";
    const posted: (string | null)[] = [];
    server.use(
      http.get(`${BASE}/api/v1/me`, () => HttpResponse.json({ csrf_token: token, user: { login: token } })),
      http.post(`${BASE}/api/v1/*/questions`, ({ request }) => {
        posted.push(request.headers.get("X-CSRF-Token"));
        return HttpResponse.json({ code: "csrf_rejected", message: "Reload." }, { status: 403 });
      }),
    );
    const api = createApiClient(BASE);
    const { sessionScope } = await api.getBrowserSession();
    token = "second-session";
    const body = { anchor: { kind: "pr" as const }, text: "Question", context: "First draft" };
    const send = () =>
      kind === "analysis"
        ? api.askAnchored("a1", body, sessionScope)
        : api.askPrQuestion(pr, body, sessionScope);
    await expect(send()).rejects.toMatchObject({ code: "csrf_rejected" });
    await expect(send()).rejects.toMatchObject({ code: "csrf_rejected" });
    expect(posted).toEqual(["first-session"]);
  });

  it("discards a successful Ask response that finishes after the session changes", async () => {
    let token = "first-session";
    let received!: () => void;
    let finish!: () => void;
    const started = new Promise<void>((resolve) => {
      received = resolve;
    });
    const waiting = new Promise<void>((resolve) => {
      finish = resolve;
    });
    server.use(
      http.get(`${BASE}/api/v1/me`, () => HttpResponse.json({ csrf_token: token, user: { login: token } })),
      http.post(`${BASE}/api/v1/analyses/a1/questions`, async () => {
        received();
        await waiting;
        return HttpResponse.json({ id: "old-question" });
      }),
    );
    const api = createApiClient(BASE);
    const { sessionScope } = await api.getBrowserSession();
    const pending = api.askAnchored("a1", { anchor: { kind: "pr" }, text: "Question" }, sessionScope);
    await started;
    token = "second-session";
    await api.getBrowserSession();
    finish();
    await expect(pending).rejects.toMatchObject({ code: "csrf_rejected" });
  });

  it("keeps the newer browser session when concurrent identity reads finish out of order", async () => {
    let calls = 0;
    let received!: () => void;
    let finish!: () => void;
    const started = new Promise<void>((resolve) => {
      received = resolve;
    });
    const waiting = new Promise<void>((resolve) => {
      finish = resolve;
    });
    server.use(
      http.get(`${BASE}/api/v1/me`, async () => {
        const first = calls++ === 0;
        if (first) {
          received();
          await waiting;
        }
        const login = first ? "alice" : "bob";
        return HttpResponse.json({ csrf_token: login + "-session", user: { login } });
      }),
    );
    const api = createApiClient(BASE);
    const earlier = api.getBrowserSession();
    await started;
    const current = await api.getBrowserSession();
    finish();
    await expect(earlier).rejects.toMatchObject({ code: "csrf_rejected" });
    expect(api.currentSessionScope()).toBe(current.sessionScope);
  });

  it("refreshes the identity after a private read reports an expired browser session", async () => {
    let signedIn = true;
    server.use(
      http.get(`${BASE}/api/v1/me`, () =>
        HttpResponse.json(
          signedIn
            ? { csrf_token: "first-session", user: { login: "alice" } }
            : { csrf_token: null, user: null },
        ),
      ),
      http.get(`${BASE}/api/v1/analyses/a1/questions`, () =>
        HttpResponse.json({ code: "unauthenticated", message: "Sign in." }, { status: 401 }),
      ),
    );
    const api = createApiClient(BASE);
    const { sessionScope } = await api.getBrowserSession();
    signedIn = false;
    await expect(api.listQuestions("a1", sessionScope)).rejects.toMatchObject({ code: "unauthenticated" });
    expect(api.currentSessionScope()).not.toBe(sessionScope);
  });

  it("passes query parameters of range routes", async () => {
    let url = "";
    server.use(
      me("fixture"),
      http.get(`${BASE}/api/v1/analyses/:id/lines`, ({ request }) => {
        url = request.url;
        return HttpResponse.json({});
      }),
    );
    const api = createApiClient(BASE);
    await api.getLines(
      "a1",
      { path: "src/a b.rs", side: "head", from: 3, to: 9 },
      (await api.getBrowserSession()).sessionScope,
    );
    const query = new URL(url).searchParams;
    expect([query.get("path"), query.get("side"), query.get("from"), query.get("to")]).toEqual([
      "src/a b.rs",
      "head",
      "3",
      "9",
    ]);
  });

  it("turns an error body into an ApiError with code, status and plain message", async () => {
    server.use(
      http.get(`${BASE}/api/v1/analyses/:id/tour`, () =>
        HttpResponse.json(
          { code: "analysis_not_finished", message: "The analysis has not finished." },
          { status: 409 },
        ),
      ),
    );
    const error = await createApiClient(BASE)
      .getTour("a1")
      .catch((e: unknown) => e);
    expect(error).toBeInstanceOf(ApiError);
    expect(error).toMatchObject({
      status: 409,
      code: "analysis_not_finished",
      message: "The analysis has not finished.",
    });
  });

  it("reports a non-JSON error as internal without leaking the body", async () => {
    server.use(
      http.get(`${BASE}/api/v1/me`, () => new HttpResponse("<html>stack trace</html>", { status: 502 })),
    );
    const error = await createApiClient(BASE)
      .getMe()
      .catch((e: unknown) => e);
    expect(error).toMatchObject({ status: 502, code: "internal" });
    expect((error as ApiError).message).not.toContain("stack trace");
  });

  it("reports an unreachable server as an ApiError", async () => {
    server.use(http.get(`${BASE}/api/v1/me`, () => HttpResponse.error()));
    const error = await createApiClient(BASE)
      .getMe()
      .catch((e: unknown) => e);
    expect(error).toBeInstanceOf(ApiError);
    expect(error).toMatchObject({ status: 0, code: "internal" });
  });

  describe("a busy server (503 unavailable)", () => {
    const BUSY = "The server is busy. Try again in a moment.";
    /** Answers `unavailable` with `retryAfter` the first `busyTimes` calls, then `ok`; counts calls. */
    const busyThen = (busyTimes: number, retryAfter: string, ok: () => Response) => {
      const calls: number[] = [];
      const respond = () => {
        calls.push(Date.now());
        if (calls.length <= busyTimes) {
          return HttpResponse.json(
            { code: "unavailable", message: BUSY },
            { status: 503, headers: { "Retry-After": retryAfter } },
          );
        }
        return ok();
      };
      return { calls, respond };
    };

    it("retries an idempotent GET once after the Retry-After delay", async () => {
      const busy = busyThen(1, "1", () => HttpResponse.json({ ticked_steps: [], last_viewed: null }));
      server.use(me("fixture"), http.get(`${BASE}/api/v1/analyses/:id/review-state`, busy.respond));
      const api = createApiClient(BASE);
      await expect(api.getReviewState("a1", (await api.getBrowserSession()).sessionScope)).resolves.toEqual({
        ticked_steps: [],
        last_viewed: null,
      });
      expect(busy.calls).toHaveLength(2);
      const [first = 0, second = 0] = busy.calls;
      expect(second - first).toBeGreaterThanOrEqual(900);
    });

    it("retries PUT and DELETE once", async () => {
      const put = busyThen(1, "0", () => new HttpResponse(null, { status: 204 }));
      const del = busyThen(1, "0", () => new HttpResponse(null, { status: 204 }));
      server.use(
        me("tok-1"),
        http.put(`${BASE}/api/v1/analyses/:id/review-state`, put.respond),
        http.delete(`${BASE}/api/v1/analyses/:id/feedback/:feedback_id`, del.respond),
      );
      const api = createApiClient(BASE);
      const { sessionScope } = await api.getBrowserSession();
      await api.putReviewState("a1", { ticked_steps: [], last_viewed: null }, sessionScope);
      await api.deleteFeedback("a1", "fb-1", sessionScope);
      expect(put.calls).toHaveLength(2);
      expect(del.calls).toHaveLength(2);
    });

    it("gives up after one retry with the server's sentence", async () => {
      const busy = busyThen(2, "0", () => HttpResponse.json({}));
      server.use(http.get(`${BASE}/api/v1/analyses/:id/tour`, busy.respond));
      const error = await createApiClient(BASE)
        .getTour("a1")
        .catch((e: unknown) => e);
      expect(error).toMatchObject({ status: 503, code: "unavailable", message: BUSY });
      expect(busy.calls).toHaveLength(2);
    });

    it("never retries a POST and shows the server's sentence", async () => {
      const busy = busyThen(1, "0", () => HttpResponse.json({}));
      server.use(me("tok-1"), http.post(`${BASE}/api/v1/pr/resolve`, busy.respond));
      const api = createApiClient(BASE);
      const error = await api
        .resolvePr(
          { url: "https://github.com/acme/node-client/pull/482" },
          (await api.getBrowserSession()).sessionScope,
        )
        .catch((e: unknown) => e);
      expect(error).toBeInstanceOf(ApiError);
      expect(error).toMatchObject({ status: 503, code: "unavailable", message: BUSY });
      expect(busy.calls).toHaveLength(1);
    });
  });
});
