import type { CredentialStatus, PlanUsage } from "../../api/generated/types";

function planPercent(value: number): string {
  return `${value}%`; // wording-check: allow provider-observed plan usage (D13)
}

function timeText(iso: string, timeZone?: string): string {
  if (!timeZone) return iso;
  try {
    const format = new Intl.DateTimeFormat("en-GB", { dateStyle: "medium", timeStyle: "short", timeZone });
    return `${format.format(new Date(iso))} (${timeZone})`;
  } catch (error) {
    if (!(error instanceof RangeError)) throw error;
    return iso;
  }
}

function Projection({ usage, timeZone }: { usage: PlanUsage; timeZone?: string }) {
  const { used_percent: used, resets_at, observed_at, window_minutes } = usage;
  if (used === 100) return <p>The provider reported the limit reached.</p>;
  if (
    used == null ||
    !(used > 0 && used < 100) ||
    !resets_at ||
    !observed_at ||
    window_minutes == null ||
    window_minutes <= 0
  )
    return null;
  const duration = window_minutes * 60_000;
  const reset = Date.parse(resets_at);
  const start = reset - duration;
  const observed = Date.parse(observed_at);
  const elapsed = observed - start;
  if (!(elapsed > 0 && elapsed < duration)) return null;
  const projectedDuration = (elapsed * 100) / used;
  const rate = `at the average rate observed on ${timeText(observed_at, timeZone)}`;
  if (projectedDuration >= duration) return <p>Projected to last until reset {rate}.</p>;
  const estimate = new Date(start + projectedDuration).toISOString();
  return (
    <>
      <div
        className="relative mt-1 h-3 border-b border-muted"
        role="img"
        aria-label={`Window start to reset. Dashed line marks projected exhaustion at ${timeText(estimate, timeZone)}.`}
      >
        <span
          className="absolute inset-y-0 border-l-2 border-dashed border-text"
          style={{ left: planPercent((projectedDuration / duration) * 100) }}
        />
      </div>
      <div className="flex justify-between text-xs text-muted" aria-hidden="true">
        <span>Window start</span>
        <span>Reset</span>
      </div>
      <p>
        Projected exhaustion {timeText(estimate, timeZone)} {rate}.
      </p>
    </>
  );
}

function PlanWindow({
  label,
  usage,
  now,
  timeZone,
}: {
  label: string;
  usage: PlanUsage | null;
  now: Date;
  timeZone?: string;
}) {
  const reset = usage?.resets_at;
  const resetText = reset ? timeText(reset, timeZone) : "not reported yet";
  if (reset && Date.parse(reset) <= now.getTime())
    return (
      <p>
        {label}: reset at {resetText}; no newer observation.
      </p>
    );
  const used = usage?.used_percent;
  if (used == null || !(used >= 0 && used <= 100))
    return (
      <p>
        {label}: not reported yet; resets at {resetText}.
      </p>
    );
  const available = Number((100 - used).toPrecision(15));
  const shares = `${planPercent(used)} used, ${planPercent(available)} available`;
  return (
    <div className="grid min-w-0 gap-1">
      <p data-codex-plan-usage>
        {label}: {shares}; resets at {resetText}.
      </p>
      <div
        role="meter"
        aria-label={label}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={used}
        aria-valuetext={shares}
        className="h-2 w-full overflow-hidden rounded-full bg-add-bd"
      >
        <div className="h-full bg-high-bd" style={{ width: planPercent(used) }} />
      </div>
      {usage && <Projection usage={usage} timeZone={timeZone} />}
    </div>
  );
}

/** Provider-reported plan usage, including when a window reset after the last observation. */
export function CodexPlanUsage({
  status,
  now,
  timeZone,
}: {
  status?: CredentialStatus;
  now: Date;
  timeZone?: string;
}) {
  if (status?.state !== "linked") return <p>Plan usage has not been reported.</p>;
  return (
    <>
      {status.paused_until && Date.parse(status.paused_until) > now.getTime() && (
        <p>Plan usage paused until {timeText(status.paused_until, timeZone)}.</p>
      )}
      <PlanWindow label="Primary plan usage" usage={status.telemetry.primary} now={now} timeZone={timeZone} />
      <PlanWindow
        label="Secondary plan usage"
        usage={status.telemetry.secondary}
        now={now}
        timeZone={timeZone}
      />
    </>
  );
}
