import { cleanup, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";
import { expect, it, vi } from "vitest";
import { renderRoute, startMockServer } from "../../__tests__/screen";
import { listItems, overview } from "../../mocks/review-loop";

const server = startMockServer();
const PR = "/pr/acme/node-client/482";

it.each(["", "/table", "/rounds", "/carry-overs", "/log"])(
  "opens Comments%s without submitting a comment assessment",
  async (path) => {
    const start = vi.fn(() => HttpResponse.json({ code: "credential_missing" }, { status: 409 }));
    server.use(http.post("/api/v1/prs/:owner/:name/:number/comments/assess", start));
    const url = `${PR}/comments${path}`;

    renderRoute(url);
    expect(await screen.findByRole("navigation", { name: "Comments pages" })).toBeVisible();
    cleanup();
    renderRoute(url);

    expect(await screen.findByRole("navigation", { name: "Comments pages" })).toBeVisible();
    expect(start).not.toHaveBeenCalled();
  },
);

it("keeps assessment available for same-head edits and reports an empty pass request", async () => {
  const data = overview();
  data.assessment.assessed = data.assessment.total;
  const start = vi.fn(() => new HttpResponse(null, { status: 204 }));
  server.use(
    http.get("/api/v1/prs/:owner/:name/:number/comments", () => HttpResponse.json(data)),
    http.post("/api/v1/prs/:owner/:name/:number/comments/assess", start),
  );
  renderRoute(`${PR}/comments`);

  await userEvent.click(await screen.findByRole("button", { name: "Assess comments" }));

  expect(await screen.findByText("No new comment assessment was queued.")).toBeVisible();
  expect(start).toHaveBeenCalledOnce();
});

const failures = [
  {
    status: 429,
    body: { code: "assessment_daily_limit", resets_at: "2026-11-26T00:00:00Z" },
    note: /Daily comment assessment limit reached/,
  },
  {
    status: 409,
    body: { code: "credential_missing" },
    note: /Link a Codex account in Settings/,
  },
];

function expectAdmissionNote(note: RegExp, resetsAt?: string) {
  const message = screen.getByText(note);
  const status = message.closest('[role="status"]');
  expect(status).toBeVisible();
  if (resetsAt) expect(status?.querySelector("time")).toHaveAttribute("datetime", resetsAt);
  else expect(within(status as HTMLElement).getByRole("link")).toHaveAttribute("href", "/settings/llm");
  expect(screen.queryByRole("alert")).toBeNull();
}

it.each(failures)(
  "explains a $status refusal after requesting assessment",
  async ({ status, body, note }) => {
    listItems().find(({ no }) => no === 14)!.assessment_state = { state: "not_assessed", reason: "not_run" };
    server.use(
      http.post("/api/v1/prs/:owner/:name/:number/comments/assess", () =>
        HttpResponse.json(body, { status }),
      ),
    );
    renderRoute(`${PR}/comments`);
    await userEvent.click(await screen.findByRole("button", { name: "Assess comments" }));
    await screen.findByText(note);
    expectAdmissionNote(note, body.resets_at);
    expect(screen.getByRole("navigation", { name: "Queue" })).toBeVisible();
  },
);

it.each(failures)(
  "keeps a successful GitHub read when assessment returns $status",
  async ({ status, body, note }) => {
    let starts = 0;
    const title = "A newly read discussion";
    server.use(
      http.post("/api/v1/prs/:owner/:name/:number/comments/assess", () => {
        starts += 1;
        return HttpResponse.json(body, { status });
      }),
      http.post("/api/v1/prs/:owner/:name/:number/comments/read", () => {
        const items = listItems();
        items.push({
          ...items.find(({ no }) => no === 14)!,
          no: 90,
          id: "new-item",
          title,
          llm_title: undefined,
        });
        return new HttpResponse(null, { status: 202 });
      }),
    );
    renderRoute(`${PR}/comments`);
    await screen.findByRole("navigation", { name: "Queue" });
    await userEvent.click(screen.getByRole("button", { name: "Questions waiting" }));
    await userEvent.click(screen.getByRole("button", { name: "Read GitHub again" }));
    expect(await screen.findByRole("button", { name: /C90.*A newly read discussion/ })).toBeVisible();
    await screen.findByRole("button", { name: "Read GitHub again" });
    expectAdmissionNote(note, body.resets_at);
    expect(starts).toBe(1);
  },
);
