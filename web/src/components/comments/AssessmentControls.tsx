import { AssessmentQuotaText } from "./AssessmentQuotaText";
import type { AssessmentSettings } from "../../api/generated/types";

/** Active comment assessment method and daily UTC quota on a PR's Comments view. */
export function AssessmentControls({ settings }: { settings: AssessmentSettings }) {
  return (
    <div className="my-3 grid gap-1 text-sm">
      <p>Comment assessment uses prompt_v4.</p>
      <p>
        <AssessmentQuotaText quota={settings.quota} />
      </p>
    </div>
  );
}
