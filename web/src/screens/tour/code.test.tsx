import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, render, renderHook, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { HttpResponse, http } from "msw";
import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import fileSeed from "../../mocks/files-482.json";
import { seedFor } from "../../mocks/fixtures";
import { startMockServer } from "../../__tests__/screen";
import type {
  AnalysisSummary,
  FilesResponse,
  LinesResponse,
  MeResponse,
  RangeQuery,
} from "../../api/generated/types";
import {
  ChunkedCode,
  DiffCode,
  FileDiffCode,
  MAX_RANGE_LINES,
  RangeCode,
  rangeChunks,
  useHideContextChanges,
  type CodeContext,
} from "./code";

const server = startMockServer();
let requests: RangeQuery[] = [];
const DELETED = 5001;

beforeEach(() => {
  requests = [];
  server.use(
    http.get("/api/v1/analyses/:id/lines", ({ request }) => {
      const q = new URL(request.url).searchParams;
      const query: RangeQuery = {
        path: q.get("path")!,
        side: q.get("side") as RangeQuery["side"],
        from: Number(q.get("from")),
        to: Number(q.get("to")),
      };
      requests.push(query);
      if (query.to - query.from + 1 > MAX_RANGE_LINES) {
        return HttpResponse.json({ code: "range_too_large", message: "Too many lines." }, { status: 400 });
      }
      const lines: LinesResponse = {
        path: query.path,
        side: query.side,
        from: query.from,
        to: query.to,
        total_lines: 10_000,
        lines: Array.from({ length: query.to - query.from + 1 }, (_, i) => `line ${query.from + i}`),
        changed: [],
        // The head range 1..1 carries a removed block of 5001 lines, 2000 of them in this response.
        deleted:
          query.side === "head" && query.from === 1
            ? [{ after_line: 1, base_start: 100, total_lines: DELETED, lines: Array(2000).fill("gone") }]
            : [],
        moved: [],
        comments: { scope: "in_diff", line_thread_ranges: [] },
      };
      return HttpResponse.json(lines);
    }),
  );
});

const ctx = (activeLine: CodeContext["activeLine"] = null): CodeContext => ({
  analysisId: "6d3a2f1e-0482-4c5e-9a7b-000000000482",
  threads: [],
  comments: [],
  revealComment: null,
  onEditComment: () => Promise.resolve(),
  onDeleteComment: () => Promise.resolve(),
  activeLine,
  onComment: () => {},
});

function show(node: ReactNode) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(<QueryClientProvider client={client}>{node}</QueryClientProvider>);
}

it("loads the saved context visibility when the login arrives and keeps accounts separate", () => {
  const key = "diffpilot.hide-context-changes.alice";
  localStorage.setItem(key, "false");
  try {
    const { result, rerender } = renderHook(useHideContextChanges, { initialProps: null as string | null });
    expect(result.current[0]).toBe(true);
    rerender("alice");
    expect(result.current[0]).toBe(false);
    rerender("bob");
    expect(result.current[0]).toBe(true);
    rerender("alice");
    expect(result.current[0]).toBe(false);
    act(() => result.current[1](true));
    expect(localStorage.getItem(key)).toBe("true");
  } finally {
    localStorage.removeItem(key);
  }
});

describe("code of long and disjoint ranges", () => {
  it("makes the whole test file's classic diff accessible beyond the range limit", async () => {
    const seen: number[] = [];
    server.use(
      http.get("/api/v1/analyses/:id/diff", ({ request }) => {
        const q = new URL(request.url).searchParams;
        seen.push(Number(q.get("from")));
        return HttpResponse.json({ path: "tests/large.rs", side: "head", hunks: [] });
      }),
    );
    show(<FileDiffCode ctx={ctx()} path="tests/large.rs" side="head" />);
    await screen.findByRole("button", { name: "Show diff lines 2001–4000" });
    await userEvent.click(screen.getByRole("button", { name: "Show diff lines 2001–4000" }));
    await screen.findByRole("button", { name: "Show diff lines 4001–6000" });
    expect(seen).toEqual([1, 2001]);
    expect(requests.map((q) => [q.from, q.to])).toEqual([[1, 1]]);
  });

  it("splits ranges into requests of at most the server limit, never joining disjoint ranges", () => {
    expect(
      rangeChunks("a.rs", "head", [
        { start_line: 10, end_line: 10 },
        { start_line: 3010, end_line: 7100 },
      ]).map((q) => [q.from, q.to]),
    ).toEqual([
      [10, 10],
      [3010, 5009],
      [5010, 7009],
      [7010, 7100],
    ]);
  });

  it("shows disjoint Unexplained ranges one by one, without the lines between them", async () => {
    show(
      <ChunkedCode
        ctx={ctx()}
        path="a.rs"
        side="head"
        ranges={[
          { start_line: 10, end_line: 10 },
          { start_line: 3010, end_line: 3010 },
        ]}
      />,
    );
    expect(await screen.findByRole("region", { name: "a.rs, lines 10 to 10" })).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "Show lines 3010–3010 of a.rs" }));
    expect(await screen.findByRole("region", { name: "a.rs, lines 3010 to 3010" })).toBeInTheDocument();
    expect(requests.map((q) => [q.from, q.to])).toEqual([
      [10, 10],
      [3010, 3010],
    ]);
  });

  it("reads the rest of a long removed block in parts of at most the limit", async () => {
    show(<RangeCode ctx={ctx()} query={{ path: "a.rs", side: "head", from: 1, to: 1 }} />);
    const user = userEvent.setup();
    const moreDeleted = await screen.findByLabelText("Show 3001 more deleted lines", { selector: "button" });
    expect(moreDeleted).toHaveAccessibleName("Show 3001 more deleted lines");
    await user.click(moreDeleted);
    await screen.findByLabelText("a.rs, lines 2100 to 4099, removed code at the base commit", {
      selector: '[role="region"]',
    });
    const next = screen.getByText("Show lines 4100–5100 of a.rs (base commit)", { selector: "button" });
    expect(next).toHaveAccessibleName("Show lines 4100–5100 of a.rs (base commit)");
    await user.click(next);
    await screen.findByLabelText("a.rs, lines 4100 to 5100, removed code at the base commit", {
      selector: '[role="region"]',
    });
    expect(requests.slice(1).map((q) => [q.side, q.from, q.to])).toEqual([
      ["base", 2100, 4099],
      ["base", 4100, 5100],
    ]);
    expect(screen.queryByText(/Too many lines/)).toBeNull();
  });
});

describe("the line being commented on", () => {
  it("is marked only in the view of its own file", async () => {
    const target = { path: "a.rs", side: "head" as const, start_line: null, line: 10 };
    show(
      <>
        <RangeCode ctx={ctx(target)} query={{ path: "a.rs", side: "head", from: 10, to: 11 }} />
        <RangeCode ctx={ctx(target)} query={{ path: "b.rs", side: "head", from: 10, to: 11 }} />
      </>,
    );
    const a = await screen.findByRole("region", { name: "a.rs, lines 10 to 11" });
    const b = await screen.findByRole("region", { name: "b.rs, lines 10 to 11" });
    expect(within(a).getByText(/commenting on this line/)).toBeInTheDocument();
    expect(within(b).queryByText(/commenting on this line/)).toBeNull();
  });
});

it("looks up the base Rust path of a rename using its UTF-8 byte column", async () => {
  const { pr, id } = seedFor("default", "analysis") as AnalysisSummary;
  const { files } = fileSeed as FilesResponse;
  const file = { ...files[0]!, path: "new.txt", old_path: "old.rs" };
  const seen: URLSearchParams[] = [];
  server.use(
    http.get("/api/v1/analyses/:id/diff", () =>
      HttpResponse.json({
        path: file.path,
        side: "head",
        hunks: [
          {
            header: "@@ -7 +8 @@",
            lines: [
              { kind: "removed", old_line: 7, new_line: null, text: "/* Ł */ old();", eol: null },
              { kind: "added", old_line: null, new_line: 8, text: "new();", eol: null },
            ],
          },
        ],
      }),
    ),
    http.get("/api/v1/analyses/:id/symbol", ({ request }) => {
      seen.push(new URL(request.url).searchParams);
      return HttpResponse.json({ commit: pr.base_sha, repository: pr.repo, precise: false, candidates: [] });
    }),
  );
  show(
    <DiffCode
      comments={{ ...ctx(), pr, files: [file] }}
      revision={id}
      query={{ path: file.path, side: "head", from: 8, to: 8 }}
    />,
  );
  const old = await screen.findByRole("button", { name: "Inspect old" });
  expect(screen.queryByRole("button", { name: "Inspect new" })).toBeNull();
  old.focus();
  await userEvent.keyboard("{Enter}");
  await screen.findByText(/no .*definition/i);
  expect(seen.map((q) => [q.get("path"), q.get("side"), q.get("line"), q.get("column")])).toEqual([
    ["old.rs", "base", "7", "9"],
  ]);
});

it.each(
  [
    { precise: true, internal: true, keyboard: false },
    { precise: true, internal: false, keyboard: true },
    { precise: false, internal: true, keyboard: true },
    { precise: false, internal: false, keyboard: false },
  ].flatMap((options) => [false, true].map((switched) => ({ ...options, switched }))),
)(
  "checks the originating reader before opening a candidate ($precise, $internal, $keyboard, $switched)",
  async ({ precise, internal, keyboard, switched }) => {
    const { pr } = seedFor("default", "analysis") as AnalysisSummary;
    const path = "src/wallet.rs";
    const query = { path, side: "head" as const, from: 1, to: 1 };
    const candidate = {
      path,
      label: "Wallet::open",
      line: 9,
      column: 3,
      signature: "fn open()",
      documentation: "",
      in_files: internal,
    };
    const destination = document.createElement("a");
    const follow = vi.spyOn(destination, "click").mockImplementation(() => {});
    const tab = { opener: {}, document: { createElement: () => destination }, close: vi.fn() };
    const open = vi.spyOn(window, "open").mockImplementation(() => tab as unknown as Window);
    try {
      server.use(
        http.get("/api/v1/analyses/:id/lines", () =>
          HttpResponse.json({
            ...query,
            total_lines: 1,
            lines: ["wallet.open()"],
            changed: [],
            deleted: [],
            moved: [],
            comments: { scope: "in_diff", line_thread_ranges: [] },
          }),
        ),
        http.get("/api/v1/analyses/:id/symbol", () =>
          HttpResponse.json({
            commit: pr.head_sha,
            repository: pr.repo,
            precise,
            candidates: precise ? [candidate] : [{ ...candidate, label: "Other::open", line: 2 }, candidate],
          }),
        ),
      );
      show(<RangeCode ctx={{ ...ctx(), pr }} query={query} />);
      const word = await screen.findByRole("button", { name: "Inspect open" });
      word.focus();
      await userEvent.keyboard("{Enter}");
      const link = await screen.findByRole("link", { name: /Open Wallet::open/ });
      if (switched) {
        const me = seedFor("default", "me") as MeResponse;
        server.use(
          http.get("/api/v1/me", () => HttpResponse.json({ ...me, csrf_token: "replacement-reader" })),
        );
      }
      if (keyboard) {
        link.focus();
        await userEvent.keyboard("{Enter}");
      } else await userEvent.click(link);
      if (switched) {
        await waitFor(() => expect(tab.close).toHaveBeenCalledOnce());
        expect(follow).not.toHaveBeenCalled();
      } else {
        await waitFor(() => expect(follow).toHaveBeenCalledOnce());
        expect(destination).toHaveAttribute(
          "href",
          expect.stringContaining(
            internal ? "file=src%2Fwallet.rs&side=head&line=9" : `/blob/${pr.head_sha}/src/wallet.rs#L9`,
          ),
        );
        expect(tab.close).not.toHaveBeenCalled();
      }
      expect(open).toHaveBeenCalledWith("about:blank", "_blank");
      expect(link).not.toHaveAttribute("href");
    } finally {
      open.mockRestore();
    }
  },
);
