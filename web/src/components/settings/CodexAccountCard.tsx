import { Sub2ApiForm } from "./Sub2ApiForm";
import { Tooltip } from "../tooltip/Tooltip";
import { useEffect, useRef, useState } from "react";
import type { CredentialStatus, DeviceLink } from "../../api/generated/types";
import { buttonClass } from "../button/button";
import { SettingsCard } from "./Card";

function deviceUrl(value: string): string | undefined {
  try {
    const url = new URL(value);
    if (url.username || url.password) return;
    if (
      url.protocol === "https:" ||
      (url.protocol === "http:" && ["127.0.0.1", "localhost"].includes(url.hostname))
    )
      return url.href;
  } catch {
    /* An invalid provider URL stays text. */
  }
}

/** Personal provider controls; device tokens never enter the page. */
export function CodexAccountCard({
  status,
  challenge,
  now,
  busy,
  error,
  onLink,
  onUnlink,
  onConnect,
}: {
  status?: CredentialStatus;
  challenge?: DeviceLink;
  now: Date;
  busy: boolean;
  error?: string;
  onLink: () => void;
  onUnlink: () => void;
  onConnect?: (key: string) => Promise<string | undefined>;
}) {
  const [selection, setSelection] = useState<string>();
  const [confirm, setConfirm] = useState(false);
  const unlinkButton = useRef<HTMLButtonElement>(null);
  const linkButton = useRef<HTMLButtonElement>(null);
  const restoreAfterUnlink = useRef(false);
  const keepButton = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    if (confirm) keepButton.current?.focus();
  }, [confirm]);
  useEffect(() => {
    if (restoreAfterUnlink.current && status?.state !== "linked" && !busy) {
      linkButton.current?.focus();
      restoreAfterUnlink.current = false;
    }
  }, [status?.state, busy]);
  const closeConfirmation = () => {
    setConfirm(false);
    (unlinkButton.current ?? linkButton.current)?.focus();
  };
  const expired = challenge !== undefined && Date.parse(challenge.expires_at) <= now.getTime();
  const href = challenge && !expired ? deviceUrl(challenge.verification_url) : undefined;
  const linking = challenge ? !expired : status?.state === "linking";
  const sub = status?.mode === "sub2api";
  const selectingKey = !linking && (selection ?? status?.mode) === "sub2api";
  const linkBlocked = busy || !status || (linking && !expired);
  return (
    <SettingsCard title="Codex account">
      {onConnect && status && (
        <label>
          Provider
          <select
            className="ml-2 rounded border border-border bg-surface p-1"
            value={selectingKey ? "sub2api" : "chatgpt_plan"}
            disabled={busy || linking || confirm}
            onChange={(e) => setSelection(e.currentTarget.value)}
          >
            <option value="chatgpt_plan">ChatGPT plan</option>
            <option value="sub2api">Sub2API</option>
          </select>
        </label>
      )}
      {selectingKey && onConnect ? (
        <Sub2ApiForm busy={busy || confirm} onConnect={onConnect} />
      ) : (
        <>
          {sub && <p>Finishing device login replaces your Sub2API key for future requests.</p>}
          <p>Use your ChatGPT plan for jobs you start.</p>
          <p className="rounded border border-border bg-surface-2 p-2">
            Linking may log your Codex out on other machines. You may need to sign in there again. The scope
            and likelihood are unknown; a separate link does not guarantee session isolation.
          </p>
        </>
      )}
      {sub && status.state === "linked" && <p>Connected to Sub2API.</p>}
      {!status && !error && <p role="status">Loading your Codex account…</p>}
      {!sub && status?.state === "linked" && (
        <p>
          Linked: {status.label ?? "not reported yet"} · Plan: {status.plan ?? "not reported yet"}
        </p>
      )}
      {status?.state === "relink_needed" && (
        <p>
          {sub
            ? "Enter a new Sub2API key to continue."
            : status.relink_reason === "quarantined"
              ? "Link paused because a credential exchange outcome is uncertain. Relink to continue; the exchange will not be repeated."
              : "Your Codex account needs linking before jobs can run."}
        </p>
      )}
      {status?.state === "linked" && <p>Linked at: {status.telemetry.linked_at ?? "not reported yet"}.</p>}
      {status?.state === "linked" && (
        <p>
          Live containers (claimed or running):{" "}
          {status.telemetry.live_containers?.length ?? "not reported yet"}.
        </p>
      )}
      {linking && <p role="status">Waiting for you to finish linking…</p>}
      {challenge && (
        <div className="grid gap-1" aria-label="Device linking">
          {expired ? (
            <p role="status">The device code expired. Start linking again.</p>
          ) : (
            <>
              <p>
                Device code: <code className="select-all font-bold">{challenge.user_code}</code>
              </p>
              <p>Expires at {challenge.expires_at}.</p>
              {href ? (
                <a className="text-accent underline" href={href} target="_blank" rel="noopener noreferrer">
                  Open the device linking page<span className="sr-only"> (opens in a new tab)</span>
                </a>
              ) : (
                <p>The device linking URL could not be opened. Try linking again.</p>
              )}
            </>
          )}
        </div>
      )}
      {error && <p role="alert">{error}</p>}
      <div className="flex flex-wrap gap-2">
        {!selectingKey && (
          <Tooltip
            tip={
              !status
                ? "Account status is unavailable; linking is possible once it loads."
                : linkBlocked
                  ? "Wait for the current operation or device code to finish or expire."
                  : "Starts device linking. Linking may end Codex sessions on other machines."
            }
          >
            <button
              ref={linkButton}
              type="button"
              aria-disabled={linkBlocked || undefined}
              className={buttonClass("plain", true)}
              onClick={() => !linkBlocked && onLink()}
            >
              {status?.state === "linked" || status?.relink_reason === "quarantined"
                ? "Relink Codex account"
                : "Link Codex account"}
            </button>
          </Tooltip>
        )}
        {(status?.state === "linked" || (sub && !linking)) && (
          <Tooltip
            tip={
              busy
                ? "An account operation is in progress. Wait for it to finish."
                : sub
                  ? "Confirm removal of your saved key."
                  : "Shows a confirmation before revoking the linked account."
            }
          >
            <button
              type="button"
              aria-disabled={busy || undefined}
              className={buttonClass("plain", true)}
              ref={unlinkButton}
              onClick={() => !busy && setConfirm(true)}
            >
              {sub ? "Remove Sub2API key" : "Unlink Codex account"}
            </button>
          </Tooltip>
        )}
      </div>
      {confirm && (
        <div className="grid gap-2" role="group" aria-label="Confirm account unlink">
          <p>
            {sub ? (
              "Remove the saved key from DiffPilot? This ends worker access. The key stays valid at Sub2API."
            ) : (
              <>
                Unlink revokes this account's access and refresh token. Running turns will end with “Codex
                account unlinked”.
              </>
            )}
          </p>
          <div className="flex gap-2">
            <Tooltip
              tip={
                busy
                  ? "An account operation is in progress. Wait for it to finish."
                  : sub
                    ? "Remove the saved key from DiffPilot."
                    : "Revokes this linked account and ends its running turns."
              }
            >
              <button
                type="button"
                aria-disabled={busy || undefined}
                className={buttonClass("plain", true)}
                onClick={() => {
                  if (!busy) {
                    restoreAfterUnlink.current = true;
                    closeConfirmation();
                    setSelection(undefined);
                    onUnlink();
                  }
                }}
              >
                {sub ? "Confirm removal" : "Confirm unlink"}
              </button>
            </Tooltip>
            <Tooltip
              tip={
                busy
                  ? "An account operation is in progress. Wait for it to finish."
                  : "Closes this confirmation without unlinking the account."
              }
            >
              <button
                type="button"
                aria-disabled={busy || undefined}
                className={buttonClass("plain", true)}
                ref={keepButton}
                onClick={() => !busy && closeConfirmation()}
              >
                {sub ? "Keep key" : "Keep linked"}
              </button>
            </Tooltip>
          </div>
        </div>
      )}
    </SettingsCard>
  );
}
