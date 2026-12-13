import { useState } from "react";
import { errorText } from "../../api/client";
import { Tooltip } from "../../components/tooltip/Tooltip";
import { buttonClass } from "../../components/button/button";
import {
  ExcludedItems,
  type ExcludedItemsProps,
} from "../../components/dashboard/excluded-items/ExcludedItems";
import { useExcludedPage } from "./queries";

/** Shows one excluded page at a time; a new first-page cursor resets navigation to that revision. */
export function DashboardExclusions(props: ExcludedItemsProps) {
  const next = props.exclusions?.next_cursor;
  return next ? <PagedExclusions key={next} {...props} /> : <ExcludedItems {...props} />;
}

function PagedExclusions({ exclusions, ...options }: ExcludedItemsProps) {
  const [cursors, setCursors] = useState<string[]>([]);
  const cursor = cursors.at(-1);
  const page = useExcludedPage(cursor);
  const current = cursor ? page.data : exclusions;
  const next = current?.next_cursor;
  return (
    <>
      {current && <ExcludedItems exclusions={current} {...options} />}
      {cursor && page.isPending && <p role="status">Loading exclusions…</p>}
      {page.isError && <p role="alert">{errorText(page.error)}</p>}
      <nav aria-label="Excluded pages" className="mt-2 flex items-center gap-2 text-xs">
        <Tooltip
          tip={
            cursor
              ? "Show the previous page of excluded and snoozed items."
              : "You are on the first page of exclusions."
          }
        >
          <button
            type="button"
            className={buttonClass("plain", true)}
            aria-disabled={!cursor || undefined}
            onClick={() => cursor && setCursors(cursors.slice(0, -1))}
          >
            Previous exclusions
          </button>
        </Tooltip>
        <span>Page {cursors.length + 1}</span>
        <Tooltip
          tip={
            next
              ? "Show more excluded and snoozed items."
              : current
                ? "You are on the last page of exclusions."
                : page.isPending
                  ? "The next page is unavailable until this page loads."
                  : "This page could not load. Go back one page and try again."
          }
        >
          <button
            type="button"
            className={buttonClass("plain", true)}
            aria-disabled={!next || undefined}
            onClick={() => next && setCursors([...cursors, next])}
          >
            Next exclusions
          </button>
        </Tooltip>
      </nav>
    </>
  );
}
