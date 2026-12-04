import { useId } from "react";
import type {
  Evidence,
  FitAssessment as Assessment,
  FitQuestion,
  PrSummary,
  RelatedWorkLink,
} from "../../api/generated/types";
import { githubLineUrl } from "../github/links";
import { CodeText } from "../section/CodeText";
import { ProvenanceTag } from "../section/ProvenanceTag";
import { Tooltip } from "../tooltip/Tooltip";

const OUTCOME = { ok: "OK", needs_changes: "Needs changes", uncertain: "Uncertain" };
const CARD = "rounded-md border border-border bg-surface-2 px-2 py-1.5 text-[12.5px]";
const cite = (line: Evidence) => `${line.file}:${line.line}${line.side === "base" ? " (base)" : ""}`;
const evidenceUrl = (pr: PrSummary, line: Evidence) =>
  githubLineUrl(pr, { path: line.file, start: line.line, end: line.line, side: line.side }, false);
const relatedUrl = (link: RelatedWorkLink) =>
  link.verified &&
  /^[a-z\d-]+\/[a-z\d_.-]+$/i.test(link.repo) &&
  !link.repo.split("/").some((part) => part === "." || part === "..") &&
  Number.isSafeInteger(link.number) &&
  link.number > 0
    ? `https://github.com/${link.repo}/${link.kind === "pull_request" ? "pull" : "issues"}/${link.number}`
    : undefined;

/** Each scoped LLM fit result and its evidenced Ask draft; stored questions remain unassessed. */
export function FitAssessment({
  pr,
  results,
  legacy,
  links,
  onAsk,
  onLegacyEvidence,
}: {
  pr: PrSummary;
  results?: Assessment[] | null;
  legacy: FitQuestion[];
  links: readonly RelatedWorkLink[];
  onAsk?: (draft: string) => void;
  onLegacyEvidence?: (line: Evidence) => void;
}) {
  const heading = useId();
  const entries = results
    ? results.map((item) => ({
        title: item.concern,
        outcome: OUTCOME[item.status],
        detail: [
          ["Checked", item.checked],
          ["Rationale", item.rationale],
          ["Consequence", item.consequence],
          ["Missing evidence", item.missing_evidence],
          ["Recommended action", item.action],
        ],
        code: item.evidence,
        related: item.related_references,
      }))
    : legacy.map((item) => ({
        title: item.question,
        outcome: "Unassessed",
        detail: [],
        code: item.evidence,
        related: [],
      }));
  return (
    <section aria-labelledby={heading} className="mt-3 grid gap-1.5">
      <h4 id={heading} className="text-[13px] font-semibold">
        Fit assessment
      </h4>
      {entries.length === 0 && (
        <p className="m-0 text-muted">
          {results ? "No fit items surfaced in this assessment." : "PR fit was not assessed."}
        </p>
      )}
      {entries.length > 0 && (
        <ul className="m-0 grid list-none gap-1.5 p-0">
          {entries.map(({ title, outcome, detail, code, related }, index) => {
            const sources = related.map((reference) => {
              const link = links.find((candidate) => candidate.reference === reference);
              return { reference, href: link ? relatedUrl(link) : undefined };
            });
            const draft = [
              `PR fit assessment (LLM) · ${outcome}`,
              title,
              ...detail.flatMap(([label, text]) => (text ? [`${label}: ${text}`] : [])),
              ...(code.length || sources.length ? ["Evidence:"] : []),
              ...code.map((line) => `${cite(line)} · ${evidenceUrl(pr, line)}`),
              ...sources.map((item) => item.href ?? item.reference),
              ...(!results
                ? ["Investigate this legacy question and assess the concern at the reviewed revision."]
                : []),
            ].join("\n");
            return (
              <li key={index} className={CARD}>
                <div className="flex flex-wrap items-baseline gap-2">
                  <strong>{outcome}</strong>
                  <ProvenanceTag source="llm" />
                </div>
                <p className="my-1 font-semibold">
                  <CodeText text={title} />
                </p>
                {detail.map(
                  ([label, text]) =>
                    text && (
                      <p key={label} className="my-1">
                        <strong>{label}</strong> <CodeText text={text} />
                      </p>
                    ),
                )}
                <div className="flex flex-wrap items-baseline gap-x-2">
                  {code.map((line) =>
                    !results && onLegacyEvidence ? (
                      <Tooltip key={`${line.side}:${cite(line)}`} tip="Open the cited line in the review.">
                        <button
                          type="button"
                          className="min-h-6 min-w-6 cursor-pointer font-mono text-accent underline"
                          aria-label={`Show ${cite(line)}`}
                          onClick={() => onLegacyEvidence(line)}
                        >
                          {cite(line)}
                        </button>
                      </Tooltip>
                    ) : (
                      <a
                        key={`${line.side}:${cite(line)}`}
                        href={evidenceUrl(pr, line)}
                        target="_blank"
                        rel="noopener noreferrer"
                        className="font-mono"
                      >
                        {cite(line)}
                      </a>
                    ),
                  )}
                  {sources.map(({ reference, href }) =>
                    href ? (
                      <a key={reference} href={href} target="_blank" rel="noopener noreferrer">
                        {reference}
                      </a>
                    ) : (
                      <span key={reference}>{reference}</span>
                    ),
                  )}
                </div>
                {onAsk && (
                  <Tooltip tip="Open a private question with this finding and its evidence.">
                    <button
                      type="button"
                      className="mt-1 min-h-6 min-w-6 cursor-pointer text-accent underline"
                      aria-label={`Ask about ${title}`}
                      onClick={() => onAsk(draft)}
                    >
                      Ask
                    </button>
                  </Tooltip>
                )}
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}
