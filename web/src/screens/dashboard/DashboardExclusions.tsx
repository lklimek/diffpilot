import { useState } from "react";
import { errorText } from "../../api/client";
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
        <button
          type="button"
          className={buttonClass("plain", true)}
          disabled={!cursor}
          onClick={() => setCursors(cursors.slice(0, -1))}
        >
          Previous exclusions
        </button>
        <span>Page {cursors.length + 1}</span>
        <button
          type="button"
          className={buttonClass("plain", true)}
          disabled={!next}
          onClick={() => next && setCursors([...cursors, next])}
        >
          Next exclusions
        </button>
      </nav>
    </>
  );
}
