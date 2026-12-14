import { QueryClient } from "@tanstack/react-query";
import { act, cleanup, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { HttpResponse, http } from "msw";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { FakeEventSource } from "../../__tests__/fake-event-source";
import { renderRoute, startMockServer } from "../../__tests__/screen";
import { expectTrustWording } from "../../__tests__/wording";
import type { AnalysisSummary, AnchoredAskRequest, FilesResponse, Tour } from "../../api/generated/types";
import seed from "../../mocks/files-482.json";
import { seedFor } from "../../mocks/fixtures";
import { MOVED_HEAD, setScenario } from "../../mocks/scenarios";

const server = startMockServer();
const ID = (seedFor("default", "analysis") as AnalysisSummary).id;

beforeEach(() => {
  FakeEventSource.reset();
  vi.stubGlobal("EventSource", FakeEventSource);
});
afterEach(() => {
  vi.unstubAllGlobals();
  window.localStorage.clear();
});

const user = () => userEvent.setup();
const inspector = () => screen.getByRole("complementary", { name: "Inspector" });
const askChat = () => screen.getByRole("dialog", { name: "Ask" });
const askField = () => within(askChat()).getByRole("textbox", { name: "Your question" });
const tree = () => screen.getByRole("navigation", { name: "Files" });
const inspectorHeading = () =>
  within(inspector())
    .getAllByRole("heading", { level: 2 })
    .find((h) => !h.hasAttribute("data-column-title"))!;
const fileHeading = () =>
  within(screen.getByRole("main"))
    .getAllByRole("heading", { level: 2 })
    .find((h) => !h.hasAttribute("data-column-title"))!;
const hashOf = (router: ReturnType<typeof renderRoute>) => decodeURIComponent(router.state.location.hash);

async function open(hash = "") {
  const router = renderRoute(`/pr/acme/node-client/482/analyses/${ID}/files${hash}`);
  await waitFor(() => expect(fileHeading()).toBeDefined());
  return router;
}

describe("Files view (brief §4.5)", () => {
  it("opens the first file in tree order with the file summary, and writes the file into the URL", async () => {
    const router = await open();
    expect(fileHeading()).toHaveTextContent("src/config.rs");
    expect(within(tree()).getByRole("button", { name: /config\.rs/ })).toHaveAttribute(
      "aria-current",
      "page",
    );
    expect(inspectorHeading()).toHaveTextContent("src/config.rs");
    expect(within(inspector()).getByRole("region", { name: /Flows in this file \(1\)/ })).toHaveTextContent(
      "0 of 1 ticked in Flows",
    );
    await waitFor(() => expect(hashOf(router)).toBe("#lines?file=src/config.rs&side=head"));
    expect(screen.getAllByRole("banner")[0]).toHaveTextContent("Your progress");
    expect(screen.getByRole("button", { name: "View: Files" })).toBeVisible();
    expect(inspector()).toHaveTextContent("Select lines by their numbers in the code");
    expectTrustWording(document.body.textContent ?? "");
  });

  it("restores only the admitted reader's last selection and ignores the legacy browser key", async () => {
    const selection = "#lines?file=src%2Frpc%2Fclient.rs&side=head&line=100&end=102";
    localStorage.setItem(`diffpilot.files.last.${ID}`, selection);
    let login = "alice";
    server.use(http.get("/api/v1/me", () => HttpResponse.json({ user: { login }, csrf_token: login })));
    await open();
    expect(fileHeading()).toHaveTextContent("src/config.rs");
    cleanup();
    await open(selection);
    expect(inspectorHeading()).toHaveTextContent("client.rs lines 100–102");
    cleanup();
    login = "bob";
    await open();
    expect(fileHeading()).toHaveTextContent("src/config.rs");
    cleanup();
    login = "alice";
    await open();
    expect(inspectorHeading()).toHaveTextContent("client.rs lines 100–102");
  });

  it("a permalink to lines opens them as the reader's selection; Ask is anchored to them and their one step", async () => {
    let asked: AnchoredAskRequest | null = null;
    server.use(
      http.post("/api/v1/analyses/:id/questions", async ({ request }) => {
        asked = (await request.json()) as AnchoredAskRequest;
        return HttpResponse.json(
          {
            id: "q-new",
            anchor: asked.anchor,
            step_id: "f1.6",
            text: asked.text,
            state: "pending",
            mine: true,
            answer: null,
            failure: null,
            created_at: new Date().toISOString(),
          },
          { status: 202 },
        );
      }),
    );
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head&line=100&end=102");
    expect(inspectorHeading()).toHaveTextContent("Your selection · client.rs lines 100–102");
    expect(within(inspector()).getByRole("group", { name: /^Flow 1/ })).toHaveTextContent("Step 6");
    await waitFor(() => expect(document.querySelectorAll("[data-line][data-selected-line]")).toHaveLength(3));
    await user().click(within(inspector()).getByRole("button", { name: "Ask about these lines" }));
    const field = askField();
    await waitFor(() => expect(field).toHaveFocus());
    expect(field).toHaveAttribute("placeholder", "Ask about these lines…");
    await user().type(field, "Why sleep here?{Enter}");
    await waitFor(() => expect(asked).not.toBeNull());
    expect(asked!.anchor).toEqual({
      kind: "step",
      step_id: "f1.6",
      lines: { start_line: 100, end_line: 102 },
    });
  });

  it("lines over several steps are asked about as lines, without a step (A4)", async () => {
    let asked: AnchoredAskRequest | null = null;
    server.use(
      http.post("/api/v1/analyses/:id/questions", async ({ request }) => {
        asked = (await request.json()) as AnchoredAskRequest;
        return HttpResponse.json({}, { status: 500 });
      }),
    );
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head&line=98&end=101");
    await user().click(within(inspector()).getByRole("button", { name: "Ask about these lines" }));
    await user().type(askField(), "Q?{Enter}");
    await waitFor(() => expect(asked).not.toBeNull());
    expect(asked!.anchor).toEqual({
      kind: "lines",
      path: "src/rpc/client.rs",
      side: "head",
      range: { start_line: 98, end_line: 101 },
    });
  });

  it("a hunk lists its flows and steps; Details narrows to a step; Esc goes back to the hunk, then the file", async () => {
    const router = await open("#lines?file=src%2Frpc%2Fclient.rs&side=head&line=96&end=109");
    expect(inspectorHeading()).toHaveTextContent("client.rs · hunk, lines 96–109 (+ 2 removed)");
    const flow = within(inspector()).getByRole("group", { name: /^Flow 1/ });
    expect(within(flow).getAllByRole("listitem")).toHaveLength(7);
    await user().click(within(flow).getByRole("button", { name: /^Details: Step 5/ }));
    expect(inspectorHeading()).toHaveTextContent("Step 5 of flow 1 · Retry allowed?");
    expect(within(inspector()).getByRole("button", { name: "← Back to hunk" })).toBeVisible();
    expect(hashOf(router)).toContain("step=f1.5");
    await user().keyboard("{Escape}");
    expect(inspectorHeading()).toHaveTextContent("client.rs · hunk");
    await user().keyboard("{Escape}");
    expect(inspectorHeading()).toHaveTextContent("src/rpc/client.rs");
    expect(hashOf(router)).toBe("#lines?file=src/rpc/client.rs&side=head");
  });

  it("clicking a line number selects the line; Shift+click extends; the URL holds the range", async () => {
    const router = await open("#lines?file=src%2Frpc%2Fclient.rs&side=head");
    const number = async (n: number) =>
      within(screen.getByRole("main")).findByRole("button", { name: `Select line ${n}` });
    await user().click(await number(100));
    expect(inspectorHeading()).toHaveTextContent("Your selection · client.rs line 100");
    const u = user();
    await u.keyboard("{Shift>}");
    await u.click(await number(102));
    await u.keyboard("{/Shift}");
    expect(inspectorHeading()).toHaveTextContent("Your selection · client.rs lines 100–102");
    expect(hashOf(router)).toBe("#lines?file=src/rpc/client.rs&side=head&line=100&end=102");
    // The comment composer targets the selection's last line, without taking the focus.
    expect(
      within(inspector()).getByRole("textbox", { name: "Comment on src/rpc/client.rs:102" }),
    ).not.toHaveFocus();
  });

  it("v marks the file Viewed on GitHub after confirmation, then opens the next file with focus on its header", async () => {
    await open("#lines?file=src%2Flib.rs&side=head");
    await user().keyboard("v");
    expect(screen.getByRole("button", { name: "Saving to GitHub…" })).toHaveAttribute(
      "aria-disabled",
      "true",
    );
    await waitFor(() => expect(fileHeading()).toHaveTextContent("src/rpc/client.rs"));
    // The focus moves in an effect after the next file renders.
    await waitFor(() => expect(fileHeading()).toHaveFocus());
    expect(
      screen.getByText("Marked lib.rs as viewed on GitHub. Opened the next file, client.rs."),
    ).toHaveAttribute("role", "status");
    expect(within(tree()).getByRole("button", { name: /lib\.rs/ })).toHaveTextContent("viewed on GitHub");
  });

  it("a refusal by GitHub keeps the mark and the file, and says so with Retry", async () => {
    setScenario("viewed-refused");
    await open("#lines?file=src%2Flib.rs&side=head");
    await user().click(screen.getByRole("button", { name: "Viewed" }));
    const alert = await screen.findByRole("alert");
    expect(alert.querySelector("p")).toHaveTextContent(
      /^Not saved on GitHub: GitHub refused the change\. Your mark is unchanged; try again later or mark it on GitHub\.$/,
    );
    expect(fileHeading()).toHaveTextContent("src/lib.rs");
    expect(screen.getByRole("button", { name: "Viewed" })).toHaveAttribute("aria-pressed", "false");
  });

  it("marks and unmarks another file from the sidebar without opening it", async () => {
    const router = await open("#lines?file=src%2Frpc%2Fclient.rs&side=head&line=100");
    const mark = within(tree()).getByRole("checkbox", { name: "Viewed: src/lib.rs" });
    const hash = hashOf(router);
    expect(mark).not.toBeChecked();

    await user().click(mark);
    await waitFor(() => expect(mark).toBeChecked());
    expect(tree()).toHaveTextContent("Viewed on GitHub: 4 / 13 files");
    expect(fileHeading()).toHaveTextContent("src/rpc/client.rs");
    expect(hashOf(router)).toBe(hash);

    await waitFor(() => expect(mark).not.toHaveAttribute("aria-busy"));
    mark.focus();
    await user().keyboard(" ");
    await waitFor(() => expect(mark).not.toBeChecked());
    expect(tree()).toHaveTextContent("Viewed on GitHub: 3 / 13 files");
    expect(fileHeading()).toHaveTextContent("src/rpc/client.rs");
    expect(hashOf(router)).toBe(hash);
  });

  it("keeps the active file and synchronizes its header when marked in the sidebar", async () => {
    const router = await open("#lines?file=src%2Flib.rs&side=head");
    const mark = within(tree()).getByRole("checkbox", { name: "Viewed: src/lib.rs" });
    const hash = hashOf(router);

    await user().click(mark);

    await waitFor(() => expect(mark).toBeChecked());
    expect(await screen.findByRole("button", { name: "Viewed" })).toHaveAttribute("aria-pressed", "true");
    expect(fileHeading()).toHaveTextContent("src/lib.rs");
    expect(hashOf(router)).toBe(hash);
  });

  it("shows a refused sidebar Viewed save at that row", async () => {
    setScenario("viewed-refused");
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head");
    const mark = within(tree()).getByRole("checkbox", { name: "Viewed: src/lib.rs" });

    await user().click(mark);

    const row = mark.closest("li")!;
    expect(await within(row).findByRole("alert")).toHaveTextContent("GitHub refused the change");
    expect(mark).not.toBeChecked();
    expect(fileHeading()).toHaveTextContent("src/rpc/client.rs");
  });

  it("disables a sidebar retry when the refreshed Viewed state is unknown", async () => {
    let refetch = false;
    server.use(
      http.put("/api/v1/analyses/:id/files/viewed", () => {
        refetch = true;
        return HttpResponse.json(
          { code: "github_unavailable", message: "Confirmation missing." },
          { status: 502 },
        );
      }),
      http.get("/api/v1/analyses/:id/files", () => {
        const files = structuredClone(seed) as FilesResponse;
        if (refetch) files.files.find((file) => file.path === "src/lib.rs")!.viewed = null;
        return HttpResponse.json(files);
      }),
    );
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head");
    const mark = within(tree()).getByRole("checkbox", { name: "Viewed: src/lib.rs" });
    await user().click(mark);

    const row = mark.closest("li")!;
    expect(await within(row).findByRole("alert")).toHaveTextContent("Confirmation missing.");
    await waitFor(() => expect(mark).toHaveAttribute("aria-disabled", "true"));
    expect(within(row).queryByRole("button", { name: "Retry" })).toBeNull();
  });

  it("clears a sidebar error when GitHub confirms the requested Viewed mark on reread", async () => {
    let refetch = false;
    server.use(
      http.put("/api/v1/analyses/:id/files/viewed", () => {
        refetch = true;
        return HttpResponse.json(
          { code: "github_unavailable", message: "Confirmation missing." },
          { status: 502 },
        );
      }),
      http.get("/api/v1/analyses/:id/files", () => {
        const files = structuredClone(seed) as FilesResponse;
        if (refetch) files.files.find((file) => file.path === "src/lib.rs")!.viewed = "viewed";
        return HttpResponse.json(files);
      }),
    );
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head");
    const mark = within(tree()).getByRole("checkbox", { name: "Viewed: src/lib.rs" });
    await user().click(mark);

    await waitFor(() => expect(mark).toBeChecked());
    expect(within(mark.closest("li")!).queryByRole("alert")).toBeNull();
  });

  it("a Viewed change still being saved elsewhere says so and offers Retry", async () => {
    setScenario("viewed-busy");
    await open("#lines?file=src%2Flib.rs&side=head");
    await user().click(screen.getByRole("button", { name: "Viewed" }));
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent(
      "Your previous Viewed change is still being saved. Try again in a moment.",
    );
    expect(within(alert).getByRole("button", { name: "Retry" })).toBeVisible();
  });

  it("a pull request GitHub could not read says nothing was sent, with Retry", async () => {
    setScenario("viewed-head-unread");
    await open("#lines?file=src%2Flib.rs&side=head");
    await user().click(screen.getByRole("button", { name: "Viewed" }));
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent(
      "Could not read the pull request from GitHub, so nothing was sent. Your mark is unchanged; try again.",
    );
    expect(within(alert).getByRole("button", { name: "Retry" })).toBeVisible();
  });

  it("an ended GitHub sign-in on Viewed offers Sign in again, not Retry", async () => {
    setScenario("viewed-signed-out");
    await open("#lines?file=src%2Flib.rs&side=head");
    await user().click(screen.getByRole("button", { name: "Viewed" }));
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("Your GitHub sign-in has ended. Sign in again.");
    expect(within(alert).getByRole("link", { name: "Sign in again" })).toHaveAttribute(
      "href",
      "/auth/github/login",
    );
    expect(within(alert).queryByRole("button", { name: "Retry" })).toBeNull();
  });

  it("an ended GitHub sign-in when reading the files offers Sign in again", async () => {
    server.use(
      http.get("/api/v1/analyses/:id/files", () =>
        HttpResponse.json({ code: "unauthenticated", message: "Sign in again." }, { status: 401 }),
      ),
    );
    renderRoute(`/pr/acme/node-client/482/analyses/${ID}/files`);
    expect(await screen.findByText("Sign in again.")).toBeVisible();
    expect(screen.getByRole("link", { name: "Sign in again" })).toHaveAttribute("href", "/auth/github/login");
  });

  it("the Ask limit is said in plain words", async () => {
    const limit = "You have 50 questions on this analysis, the most allowed.";
    server.use(
      http.post("/api/v1/analyses/:id/questions", () =>
        HttpResponse.json({ code: "conflict", message: limit }, { status: 409 }),
      ),
    );
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head&line=100&end=102");
    await user().click(within(inspector()).getByRole("button", { name: "Ask about these lines" }));
    const field = askField();
    await user().type(field, "Why?{Enter}");
    expect(await within(askChat()).findByRole("alert")).toHaveTextContent(new RegExp(`Not sent: ${limit}$`));
  });

  it("the toggle is disabled with the reason when the PR head moved", async () => {
    setScenario("viewed-head-moved");
    await open("#lines?file=src%2Flib.rs&side=head");
    const toggle = screen.getByRole("button", { name: "Viewed" });
    expect(toggle).toHaveAttribute("aria-disabled", "true");
    expect(toggle).toHaveAccessibleDescription(/the PR is now at d41b7a0/);
  });

  it("pr_head_changed on save re-reads the file list, so the toggle explains that the PR moved on", async () => {
    let moved = false;
    server.use(
      http.put("/api/v1/analyses/:id/files/viewed", () => {
        moved = true;
        return HttpResponse.json(
          { code: "pr_head_changed", message: "The pull request has new commits." },
          { status: 409 },
        );
      }),
      http.get("/api/v1/analyses/:id/files", () => {
        const files = structuredClone(seed) as FilesResponse;
        if (moved) files.current_head = MOVED_HEAD;
        return HttpResponse.json(files);
      }),
    );
    await open("#lines?file=src%2Flib.rs&side=head");
    await user().click(screen.getByRole("button", { name: "Viewed" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("The pull request has new commits.");
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Viewed" })).toHaveAttribute("aria-disabled", "true"),
    );
  });

  it("github_unavailable shows the server's message and re-reads the file list (the mark may have changed)", async () => {
    let reads = 0;
    server.use(
      http.put("/api/v1/analyses/:id/files/viewed", () =>
        HttpResponse.json(
          {
            code: "github_unavailable",
            message: "GitHub did not confirm the change. Reload to see your mark, then try again.",
          },
          { status: 502 },
        ),
      ),
      http.get("/api/v1/analyses/:id/files", () => {
        reads += 1;
        return HttpResponse.json(seed);
      }),
    );
    await open("#lines?file=src%2Flib.rs&side=head");
    const before = reads;
    await user().click(screen.getByRole("button", { name: "Viewed" }));
    const alert = await screen.findByRole("alert");
    expect(alert).not.toHaveTextContent("Your mark is unchanged");
    expect(alert).toHaveTextContent("GitHub did not confirm the change.");
    await waitFor(() => expect(reads).toBeGreaterThan(before));
  });

  it("a mark confirmed after the reader moved on does not take them back; another save waits for it", async () => {
    await open("#lines?file=src%2Flib.rs&side=head");
    await user().keyboard("v");
    await user().click(within(tree()).getByRole("button", { name: /metrics\.rs/ }));
    expect(fileHeading()).toHaveTextContent("src/rpc/metrics.rs");
    // While lib.rs is saving, metrics.rs cannot start its own save (its outcome would be lost).
    expect(screen.getByRole("button", { name: "Viewed" })).toHaveAttribute("aria-disabled", "true");
    await waitFor(() =>
      expect(within(tree()).getByRole("button", { name: /lib\.rs/ })).toHaveTextContent("viewed on GitHub"),
    );
    expect(fileHeading()).toHaveTextContent("src/rpc/metrics.rs");
    expect(fileHeading()).not.toHaveFocus();
  });

  it("a partial Viewed read (over 3000 files) gives GitHub's file limit as the reason", async () => {
    server.use(
      http.get("/api/v1/analyses/:id/files", () => {
        const files = structuredClone(seed) as FilesResponse;
        files.viewed_status = "partial";
        files.files = files.files.map((f) => (f.path === "src/lib.rs" ? { ...f, viewed: null } : f));
        return HttpResponse.json(files);
      }),
    );
    await open("#lines?file=src%2Flib.rs&side=head");
    expect(screen.getByRole("button", { name: "Viewed" })).toHaveAccessibleDescription(/first 3000 files/);
  });

  it("a link to a file outside the PR says so and opens the first file", async () => {
    await open("#lines?file=src%2Fnope.rs&side=head");
    expect(
      screen.getByText("This link names src/nope.rs, which is not a file of this pull request."),
    ).toHaveAttribute("role", "status");
    expect(fileHeading()).toHaveTextContent("src/config.rs");
  });

  it("s switches to the Flows view at the narrowed step", async () => {
    const router = await open("#lines?file=src%2Frpc%2Fclient.rs&side=head&line=99&step=f1.5");
    await user().keyboard("s");
    await waitFor(() =>
      expect(router.state.location.pathname).toBe(`/pr/acme/node-client/482/analyses/${ID}`),
    );
    expect(router.state.location.hash).toBe("#f1.5");
  });
});

describe("Files Inspector panels (proposal §3)", () => {
  it("flows and steps with LLM flags show the flag marker; a click opens the first strongest flag's step", async () => {
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head");
    await user().click(
      within(inspector()).getByRole("button", { name: "Go to the first red flag in flow 1" }),
    );
    await waitFor(() => expect(inspectorHeading()).toHaveTextContent("Step 5 of flow 1 · Retry allowed?"));
  });

  it("in a hunk, each step with LLM flags shows its flag marker", async () => {
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head&line=96&end=109");
    expect(
      within(inspector()).getByRole("button", { name: "Go to the first red flag on step 5" }),
    ).toBeVisible();
    expect(within(inspector()).queryByRole("button", { name: /flag on step 3$/ })).toBeNull();
  });

  it("Use as review comment translates the flag into an editable draft on its lines", async () => {
    const translated = vi.fn<(text: string) => void>();
    const posted = vi.fn();
    server.use(
      http.post("/api/v1/comment-translation", async ({ request }) => {
        const body = (await request.json()) as { text: string };
        translated(body.text);
        return HttpResponse.json({ text: "Check the retry budget." });
      }),
      http.post("/api/v1/analyses/:id/pending-review/comments", () => {
        posted();
        return new HttpResponse(null, { status: 500 });
      }),
    );
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head&line=96&end=109");
    const card = await waitFor(() => {
      const found = inspector().querySelector<HTMLElement>('[data-annotation-id="f1.5.a3"]');
      expect(found).not.toBeNull();
      return found!;
    });
    await userEvent.setup().click(await within(card).findByRole("button", { name: "Use as review comment" }));
    const composer = await within(inspector()).findByRole("textbox", { name: /^Comment on / });
    expect(composer).toHaveAccessibleName("Comment on src/rpc/client.rs:99");
    await waitFor(() =>
      expect(composer).toHaveValue("LLM-suggested — review before posting\n\nCheck the retry budget."),
    );
    expect(translated).toHaveBeenCalledOnce();
    expect(translated.mock.calls[0]?.[0]).not.toMatch(/^LLM-suggested/);
    expect(posted).not.toHaveBeenCalled();
  });

  it("a flag whose last line is folded away still opens the composer on its lines", async () => {
    const tour = seedFor("default", "tour") as Tour;
    const flag = tour.flows[0]!.steps.find((s) => s.id === "f1.5")!.llm.annotations.find(
      (a) => a.id === "f1.5.a3",
    )!;
    flag.range = { start_line: 99, end_line: 170 };
    server.use(http.get("/api/v1/analyses/:id/tour", () => HttpResponse.json(tour)));
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head&line=96&end=109");
    const card = await waitFor(() => {
      const found = inspector().querySelector<HTMLElement>('[data-annotation-id="f1.5.a3"]');
      expect(found).not.toBeNull();
      return found!;
    });
    expect(document.querySelector('[data-line="170"][data-side="head"]')).toBeNull();
    await userEvent.setup().click(await within(card).findByRole("button", { name: "Use as review comment" }));
    const composer = await within(inspector()).findByRole("textbox", { name: /^Comment on / });
    expect(composer).toHaveAccessibleName("Comment on src/rpc/client.rs:99–170");
  });

  it("the hunk list names the lines of each part in no flow, so a deletion never reads as whitespace", async () => {
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head");
    const hunks = within(inspector()).getByRole("region", { name: /^Hunks in this file/ });
    const deletion = within(hunks)
      .getAllByRole("listitem")
      .find((li) => li.textContent?.startsWith("removed lines 52–62"))!;
    expect(deletion).toHaveTextContent("flow 4 · 1 step; removed line 62: whitespace only");
    expect(deletion).not.toHaveTextContent(/step; whitespace only/);
  });

  it("a hunk with one step shows that step's sections and flags, without Details or the per-step hint", async () => {
    await open("#lines?file=src%2Fconfig.rs&side=head&line=23");
    expect(inspectorHeading()).toHaveTextContent("config.rs · hunk, line 23");
    const flags = within(inspector()).getByRole("region", { name: /^Flags \(1\)/ });
    expect(flags.querySelector("[data-flag=red]")).not.toBeNull();
    expect(within(inspector()).getByRole("region", { name: /^Behaviour/ })).toBeDefined();
    expect(within(inspector()).queryByRole("button", { name: /^Details:/ })).toBeNull();
    expect(within(inspector()).queryByRole("region", { name: /^Called by/ })).toBeNull();
    expect(inspector()).not.toHaveTextContent("pick Details on a step");
  });

  it("a hunk with several steps lists every step's flags, each naming its step, and the per-step hint", async () => {
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head&line=96&end=109");
    const flags = within(inspector()).getByRole("region", { name: /^Flags \(3\)/ });
    expect(flags).toHaveTextContent("step 5 of flow 1");
    expect(flags).toHaveTextContent("step 6 of flow 1");
    expect(flags).toHaveTextContent("step 7 of flow 1");
    expect(within(inspector()).queryByRole("region", { name: /^Behaviour/ })).toBeNull();
    expect(inspector()).toHaveTextContent("pick Details on a step");
  });

  it("a step narrowed from a hunk keeps its flow, tick and the lines it explains here, and marks them", async () => {
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head&line=99&step=f1.5");
    expect(inspectorHeading()).toHaveTextContent("Step 5 of flow 1 · Retry allowed?");
    expect(inspector()).toHaveTextContent("Explains in this hunk: line 99");
    const flow = within(inspector()).getByRole("group", { name: /^Flow 1/ });
    expect(within(flow).getAllByRole("listitem")).toHaveLength(1);
    expect(flow).toHaveTextContent("☐ not ticked in Flows");
    expect(within(flow).getByRole("button", { name: /^Open in Flows: Step 5/ })).toBeDefined();
    expect(within(inspector()).getByRole("region", { name: /^Classic diff of these lines/ })).toBeDefined();
    expect(within(inspector()).queryByRole("region", { name: /^Called by/ })).toBeNull();
    await waitFor(() =>
      expect(
        [...document.querySelectorAll("[data-line][data-selected-line]")].map((r) =>
          r.getAttribute("data-line"),
        ),
      ).toEqual(["99"]),
    );
  });

  it("the file summary is compact: per flow its steps here with ticks, a counter, and the hunks", async () => {
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head");
    const flows = within(inspector()).getByRole("region", { name: /^Flows in this file \(2\)/ });
    expect(flows).toHaveTextContent("Steps here:");
    expect(flows).toHaveTextContent("0 of 8 ticked in Flows");
    expect(within(flows).queryByRole("button", { name: /^Details:/ })).toBeNull();
    expect(flows).not.toHaveTextContent("Where these lines are explained");
    expect(within(inspector()).getByRole("region", { name: /^Hunks in this file/ })).toBeDefined();
  });

  it("a hunk in no flow titles its section without a count and gives no per-step hint", async () => {
    await open("#lines?file=src%2Frpc%2Fmetrics.rs&side=head&line=40&end=46");
    expect(within(inspector()).getByRole("region", { name: /^Flows$/ })).toBeDefined();
    expect(inspector()).not.toHaveTextContent("Flows (0)");
    expect(inspector()).not.toHaveTextContent("pick Details on a step");
    expect(inspector()).not.toHaveTextContent("the code view shows these lines as unchanged");
  });

  it("a file recognised by its path carries the classified-by-path badge in its header and the Inspector", async () => {
    await open("#lines?file=tests%2Frpc_retry.rs&side=head");
    expect(fileHeading().closest("header")).toHaveTextContent(/classified by path/i);
    expect(inspector()).toHaveTextContent(/classified by path/i);
  });
});

describe("Files code view", () => {
  it("a hunk of several steps keeps one remark label and one rating bar per step", async () => {
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head&line=96&end=109");
    await waitFor(() => expect(document.querySelectorAll("[data-highlight]").length).toBeGreaterThan(1));
    // Each label names the remarks of one step; steps 3-8 each have their own label.
    const steps = [
      ...document.querySelectorAll("[data-highlight] > :is(span, button)[aria-describedby]"),
    ].map((label) => [...new Set([...(label.textContent ?? "").matchAll(/step (\d+)\)/g)].map((m) => m[1]))]);
    for (const named of steps) expect(named.length).toBeLessThanOrEqual(1);
    for (const step of ["3", "4", "5", "6", "7", "8"])
      expect(steps.filter((named) => named[0] === step)).toHaveLength(1);
    const run = (line: number) =>
      document.querySelector(`[data-line="${line}"][data-side="head"]`)!.closest("[data-highlight]")!;
    expect(run(99)).toHaveAttribute("data-band", "high");
    expect(run(97)).toHaveAttribute("data-band", "low");
  });

  it("draws the remarks of a step on removed code on the removed rows (no ◆ means no remark)", async () => {
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head");
    await waitFor(() =>
      expect(document.querySelectorAll('[data-side="base"] [data-mark=remark]').length).toBeGreaterThan(0),
    );
    const rows = [...document.querySelectorAll('[data-side="base"] [data-mark=remark]')].map((m) =>
      m.closest("[data-line]")!.getAttribute("data-line"),
    );
    // f4.1: a consequence and two flags on removed lines 52–53.
    expect(rows).toEqual(["52", "52", "53"]);
  });

  it("a remark on removed code starting on a line not removed keeps its ◆ on its first removed line", async () => {
    const tour = seedFor("default", "tour") as Tour;
    const step = tour.flows.flatMap((f) => f.steps).find((s) => s.id === "f4.1")!;
    const remark = step.llm.annotations.find((a) => a.range.start_line === 52)!;
    // Base lines 50–51 are unchanged: the first line of the remark shown as removed is 52.
    remark.range = { ...remark.range, start_line: 50 };
    server.use(http.get("/api/v1/analyses/:id/tour", () => HttpResponse.json(tour)));
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head");
    await waitFor(() =>
      expect(document.querySelectorAll('[data-side="base"] [data-mark=remark]').length).toBeGreaterThan(0),
    );
    const rows = [...document.querySelectorAll('[data-side="base"] [data-mark=remark]')].map((m) =>
      m.closest("[data-line]")!.getAttribute("data-line"),
    );
    expect(rows).toEqual(["52", "52", "53"]);
  });

  it("the ◆ of such a remark still names the remark's own lines", async () => {
    const tour = seedFor("default", "tour") as Tour;
    const step = tour.flows.flatMap((f) => f.steps).find((s) => s.id === "f4.1")!;
    const remark = step.llm.annotations.find((a) => a.range.start_line === 53)!;
    remark.range = { start_line: 50, end_line: 54 };
    server.use(http.get("/api/v1/analyses/:id/tour", () => HttpResponse.json(tour)));
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head");
    const row = await waitFor(() => {
      const found = document.querySelector<HTMLElement>('[data-line="52"][data-side="base"]');
      expect(found?.querySelectorAll("[data-mark=remark]").length).toBe(3);
      return found!;
    });
    // One of the ◆ on line 52 is that remark's; its popover names lines 50–54, as the LLM wrote them.
    const shown = new Set<string>();
    for (const marker of row.querySelectorAll<HTMLElement>("[data-mark=remark]")) {
      await userEvent.setup().click(marker);
      for (const d of document.querySelectorAll('[role="dialog"]')) shown.add(d.textContent ?? "");
    }
    expect([...shown].some((t) => t.includes("· lines 50–54 ·"))).toBe(true);
    expect([...shown].some((t) => t.includes("· lines 52–54 ·"))).toBe(false);
  });

  it("a whitespace-only removed line is not where a remark on removed code puts its ◆", async () => {
    const tour = seedFor("default", "tour") as Tour;
    const step = tour.flows.flatMap((f) => f.steps).find((s) => s.id === "f4.1")!;
    const remark = step.llm.annotations.find((a) => a.range.start_line === 53)!;
    // Removed line 62 changed only in whitespace; the first removed line with a real change after it is 99.
    remark.range = { start_line: 62, end_line: 99 };
    server.use(http.get("/api/v1/analyses/:id/tour", () => HttpResponse.json(tour)));
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head");
    await waitFor(() =>
      expect(document.querySelector('[data-line="99"][data-side="base"] [data-mark=remark]')).not.toBeNull(),
    );
    expect(document.querySelector('[data-line="62"][data-side="base"] [data-mark=remark]')).toBeNull();
  });

  it("a selection of removed lines is marked on the removed rows", async () => {
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=base&line=102&end=103");
    await waitFor(() =>
      expect(
        [...document.querySelectorAll("[data-selected-line]")].map(
          (r) => `${r.getAttribute("data-side")}:${r.getAttribute("data-line")}`,
        ),
      ).toEqual(["base:102", "base:103"]),
    );
  });

  it("a removed block replaced in the same hunk reads as changed, not removed", async () => {
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head&line=42");
    expect(
      await within(screen.getByRole("main")).findByRole("group", {
        name: /^Changed code after line 41: 1 line/,
      }),
    ).toHaveTextContent("Changed: 1 line replaced");
  });
});

describe("Files affordances (mockup)", () => {
  it("shows the keys on the controls, how to select, and a key strip under the tree", async () => {
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head");
    const main = screen.getByRole("main");
    expect(main).toHaveTextContent("Click a hunk for its flows. Click, Shift+click or drag line numbers");
    expect(screen.getByRole("button", { name: "Viewed" }).querySelector("kbd")).toHaveTextContent("v");
    expect(screen.getByRole("button", { name: "Show old code" }).querySelector("kbd")).toHaveTextContent("d");
    expect(
      within(main)
        .getByRole("button", { name: /^Next:/ })
        .querySelector("kbd"),
    ).toHaveTextContent("j");
    expect(tree()).toHaveTextContent("j k hunk · n p file · v viewed · s Flows · ? help");
  });
});

describe("Files links and selection edge cases", () => {
  it("a link past the end of the file says so and opens the file", async () => {
    const router = await open("#lines?file=src%2Flib.rs&side=head&line=999");
    expect(
      await screen.findByText("Line 999 is outside src/lib.rs at this analysis (20 lines)."),
    ).toHaveAttribute("role", "status");
    await waitFor(() => expect(hashOf(router)).toBe("#lines?file=src/lib.rs&side=head"));
    expect(inspectorHeading()).toHaveTextContent("src/lib.rs");
    await user().click(
      await within(screen.getByRole("main")).findByRole("button", { name: "Select line 13" }),
    );
    expect(screen.queryByText(/is outside src\/lib\.rs/)).toBeNull();
  });

  it("keeps a canonical line notice in history only for its reader", async () => {
    let login = "alice";
    server.use(
      http.get("/api/v1/me", () =>
        HttpResponse.json({ user: { login }, csrf_token: login }, { headers: { "X-Stream-Reader": login } }),
      ),
    );
    const client = new QueryClient();
    const path = `/pr/acme/node-client/482/analyses/${ID}/files`;
    const router = renderRoute(path + "#lines?file=src%2Flib.rs&side=head&line=999", client);
    const notice = "Line 999 is outside src/lib.rs at this analysis (20 lines).";
    await screen.findByText(notice);
    await act(() => router.navigate(path + "#lines?file=src%2Fconfig.rs&side=head"));
    await act(() => router.navigate(-1));
    expect(await screen.findByText(notice)).toBeVisible();
    login = "bob";
    await act(() => client.refetchQueries({ queryKey: ["me"], exact: true }));
    await screen.findByRole("button", { name: /^bob/ });
    await screen.findByRole("navigation", { name: "Files" });
    expect(screen.queryByText(notice)).toBeNull();
    await act(() => router.navigate(1));
    await act(() => router.navigate(-1));
    expect(screen.queryByText(notice)).toBeNull();
    await act(() => router.navigate(path + "#lines?file=src%2Flib.rs&side=head", { state: { notice } }));
    expect(screen.queryByText(notice)).toBeNull();
  });

  it("the not-in-PR notice goes away once the reader opens another file", async () => {
    await open("#lines?file=src%2Fnope.rs&side=head");
    expect(screen.getByText(/which is not a file of this pull request/)).toBeVisible();
    await user().click(within(tree()).getByRole("button", { name: /lib\.rs/ }));
    expect(screen.queryByText(/which is not a file of this pull request/)).toBeNull();
  });

  it("Shift+click extends a linked selection, and never from a line of another file", async () => {
    const router = await open("#lines?file=src%2Frpc%2Fclient.rs&side=head&line=100&end=102");
    const number = (n: number) =>
      within(screen.getByRole("main")).findByRole("button", { name: `Select line ${n}` });
    const u = user();
    await u.keyboard("{Shift>}");
    await u.click(await number(105));
    await u.keyboard("{/Shift}");
    expect(hashOf(router)).toBe("#lines?file=src/rpc/client.rs&side=head&line=100&end=105");
    await u.click(within(tree()).getByRole("button", { name: /metrics\.rs/ }));
    await u.keyboard("{Shift>}");
    await u.click(await number(42));
    await u.keyboard("{/Shift}");
    expect(hashOf(router)).toBe("#lines?file=src/rpc/metrics.rs&side=head&line=42");
  });

  it("c on a hunk of removed lines opens the comment on its first removed line", async () => {
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=base&line=52&end=62");
    expect(inspectorHeading()).toHaveTextContent("client.rs · hunk");
    await waitFor(() => expect(document.querySelector('[data-side="base"][data-line="52"]')).not.toBeNull());
    await user().keyboard("c");
    expect(
      await within(inspector()).findByRole("textbox", { name: /^Comment on src\/rpc\/client\.rs:52/ }),
    ).toHaveFocus();
  });

  it("unreadable step ticks are said so, not shown as unticked facts", async () => {
    server.use(
      http.get("/api/v1/analyses/:id/review-state", () =>
        HttpResponse.json({ code: "internal", message: "The server failed." }, { status: 500 }),
      ),
    );
    await open("#lines?file=src%2Frpc%2Fclient.rs&side=head");
    expect(await screen.findByText(/Your step ticks could not be read/)).toBeVisible();
  });
});
