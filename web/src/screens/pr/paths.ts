// In-app paths of the PR page and the Comments view (plan docs/review-workflow-plan.md §3 V0–V6).
import type { AnalysisId, PrRef } from "../../api/generated/types";
import { validRepo } from "../../lib/githubRepo";
import type { CommentsPage } from "../../components/comments/CommentsTabs";

const seg = (value: string | number) => encodeURIComponent(String(value));

/** V0 PR page: `/pr/:owner/:repo/:number`. */
export const prPath = (pr: PrRef) => `/pr/${seg(pr.repo.owner)}/${seg(pr.repo.name)}/${seg(pr.number)}`;

/** Files opened from the pull request itself, usable before an analysis. */
export const prFilesPath = (pr: PrRef) => `${prPath(pr)}/files`;

/** A browser link to an analysis or one of its views. */
export const analysisPath = (pr: PrRef, id: AnalysisId, view?: "files" | "deps") =>
  `${prPath(pr)}/analyses/${seg(id)}${view ? `/${view}` : ""}`;

/** The PR page with the selected analysis's progress. */
export const analysisProgressPath = (pr: PrRef, id: AnalysisId) => `${analysisPath(pr, id)}/progress`;

/** GitHub repository identity is case-insensitive. */
export const samePr = (a: PrRef, b: PrRef) =>
  a.number === b.number &&
  a.repo.owner.toLowerCase() === b.repo.owner.toLowerCase() &&
  a.repo.name.toLowerCase() === b.repo.name.toLowerCase();

const PAGE_PATH: Record<CommentsPage, string> = {
  questions: "",
  table: "/table",
  rounds: "/rounds",
  "carry-overs": "/carry-overs",
  log: "/log",
};

/** A Comments page of the PR (V1–V5). */
export const commentsPath = (pr: PrRef, page: CommentsPage = "questions") =>
  `${prPath(pr)}/comments${PAGE_PATH[page]}`;

/** Questions with one item open (`?item=C14`). */
export const itemPath = (pr: PrRef, no: number) => `${commentsPath(pr)}?item=C${no}`;

/** The exact GitHub review thread, resolved within the PR's Comments view. */
export const githubThreadPath = (pr: PrRef, id: string, analysis?: AnalysisId) =>
  `${commentsPath(pr)}?${new URLSearchParams(analysis ? { thread: id, analysis } : { thread: id })}`;

/** Carry-overs of all pull requests (V5). */
export const ALL_CARRY_OVERS_PATH = "/comments/carry-overs";

/** The PR of the route parameters `owner`, `repo`, `number`. */
export const prOfParams = (params: { owner?: string; repo?: string; number?: string }): PrRef => ({
  repo: { owner: params.owner ?? "", name: params.repo ?? "" },
  number: Number(params.number ?? 0),
});

function prFromMatch(match: RegExpExecArray | null): PrRef | null {
  if (!match) return null;
  const repo = { owner: match[1]!, name: match[2]! };
  const number = Number(match[3]);
  return validRepo(repo) && number <= 0xffffffff ? { repo, number } : null;
}

/** The owner/repo#number identity stored in dashboard history. */
export const parsePrId = (id: string) => prFromMatch(/^([^/]+)\/([^/#]+)#([1-9]\d*)$/.exec(id));

/** GitHub pull links and owner/repo#number from the PR opener. */
export function parsePrRef(input: string): PrRef | null {
  const text = input.trim();
  const id = parsePrId(text);
  if (id) return id;
  try {
    const url = new URL(text.includes("://") ? text : `https://${text}`);
    if (
      (url.protocol !== "https:" && url.protocol !== "http:") ||
      (url.hostname !== "github.com" && url.hostname !== "www.github.com") ||
      url.port ||
      url.username ||
      url.password
    )
      return null;
    // Inspect the submitted path before URL normalizes backslashes and dot segments.
    const rawPath = /^(?:https?:\/\/)?[^/?#\\]+(\/[^?#]*)/i.exec(text)?.[1];
    if (rawPath !== url.pathname) return null;
    return prFromMatch(/^\/([^/]+)\/([^/]+)\/pull\/([1-9]\d*)(?:\/|$)/i.exec(rawPath));
  } catch {
    return null;
  }
}
