import { useState, type ReactNode } from "react";
import { Link } from "react-router";
import type {
  AnalysisSummary,
  PrPage,
  PrWorkRow,
  PrWorkState,
  PrWorkTarget,
  SizeWarning as Warning,
} from "../../api/generated/types";
import { errorText } from "../../api/client";
import { usePrAnalysisWork } from "../../api/queries";
import { buttonClass } from "../../components/button/button";
import { prGithubUrl } from "../../components/github/links";
import { SizeWarning } from "../../components/pr-form/SizeWarning";
import { StatusMessage } from "../../components/status/StatusMessage";
import { Tooltip } from "../../components/tooltip/Tooltip";
import { analysisPath, commentsPath, prFilesPath } from "./paths";

const STATE: Record<PrWorkState, string> = {
  idle: "Not requested",
  waiting: "Waiting",
  queued: "Queued",
  running: "Running",
  ready: "Complete",
  partial: "Partial",
  failed: "Failed",
  stale: "Outdated",
};

function ActionLink({
  name,
  href,
  tip,
  reason,
}: {
  name: string;
  href: string | null;
  tip: string;
  reason?: string;
}) {
  return (
    <Tooltip tip={href ? tip : (reason ?? "Unavailable")}>
      {href ? (
        <Link className={buttonClass("plain")} to={href}>
          {name}
        </Link>
      ) : (
        <button type="button" aria-disabled="true" className={buttonClass("plain", true)}>
          {name}
        </button>
      )}
    </Tooltip>
  );
}

function WorkRow({
  name,
  status,
  busy,
  onSelect,
  mixed = false,
  expanded,
  child,
  action,
  describedBy,
}: {
  name: string;
  status: PrWorkRow | undefined;
  busy: boolean;
  onSelect: (selected: boolean) => void;
  mixed?: boolean;
  expanded?: ReactNode;
  child?: boolean;
  action?: string;
  describedBy?: string;
}) {
  const retry = status?.state === "failed" || (status?.selected && status.state === "idle");
  const actionLabel = action ?? (retry ? "Retry" : undefined);
  const blocked =
    !status ||
    busy ||
    (status.selected && !mixed && !status.can_withdraw && status.state !== "failed") ||
    (!status.selected && status.state === "ready");
  return (
    <tr className="border-t border-border">
      <td className="px-3 py-2 align-top">
        <input
          type="checkbox"
          aria-label={name}
          aria-describedby={describedBy}
          aria-checked={mixed ? "mixed" : undefined}
          ref={(control) => {
            if (control) control.indeterminate = mixed;
          }}
          checked={status?.selected ?? false}
          disabled={blocked}
          onChange={(event) => onSelect(event.target.checked)}
          className="size-4 accent-accent"
        />
      </td>
      <th scope="row" className={`py-2 pr-3 text-left font-semibold ${child ? "pl-4" : ""}`}>
        {name} {expanded}
      </th>
      <td className="py-2 pr-3">
        <span className={status?.state === "failed" ? "text-high" : ""}>
          {status ? STATE[status.state] : "Checking…"}
        </span>
        {status?.detail && <span className="ml-1.5 text-muted">{status.detail}</span>}
        {actionLabel && (
          <Tooltip
            tip={
              busy
                ? "Another request is being saved."
                : action === "Assess new comments"
                  ? "Uses your selected LLM provider to assess comments that need an update."
                  : "Requests the remaining work for this analysis."
            }
          >
            <button
              type="button"
              className={`ml-2 ${buttonClass("plain", true)}`}
              aria-disabled={busy || undefined}
              onClick={() => {
                if (!busy) onSelect(true);
              }}
              aria-label={actionLabel === "Retry" ? `Retry ${name}` : actionLabel}
            >
              {actionLabel}
            </button>
          </Tooltip>
        )}
      </td>
    </tr>
  );
}

/** The selected work is stored per reader, so reloads and other tabs show server status. */
export function PrAnalysisTable({
  page,
  fallback,
  sizeWarning,
  sizeWarningId,
}: {
  page: PrPage;
  fallback: AnalysisSummary | null;
  sizeWarning?: Warning;
  sizeWarningId?: string;
}) {
  const pr = page.pr;
  const { read, request } = usePrAnalysisWork(pr, prGithubUrl(pr));
  const [expanded, setExpanded] = useState(false);
  const work = read.data;
  const headChanged = work !== undefined && work.head !== page.head;
  const busy = request.isPending || headChanged;
  const flows = work?.flow_rows ?? [];
  const allFlows = flows.length ? flows.every((flow) => flow.work.selected) : (work?.flows.selected ?? false);
  const someFlows = flows.some((flow) => flow.work.selected);
  const overview = work && { ...work.flows, selected: allFlows };
  const current = fallback?.pr.head_sha === page.head ? fallback : null;
  const fallbackReady =
    current?.review_ready || current?.state.state === "finished" ? (current?.id ?? null) : null;
  const ready = headChanged ? null : work?.review_ready ? work.analysis_id : fallbackReady;
  const toggle = (target: PrWorkTarget) => (selected: boolean) => {
    if (!work || busy) return;
    request.mutate({ head: page.head, target, selected });
  };
  return (
    <section
      aria-label="PR analyses"
      className="grid gap-2 rounded-lg border border-border bg-surface px-3 py-2.5"
    >
      <nav aria-label="Review sections" className="flex flex-wrap gap-2">
        <ActionLink
          name="Flows"
          href={ready ? analysisPath(pr, ready) : null}
          tip="Review the changes flow by flow."
          reason="Available after Initial analysis."
        />
        <ActionLink
          name="Open Files"
          href={prFilesPath(pr)}
          tip="Review the changed files and mark them Viewed."
        />
        <ActionLink
          name="Dependencies"
          href={ready ? analysisPath(pr, ready, "deps") : null}
          tip="Explore dependencies affected by the changes."
          reason="Available after Initial analysis."
        />
        <ActionLink
          name="Comments"
          href={commentsPath(pr)}
          tip="Read GitHub comments and any saved assessments."
        />
      </nav>
      {headChanged && (
        <StatusMessage kind="error">
          The PR head changed. Reload this page before requesting analysis.
        </StatusMessage>
      )}
      {sizeWarning && <SizeWarning warning={sizeWarning} id={sizeWarningId} />}
      <div className="overflow-x-auto">
        <table className="w-full border-collapse text-sm" aria-label="Analysis requests">
          <thead>
            <tr className="text-left text-xs text-muted">
              <th scope="col" className="w-10">
                <span className="sr-only">Requested</span>
              </th>
              <th scope="col">Analysis</th>
              <th scope="col">Status</th>
            </tr>
          </thead>
          <tbody>
            <WorkRow
              name="Initial analysis"
              status={work?.initial}
              busy={busy}
              onSelect={toggle({ kind: "initial" })}
              describedBy={sizeWarningId}
            />
            <WorkRow
              name="Flow analysis"
              status={overview}
              mixed={!allFlows && someFlows}
              busy={busy}
              onSelect={toggle({ kind: "all_flows" })}
              expanded={
                flows.length > 0 && (
                  <Tooltip tip="Shows or hides the checkboxes for individual flows.">
                    <button
                      type="button"
                      aria-expanded={expanded}
                      className={buttonClass("plain", true)}
                      onClick={() => setExpanded(!expanded)}
                    >
                      {expanded ? "Hide flows" : "Choose flows"}
                    </button>
                  </Tooltip>
                )
              }
            />
            {expanded &&
              flows.map((flow) => (
                <WorkRow
                  key={flow.id}
                  name={flow.title}
                  status={flow.work}
                  busy={busy}
                  onSelect={toggle({ kind: "flow", flow_id: flow.id })}
                  child
                />
              ))}
            <WorkRow
              name="Comment assessment"
              status={work?.comments}
              busy={busy}
              onSelect={toggle({ kind: "comments" })}
              action={
                work?.comments.state === "partial" || work?.comments.state === "ready"
                  ? "Assess new comments"
                  : undefined
              }
            />
            <WorkRow
              name="File line annotations"
              status={work?.annotations}
              busy={busy}
              onSelect={toggle({ kind: "annotations" })}
              action={work?.annotations.state === "partial" ? "Retry" : undefined}
            />
          </tbody>
        </table>
      </div>
      {(request.error || read.error) && (
        <StatusMessage kind="error">{errorText(request.error ?? read.error)}</StatusMessage>
      )}
    </section>
  );
}
