import { expect, it } from "vitest";
import { symbolLinks } from "./symbols";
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
  repository: { owner: "reader", name: "fork" },
  candidates: [candidate],
};

it("pins a fork, the old base, and the base network for a missing head repository", () => {
  expect(symbolLinks(pr, "a", "head", reply).candidates[0]?.href).toBe(
    `https://github.com/reader/fork/blob/${pr.head_sha}/src/space%20name.rs#L4`,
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
