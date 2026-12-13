import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";
import { expect, it } from "vitest";
import items from "../../../../fixtures/dashboard/api/items.json";
import summary from "../../../../fixtures/dashboard/api/summary.json";
import { renderRoute, startMockServer } from "../../__tests__/screen";

const server = startMockServer();

it("leaves known-private PRs in secondary lists linked only to GitHub", async () => {
  const mention = {
    ...summary.mentions[0]!,
    kind: "pr",
    title: "Private PR mention",
    number: 333,
    url: "https://github.com/acme/wallet-ui/pull/333#issuecomment-1",
  };
  server.use(
    http.get("/api/v1/dashboard", () => HttpResponse.json({ ...summary, mentions: [mention] })),
    http.get("/api/v1/dashboard/items", () =>
      HttpResponse.json({
        ...items,
        items: items.items.map((item) =>
          item.repo && ["wallet-ui", "platform"].includes(item.repo.name)
            ? { ...item, repo: { ...item.repo, owner: "ACME" }, private: true }
            : item,
        ),
      }),
    ),
  );

  renderRoute("/");
  await screen.findByRole("region", { name: "Needs you" });
  const user = userEvent.setup();
  await user.click(screen.getByRole("button", { name: "Mentions (1)" }));
  await user.click(screen.getByRole("button", { name: /^Status:/ }));
  await user.click(screen.getByRole("menuitemradio", { name: /^Excluded and snoozed/ }));

  const privateRows = [
    [
      "feat(wallet): show pending withdrawals",
      "Open WUI-311 on GitHub (new tab)",
      "https://github.com/acme/wallet-ui/pull/311",
    ],
    [
      "feat(sync): parallel header download",
      "Open PLAT-1176 on GitHub (new tab)",
      "https://github.com/acme/platform/pull/1176",
    ],
    [
      "chore(deps): bump vite from 7.1.2 to 7.1.3",
      "Open WUI-330 on GitHub (new tab)",
      "https://github.com/acme/wallet-ui/pull/330",
    ],
    [mention.title, "Open mention on acme/wallet-ui#333 on GitHub (new tab)", mention.url],
  ] as const;
  for (const [title, external, url] of privateRows) {
    expect(screen.getByText(title)).toBeVisible();
    expect(screen.queryByRole("link", { name: title })).toBeNull();
    expect(screen.getByRole("link", { name: external })).toHaveAttribute("href", url);
  }
  expect(screen.getByRole("link", { name: "fix(rpc): close idle connections" })).toHaveAttribute(
    "href",
    "/pr/acme/node-client/476",
  );
});

it("opens the next excluded page and restores its alarm independently", async () => {
  const restored: string[] = [];
  const row = (n: number) => ({
    ...summary.snapshot.exclusions.items[0],
    key: `acme~wallet-ui~pr~${n}`,
    id: `WUI-${n}`,
    number: n,
    reason: "snoozed",
    p0_suppressed: true,
  });
  const first = Array.from({ length: 200 }, (_, index) => row(index + 1));
  server.use(
    http.get("/api/v1/dashboard", ({ request }) => {
      const cursor = new URL(request.url).searchParams.get("excluded_cursor");
      const exclusions = {
        total: 201,
        counts: [{ reason: "snoozed", count: 201 }],
        items: cursor === "next" ? [row(201)] : first,
        next_cursor: cursor === "next" ? undefined : "next",
      };
      return HttpResponse.json({ ...summary, snapshot: { ...summary.snapshot, exclusions } });
    }),
    http.delete("/api/v1/dashboard/items/:key/p0-suppression", ({ params }) => {
      restored.push(String(params.key));
      return new HttpResponse(null, { status: 204 });
    }),
  );
  renderRoute("/");
  await screen.findByRole("region", { name: "Needs you" });
  const user = userEvent.setup();
  await user.click(screen.getByRole("button", { name: /^Status:/ }));
  await user.click(screen.getByRole("menuitemradio", { name: /^Excluded and snoozed/ }));
  expect(screen.queryByRole("button", { name: "Restore P0 WUI-201" })).toBeNull();
  const previous = screen.getByRole("button", { name: "Previous exclusions" });
  expect(previous).toHaveAttribute("aria-disabled", "true");
  await user.click(previous);
  expect(previous).toHaveFocus();
  expect(previous).toHaveAccessibleDescription("You are on the first page of exclusions.");
  await user.keyboard("{Enter}");
  expect(screen.getByText("Page 1")).toBeVisible();
  await user.click(screen.getByRole("button", { name: "Next exclusions" }));
  await screen.findByRole("button", { name: "Restore P0 WUI-201" });
  expect(screen.queryByRole("button", { name: "Restore P0 WUI-1" })).toBeNull();
  const last = screen.getByRole("button", { name: "Next exclusions" });
  expect(last).toHaveAttribute("aria-disabled", "true");
  expect(last).toHaveAccessibleDescription("You are on the last page of exclusions.");
  await user.click(last);
  expect(screen.getByText("Page 2")).toBeVisible();
  await user.click(screen.getByRole("button", { name: "Previous exclusions" }));
  expect(screen.getByRole("button", { name: "Restore P0 WUI-1" })).toBeVisible();
  await user.click(screen.getByRole("button", { name: "Next exclusions" }));
  await user.click(await screen.findByRole("button", { name: "Restore P0 WUI-201" }));
  await waitFor(() => expect(restored).toEqual(["acme~wallet-ui~pr~201"]));
});

it("returns to the current exclusions when the next page's revision expires", async () => {
  let expired = false;
  server.use(
    http.get("/api/v1/dashboard", ({ request }) => {
      if (new URL(request.url).searchParams.has("excluded_cursor")) {
        expired = true;
        return HttpResponse.json({ code: "cursor_expired", message: "The list changed." }, { status: 409 });
      }
      const exclusions = {
        ...summary.snapshot.exclusions,
        next_cursor: expired ? undefined : "previous-revision",
        items: summary.snapshot.exclusions.items.map((row) => ({
          ...row,
          title: expired ? `Current ${row.id}` : row.title,
        })),
      };
      return HttpResponse.json({ ...summary, snapshot: { ...summary.snapshot, exclusions } });
    }),
  );
  renderRoute("/");
  await screen.findByRole("region", { name: "Needs you" });
  const user = userEvent.setup();
  await user.click(screen.getByRole("button", { name: /^Status:/ }));
  await user.click(screen.getByRole("menuitemradio", { name: /^Excluded and snoozed/ }));
  await user.click(screen.getByRole("button", { name: "Next exclusions" }));
  expect(await screen.findByText("Current WUI-330")).toBeVisible();
  expect(screen.queryByRole("button", { name: "Next exclusions" })).toBeNull();
});

it("restores a waiting PR's alarm by keyboard and keeps it waiting", async () => {
  const waiting = summary.snapshot.awaiting[0]!;
  const key = `${waiting.repo.owner}~${waiting.repo.name}~pr~${waiting.number}`;
  const restored: string[] = [];
  server.use(
    http.get("/api/v1/dashboard", () =>
      HttpResponse.json({
        ...summary,
        snapshot: {
          ...summary.snapshot,
          awaiting: [{ ...waiting, p0_restore_key: restored.length ? undefined : key }],
        },
      }),
    ),
    http.delete("/api/v1/dashboard/items/:key/p0-suppression", ({ params }) => {
      restored.push(String(params.key));
      return new HttpResponse(null, { status: 204 });
    }),
  );
  renderRoute("/");
  const label = `Restore P0 ${waiting.id}`;
  const action = await screen.findByRole("button", { name: label });
  action.focus();
  await userEvent.keyboard("{Enter}");
  await waitFor(() => expect(screen.queryByRole("button", { name: label })).toBeNull());
  expect(restored).toEqual([key]);
  expect(screen.getByText(waiting.title)).toBeVisible();
});
