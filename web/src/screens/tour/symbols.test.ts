import { expect, it, vi } from "vitest";
import { lookupDefinition, symbolLinks } from "./symbols";
import type { SymbolResponse } from "../../api/generated/types";

const pr = {
  repo: { owner: "org", name: "project" },
  number: 8,
  base_sha: "a".repeat(40),
  head_sha: "b".repeat(40),
};
const candidate = {
  path: "src/space name.rs",
  line: 4,
  column: 7,
  label: "run",
  signature: "fn run()",
  documentation: "",
  in_files: false,
};
const reply: SymbolResponse = {
  commit: pr.head_sha,
  precise: true,
  repository: { owner: "mona-cat_octo", name: "private-fork" },
  candidates: [candidate],
};

it("pins a fork, the old base, and the base network for a missing head repository", () => {
  expect(symbolLinks(pr, "a", "head", reply).candidates[0]?.href).toBe(
    `https://github.com/mona-cat_octo/private-fork/blob/${pr.head_sha}/src/space%20name.rs#L4`,
  );
  expect(symbolLinks(pr, "a", "head", { ...reply, repository: null }).candidates[0]).toMatchObject({
    href: `https://github.com/org/project/blob/${pr.head_sha}/src/space%20name.rs#L4`,
    viaBase: true,
  });
  expect(
    symbolLinks(pr, "a", "base", { ...reply, repository: pr.repo, commit: pr.base_sha }).candidates[0]?.href,
  ).toContain(`/org/project/blob/${pr.base_sha}/`);
  expect(() => symbolLinks(pr, "a", "base", reply)).toThrow();
});
it("pins the full SHA-256 revision and rejects a different commit", () => {
  const head_sha = "b".repeat(64);
  const source = { ...pr, head_sha };
  expect(symbolLinks(source, "a", "head", { ...reply, commit: head_sha }).candidates[0]?.href).toContain(
    `/blob/${head_sha}/`,
  );
  expect(() => symbolLinks(source, "a", "head", { ...reply, commit: "a".repeat(64) })).toThrow();
});

it("pins manual Files to both commits and drops an invalid destination", () => {
  const source = { pr, revision: { base_sha: pr.base_sha, head_sha: pr.head_sha }, sessionScope: 1 };
  expect(
    symbolLinks(pr, source, "head", { ...reply, candidates: [{ ...candidate, in_files: true }] })
      .candidates[0]?.href,
  ).toBe(
    `/pr/org/project/8/files?manual=1&base_sha=${pr.base_sha}&head_sha=${pr.head_sha}#lines?file=src%2Fspace+name.rs&side=head&line=4`,
  );
  expect(
    symbolLinks(pr, "a", "head", { ...reply, repository: { owner: "bad/owner", name: "fork" } }).candidates[0]
      ?.href,
  ).toBeNull();
  expect(
    symbolLinks(pr, "a", "head", { ...reply, candidates: [{ ...candidate, path: "../other" }] }).candidates[0]
      ?.href,
  ).toBeNull();
});

it("reserves the tab synchronously and navigates only to a single precise destination", async () => {
  const destination = document.createElement("a");
  const follow = vi.spyOn(destination, "click").mockImplementation(() => {});
  const tab = { opener: {}, document: { createElement: () => destination }, close: vi.fn() };
  const open = vi.spyOn(window, "open").mockImplementation(() => tab as unknown as Window);
  try {
    const result = symbolLinks(pr, "a", "head", reply);
    const fetch = vi.fn(async () => {
      expect(open).toHaveBeenCalledWith("about:blank", "_blank");
      expect(tab.opener).toBeNull();
      return result;
    });
    await expect(
      lookupDefinition(true, fetch, () => {
        throw Error("Session changed");
      }),
    ).rejects.toThrow("Session changed");
    expect(follow).not.toHaveBeenCalled();
    expect(tab.close).toHaveBeenCalledOnce();
    tab.close.mockClear();
    await lookupDefinition(true, fetch, () => {});
    expect(follow).toHaveBeenCalledOnce();
    expect(destination).toHaveAttribute("href", result.candidates[0]!.href);
    await lookupDefinition(
      true,
      async () => ({ ...result, precise: false }),
      () => {},
    );
    expect(tab.close).toHaveBeenCalledTimes(1);
    await expect(
      lookupDefinition(
        true,
        async () => {
          throw Error("offline");
        },
        () => {},
      ),
    ).rejects.toThrow("offline");
    expect(tab.close).toHaveBeenCalledTimes(2);
  } finally {
    open.mockRestore();
  }
});

it.each([
  ["disappeared", { ...reply, candidates: [] }],
  ["moved on the same line", { ...reply, candidates: [{ ...candidate, column: 8 }] }],
  ["lost the fork", { ...reply, repository: null }],
  ["changed destination", { ...reply, candidates: [{ ...candidate, in_files: true }] }],
  ["changed revision", { ...reply, commit: pr.base_sha }],
  ["became unavailable", null],
] satisfies [string, SymbolResponse | null][])(
  "closes the reserved tab when the inspected definition %s",
  async (_, refreshed) => {
    const follow = vi.fn();
    const tab = { opener: {}, document: { createElement: () => ({ click: follow }) }, close: vi.fn() };
    const open = vi.spyOn(window, "open").mockImplementation(() => tab as unknown as Window);
    try {
      let source: SymbolResponse | null = reply;
      const fetch = async () => {
        if (!source) throw Error("offline");
        return symbolLinks(pr, "a", "head", source);
      };
      const result = await lookupDefinition(false, fetch, () => {});
      source = refreshed;
      await expect(result.candidates[0]!.open!()).rejects.toThrow();
      expect(tab.close).toHaveBeenCalledOnce();
      expect(follow).not.toHaveBeenCalled();
    } finally {
      open.mockRestore();
    }
  },
);
