import { useState } from "react";
import { buttonClass, busyTip } from "../button/button";
import { Tooltip } from "../tooltip/Tooltip";

export function Sub2ApiForm({
  busy,
  onConnect,
}: {
  busy: boolean;
  onConnect: (key: string) => Promise<string | undefined>;
}) {
  const [error, setError] = useState<string>();
  return (
    <form
      className="grid gap-2"
      onSubmit={async (event) => {
        event.preventDefault();
        if (busy) return;
        const input = event.currentTarget.elements.namedItem("personalKey") as HTMLInputElement;
        const value = input.value.trim();
        input.value = "";
        setError(undefined);
        setError(await onConnect(value));
      }}
    >
      <p>
        Connecting replaces the current provider and ends existing worker access. Jobs including queued work
        may send code and conversation history to sub2api.manago.cloud and charge your key.
      </p>
      <div className="flex flex-wrap items-center gap-2">
        <label>
          Sub2API key
          <input
            type="password"
            className="ml-2 rounded border border-border bg-surface p-1"
            name="personalKey"
            autoComplete="new-password"
            required
            maxLength={512}
            disabled={busy}
          />
        </label>
        <Tooltip tip={busyTip("Check access to the model catalog and save this key for your account.", busy)}>
          <button type="submit" className={buttonClass("primary", true)} aria-disabled={busy || undefined}>
            Connect Sub2API
          </button>
        </Tooltip>
      </div>
      {error && <p role="alert">{error}</p>}
    </form>
  );
}
