import { cleanup, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { HttpResponse, http } from "msw";
import { expect, it } from "vitest";
import { renderRoute, startMockServer } from "../../__tests__/screen";
import { unlinkedCodex, assessmentSettings } from "../../mocks/assessment";

const server = startMockServer();
it("shows a code, polls only the local endpoint, and handles quarantine without restarting login", async () => {
  let posts = 0;
  server.use(
    http.post("/api/v1/settings/codex/link", async ({ request }) => {
      posts++;
      expect(await request.json()).toEqual({ mode: "chatgpt_plan" });
      expect(request.headers.get("X-CSRF-Token")).toBeTruthy();
      return HttpResponse.json({
        user_code: "FAKE-ONLY",
        verification_url: "https://example.invalid/device",
        expires_at: new Date(Date.now() + 300_000).toISOString(),
      });
    }),
    http.get("/api/v1/settings/codex/link", () =>
      HttpResponse.json(posts ? { ...unlinkedCodex, relink_reason: "quarantined" } : unlinkedCodex),
    ),
  );
  renderRoute("/settings/llm");
  const card = await screen.findByRole("region", { name: "Codex account" });
  await userEvent.click(await within(card).findByRole("button", { name: "Link Codex account" }));
  expect(await within(card).findByText(/outcome is uncertain/)).toBeVisible();
  await waitFor(() =>
    expect(within(card).getByRole("button", { name: "Relink Codex account" })).not.toHaveAttribute(
      "aria-disabled",
    ),
  );
  expect(posts).toBe(1);
});
it("reports save failures, preserves selections and does not queue work", async () => {
  const bodies: unknown[] = [];
  server.use(
    http.get("/api/v1/settings/comment-assessment", () =>
      HttpResponse.json({
        ...assessmentSettings,
        config: { ...assessmentSettings.config, ab_prs: ["acme/node-client#482"] },
      }),
    ),
    http.put("/api/v1/settings/comment-assessment", async ({ request }) => {
      bodies.push(await request.json());
      return HttpResponse.json(
        { code: "invalid_request", message: "Settings could not be saved." },
        { status: 400 },
      );
    }),
  );
  renderRoute("/settings/review-loop");
  await screen.findByLabelText("Primary assessment method");
  const card = screen.getByRole("region", { name: "Comment assessment" });
  await userEvent.selectOptions(await within(card).findByLabelText("Primary assessment method"), "prompt_v4");
  await userEvent.click(within(card).getByRole("button", { name: "Save assessment settings" }));
  expect(await within(card).findByRole("alert")).toHaveTextContent("Settings could not be saved.");
  expect(bodies).toEqual([
    {
      config: { primary_method: "prompt_v4", ab_prs: ["acme/node-client#482"], ab_until: null },
      revision: assessmentSettings.revision,
    },
  ]);
});
it("a missing comparison is empty", async () => {
  server.use(
    http.get("/api/v1/prs/:owner/:name/:number/comments/assessment-comparison", () =>
      HttpResponse.json({ code: "not_found", message: "Not found" }, { status: 404 }),
    ),
  );
  renderRoute("/pr/acme/node-client/482/comments");
  await userEvent.click(await screen.findByText("Assessment comparison (read-only)"));
  expect(await screen.findByText("No assessment comparison yet.")).toBeVisible();
});

it.each([401, 403])("comparison authentication failure %s stays an error", async (status) => {
  server.use(
    http.get("/api/v1/prs/:owner/:name/:number/comments/assessment-comparison", () =>
      HttpResponse.json({ code: "forbidden", message: "Sign in to read this comparison." }, { status }),
    ),
  );
  renderRoute("/pr/acme/node-client/482/comments");
  await userEvent.click(await screen.findByText("Assessment comparison (read-only)"));
  expect(await screen.findByText("Sign in to read this comparison.")).toBeVisible();
  expect(screen.queryByText("No assessment comparison yet.")).toBeNull();
});
it("restores an in-flight code from GET after remount without posting", async () => {
  let posts = 0;
  const linking = { ...unlinkedCodex, state: "linking", relink_reason: null };
  server.use(
    http.get("/api/v1/settings/codex", () => HttpResponse.json(linking)),
    http.get("/api/v1/settings/codex/link", () =>
      HttpResponse.json({
        ...linking,
        challenge: {
          user_code: "RESTORED",
          verification_url: "https://example.invalid/device",
          expires_at: new Date(Date.now() + 300000).toISOString(),
        },
      }),
    ),
    http.post("/api/v1/settings/codex/link", () => {
      posts++;
      return HttpResponse.error();
    }),
  );
  renderRoute("/settings/llm");
  expect(await screen.findByText("RESTORED")).toBeVisible();
  cleanup();
  renderRoute("/settings/llm");
  expect(await screen.findByText("RESTORED")).toBeVisible();
  expect(posts).toBe(0);
});
it("conflicting settings refresh the revision without automatically replaying a stale write", async () => {
  let gets = 0;
  const bodies: unknown[] = [];
  server.use(
    http.get("/api/v1/settings/comment-assessment", () =>
      HttpResponse.json({ ...assessmentSettings, revision: gets++ ? "newer" : "initial" }),
    ),
    http.put("/api/v1/settings/comment-assessment", async ({ request }) => {
      bodies.push(await request.json());
      return HttpResponse.json(
        { code: "conflict", message: "Settings changed. Reload and try again." },
        { status: 409 },
      );
    }),
  );
  renderRoute("/settings/review-loop");
  await screen.findByLabelText("Primary assessment method");
  const card = screen.getByRole("region", { name: "Comment assessment" });
  await userEvent.selectOptions(await within(card).findByLabelText("Primary assessment method"), "prompt_v4");
  await userEvent.click(within(card).getByRole("button", { name: "Save assessment settings" }));
  expect(await within(card).findByRole("alert")).toHaveTextContent("Your edits are kept.");
  await waitFor(() => expect(gets).toBe(2));
  expect(bodies).toEqual([
    { config: { ...assessmentSettings.config, primary_method: "prompt_v4" }, revision: "initial" },
  ]);
});

it("repeated link-status reads after unlink never create another connection", async () => {
  const { api } = await import("../../api/client");
  const { sessionScope } = await api.getBrowserSession();
  expect((await api.getCodexLink(sessionScope)).state).toBe("relink_needed");
  await api.linkCodex(sessionScope);
  expect((await api.getCodexLink(sessionScope)).state).toBe("linking");
  expect((await api.getCodexLink(sessionScope)).state).toBe("linked");
  await api.unlinkCodex(sessionScope);
  expect((await api.getCodexLink(sessionScope)).state).toBe("relink_needed");
  expect((await api.getCodexLink(sessionScope)).state).toBe("relink_needed");
});

it("keeps edits through a conflicting primary and deadline change and reapplies them to the new revision", async () => {
  const changed = {
    ...assessmentSettings,
    revision: "elsewhere",
    config: {
      primary_method: "prompt_v4" as const,
      ab_until: "2026-12-01T00:00:00Z",
      ab_prs: ["acme/other#10"],
    },
  };
  let current = assessmentSettings;
  const bodies: unknown[] = [];
  server.use(
    http.get("/api/v1/settings/comment-assessment", () => HttpResponse.json(current)),
    http.put("/api/v1/settings/comment-assessment", async ({ request }) => {
      const body = await request.json();
      bodies.push(body);
      if (bodies.length === 1) {
        current = changed;
        return HttpResponse.json({ code: "conflict", message: "Reload and try again." }, { status: 409 });
      }
      if (bodies.length === 3)
        return HttpResponse.json(
          { code: "invalid_request", message: "Settings could not be saved." },
          { status: 400 },
        );
      current = { ...changed, revision: "saved", config: (body as typeof changed).config };
      return HttpResponse.json(current);
    }),
  );
  renderRoute("/settings/review-loop");
  await screen.findByLabelText("Primary assessment method");
  const card = screen.getByRole("region", { name: "Comment assessment" });
  const primary = await within(card).findByLabelText("Primary assessment method");
  const deadline = within(card).getByLabelText("Optional A/B deadline (UTC)");
  await userEvent.selectOptions(primary, "prompt_v4");
  await userEvent.type(deadline, "2026-11-30T00:00:00Z");
  await userEvent.click(within(card).getByRole("button", { name: "Save assessment settings" }));
  expect(await within(card).findByRole("alert")).toHaveTextContent("Your edits are kept.");
  expect(within(card).queryByText(/Reload/)).toBeNull();
  expect(await within(card).findByText(/Primary method changed elsewhere:.*prompt_v4/)).toBeVisible();
  expect(within(card).getByText(/A\/B deadline changed elsewhere:.*2026-12-01T00:00:00Z/)).toBeVisible();
  expect(within(card).getByText(/Selected PRs changed elsewhere:.*acme\/other#10/)).toBeVisible();
  expect(primary).toHaveValue("prompt_v4");
  expect(deadline).toHaveValue("2026-11-30T00:00:00Z");
  expect(bodies).toHaveLength(1);
  await userEvent.click(within(card).getByRole("button", { name: "Save assessment settings" }));
  expect(await screen.findByText("Assessment settings saved.")).toBeVisible();
  const savedCard = screen.getByRole("region", { name: "Comment assessment" });
  expect(bodies[1]).toEqual({
    revision: "elsewhere",
    config: { ...changed.config, ab_until: "2026-11-30T00:00:00.000Z" },
  });
  expect(within(savedCard).getByLabelText("Optional A/B deadline (UTC)")).toHaveValue(
    "2026-11-30T00:00:00.000Z",
  );
  expect(within(savedCard).queryByText(/changed elsewhere/)).toBeNull();
  const nextDeadline = within(savedCard).getByLabelText("Optional A/B deadline (UTC)");
  await userEvent.clear(nextDeadline);
  await userEvent.type(nextDeadline, "2026-11-29T00:00:00Z");
  await userEvent.click(within(savedCard).getByRole("button", { name: "Save assessment settings" }));
  expect(await screen.findByRole("alert")).toHaveTextContent("Settings could not be saved.");
  expect(screen.getByLabelText("Optional A/B deadline (UTC)")).toHaveValue("2026-11-29T00:00:00Z");
});

it("sends a write-only API key for this session and shows the active provider", async () => {
  let saved = false;
  server.use(
    http.put("/api/v1/settings/codex/sub2api", async ({ request }) => {
      expect(request.headers.get("X-CSRF-Token")).toBeTruthy();
      expect(await request.json()).toEqual({
        base_url: "https://api.example.com/v1",
        headers: [
          { name: "X-One", value: "test-one" },
          { name: "X-Two", value: "test-two" },
        ],
        api_key: "sk-test-only",
        link_generation: 0,
      });
      saved = true;
      return new HttpResponse(null, { status: 204 });
    }),
    http.get("/api/v1/settings/codex/link", () =>
      HttpResponse.json(
        saved ? { ...unlinkedCodex, mode: "sub2api", state: "linked", relink_reason: null } : unlinkedCodex,
      ),
    ),
  );
  renderRoute("/settings/llm");
  await userEvent.selectOptions(await screen.findByLabelText("Provider"), "sub2api");
  const input = screen.getByLabelText("API key");
  expect(input).toHaveAttribute("type", "password");
  await userEvent.type(input, "sk-test-only");
  await userEvent.type(screen.getByLabelText("API base URL"), "https://api.example.com/v1/");
  for (const [index, name, value] of [
    [1, "X-One", "test-one"],
    [2, "X-Two", "test-two"],
  ] as const) {
    await userEvent.click(screen.getByRole("button", { name: "Add header" }));
    await userEvent.type(screen.getByLabelText("Header name " + index), name);
    await userEvent.type(screen.getByLabelText("Header value " + index), value);
  }
  await userEvent.click(screen.getByRole("button", { name: "Add header" }));
  await userEvent.click(screen.getByRole("button", { name: "Remove header 3" }));
  await userEvent.click(screen.getByRole("button", { name: "Connect provider" }));
  expect(await screen.findByText("Connected to manual provider.")).toBeVisible();
  expect(screen.queryByDisplayValue("sk-test-only")).toBeNull();
  expect(screen.queryByDisplayValue("test-two")).toBeNull();
  expect(screen.queryByText("Codex plan")).toBeNull();
});

it("keeps the header limit accessible without accepting a ninth row", async () => {
  renderRoute("/settings/llm");
  await userEvent.selectOptions(await screen.findByLabelText("Provider"), "sub2api");
  const add = screen.getByRole("button", { name: "Add header" });
  for (let i = 0; i < 8; i++) await userEvent.click(add);
  expect(add).toHaveAttribute("aria-disabled", "true");
  await userEvent.click(add);
  expect(add).toHaveFocus();
  expect(screen.queryByLabelText("Header name 9")).toBeNull();
  await userEvent.click(screen.getByRole("button", { name: "Remove header 8" }));
  expect(add).not.toHaveAttribute("aria-disabled");
});

it("clears a rejected key and never replays an ambiguous provider change", async () => {
  let writes = 0;
  server.use(
    http.put("/api/v1/settings/codex/sub2api", () => {
      writes++;
      return HttpResponse.json(
        { code: "unavailable", message: "Check connection status." },
        { status: 503, headers: { "Retry-After": "0" } },
      );
    }),
    http.get("/api/v1/settings/codex/link", () =>
      HttpResponse.json({
        ...unlinkedCodex,
        mode: "chatgpt_plan",
        label: "existing",
        state: "linked",
        relink_reason: null,
      }),
    ),
  );
  renderRoute("/settings/llm");
  await userEvent.selectOptions(await screen.findByLabelText("Provider"), "sub2api");
  await userEvent.type(screen.getByLabelText("API key"), "sk-test-only");
  await userEvent.type(screen.getByLabelText("API base URL"), "https://api.example.com/v1/");
  await userEvent.click(screen.getByRole("button", { name: "Connect provider" }));
  expect(await screen.findByText("Check connection status.")).toBeVisible();
  expect(screen.getByLabelText("API key")).toHaveValue("");
  expect(screen.getByText(/Linked: existing/)).toBeVisible();
  expect(writes).toBe(1);
});

it("binds removal to the confirmed provider and refreshes on conflict", async () => {
  let changed = false;
  server.use(
    http.get("/api/v1/settings/codex/link", () =>
      HttpResponse.json({
        ...unlinkedCodex,
        mode: changed ? "chatgpt_plan" : "sub2api",
        label: changed ? "new account" : null,
        state: "linked",
        relink_reason: null,
        telemetry: { ...unlinkedCodex.telemetry, link_generation: changed ? 10 : 9 },
      }),
    ),
    http.delete("/api/v1/settings/codex", ({ request }) => {
      expect(new URL(request.url).searchParams.get("link_generation")).toBe("9");
      changed = true;
      return HttpResponse.json({ code: "conflict", message: "Your provider changed." }, { status: 409 });
    }),
  );
  renderRoute("/settings/llm");
  await userEvent.click(await screen.findByRole("button", { name: "Remove API key" }));
  await userEvent.click(screen.getByRole("button", { name: "Confirm removal" }));
  expect(await screen.findByText(/Linked: new account/)).toBeVisible();
  expect(screen.getByText("Your provider changed.")).toBeVisible();
  expect(screen.queryByRole("button", { name: "Confirm removal" })).toBeNull();
});

it("reports a rejected key change after refreshing to a different personal key", async () => {
  let generation = 9;
  server.use(
    http.get("/api/v1/settings/codex/link", () =>
      HttpResponse.json({
        ...unlinkedCodex,
        mode: "sub2api",
        state: "linked",
        relink_reason: null,
        telemetry: { ...unlinkedCodex.telemetry, link_generation: generation },
      }),
    ),
    http.put("/api/v1/settings/codex/sub2api", async ({ request }) => {
      expect(await request.json()).toEqual({
        base_url: "https://api.example.com/v1",
        headers: [],
        api_key: "sk-fake-only",
        link_generation: 9,
      });
      generation++;
      return HttpResponse.json({ code: "conflict", message: "Your provider changed." }, { status: 409 });
    }),
  );
  renderRoute("/settings/llm");
  await userEvent.type(await screen.findByLabelText("API key"), "sk-fake-only");
  await userEvent.type(screen.getByLabelText("API base URL"), "https://api.example.com/v1/");
  await userEvent.click(screen.getByRole("button", { name: "Connect provider" }));
  expect(await screen.findByText("Your provider changed.")).toBeVisible();
  expect(screen.getByLabelText("API key")).toHaveValue("");
});
