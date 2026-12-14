import type { CodeRevision } from "../../api/queries";
import type { LineSide, SymbolResponse } from "../../api/generated/types";
import { filesHash } from "../../components/files/model";
import { githubBlobUrl, type PrLinkBase } from "../../components/github/links";
import type { SymbolResult } from "../../components/code-view/Symbols";
import { validRepo } from "../../lib/githubRepo";
import { analysisPath, prFilesPath } from "../pr/paths";

const validPath = (path: string) =>
  path.length > 0 &&
  path.length <= 3900 &&
  path.split("/").every((p) => p && p !== "." && p !== "..") &&
  !Array.from(path).some((c) => {
    const code = c.charCodeAt(0);
    return code < 32 || code === 127;
  });

/** Construct destinations locally from immutable source evidence, including manual revision pins. */
export function symbolLinks(
  pr: PrLinkBase,
  revision: CodeRevision,
  side: LineSide,
  response: SymbolResponse,
) {
  const commit = side === "base" ? pr.base_sha : pr.head_sha;
  if (response.commit !== commit || !/^[0-9a-f]{40}(?:[0-9a-f]{24})?$/i.test(commit) || !validRepo(pr.repo))
    throw new Error("Source revision changed");
  const repository = response.repository ?? pr.repo;
  const base =
    typeof revision === "string"
      ? analysisPath(pr, revision, "files")
      : prFilesPath(pr) +
        "?" +
        new URLSearchParams({ manual: "1", base_sha: pr.base_sha, head_sha: pr.head_sha });
  return {
    precise: response.precise,
    candidates: response.candidates.map((c) => {
      let href = null;
      if (validPath(c.path) && Number.isSafeInteger(c.line) && c.line > 0) {
        if (c.in_files) href = base + filesHash({ file: c.path, side, line: c.line });
        else if (validRepo(repository))
          href = githubBlobUrl(repository, commit, c.path) + "#L" + String(c.line);
      }
      return { ...c, href, viaBase: !c.in_files && side === "head" && !response.repository };
    }),
  };
}

/** Reserve a blank tab during the browser gesture and discard it if validation fails. */
async function withDefinitionTab<T>(open: boolean | undefined, action: (tab: Window | null) => Promise<T>) {
  const tab = open ? window.open("about:blank", "_blank") : null;
  if (tab) tab.opener = null;
  try {
    return await action(tab);
  } catch (error) {
    tab?.close();
    throw error;
  }
}

export function lookupDefinition(
  open: boolean | undefined,
  fetch: () => Promise<ReturnType<typeof symbolLinks>>,
  checkSession: (navigating: boolean) => void | Promise<void>,
): Promise<SymbolResult> {
  const navigate = async (tab: Window | null, href: string | null) => {
    await checkSession(Boolean(tab && href));
    if (!tab) return;
    if (!href) {
      tab.close();
      return;
    }
    const link = tab.document.createElement("a");
    link.href = href;
    link.rel = "noreferrer";
    link.click();
  };
  // A panel can outlive the source or its fork. Recheck the selected definition
  // on the initiating revision before validating the reader and following it.
  const reopen = (selected: ReturnType<typeof symbolLinks>["candidates"][number]) =>
    withDefinitionTab(true, async (tab) => {
      if (!tab) throw new Error("Could not open a definition tab");
      const fresh = await fetch();
      const target = fresh.candidates.find(
        (c) =>
          c.path === selected.path &&
          c.line === selected.line &&
          c.column === selected.column &&
          c.label === selected.label &&
          c.href === selected.href &&
          c.viaBase === selected.viaBase,
      );
      if (!target) throw new Error("Definition changed");
      await navigate(tab, target.href);
    });
  return withDefinitionTab(open, async (tab) => {
    const { precise, candidates } = await fetch();
    await navigate(tab, precise && candidates.length === 1 ? candidates[0]!.href : null);
    return {
      precise,
      candidates: candidates.map((selected) => {
        const { href, ...candidate } = selected;
        return { ...candidate, open: href ? () => reopen(selected) : null };
      }),
    };
  });
}
