import { useState } from "react";
import { ApiError, errorText } from "../../api/client";
import type { PrSummary } from "../../api/generated/types";
import { useLineAnnotationWork } from "../../api/queries";
import { buttonClass } from "../../components/button/button";
import { StatusMessage } from "../../components/status/StatusMessage";
import { Tooltip } from "../../components/tooltip/Tooltip";

/** Reading status and showing text are independent of requesting generation. */
export function useFileLineAnnotations(pr: PrSummary, path: string | undefined, current = true) {
  const [shown, show] = useState(false);
  const work = useLineAnnotationWork(
    pr,
    current ? { base_sha: pr.base_sha, head_sha: pr.head_sha } : undefined,
    shown ? (path ?? null) : null,
  );
  const annotations =
    shown && current && !work.status.isError
      ? new Map(work.lines.data?.lines.map((line) => [`${line.side}:${line.line}`, line.text]))
      : undefined;
  return { ...work, annotations, current, shown, show };
}

export function LineAnnotationsControls({ work }: { work: ReturnType<typeof useFileLineAnnotations> }) {
  if (!work.current) return null;
  const { status, lines, setDemand, shown, show } = work;
  if (status.error instanceof ApiError && status.error.code === "pr_head_changed") {
    return (
      <p className="m-0 text-xs text-muted">
        Line annotation generation is available on the current revision.
      </p>
    );
  }
  const data = status.data;
  const queued = data?.state === "queued";
  const running = data?.state === "running";
  const ready = data?.state === "ready";
  const partial = data?.state === "partial";
  const failed = data?.state === "failed";
  const started = Boolean(queued || running);
  const unavailable = setDemand.isPending || !data;
  const progress =
    data && data.state !== "idle"
      ? `${data.completed_lines}/${data.total_lines} lines · ${queued ? "Queued" : running ? "Generating" : ready ? "Ready" : partial ? "Partial" : "Failed"}`
      : null;
  return (
    <section aria-label="Line annotations" className="flex flex-wrap items-center gap-2">
      {!ready && !started && (
        <Tooltip
          tip={
            unavailable
              ? "Checking annotation status."
              : "Requests explanations for added and removed lines across the whole pull request. Uses your selected LLM provider."
          }
        >
          <button
            type="button"
            className={buttonClass("plain", true)}
            aria-disabled={unavailable || undefined}
            onClick={() => {
              if (!unavailable) setDemand.mutate(true);
            }}
          >
            {setDemand.isPending
              ? "Requesting…"
              : partial || failed
                ? "Retry line annotations"
                : "Generate line annotations"}
          </button>
        </Tooltip>
      )}
      {Boolean(data?.completed_lines) && (
        <Tooltip tip="Shows or hides the explanations already available for this revision.">
          <button
            type="button"
            aria-pressed={shown}
            className={buttonClass("plain", true)}
            onClick={() => show(!shown)}
          >
            {shown ? "Hide line annotations" : "Show line annotations"}
          </button>
        </Tooltip>
      )}
      {progress && (
        <span role="status" className="text-xs text-muted">
          {progress} {data?.detail}
        </span>
      )}
      {(setDemand.error || status.error || (shown && lines.error)) && (
        <StatusMessage kind="error">
          {errorText(setDemand.error ?? status.error ?? lines.error)}
        </StatusMessage>
      )}
    </section>
  );
}
