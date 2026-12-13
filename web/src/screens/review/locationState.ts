import type { AnalysisId } from "../../api/generated/types";

interface ReviewLocationState {
  login: string;
  streamReader: string;
  notice?: string;
  progressId?: AnalysisId;
}

/** Browser history outlives the React tree and can be reopened by another signed-in reader. */
export function reviewLocationState(
  state: unknown,
  login: string | undefined,
  streamReader: string | null | undefined,
) {
  const entry = state as ReviewLocationState | null;
  return streamReader && login !== undefined && entry?.login === login && entry.streamReader === streamReader
    ? entry
    : undefined;
}
