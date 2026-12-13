import { useQueryClient } from "@tanstack/react-query";
import { useCallback, useMemo, useRef } from "react";
import { useNavigate } from "react-router";
import { api, ApiError } from "../../api/client";
import { useReviewSession, useSignOut } from "../../api/queries";
import { beginDraftLogout } from "../tour/drafts";
import { MY_WORK_PATH } from "./paths";

/** The shared logout action for the user menu and Settings. */
export function useSessionSignOut(login: string | null) {
  const { mutateAsync, isPending, error, variables } = useSignOut();
  const { reader } = useReviewSession();
  const scope = reader?.login === login ? reader?.sessionScope : undefined;
  const client = useQueryClient();
  const navigate = useNavigate();
  const leavingScope = useRef<number | undefined>(undefined);
  const leaving = useCallback(
    () => leavingScope.current !== undefined && api.sessionEndedFrom(leavingScope.current),
    [],
  );
  const ownMutation = scope !== undefined && variables?.scope === scope;
  const pending = ownMutation && isPending;
  const ended = variables !== undefined && api.sessionEndedFrom(variables.scope);

  const leave = useCallback(
    (everywhere: boolean) => {
      if (!login || scope === undefined || pending) return;
      const drafts = beginDraftLogout(login, () => api.currentSessionScope() === scope);
      const signedOut = (alreadyEnded: boolean) => {
        if (!api.sessionEndedFrom(scope)) return;
        leavingScope.current = scope;
        if (alreadyEnded) drafts.revoke();
        client.clear();
        void navigate(MY_WORK_PATH, { replace: true });
      };
      // Confirmed sign-out still completes when its reader-keyed review screen unmounts.
      void mutateAsync({ everywhere, scope, onRevoked: drafts.revoke })
        .then(
          () => signedOut(false),
          (error: unknown) => {
            if (!everywhere && error instanceof ApiError && error.status === 401) signedOut(true);
          },
        )
        .finally(drafts.finish);
    },
    [client, pending, login, mutateAsync, navigate, scope],
  );

  const everywhere = (ownMutation || ended) && variables?.everywhere === true;
  const visibleError = ownMutation || ended ? error : null;
  const errorText =
    ended && everywhere && visibleError instanceof ApiError && visibleError.status === 401
      ? "your session had already ended, so nothing was revoked. Other sessions and personal access tokens still work; sign in and choose Sign out everywhere again."
      : visibleError instanceof ApiError
        ? visibleError.message
        : visibleError
          ? "Something went wrong. Reload the page."
          : undefined;

  return useMemo(
    () => ({ leave, leaving, pending, error: errorText, everywhere }),
    [leave, leaving, pending, errorText, everywhere],
  );
}
