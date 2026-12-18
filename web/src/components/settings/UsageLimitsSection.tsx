import { AssessmentQuotaText } from "../comments/AssessmentQuotaText";
import { Tooltip } from "../tooltip/Tooltip";
import { useEffect, useId, useRef, useState, type ReactNode } from "react";
import type {
  AssessmentQuota,
  CredentialStatus,
  LlmCallOutcome,
  LlmTestResult,
  RankingUsage,
  UsageTotals,
  UsageWindows,
} from "../../api/generated/types";
import { buttonClass } from "../button/button";
import { dateTimeText } from "../format/time";
import { useAction } from "../inspector/action";
import { UsageLine } from "../usage/UsageLine";
import { CodexPlanUsage } from "./CodexPlanUsage";
import { Section } from "./Section";

function Tile({ title, children }: { title: string; children: ReactNode }) {
  const id = useId();
  return (
    <section
      aria-labelledby={id}
      className="grid min-w-0 content-start gap-1 rounded-lg border border-border bg-surface-2 p-3 text-sm"
    >
      <h3 id={id} className="font-semibold">
        {title}
      </h3>
      {children}
    </section>
  );
}

function resetTime(at: string, zone?: string): string {
  const date = new Date(at);
  if (Number.isNaN(date.getTime())) return "an unknown time";
  if (zone) {
    try {
      return `${new Intl.DateTimeFormat("en-GB", { timeStyle: "short", timeZone: zone }).format(date)} (${zone})`;
    } catch (error) {
      if (!(error instanceof RangeError)) throw error;
    }
  }
  return dateTimeText(at);
}

function tokenUsageFallback(usage: UsageWindows | UsageTotals | null | undefined): string {
  if (usage === undefined) return "loading…";
  if (usage === null) return "not available yet";
  return "0 jobs with token reports";
}

function microsecondInstant(iso: string): string {
  const match = /^(.+T\d{2}:\d{2}:\d{2})(?:\.(\d+))?Z$/.exec(iso);
  const head = match?.[1];
  if (!head) return iso;
  const fraction = (match[2] ?? "").slice(0, 6).replace(/0+$/, "");
  return fraction ? `${head}.${fraction}Z` : `${head}Z`;
}

/** Usage based on server counts and the last observations from the provider. */
export function UsageLimitsSection({
  ranking,
  rankingError,
  rankingZone,
  onReset,
  quota,
  quotaError,
  tokens,
  tokensError,
  codex,
  codexError,
  now,
  lastCall,
  onTestLlm,
  testingLlm,
  testLlmResult,
  testLlmError,
  testedModelLabel,
  modelLabels,
}: {
  ranking?: RankingUsage | null;
  rankingError?: string;
  rankingZone?: string;
  onReset: () => Promise<unknown>;
  quota?: AssessmentQuota;
  quotaError?: string;
  tokens?: UsageWindows | null;
  tokensError?: string;
  codex?: CredentialStatus;
  codexError?: string;
  now: Date;
  lastCall?: LlmCallOutcome | null;
  onTestLlm?: () => void;
  testingLlm?: boolean;
  testLlmResult?: LlmTestResult;
  testLlmError?: string;
  testedModelLabel?: string;
  modelLabels?: Readonly<Record<string, string>>;
}) {
  const [confirm, setConfirm] = useState(false);
  const trigger = useRef<HTMLButtonElement>(null);
  const action = useAction();
  const cancel = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    if (confirm) cancel.current?.focus();
  }, [confirm]);
  const close = () => {
    setConfirm(false);
    trigger.current?.focus();
  };
  const reset = async () => {
    if (await action.run(onReset)) close();
  };
  return (
    <Section title="Usage and limits">
      <div className="grid grid-cols-1 @min-[560px]/settings:grid-cols-[repeat(auto-fit,minmax(260px,1fr))] gap-3">
        <Tile title="Ranking today">
          {ranking ? (
            <>
              <p className="font-semibold">
                {ranking.sent_today} of {ranking.daily_cap} items sent for judgement
              </p>
              <meter
                aria-label="Items sent for judgement today"
                aria-valuetext={`${ranking.sent_today} of ${ranking.daily_cap} items`}
                value={ranking.sent_today}
                max={Math.max(1, ranking.daily_cap)}
                className="w-full accent-accent"
              />
              <p>Up to {ranking.per_refresh_cap} per refresh</p>
              <p>Resets at {resetTime(ranking.resets_at, rankingZone)}</p>
              <p>Left provisional by a limit: {ranking.left_provisional}</p>
              <Tooltip tip="Shows what will be reset before you confirm.">
                <button
                  ref={trigger}
                  type="button"
                  aria-expanded={confirm}
                  className={`${buttonClass("plain")} w-fit`}
                  onClick={() => {
                    action.setError(null);
                    setConfirm(true);
                  }}
                >
                  Reset my limits
                </button>
              </Tooltip>
              {confirm && (
                <div
                  role="group"
                  aria-label="Confirm ranking limit reset"
                  className="grid gap-1"
                  onKeyDown={(event) => {
                    if (event.key === "Escape" && !action.busy) close();
                  }}
                >
                  <p>
                    Sets today’s count to 0 for you; a running ranking continues; the per-refresh cap stays.
                  </p>
                  <div className="flex flex-wrap gap-2">
                    <Tooltip tip="Keeps today’s ranking count.">
                      <button
                        type="button"
                        ref={cancel}
                        aria-disabled={action.busy || undefined}
                        className={buttonClass("plain")}
                        onClick={() => !action.busy && close()}
                      >
                        Cancel
                      </button>
                    </Tooltip>
                    <Tooltip tip="Sets your count for today to zero.">
                      <button
                        type="button"
                        aria-disabled={action.busy || undefined}
                        className={buttonClass("plain")}
                        onClick={() => void reset()}
                      >
                        Reset today&apos;s count
                      </button>
                    </Tooltip>
                  </div>
                </div>
              )}
              {action.error && <p role="alert">{action.error}</p>}
            </>
          ) : rankingError ? (
            <p role="alert">Could not load ranking usage. {rankingError}</p>
          ) : (
            <p role="status">{ranking === undefined ? "Loading ranking usage…" : "Not available yet"}</p>
          )}
        </Tile>
        <Tile title="Comment assessment">
          {quota ? (
            <p>
              <AssessmentQuotaText quota={quota} />
            </p>
          ) : quotaError ? (
            <p role="alert">{quotaError}</p>
          ) : (
            <p role="status">Loading comment assessment usage…</p>
          )}
        </Tile>
        <Tile title="Tokens">
          {tokensError ? (
            <p role="alert">Could not load token usage. {tokensError}</p>
          ) : (
            (
              [
                ["Today", tokens?.today, tokens],
                ["Last 7 days", tokens?.last_7_days, tokens],
                [
                  "This month",
                  tokens?.this_month,
                  tokens === undefined ? undefined : (tokens?.this_month ?? null),
                ],
              ] as const
            ).map(([label, usage, fallback]) =>
              usage?.jobs ? (
                <UsageLine key={label} label={label} usage={usage} />
              ) : (
                <p key={label}>
                  {label}: {tokenUsageFallback(fallback)}
                </p>
              ),
            )
          )}
        </Tile>
        {codex?.mode === "sub2api" ? (
          <Tile title="Manual configuration">
            {codex.paused_until && Date.parse(codex.paused_until) > now.getTime() && (
              <p>Usage paused until {dateTimeText(codex.paused_until)}.</p>
            )}
            <p>Check your balance with your API provider.</p>
          </Tile>
        ) : (
          <Tile title="Codex plan">
            <p className="text-xs text-muted">Reported by the provider.</p>
            <CodexPlanUsage status={codex} now={now} timeZone={rankingZone} />
          </Tile>
        )}
        {lastCall !== undefined && (
          <Tile title="Last LLM call">
            {(() => {
              const providerCall = codex?.last_call ?? null;
              const sameCall =
                lastCall != null &&
                providerCall != null &&
                microsecondInstant(lastCall.at) === microsecondInstant(providerCall.at) &&
                lastCall.status.state === providerCall.status.state;
              const primaryCall =
                sameCall && providerCall.status.state === "not_working" && providerCall.status.diagnostic
                  ? providerCall
                  : (lastCall ?? providerCall);
              const showSeparateProvider =
                lastCall != null &&
                providerCall != null &&
                !sameCall &&
                (lastCall.status.state === "not_working" || providerCall.status.state === "not_working");
              const showRelinkAlongside =
                sameCall &&
                lastCall.status.state === "not_working" &&
                providerCall.status.state === "not_working" &&
                providerCall.status.diagnostic != null &&
                lastCall.status.message !== providerCall.status.message &&
                lastCall.status.message.includes("Link your Codex account");
              if (!primaryCall) return <p>No LLM call yet.</p>;
              return (
                <>
                  <p>
                    {primaryCall.status.state === "working" ? "Succeeded" : "Failed"} ·{" "}
                    {dateTimeText(primaryCall.at)}
                  </p>
                  {primaryCall.status.state === "not_working" && <p>{primaryCall.status.message}</p>}
                  {showRelinkAlongside && lastCall.status.state === "not_working" && (
                    <p>{lastCall.status.message}</p>
                  )}
                  {showSeparateProvider && (
                    <div className="mt-1 grid gap-0.5 border-t border-border pt-1">
                      <p className="text-xs text-muted">
                        Latest provider response ·{" "}
                        {providerCall.status.state === "working" ? "Succeeded" : "Failed"} ·{" "}
                        {dateTimeText(providerCall.at)}
                      </p>
                      {providerCall.status.state === "not_working" && <p>{providerCall.status.message}</p>}
                    </div>
                  )}
                </>
              );
            })()}
            {onTestLlm &&
              (() => {
                const linked = codex?.state === "linked";
                const testBlocked = Boolean(testingLlm) || !linked;
                const testTip = testingLlm
                  ? "Wait for the current LLM test to finish."
                  : !codex
                    ? codexError
                      ? "Provider status could not be loaded."
                      : "Provider status is loading."
                    : !linked
                      ? "Link your Codex account or save a manual provider first."
                      : `Runs one small synthetic test call using ${testedModelLabel ?? "your saved model"} and your active provider.`;
                const testedName = testLlmResult
                  ? (modelLabels?.[testLlmResult.model] ?? testLlmResult.model)
                  : undefined;
                return (
                  <div className="mt-1 grid gap-1">
                    <Tooltip tip={testTip}>
                      <button
                        type="button"
                        aria-disabled={testBlocked || undefined}
                        className={`${buttonClass("plain", true)} w-fit`}
                        onClick={() => {
                          if (!testBlocked) onTestLlm();
                        }}
                      >
                        {testingLlm ? "Testing LLM…" : "Test LLM"}
                      </button>
                    </Tooltip>
                    {testingLlm && <p role="status">Testing {testedModelLabel ?? "your saved model"}…</p>}
                    {!testingLlm && testLlmError && <p role="alert">{testLlmError}</p>}
                    {!testingLlm &&
                      !testLlmError &&
                      testLlmResult &&
                      (testLlmResult.status.state === "working" ? (
                        <p role="status">
                          Test succeeded · {testedName} · {testLlmResult.duration_ms} ms
                        </p>
                      ) : (
                        <p role="alert">
                          Test failed · {testedName}: {testLlmResult.status.message}
                        </p>
                      ))}
                  </div>
                );
              })()}
          </Tile>
        )}
      </div>
    </Section>
  );
}
