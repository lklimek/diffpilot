import { AssessmentQuotaText } from "../comments/AssessmentQuotaText";
import type { AssessmentSettings } from "../../api/generated/types";
import { SettingsCard } from "./Card";
import { HelpTip } from "./HelpTip";

/** Active comment assessment method and daily UTC quota. */
export function AssessmentSettingsCard({ settings }: { settings: AssessmentSettings }) {
  return (
    <SettingsCard title="Comment assessment" help={<HelpTip topic="comment_assessment" />}>
      <p>
        Method: <strong>prompt_v4</strong>. New comment assessments always use prompt_v4.
      </p>
      <p>
        <AssessmentQuotaText quota={settings.quota} />
      </p>
    </SettingsCard>
  );
}
