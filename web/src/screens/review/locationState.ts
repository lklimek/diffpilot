import type { AnalysisId } from "../../api/generated/types";

interface ReviewLocationState {
  login: string;
  sessionScope: number;
  notice?: string;
  progressId?: AnalysisId;
}

/** Browser history outlives the React tree and can be reopened by another signed-in reader. */
export function reviewLocationState(state: unknown, login: string | undefined, scope: number | undefined) {
  const entry = state as ReviewLocationState | null;
  return scope !== undefined && login !== undefined && entry?.login === login && entry.sessionScope === scope
    ? entry
    : undefined;
}
