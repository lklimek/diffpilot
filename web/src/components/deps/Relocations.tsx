import { useId, type ReactNode } from "react";
import type { RelocationRecommendation, RelocationsView, RepoRef, Evidence } from "../../api/generated/types";
import { githubBlobUrl, type PrLinkBase } from "../github/links";
import { Popover } from "../popover/Popover";
import { ProvenanceTag } from "../section/ProvenanceTag";

const STATUS = {
  not_assessed: "Relocations have not been assessed.",
  in_progress: "Relocation assessment is in progress.",
  partial: "Relocation assessment has partial coverage.",
  assessed: "No relocation recommendations from this assessment.",
};

export const relocationKey = ({ source, destination, responsibility }: RelocationRecommendation) => {
  const { evidence, external, proposed } = destination;
  return JSON.stringify([
    source.side,
    source.file,
    source.line,
    evidence && [evidence.side, evidence.file, evidence.line],
    external && [external.repo.owner, external.repo.name, external.revision, external.file, external.line],
    proposed,
    responsibility,
  ]);
};

type CodeLink = (line: Evidence) => ReactNode;

/** An evidence line opened on GitHub at the reviewed revision. */
const pinnedLine = (repo: RepoRef, revision: string, line: Pick<Evidence, "file" | "line">) => (
  <a
    href={`${githubBlobUrl(repo, revision, line.file)}#L${line.line}`}
    target="_blank"
    rel="noopener noreferrer"
    className="font-mono break-all"
  >
    {line.file}:{line.line}
  </a>
);

function Move({ move, codeLink }: { move: RelocationRecommendation; codeLink: CodeLink }) {
  const { evidence, external, proposed } = move.destination;
  return (
    <>
      <span className="block font-semibold">{move.responsibility}</span>
      <span className="block">Current location {codeLink(move.source)}</span>
      <span className="block">
        {proposed ? <>Proposed {proposed} · ownership evidence </> : "Destination "}
        {evidence && codeLink(evidence)}
        {external && (
          <>
            <span className="font-mono">
              {external.repo.owner}/{external.repo.name}
            </span>{" "}
            {pinnedLine(external.repo, external.revision.toLowerCase(), external)}
          </>
        )}
      </span>
      <span className="block">{move.reason}</span>
    </>
  );
}

/** Project-scale LLM relocation recommendations and the coverage behind their results. */
export function Relocations({
  view,
  paused = false,
  codeLink,
  threadLink,
}: {
  view?: RelocationsView | null;
  paused?: boolean;
  codeLink: CodeLink;
  threadLink: (id: string) => ReactNode;
}) {
  const heading = useId();
  const recommendations = view?.recommendations ?? [];
  const state = view?.state ?? "not_assessed";
  const message =
    state === "in_progress" && paused
      ? "Relocation assessment is waiting for the analysis to resume."
      : STATUS[state];
  return (
    <section
      aria-labelledby={heading}
      className="grid max-w-3xl gap-2 rounded-lg border border-border bg-surface px-4 py-3"
    >
      <div className="flex items-baseline gap-2">
        <h2 id={heading} className="font-semibold">
          Architectural relocations
        </h2>
        <ProvenanceTag source="llm" />
      </div>
      {state === "partial" && recommendations.length === 0 && (
        <p className="m-0">No relocation recommendations within the inspected scope.</p>
      )}
      {(state !== "assessed" || recommendations.length === 0) && <p className="m-0">{message}</p>}
      {!!view?.limits.length && (
        <ul className="m-0 list-disc pl-5 text-muted">
          {view.limits.map((limit, index) => (
            <li key={index}>{limit}</li>
          ))}
        </ul>
      )}
      {recommendations.length > 0 && (
        <ul className="m-0 grid list-none gap-2 p-0">
          {recommendations.map((move) => (
            <li
              key={relocationKey(move)}
              className="grid gap-1 rounded-md border border-border bg-surface-2 p-3"
            >
              <Move move={move} codeLink={codeLink} />
              {move.review_threads.map(threadLink)}
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}

/** Open the evidenced LLM relocation in place on an affected code line or review comment. */
export function RelocationMarker({
  move,
  pr,
}: {
  move: RelocationRecommendation;
  pr: Pick<PrLinkBase, "repo" | "head_sha">;
}) {
  const label = `LLM relocation recommendation for ${move.responsibility}`;
  return (
    <Popover
      label={label}
      tag="llm"
      hint="Open the relocation recommendation and its evidence."
      content={() => <Move move={move} codeLink={(line) => pinnedLine(pr.repo, pr.head_sha, line)} />}
    >
      <button
        type="button"
        aria-label={label}
        className="cursor-pointer rounded border border-llm px-1 text-[11px] leading-4 text-llm"
      >
        ↪<span className="sr-only"> Relocation</span>
      </button>
    </Popover>
  );
}
