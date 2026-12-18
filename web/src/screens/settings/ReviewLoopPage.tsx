import { useCallback, useState } from "react";
import { useAssessmentSettings } from "../../api/assessment-settings";
import { useMarkedItems } from "../../api/review-loop";
import { errorText } from "../../api/client";
import { useNotifySetting } from "../../app/workNotifications";
import { AssessmentSettingsCard } from "../../components/settings/AssessmentSettingsCard";
import { MarkedItemsCard } from "../../components/settings/MarkedItemsCard";
import { NotificationsCard } from "../../components/settings/NotificationsCard";
import { Section } from "../../components/settings/Section";
import { StatusMessage } from "../../components/status/StatusMessage";
import { NotificationChannels } from "./NotificationChannels";
import { useReportDirty } from "./useReportDirty";

export function ReviewLoopPage({
  onDirtyChange,
  scope,
}: {
  scope: number;
  onDirtyChange: (dirty: boolean) => void;
}) {
  const assessment = useAssessmentSettings(scope);
  const marks = useMarkedItems(scope);
  const [dirty, setDirty] = useState({ ntfy: false, webhook: false });
  const channelDirty = useCallback(
    (kind: "ntfy" | "webhook", value: boolean) => setDirty((current) => ({ ...current, [kind]: value })),
    [],
  );
  useReportDirty(dirty.ntfy || dirty.webhook, onDirtyChange);
  const notify = useNotifySetting();
  return (
    <>
      {assessment.data ? (
        <AssessmentSettingsCard settings={assessment.data} />
      ) : (
        <Section title="Comment assessment">
          <StatusMessage kind={assessment.isError ? "error" : "loading"}>
            {assessment.isError ? errorText(assessment.error) : "Loading assessment settings…"}
          </StatusMessage>
        </Section>
      )}
      <section
        id="notifications"
        aria-labelledby="notifications-heading"
        className="grid min-w-0 scroll-mt-16 gap-4"
      >
        <h2 id="notifications-heading" className="text-base font-semibold">
          Notifications
        </h2>
        <NotificationsCard {...notify} />
        <NotificationChannels scope={scope} onDirtyChange={channelDirty} />
      </section>
      <MarkedItemsCard
        items={marks.data?.pages.flatMap((page) => page.items)}
        error={marks.isError ? errorText(marks.error) : undefined}
        loadingOlder={marks.isFetchingNextPage}
        onShowOlder={marks.hasNextPage ? () => void marks.fetchNextPage() : undefined}
      />
    </>
  );
}
