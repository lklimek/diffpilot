import { buttonClass, busyTip } from "../../button/button";
import { Tooltip } from "../../tooltip/Tooltip";

export function RowActionButton({
  id,
  itemKey,
  label,
  tip,
  pendingKeys,
  onAction,
}: {
  id: string;
  itemKey: string | undefined;
  label: string;
  tip: string;
  pendingKeys: string[];
  onAction?: (key: string) => void;
}) {
  if (!itemKey || !onAction) return null;
  const busy = pendingKeys.includes(itemKey);
  return (
    <Tooltip tip={busyTip(tip, busy)}>
      <button
        type="button"
        aria-label={`${label} ${id}`}
        aria-disabled={busy || undefined}
        onClick={() => {
          if (!busy) onAction(itemKey);
        }}
        className={`${buttonClass("plain", true)} shrink-0`}
      >
        {label}
      </button>
    </Tooltip>
  );
}
