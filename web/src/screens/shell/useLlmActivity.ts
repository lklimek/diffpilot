import { skipToken, useQuery } from "@tanstack/react-query";
import { api } from "../../api/client";
import { useReviewSession } from "../../api/queries";
import { useNow } from "../../app/now";
import { llmActivityKey } from "../../app/userEvents";

/** Bootstrap job activity, then follow the signed-in user's stream. */
export function useLlmActivity(login: string) {
  const now = new Date(useNow());
  const { reader } = useReviewSession();
  const scope = reader?.login === login ? reader.sessionScope : undefined;
  const jobs = useQuery({
    queryKey: llmActivityKey(scope),
    queryFn: scope === undefined ? skipToken : ({ signal }) => api.getLlmActivity(scope, signal),
    retry: false,
    staleTime: Infinity,
    refetchOnReconnect: false,
    refetchOnWindowFocus: false,
    refetchOnMount: false,
  });
  return { now, activity: jobs.data === undefined && jobs.isError ? null : jobs.data };
}
