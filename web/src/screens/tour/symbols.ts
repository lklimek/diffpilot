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
): SymbolResult {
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

/** A cold modified click reserves its tab during the browser gesture. */
export async function lookupDefinition(
  open: boolean | undefined,
  fetch: () => Promise<SymbolResult>,
  checkSession: (navigating: boolean) => void | Promise<void>,
) {
  const tab = open ? window.open("about:blank", "_blank") : null;
  if (tab) tab.opener = null;
  try {
    const result = await fetch();
    const href = result.precise && result.candidates.length === 1 && result.candidates[0]?.href;
    await checkSession(Boolean(tab && href));
    if (tab) {
      if (href) tab.location.replace(href);
      else tab.close();
    }
    return result;
  } catch (error) {
    tab?.close();
    throw error;
  }
}
