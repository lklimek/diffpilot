import { act, cleanup, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { HttpResponse, http } from "msw";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { FakeEventSource } from "../../__tests__/fake-event-source";
import { renderRoute, startMockServer } from "../../__tests__/screen";
import { expectTrustWording } from "../../__tests__/wording";
import type { AnalysisSummary } from "../../api/generated/types";
import { seedFor } from "../../mocks/fixtures";
import { setScenario } from "../../mocks/scenarios";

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

const heading = () => screen.findByRole("heading", { level: 1, name: "Dependencies" });
async function openTree() {
  const button = screen.queryByRole("button", { name: "Hide dependency tree" });
  if (!button) await userEvent.click(await screen.findByRole("button", { name: "Inspect dependency tree" }));
}
const repositories = async () => {
  await openTree();
  return screen.findByRole("list", { name: "Repositories" });
};

describe("Dependencies view (brief 2026-11-20, plan U1–U3)", () => {
  it("is the third view of the review: the menu names it and the tree opens with this repository", async () => {
    renderRoute(`/pr/acme/node-client/482/analyses/${ID}/deps`);
    await heading();
    expect(screen.getByRole("button", { name: "View: Dependencies" })).toBeVisible();
    const list = await repositories();
    expect(within(list).getByRole("button", { name: /^acme\/node-client/ })).toHaveAttribute(
      "aria-expanded",
      "true",
    );
    expect(within(list).getByRole("button", { name: /^node-client/ })).toHaveTextContent("212 lines changed");
    expectTrustWording(document.body.textContent ?? "");
  });

  it("the Files view's menu leads here", async () => {
    const router = renderRoute(`/pr/acme/node-client/482/analyses/${ID}/files`);
    await userEvent.click(await screen.findByRole("button", { name: "View: Files" }));
    await userEvent.click(screen.getByRole("menuitemradio", { name: "Dependencies" }));
    await waitFor(() =>
      expect(router.state.location.pathname).toBe(`/pr/acme/node-client/482/analyses/${ID}/deps`),
    );
    await heading();
  });

  it("a fact's line in a file of the pull request opens the Files view at that line", async () => {
    setScenario("deps-multi");
    const router = renderRoute(`/pr/acme/node-client/482/analyses/${ID}/deps`);
    await repositories();
    await userEvent.click(screen.getByRole("link", { name: "src/rpc/error.rs:12" }));
    await waitFor(() =>
      expect(router.state.location.pathname).toBe(`/pr/acme/node-client/482/analyses/${ID}/files`),
    );
    expect(decodeURIComponent(router.state.location.hash)).toBe(
      "#lines?file=src/rpc/error.rs&side=head&line=12",
    );
  });

  it("a line in a file the pull request does not change opens on GitHub at the head commit", async () => {
    setScenario("deps-multi");
    renderRoute(`/pr/acme/node-client/482/analyses/${ID}/deps`);
    await repositories();
    const tour = seedFor("default", "tour") as { analysis: { pr: { head_sha: string } } };
    const def = screen.getByRole("link", { name: "crates/node-proto/src/event.rs:8" });
    expect(def).toHaveAttribute(
      "href",
      `https://github.com/acme/node-client/blob/${tour.analysis.pr.head_sha}/crates/node-proto/src/event.rs#L8`,
    );
    expect(def).toHaveAttribute("target", "_blank");
  });

  it("a line of a PR file the Files view does not render (generated Cargo.lock) opens on GitHub", async () => {
    setScenario("deps-multi");
    renderRoute(`/pr/acme/node-client/482/analyses/${ID}/deps`);
    const list = await repositories();
    await userEvent.click(within(list).getByRole("button", { name: /^acme\/node-sdk/ }));
    await userEvent.click(within(list).getByRole("button", { name: /^rpc-types/ }));
    const tour = seedFor("default", "tour") as { analysis: { pr: { head_sha: string } } };
    const lock = screen.getByRole("link", { name: "Cargo.lock:30" });
    expect(lock).toHaveAttribute(
      "href",
      `https://github.com/acme/node-client/blob/${tour.analysis.pr.head_sha}/Cargo.lock#L30`,
    );
    expect(lock).toHaveAttribute("target", "_blank");
    expect(lock).toHaveAccessibleDescription(/on GitHub at the analysed commit \(new tab\)/);
  });

  it("a flow link opens the flow in the Flows view", async () => {
    const router = renderRoute(`/pr/acme/node-client/482/analyses/${ID}/deps`);
    await repositories();
    await userEvent.click(screen.getByRole("link", { name: "Send an RPC request with retry" }));
    await waitFor(() => expect(router.state.location.hash).toBe("#f1"));
    expect(router.state.location.pathname).toBe(`/pr/acme/node-client/482/analyses/${ID}`);
  });

  it("remembers opened and closed levels per analysis", async () => {
    setScenario("deps-multi");
    renderRoute(`/pr/acme/node-client/482/analyses/${ID}/deps`);
    const list = await repositories();
    await userEvent.click(within(list).getByRole("button", { name: /^acme\/node-sdk/ }));
    await userEvent.click(within(list).getByRole("button", { name: /^acme\/node-client/ }));
    document.body.innerHTML = "";
    renderRoute(`/pr/acme/node-client/482/analyses/${ID}/deps`);
    const again = await repositories();
    expect(within(again).getByRole("button", { name: /^acme\/node-sdk/ })).toHaveAttribute(
      "aria-expanded",
      "true",
    );
    expect(within(again).getByRole("button", { name: /^acme\/node-client/ })).toHaveAttribute(
      "aria-expanded",
      "false",
    );
  });

  it("opens another reader's dependency tree at its own default levels", async () => {
    setScenario("deps-multi");
    const route = `/pr/acme/node-client/482/analyses/${ID}/deps`;
    renderRoute(route);
    const list = await repositories();
    await userEvent.click(within(list).getByRole("button", { name: /^acme\/node-sdk/ }));
    cleanup();
    server.use(
      http.get("/api/v1/me", () => HttpResponse.json({ user: { login: "bob" }, csrf_token: "bob" })),
    );
    renderRoute(route);
    expect(within(await repositories()).getByRole("button", { name: /^acme\/node-sdk/ })).toHaveAttribute(
      "aria-expanded",
      "false",
    );
  });

  it("not_rust: the sentence only, no tree", async () => {
    setScenario("deps-not-rust");
    renderRoute(`/pr/acme/node-client/482/analyses/${ID}/deps`);
    await openTree();
    expect(
      await screen.findByText(
        "Cargo dependency tree is unavailable. No Cargo.toml was found at the reviewed revision.",
      ),
    ).toBeVisible();
    expect(screen.queryByRole("list", { name: "Repositories" })).toBeNull();
  });

  it("a read error says so and Retry reads again (nothing is shown as checked)", async () => {
    setScenario("deps-error");
    renderRoute(`/pr/acme/node-client/482/analyses/${ID}/deps`);
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "The dependencies could not be read: The repository could not be read. Try again in a minute.",
    );
    setScenario("deps-multi");
    await userEvent.click(screen.getByRole("button", { name: "Retry" }));
    await repositories();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("an unfinished dependencies response keeps the query and fragment on its progress page", async () => {
    server.use(
      http.get("/api/v1/analyses/:id/dependencies", () =>
        HttpResponse.json({ code: "analysis_not_finished", message: "Not finished." }, { status: 409 }),
      ),
    );
    const router = renderRoute(`/pr/acme/node-client/482/analyses/${ID}/deps?view=direct#crate-node-client`);
    await waitFor(() =>
      expect(router.state.location).toMatchObject({
        pathname: `/pr/acme/node-client/482/analyses/${ID}/progress`,
        search: "?view=direct",
        hash: "#crate-node-client",
      }),
    );
  });

  it("controlled organisations saved in Settings apply to the view at once", async () => {
    setScenario("deps-no-controlled");
    renderRoute("/settings/github-sync");
    const field = await screen.findByLabelText("Add a controlled organisation");
    await userEvent.type(field, "dashpay{Enter}");
    const card = screen.getByRole("region", { name: "Controlled owners" });
    await userEvent.click(within(card).getByRole("button", { name: "Save organisations" }));
    expect(await within(card).findByRole("status")).toHaveTextContent("Controlled organisations saved.");
    expect(card).toHaveTextContent(/changed by lklimek at/);
    document.body.innerHTML = "";
    renderRoute(`/pr/acme/node-client/482/analyses/${ID}/deps`);
    await repositories();
    expect(document.body).toHaveTextContent("Yours: acme (this pull request's owner), dashpay.");
    await userEvent.click(screen.getByRole("checkbox", { name: /Show unchanged dependencies/ }));
    const platform = screen.getByRole("button", { name: /^dashpay\/platform/ }).closest("li")!;
    expect(within(platform).getByText("yours")).toBeVisible();
  });
});

it("starts with unchanged crates hidden and remembers the checkbox", async () => {
  setScenario("deps-multi");
  const route = `/pr/acme/node-client/482/analyses/${ID}/deps`;
  const first = renderRoute(route);
  await openTree();
  const checkbox = await screen.findByRole("checkbox", { name: /Show unchanged dependencies/ });
  expect(checkbox).not.toBeChecked();
  await userEvent.click(checkbox);
  expect(checkbox).toBeChecked();
  await act(async () => {
    await first.navigate("/");
  });
  await act(async () => {
    await first.navigate(route);
  });
  await openTree();
  expect(await screen.findByRole("checkbox", { name: /Show unchanged dependencies/ })).toBeChecked();
});

it("opens on relocation recommendations and links to the unchanged owner at the reviewed commit", async () => {
  const tour = seedFor("default", "tour") as import("../../api/generated/types").Tour;
  const source = { file: "src/rpc/error.rs", side: "head", line: 12 };
  const destination = { file: "crates/node-proto/src/event.rs", side: "head", line: 8 };
  server.use(
    http.get("/api/v1/analyses/:id/dependencies", () =>
      HttpResponse.json({
        status: "available",
        controlled_owners: ["acme"],
        limits: [],
        files_outside_crates: 0,
        notes: "produced",
        repositories: [],
        relocations: {
          state: "assessed",
          limits: [],
          recommendations: [
            {
              source,
              destination: { evidence: destination, proposed: null, external: null },
              responsibility: "Parse retry hints",
              reason: "The protocol crate owns the wire format and can validate retry hints for all callers.",
              review_threads: [tour.threads[0]!.id],
            },
          ],
        },
      }),
    ),
  );
  renderRoute(`/pr/acme/node-client/482/analyses/${ID}/deps`);
  expect(await screen.findByText("Parse retry hints")).toBeVisible();
  expect(screen.getByText(/^The protocol crate owns/)).toBeVisible();
  expect(screen.getByRole("link", { name: "crates/node-proto/src/event.rs:8" })).toHaveAttribute(
    "href",
    `https://github.com/acme/node-client/blob/${tour.analysis.pr.head_sha}/crates/node-proto/src/event.rs#L8`,
  );
  expect(screen.getByRole("link", { name: "Review discussion" })).toHaveAttribute(
    "href",
    expect.stringContaining(`analysis=${ID}`),
  );
  expect(screen.queryByRole("list", { name: "Repositories" })).not.toBeInTheDocument();
});

it.each([
  ["assessed", "No relocation recommendations from this assessment."],
  ["partial", "No relocation recommendations within the inspected scope."],
  ["in_progress", "Relocation assessment is in progress."],
  ["not_assessed", "Relocations have not been assessed."],
])("distinguishes an empty %s result from a complete assessment", async (state, message) => {
  server.use(
    http.get("/api/v1/analyses/:id/dependencies", () =>
      HttpResponse.json({
        status: "available",
        controlled_owners: ["acme"],
        limits: [],
        files_outside_crates: 0,
        notes: "produced",
        repositories: [],
        relocations: {
          state,
          limits: state === "partial" ? ["Only first comments were sampled."] : [],
          recommendations: [],
        },
      }),
    ),
  );
  renderRoute(`/pr/acme/node-client/482/analyses/${ID}/deps`);
  expect(await screen.findByText(message!)).toBeVisible();
  if (state === "partial") expect(screen.getByText("Only first comments were sampled.")).toBeVisible();
  expect(screen.queryByText(/LLM notes on what changed/)).not.toBeInTheDocument();
});

it.each([
  ["running", "Relocation assessment is in progress."],
  ["paused-unknown", "Relocation assessment is waiting for the analysis to resume."],
] as const)("shows relocation status while analysis is %s", async (scenario, message) => {
  setScenario(scenario);
  const router = renderRoute(`/pr/acme/node-client/482/analyses/${ID}/deps`);
  expect(await screen.findByText(message)).toBeVisible();
  expect(router.state.location.pathname).toBe(`/pr/acme/node-client/482/analyses/${ID}/deps`);
  await userEvent.click(screen.getByRole("link", { name: "Analysis progress" }));
  await waitFor(() =>
    expect(router.state.location.pathname).toBe(`/pr/acme/node-client/482/analyses/${ID}/progress`),
  );
});
