import { QueryClient } from "@tanstack/react-query";
import { fireEvent, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { HttpResponse } from "msw";
import { afterAll, beforeAll, expect, it, vi } from "vitest";
import { renderRoute, startMockServer } from "../../__tests__/screen";
import type { AnalysisSummary, FilesResponse, ManualFilesResponse } from "../../api/generated/types";
import { seedFor } from "../../mocks/fixtures";
import files from "../../mocks/files-482.json";
import { route } from "../../mocks/handlers/common";
import { readStore } from "../../mocks/review-store";

const server = startMockServer();
const pr = (seedFor("default", "analysis") as AnalysisSummary).pr;
const initial: ManualFilesResponse = {
  pr,
  analysis_id: null,
  files: { ...(files as FilesResponse), files: [], current_head: pr.head_sha },
  threads: [],
  threads_status: "checked",
};
const next = { ...pr, base_sha: "b".repeat(40), head_sha: "e".repeat(40) };
const pinned = `/pr/acme/node-client/482/files?manual=1&base_sha=${pr.base_sha}&head_sha=${pr.head_sha}#lines?file=src%2Fconfig.rs&side=head&line=8`;

beforeAll(() => {
  Object.defineProperty(HTMLElement.prototype, "scrollTo", { configurable: true, value: vi.fn() });
});
afterAll(() => {
  Reflect.deleteProperty(HTMLElement.prototype, "scrollTo");
});

it("reloads a pinned manual review at the new revision and drops the previous line selection", async () => {
  let reply = initial;
  let unavailable = false;
  server.use(
    route("getPrFiles", () =>
      unavailable ? new HttpResponse(null, { status: 503 }) : HttpResponse.json(reply),
    ),
    route("getPrPendingReview", () => HttpResponse.json(readStore("pendingReview"))),
  );
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const router = renderRoute(pinned, client);
  const review = { name: "Manual review" };
  expect(await screen.findByRole("region", review)).toBeVisible();

  reply = { ...initial, pr: next, files: { ...initial.files, current_head: next.head_sha } };
  await client.invalidateQueries({ queryKey: ["manual-files"] });
  const reload = await screen.findByRole("button", { name: "Reload Files" });
  unavailable = true;
  await userEvent.click(reload);
  expect(await screen.findByText("Could not load the current revision. Try again.")).toBeVisible();
  const { pathname, search, hash } = router.state.location;
  expect(pathname + search + hash).toBe(pinned);

  unavailable = false;
  await userEvent.click(reload);
  await waitFor(() => {
    const { search, hash } = router.state.location;
    expect(Object.fromEntries(new URLSearchParams(search))).toEqual({
      manual: "1",
      base_sha: next.base_sha,
      head_sha: next.head_sha,
    });
    expect(hash).toBe("");
    expect(screen.getByRole("region", review)).toBeVisible();
    expect(screen.queryByRole("button", { name: "Reload Files" })).toBeNull();
    // Finish the new review request before MSW resets this test's handlers.
    const queryKey = ["pending-review", { revision: { head_sha: next.head_sha } }];
    expect(client.getQueriesData({ queryKey })[0]?.[1]).toEqual(readStore("pendingReview"));
  });
});

it("keeps a Rust definition open when annotation progress changes", async () => {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  let completed = 1;
  server.use(
    route("getPrFiles", () => HttpResponse.json({ ...initial, files })),
    route("getPrPendingReview", () => HttpResponse.json(readStore("pendingReview"))),
    route("getLineAnnotations", () =>
      HttpResponse.json({
        state: "running",
        requested: true,
        completed_lines: completed,
        total_lines: 3,
        detail: null,
        lines: [],
      }),
    ),
    route("getPrFileLines", () =>
      HttpResponse.json({
        path: "src/config.rs",
        side: "head",
        from: 23,
        to: 23,
        total_lines: 23,
        lines: ["parse_config();"],
        changed: [23],
        deleted: [],
        moved: [],
        comments: { scope: "not_in_diff" },
      }),
    ),
    route("getPrSymbol", () =>
      HttpResponse.json({ commit: pr.head_sha, repository: null, precise: false, candidates: [] }),
    ),
  );
  renderRoute(pinned.replace("line=8", "line=23"), client);
  const symbol = await screen.findByText("parse_config");
  fireEvent.keyDown(symbol, { key: "Enter" });
  expect(await screen.findByText("No source-confirmed definition.")).toBeVisible();
  completed = 2;
  await client.invalidateQueries({ queryKey: ["line-annotations"] });
  expect(await screen.findByText(/2\/3 lines/)).toBeVisible();
  expect(screen.getByRole("dialog", { name: "Rust definition" })).toBeVisible();
});

it("rejects a definition link whose pinned revision was already stale on entry", async () => {
  const pending = vi.fn(() => HttpResponse.json(readStore("pendingReview")));
  server.use(
    route("getPrFiles", () => HttpResponse.json({ ...initial, pr: next })),
    route("getPrPendingReview", pending),
  );
  renderRoute(pinned);
  expect(
    await screen.findByText("This link points to an earlier revision of the pull request."),
  ).toBeVisible();
  expect(screen.queryByRole("region", { name: "Manual review" })).toBeNull();
  expect(pending).not.toHaveBeenCalled();
});
