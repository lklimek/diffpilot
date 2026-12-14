import { QueryClient } from "@tanstack/react-query";
import { act, screen, waitFor } from "@testing-library/react";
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
    p0_target: `opaque-${n}`,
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
    http.delete("/api/v1/dashboard/items/:key/p0-suppression", ({ params, request }) => {
      restored.push(`${params.key}/${new URL(request.url).searchParams.get("target")}`);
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
  await waitFor(() => expect(restored).toEqual(["acme~wallet-ui~pr~201/opaque-201"]));
});

it("explains how to retry a failed exclusions page", async () => {
  let failed = false;
  server.use(
    http.get("/api/v1/dashboard", ({ request }) => {
      const next = new URL(request.url).searchParams.has("excluded_cursor");
      if (next && !failed) {
        failed = true;
        return HttpResponse.json(
          { code: "internal", message: "Failed to fetch exclusions." },
          { status: 500 },
        );
      }
      const exclusions = { ...summary.snapshot.exclusions, next_cursor: next ? undefined : "next" };
      return HttpResponse.json({ ...summary, snapshot: { ...summary.snapshot, exclusions } });
    }),
  );
  renderRoute("/");
  const user = userEvent.setup();
  await user.click(await screen.findByRole("button", { name: /^Status:/ }));
  await user.click(screen.getByRole("menuitemradio", { name: /^Excluded and snoozed/ }));
  const next = screen.getByRole("button", { name: "Next exclusions" });
  await user.click(next);
  await screen.findByText("Failed to fetch exclusions.");
  expect(next).toHaveAttribute("aria-disabled", "true");
  expect(next).toHaveAccessibleDescription("This page could not load. Go back one page and try again.");
  await user.click(screen.getByRole("button", { name: "Previous exclusions" }));
  await user.click(next);
  await waitFor(() => expect(next).toHaveAccessibleDescription("You are on the last page of exclusions."));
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
          awaiting: [
            { ...waiting, p0_restore_key: restored.length ? undefined : key, p0_target: "waiting-target" },
          ],
        },
      }),
    ),
    http.delete("/api/v1/dashboard/items/:key/p0-suppression", ({ params, request }) => {
      restored.push(`${params.key}/${new URL(request.url).searchParams.get("target")}`);
      return new HttpResponse(null, { status: 204 });
    }),
  );
  renderRoute("/");
  const label = `Restore P0 ${waiting.id}`;
  const action = await screen.findByRole("button", { name: label });
  action.focus();
  await userEvent.keyboard("{Enter}");
  await waitFor(() => expect(screen.queryByRole("button", { name: label })).toBeNull());
  expect(restored).toEqual([`${key}/waiting-target`]);
  expect(screen.getByText(waiting.title)).toBeVisible();
});

it.each([
  ["Remove P0", "put", "p0-suppression"],
  ["Restore P0", "delete", "p0-suppression"],
  ["Needs assessment", "post", "rejudge"],
] as const)(
  "rejects an open dashboard's %s action after another tab switches accounts",
  async (label, method, route) => {
    const pr = items.items.find((row) => row.kind === "pr")!;
    let login = "alice";
    const applied: string[] = [];
    const tokens: (string | null)[] = [];
    server.use(
      http.get("/api/v1/me", () => HttpResponse.json({ user: { login, language: "en" }, csrf_token: login })),
      http.get("/api/v1/dashboard", () =>
        HttpResponse.json({
          ...summary,
          snapshot: {
            ...summary.snapshot,
            awaiting: [
              {
                ...summary.snapshot.awaiting[0],
                repo: pr.repo,
                number: pr.number,
                id: pr.id,
                p0_restore_key: pr.key,
                p0_target: "pr-target",
              },
            ],
          },
        }),
      ),
      http.get("/api/v1/dashboard/items", () =>
        HttpResponse.json({
          ...items,
          items:
            method === "post"
              ? [
                  {
                    ...pr,
                    llm: null,
                    judgement: { state: "needs_assessment", judged_at: null, outdated_because: null },
                  },
                ]
              : [{ ...pr, p0_target: "pr-target", score: { ...pr.score, tier: "p0" } }],
        }),
      ),
      http[method](`/api/v1/dashboard/items/${pr.key}/${route}`, ({ request }) => {
        const token = request.headers.get("X-CSRF-Token");
        tokens.push(token);
        if (method === "post") expect(new URL(request.url).searchParams.get("localize")).toBe("true");
        else expect(new URL(request.url).searchParams.get("target")).toBe("pr-target");
        if (token !== login)
          return HttpResponse.json({ code: "csrf_rejected", message: "Sign-in changed." }, { status: 403 });
        applied.push(login);
        return new HttpResponse(null, { status: 204 });
      }),
    );
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderRoute("/", client);
    const name = method === "delete" ? `${label} ${pr.id}` : label;
    const action = await screen.findByRole("button", { name });
    login = "bob";
    await userEvent.click(action);
    await waitFor(() => expect(tokens).toEqual(["alice"]));
    await waitFor(() => expect(client.isMutating()).toBe(0));
    expect(screen.queryByText(/Could not (update this P0 alarm|re-judge this item)/)).toBeNull();
    expect(applied).toEqual([]);

    await userEvent.click(await screen.findByRole("button", { name }));
    await waitFor(() => expect(applied).toEqual(["bob"]));
    expect(tokens).toEqual(["alice", "bob"]);
  },
);

it.each(["failed", "pending", "pending on return"] as const)(
  "keeps a reader’s %s P0 action out of the next reader’s dashboard",
  async (state) => {
    const waiting = summary.snapshot.awaiting[0]!;
    const label = `Restore P0 ${waiting.id}`;
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    let login = "alice";
    const requests: (string | null)[] = [];
    let release!: () => void;
    const response = new Promise<void>((resolve) => {
      release = resolve;
    });
    server.use(
      http.get("/api/v1/me", () => HttpResponse.json({ user: { login, language: "en" }, csrf_token: login })),
      http.get("/api/v1/dashboard", () =>
        HttpResponse.json({
          ...summary,
          snapshot: {
            ...summary.snapshot,
            awaiting: [
              {
                ...waiting,
                title: `${login}'s waiting PR`,
                p0_restore_key: "shared-pr",
                p0_target: "shared-target",
              },
            ],
          },
        }),
      ),
      http.delete("/api/v1/dashboard/items/shared-pr/p0-suppression", async ({ request }) => {
        const token = request.headers.get("X-CSRF-Token");
        requests.push(token);
        if (token === "alice") {
          await response;
          return HttpResponse.json({ code: "conflict", message: "Alice's restore failed." }, { status: 409 });
        }
        return new HttpResponse(null, { status: 204 });
      }),
    );
    const router = renderRoute("/", client);
    const control = () => screen.getByRole("button", { name: label });
    const failure = /Could not update this P0 alarm/;
    try {
      await screen.findByText("alice's waiting PR");
      await userEvent.click(control());
      await waitFor(() => expect(control()).toHaveAttribute("aria-disabled", "true"));
      if (state === "failed") {
        release();
        await screen.findByText(failure);
      } else if (state === "pending on return") {
        await act(() => router.navigate("/prs"));
        await act(() => router.navigate("/"));
        await screen.findByText("alice's waiting PR");
        expect(control()).toHaveAttribute("aria-disabled", "true");
      }
      login = "bob";
      await act(() => client.refetchQueries({ queryKey: ["me"], exact: true }));
      await screen.findByText("bob's waiting PR");
      expect(control()).not.toHaveAttribute("aria-disabled", "true");
      expect(screen.queryByText(failure)).toBeNull();
      if (state === "pending") {
        release();
        await waitFor(() => expect(client.isMutating()).toBe(0));
        expect(screen.queryByText(failure)).toBeNull();
      }
      await userEvent.click(control());
      await waitFor(() => expect(requests).toEqual(["alice", "bob"]));
    } finally {
      release();
      await waitFor(() => expect(client.isMutating()).toBe(0));
    }
  },
);
