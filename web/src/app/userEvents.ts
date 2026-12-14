import { useQueryClient } from "@tanstack/react-query";
import { useEffect, useEffectEvent } from "react";
import { useNavigate } from "react-router";
import { api } from "../api/client";
import type { LlmActivity, UserEvent } from "../api/generated/types";
import { useReviewSession } from "../api/queries";
import { prPath } from "../screens/pr/paths";
import { SETTINGS_NOTIFICATIONS_PATH } from "../screens/shell/paths";
import { notifyWorkDone, useNotifySetting, type WorkEvent } from "./workNotifications";

export const llmActivityKey = (scope: number | undefined) => ["llm-activity", scope] as const;

/** The notification of a user event; its key is the event id, so every tab shows it once. */
export function userEventNotice(event: UserEvent): WorkEvent {
  return {
    key: `user-event:${event.id}`,
    title: "diffpilot",
    body: event.text,
    path: event.pr ? prPath(event.pr) : SETTINGS_NOTIFICATIONS_PATH,
  };
}

/** Follow job activity and optional browser notifications on the signed-in user's stream. */
export function useUserEvents(): void {
  const scope = useReviewSession().reader?.sessionScope;
  const client = useQueryClient();
  const navigate = useNavigate();
  const { enabled } = useNotifySetting();
  const notify = useEffectEvent((event: UserEvent, origin: number) => {
    if (enabled) void notifyWorkDone(userEventNotice(event), (path) => void navigate(path), origin);
  });
  useEffect(() => {
    if (scope === undefined || typeof EventSource === "undefined") return;
    const queryKey = llmActivityKey(scope);
    return api.subscribeUserEvents(scope, {
      onEvent: (event) => {
        if (scope === api.currentSessionScope()) notify(event, scope);
      },
      onActivity: (activity) => {
        if (scope !== api.currentSessionScope()) return;
        void client.cancelQueries({ queryKey, exact: true });
        client.setQueryData(queryKey, activity);
      },
      onError: (closed) => {
        if (closed) void client.invalidateQueries({ queryKey: ["me"], exact: true });
      },
      onReconnect: () => {
        if (client.getQueryData<LlmActivity | null>(queryKey) !== null) {
          void client.invalidateQueries({ queryKey, exact: true });
        }
      },
    });
  }, [client, scope]);
}
