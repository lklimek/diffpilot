import { QueryClient } from "@tanstack/react-query";
import { act, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";
import { renderRoute, startMockServer } from "../../__tests__/screen";
import { expectTrustWording } from "../../__tests__/wording";
import { setScenario } from "../../mocks/scenarios";

const server = startMockServer();
const region = (name: string | RegExp) => screen.findByRole("region", { name });

/** The signed-out Home: Settings shows its own sign-in card until the route change commits, so wait for it to go. */
async function expectSignedOutHome(router: ReturnType<typeof renderRoute>) {
  await waitFor(() => {
    expect(router.state.location.pathname).toBe("/");
    expect(screen.queryByRole("heading", { level: 1, name: "Account" })).toBeNull();
  });
  expect(await screen.findByRole("link", { name: "Sign in with GitHub" })).toBeVisible();
}

describe("Settings (brief §4.4)", () => {
  it("shows the latest LLM outcome and the language on LLM & usage", async () => {
    renderRoute("/settings/llm");
    const llm = await region("Last LLM call");
    expect(within(llm).getByText(/^Succeeded/)).toBeVisible();
    expect(screen.getByLabelText(/written in/)).toHaveValue("en");
    expectTrustWording(document.body.textContent ?? "");
  });

  it("LLM not working: the plain message", async () => {
    setScenario("llm-error");
    renderRoute("/settings/llm");
    const llm = await region("Last LLM call");
    expect(await within(llm).findByText(/^Failed/)).toBeVisible();
    expect(llm).toHaveTextContent("The LLM provider's usage limit was reached.");
  });

  it("Test LLM sends a CSRF POST with no browser model or secret, prevents duplicates and surfaces upstream failure", async () => {
    let testRequests = 0;
    let csrf: string | null = null;
    let rawBody = "";
    let release!: () => void;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    const linked = {
      telemetry: {
        link_generation: 1,
        linked_at: "2026-12-18T10:00:00Z",
        primary: null,
        secondary: null,
        tokens_today: null,
        tokens_month: null,
        live_containers: [],
      },
      challenge: null,
      mode: "sub2api",
      state: "linked",
      relink_reason: null,
      label: "https://api.example/v1",
      plan: null,
      paused_until: null,
      last_call: null,
    };
    const failureMsg =
      "The selected model is unavailable for your provider account (HTTP 400, model_unavailable).";
    let failedCall: { at: string; status: { state: "not_working"; message: string } } | null = null;
    server.use(
      http.get("/api/v1/settings/codex/link", () => HttpResponse.json({ ...linked, last_call: failedCall })),
      http.get("/api/v1/settings", () =>
        HttpResponse.json({
          llm_selection: {
            models: [
              { id: "gpt-6.2-sol", label: "Sol 6.2" },
              { id: "gpt-6.1-sol", label: "Sol 6.1" },
            ],
            efforts: ["low", "medium", "high"],
            current: { model: "gpt-6.2-sol", reasoning_effort: "high" },
            judge_effort: "low",
            ask_effort: "medium",
            changed_by: "alice",
            changed_at: "2026-12-18T09:00:00Z",
          },
          llm_job_slots: 1,
          llm_usage: { today: null, last_7_days: null, this_month: null },
          llm_status: failedCall,
          memcan_status: { state: "not_checked", last_success_at: null },
          language: "en",
          app_installations: [],
          repos: [],
          controlled_owners: { owners: [], changed_by: null, changed_at: null },
        }),
      ),
      http.post("/api/v1/settings/llm/test", async ({ request }) => {
        testRequests++;
        csrf = request.headers.get("X-CSRF-Token");
        rawBody = await request.text();
        await gate;
        const at = "2026-12-18T12:00:00Z";
        failedCall = { at, status: { state: "not_working", message: failureMsg } };
        return HttpResponse.json({
          at,
          mode: "sub2api",
          model: "gpt-6.2-sol",
          duration_ms: 180,
          status: {
            state: "not_working",
            message: failureMsg,
            diagnostic: { code: "model_unavailable", http_status: 400, upstream_code: "model_unavailable" },
          },
        });
      }),
    );

    renderRoute("/settings/llm");
    const llm = await region("Last LLM call");
    const button = await within(llm).findByRole("button", { name: "Test LLM" });
    await waitFor(() => expect(button).not.toHaveAttribute("aria-disabled"));
    await userEvent.click(button);
    // Double-click while running must not fire a second request.
    const busy = await within(llm).findByRole("button", { name: "Testing LLM…" });
    expect(busy).toHaveAttribute("aria-disabled", "true");
    await userEvent.click(busy);
    expect(testRequests).toBe(1);
    expect(csrf).not.toBeNull();
    expect(rawBody).toBe("");

    release();
    expect(await within(llm).findByRole("alert")).toHaveTextContent(failureMsg);
    await waitFor(() => expect(llm).toHaveTextContent(/^Last LLM callFailed/));
    expectTrustWording(document.body.textContent ?? "");
  });

  it("Test LLM updates the Last LLM call tile after refetch through the default local mocks", async () => {
    renderRoute("/settings/llm");
    const llm = await region("Last LLM call");
    // Link via manual provider in the default MSW mocks so Test LLM is enabled.
    await userEvent.selectOptions(await screen.findByLabelText("Provider"), "sub2api");
    await userEvent.type(await screen.findByLabelText("API base URL"), "https://api.example.com/v1");
    await userEvent.type(await screen.findByLabelText("API key"), "sk-fake-only");
    await userEvent.click(screen.getByRole("button", { name: "Connect provider" }));
    const button = await within(llm).findByRole("button", { name: "Test LLM" });
    await waitFor(() => expect(button).not.toHaveAttribute("aria-disabled"));
    await userEvent.click(button);
    await waitFor(() => expect(within(llm).getByRole("status")).toHaveTextContent(/Test succeeded/));
    await waitFor(() => expect(llm).toHaveTextContent(/^Last LLM callSucceeded/));
  });

  it("installations not checked: said plainly, the rest still shown", async () => {
    setScenario("installations-not-checked");
    renderRoute("/settings/github-sync");
    const app = await region("GitHub App");
    expect(app).toHaveTextContent("GitHub App installations: not checked. Signing in again may help.");
    expect(within(app).getByRole("link", { name: "Sign in with GitHub" })).toHaveAttribute(
      "href",
      "/auth/github/login",
    );
    expect(await region("Scope")).toBeVisible();
  });

  it("repository settings not known yet: a neutral note, not an error", async () => {
    const notKnown =
      "Not known yet: the repository settings are read during an analysis and appear once one has run.";
    server.use(
      http.get("/api/v1/repos/:owner/:name/settings", () =>
        HttpResponse.json({ code: "analysis_not_finished", message: notKnown }, { status: 409 }),
      ),
    );
    renderRoute("/settings/repositories?repo=acme%2Fnode-client");
    const note = await screen.findByText(notKnown);
    expect(note).toHaveAttribute("role", "status");
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("no LLM call yet is distinct from a failed call", async () => {
    setScenario("llm-unknown");
    renderRoute("/settings/llm");
    expect(await region("Last LLM call")).toHaveTextContent("No LLM call yet.");
    expect(screen.getByLabelText(/written in/)).toHaveValue("pl");
  });

  it("changing the language saves it", async () => {
    renderRoute("/settings/llm");
    await userEvent.selectOptions(await screen.findByLabelText(/written in/), "pl");
    await waitFor(() => expect(screen.getByLabelText(/written in/)).toHaveValue("pl"));
    await waitFor(() => expect(screen.getByLabelText(/written in/)).toBeEnabled());
  });

  it("an unknown repository stays in the URL until another row is chosen", async () => {
    const router = renderRoute("/settings?repo=acme/unknown");
    expect(await screen.findByText("Repository acme/unknown not found in this installation.")).toBeVisible();
    expect(screen.getByRole("table", { name: "Repositories" })).toBeVisible();
    expect(screen.queryByRole("region", { name: /Analysis rules for/ })).toBeNull();
    expect(router.state.location.search).toBe("?repo=acme/unknown");
    await userEvent.click(
      screen.getByRole("button", { name: /^Show analysis rules for acme\/node-client$/ }),
    );
    expect(await region("Analysis rules for acme/node-client")).toBeVisible();
    expect(router.state.location.search).toBe("?repo=acme%2Fnode-client");
  });

  it("settings cannot be read: plain error", async () => {
    server.use(
      http.get("/api/v1/settings", () =>
        HttpResponse.json(
          { code: "internal", message: "Something went wrong on the server." },
          { status: 500 },
        ),
      ),
    );
    renderRoute("/settings/llm");
    expect(await screen.findByRole("alert")).toHaveTextContent("Something went wrong on the server.");
  });

  it("signed out: the sign-in card instead of settings", async () => {
    setScenario("signed-out");
    renderRoute("/settings");
    expect(await screen.findByRole("link", { name: "Sign in with GitHub" })).toBeVisible();
    expect(screen.queryByRole("region", { name: "LLM status" })).toBeNull();
  });
});

it("Sign out ends the session, clears this login's drafts and shows the signed-out Home", async () => {
  window.sessionStorage.setItem("diffpilot.comment-drafts.alice.a1", JSON.stringify({ k: "mine" }));
  window.sessionStorage.setItem("diffpilot.comment-posts.alice.a1", JSON.stringify({}));
  window.sessionStorage.setItem("diffpilot.comment-drafts.bob.a1", JSON.stringify({ k: "bob's" }));
  let body: unknown;
  let csrf: string | null = null;
  server.events.on("request:start", async ({ request }) => {
    if (new URL(request.url).pathname === "/auth/logout") {
      csrf = request.headers.get("X-CSRF-Token");
      body = await request.clone().json();
    }
  });
  const router = renderRoute("/settings");
  await userEvent.click(await screen.findByRole("button", { name: /^alice/ }));
  await userEvent.click(screen.getByRole("button", { name: "Sign out" }));
  await expectSignedOutHome(router);
  expect(body).toEqual({ everywhere: false });
  expect(csrf).not.toBeNull();
  expect(window.sessionStorage.getItem("diffpilot.comment-drafts.alice.a1")).toBeNull();
  expect(window.sessionStorage.getItem("diffpilot.comment-posts.alice.a1")).toBeNull();
  expect(window.sessionStorage.getItem("diffpilot.comment-drafts.bob.a1")).toContain("bob's");
  window.sessionStorage.clear();
});

it("Sign out everywhere, once confirmed, ends every session and shows the signed-out Home", async () => {
  window.sessionStorage.setItem("diffpilot.comment-drafts.alice.a1", JSON.stringify({ k: "mine" }));
  const bodies: unknown[] = [];
  server.events.on("request:start", async ({ request }) => {
    if (new URL(request.url).pathname === "/auth/logout") bodies.push(await request.clone().json());
  });
  const router = renderRoute("/settings");
  const account = await region("GitHub sign-in");
  await userEvent.click(within(account).getByRole("button", { name: "Sign out everywhere" }));
  expect(bodies).toEqual([]);
  await userEvent.click(within(account).getByRole("button", { name: "Yes, sign out everywhere" }));
  await expectSignedOutHome(router);
  expect(bodies).toEqual([{ everywhere: true }]);
  expect(window.sessionStorage.getItem("diffpilot.comment-drafts.alice.a1")).toBeNull();
  window.sessionStorage.clear();
});

it("keeps a confirmed Sign out everywhere successful when the profile recovers after an outage", async () => {
  let profile = "alice";
  server.use(
    http.post("/auth/logout", () => {
      profile = "offline";
      return new HttpResponse(null, { status: 204 });
    }),
    http.get("/api/v1/me", () =>
      profile === "offline"
        ? HttpResponse.error()
        : HttpResponse.json(
            profile === "alice"
              ? { user: { login: "alice" }, csrf_token: "alice" }
              : { user: null, csrf_token: null },
          ),
    ),
  );
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  renderRoute("/settings", client);
  const account = await region("GitHub sign-in");
  await userEvent.click(within(account).getByRole("button", { name: "Sign out everywhere" }));
  await userEvent.click(within(account).getByRole("button", { name: "Yes, sign out everywhere" }));
  await waitFor(() => expect(client.getQueryState(["me"])?.status).toBe("error"));
  await waitFor(() => expect(client.isMutating()).toBe(0));
  profile = "anonymous";
  await act(() => client.refetchQueries({ queryKey: ["me"], exact: true }));
  expect(await screen.findByRole("link", { name: "Sign in with GitHub" })).toBeVisible();
  expect(screen.queryByText(/Not signed out/)).toBeNull();
});

it("Sign out of a session that already ended (401) still clears the drafts and shows the signed-out Home", async () => {
  window.sessionStorage.setItem("diffpilot.comment-drafts.alice.a1", JSON.stringify({ k: "mine" }));
  server.use(
    http.post("/auth/logout", () => {
      setScenario("signed-out");
      return HttpResponse.json({ code: "unauthenticated", message: "Sign in again." }, { status: 401 });
    }),
  );
  const router = renderRoute("/settings");
  await userEvent.click(await screen.findByRole("button", { name: /^alice/ }));
  await userEvent.click(screen.getByRole("button", { name: "Sign out" }));
  await expectSignedOutHome(router);
  expect(window.sessionStorage.getItem("diffpilot.comment-drafts.alice.a1")).toBeNull();
  window.sessionStorage.clear();
});

it("Sign out everywhere on an ended session (401) does not pass for success: the tokens were not revoked", async () => {
  const draft = "diffpilot.comment-drafts.alice.ended";
  sessionStorage.setItem(draft, '{"line":"keep"}');
  server.use(
    http.post("/auth/logout", () => {
      setScenario("signed-out");
      return HttpResponse.json({ code: "unauthenticated", message: "Sign in again." }, { status: 401 });
    }),
  );
  renderRoute("/settings");
  const account = await region("GitHub sign-in");
  await userEvent.click(within(account).getByRole("button", { name: "Sign out everywhere" }));
  await userEvent.click(within(account).getByRole("button", { name: "Yes, sign out everywhere" }));
  // Whatever screen follows, the user must learn that revocation is unconfirmed and how to retry.
  expect(await screen.findByRole("alert")).toHaveTextContent(/sign in/i);
  expect(screen.getByRole("alert")).toHaveTextContent(
    "This session has ended. We could not confirm sign-out on other devices or revocation of personal access tokens. Sign in and choose Sign out everywhere again.",
  );
  expect(sessionStorage.getItem(draft)).toContain("keep");
  sessionStorage.removeItem(draft);
  window.sessionStorage.clear();
});

it("Sign out that fails otherwise keeps everything and says so", async () => {
  window.sessionStorage.setItem("diffpilot.comment-drafts.alice.a1", JSON.stringify({ k: "mine" }));
  server.use(
    http.post("/auth/logout", () =>
      HttpResponse.json({ code: "internal", message: "The server failed." }, { status: 500 }),
    ),
  );
  const router = renderRoute("/settings");
  await userEvent.click(await screen.findByRole("button", { name: /^alice/ }));
  await userEvent.click(screen.getByRole("button", { name: "Sign out" }));
  expect(await screen.findByRole("alert")).toHaveTextContent("Not signed out");
  expect(router.state.location.pathname).toBe("/settings/account");
  expect(window.sessionStorage.getItem("diffpilot.comment-drafts.alice.a1")).toContain("mine");
  window.sessionStorage.clear();
});
