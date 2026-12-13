import { useEffect, useState } from "react";
import { skipToken, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { api, errorText } from "./client";
import type { AssessmentConfig, PrRef } from "./generated/types";

/** Safe plan status; a read never initiates a device challenge. */
export function useCodexAccount(now: number, scope: number) {
  const client = useQueryClient();
  const link = useMutation({ mutationFn: () => api.linkCodex(scope), retry: false });
  const [savingKey, setSavingKey] = useState(false);
  // Never put a personal key in mutation variables or query data.
  const connect = async (value: Parameters<typeof api.setSub2Api>[1], generation: number) => {
    setSavingKey(true);
    link.reset();
    unlink.reset();
    try {
      await api.setSub2Api(scope, value, generation);
      return undefined;
    } catch (reason) {
      return errorText(reason);
    } finally {
      await Promise.all([
        client.invalidateQueries({ queryKey: ["codex", scope] }),
        client.invalidateQueries({ queryKey: ["settings"] }),
      ]);
      setSavingKey(false);
    }
  };
  const unlink = useMutation({
    mutationFn: (generation: number) => api.unlinkCodex(scope, generation),
    retry: false,
    onSettled: async () => {
      link.reset();
      await Promise.all([
        client.invalidateQueries({ queryKey: ["codex", scope] }),
        client.invalidateQueries({ queryKey: ["settings"] }),
      ]);
    },
  });
  const status = useQuery({
    queryKey: ["codex", scope, link.submittedAt, link.isSuccess],
    queryFn: () => api.getCodexLink(scope),
    enabled: !link.isPending && !unlink.isPending,
    refetchInterval: (query) =>
      savingKey
        ? false
        : (!query.state.data || query.state.data.state === "linking") &&
            (!query.state.data?.challenge || Date.parse(query.state.data.challenge.expires_at) > now)
          ? 2000
          : query.state.data?.state === "linked"
            ? 30_000
            : false,
    retry: false,
  });
  useEffect(() => {
    if (status.data?.state === "linked") void client.invalidateQueries({ queryKey: ["settings"] });
  }, [client, status.data]);
  const challenge =
    status.data?.state === "linked" || status.data?.state === "relink_needed"
      ? undefined
      : (status.data?.challenge ?? link.data);
  return { status, challenge, link, unlink, connect, savingKey };
}

/** User configuration plus the server's current UTC quota. */
export const useAssessmentSettings = (scope: number | undefined) =>
  useQuery({
    queryKey: ["assessment-settings", scope],
    queryFn: scope === undefined ? skipToken : () => api.getAssessmentSettings(scope),
    refetchInterval: 30_000,
  });

/** Saving choices does not enqueue a pass. */
export function useSetAssessmentSettings(scope: number | undefined) {
  const client = useQueryClient();
  return useMutation({
    mutationFn: ({ config, revision }: { config: AssessmentConfig; revision: string }) =>
      api.setAssessmentSettings({ config, revision }, api.requireSessionScope(scope)),
    onError: () => client.invalidateQueries({ queryKey: ["assessment-settings", scope] }),
    onSuccess: (data) => client.setQueryData(["assessment-settings", scope], data),
  });
}

/** Lazy, read-only report; polling observes method completion while expanded. */
export const useAssessmentComparison = (pr: PrRef, enabled: boolean, scope: number | undefined) =>
  useQuery({
    queryKey: ["assessment-comparison", pr.repo.owner, pr.repo.name, pr.number, scope],
    queryFn: scope === undefined ? skipToken : () => api.getAssessmentComparison(pr, scope),
    enabled,
    refetchInterval: (query) =>
      query.state.data?.runs.some((run) => run.status === "running" || run.status === "queued")
        ? 2000
        : false,
  });
