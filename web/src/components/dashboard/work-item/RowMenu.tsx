import { useRef, useState } from "react";
import type { WorkItem } from "../../../api/generated/types";
import { BUSY_NOTE } from "../../button/button";
import { GithubIcon } from "../../github/GithubMark";
import { isGithubUrl } from "../../github/links";
import { MenuButton, MenuItem } from "../../menu/MenuButton";
import { useOutsidePress } from "../../popover/useOutsidePress";
import { WatchControl } from "../../watch/WatchControl";
import { httpUrl } from "../common/OpenExternal";
import { SnoozePanel } from "../snooze-menu/SnoozePanel";

export interface RowActions {
  onSetP0Suppressed?: (suppressed: boolean) => void;
  changingP0?: boolean;
  onWatch?: (watching: boolean) => void;
  watched?: boolean;
  watching?: boolean;
  onSnooze?: (days: number) => void;
  snoozing?: boolean;
}

export function RowMenu({
  item,
  onWatch,
  onSetP0Suppressed,
  changingP0,
  watched = false,
  watching,
  onSnooze,
  snoozing,
}: RowActions & { item: WorkItem }) {
  const [snooze, setSnooze] = useState(false);
  const wrapper = useRef<HTMLDivElement>(null);
  const trigger = useRef<HTMLButtonElement>(null);
  const url = httpUrl(item.url);
  const github = url && isGithubUrl(url);
  const canWatch = item.kind === "pr" && onWatch;
  const close = () => {
    setSnooze(false);
    trigger.current?.focus();
  };
  useOutsidePress(snooze, wrapper, () => setSnooze(false));
  const canRestore = item.p0_suppressed && onSetP0Suppressed;
  if (!canRestore && !canWatch && !onSnooze && !github) return null;

  return (
    <div
      ref={wrapper}
      className="relative"
      onKeyDown={(event) => {
        if (!snooze || event.key !== "Escape" || event.defaultPrevented) return;
        event.preventDefault();
        event.stopPropagation();
        close();
      }}
    >
      <MenuButton
        label={`More actions for ${item.id}`}
        trigger={<span aria-hidden>⋯</span>}
        triggerRef={trigger}
        className="inline-flex size-7 cursor-pointer items-center justify-center rounded-md border border-transparent text-muted hover:border-border hover:text-text aria-expanded:border-accent"
      >
        {canWatch && (
          <WatchControl
            variant="menuitem"
            busy={watching}
            watching={watched}
            onChange={onWatch}
            disabledReason={item.private ? "Watch reads comments from public repositories." : undefined}
          />
        )}
        {canRestore && (
          <MenuItem
            label="Restore P0"
            description="Show the alarm if the current assessment still raises it."
            disabledReason={changingP0 ? BUSY_NOTE : undefined}
            onSelect={() => onSetP0Suppressed(false)}
          />
        )}
        {onSnooze && (
          <MenuItem
            label="Snooze…"
            description="1, 3, 7, 30 days or a custom length."
            disabledReason={snoozing ? BUSY_NOTE : undefined}
            onSelect={() => setSnooze(true)}
          />
        )}
        {github && (
          <MenuItem
            label="Open on GitHub"
            description="Opens in a new tab."
            href={url}
            external
            icon={<GithubIcon />}
          />
        )}
      </MenuButton>
      {snooze && onSnooze && (
        <SnoozePanel itemId={item.id} onSnooze={onSnooze} onClose={close} pending={snoozing} />
      )}
    </div>
  );
}
