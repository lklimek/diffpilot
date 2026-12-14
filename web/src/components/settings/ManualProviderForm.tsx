import { useRef, useState } from "react";
import { buttonClass, busyTip } from "../button/button";
import { Tooltip } from "../tooltip/Tooltip";

export type ManualConfig = { base_url: string; api_key: string; headers: { name: string; value: string }[] };

export function ManualProviderForm({
  currentUrl,
  headerCount,
  busy,
  onConnect,
}: {
  headerCount?: number;
  currentUrl?: string | null;
  busy: boolean;
  onConnect: (key: ManualConfig) => Promise<void>;
}) {
  const [rows, setRows] = useState<number[]>([]);
  const nextRow = useRef(0);
  return (
    <form
      className="grid gap-2"
      onSubmit={async (event) => {
        event.preventDefault();
        if (busy) return;
        const input = event.currentTarget.elements.namedItem("personalKey") as HTMLInputElement;
        const value = input.value.trim();
        input.value = "";
        const form = new FormData(event.currentTarget);
        const headers = rows.map((id) => {
          const field = event.currentTarget.elements.namedItem("value-" + id) as HTMLInputElement;
          const value = field.value;
          field.value = "";
          return { name: String(form.get("name-" + id)).trim(), value };
        });
        await onConnect({
          api_key: value,
          base_url: String(form.get("baseUrl")).trim().replace(/\/+$/, ""),
          headers,
        });
      }}
    >
      <p>
        Connecting replaces the current provider and ends existing worker access. Jobs including queued work
        may send code and conversation history to the provider you enter and charge your key.
      </p>
      <label className="grid gap-1">
        API base URL
        <input
          type="url"
          required
          pattern="https://.+"
          name="baseUrl"
          disabled={busy}
          maxLength={512}
          defaultValue={currentUrl ?? ""}
          placeholder="https://api.example.com/v1"
          autoComplete="off"
          className="min-w-0 rounded border border-border bg-surface p-1"
        />
      </label>
      <p>Use an administrator-approved HTTPS endpoint supporting /models and /responses.</p>
      <fieldset className="grid min-w-0 gap-2">
        <legend>Optional headers</legend>
        <p>
          Use X-* headers, OpenAI-Organization, OpenAI-Project, OpenAI-Beta or api-key. Authentication and
          transport headers are managed by DiffPilot.
        </p>
        {!!headerCount && (
          <p>
            Saved headers ({headerCount}) are hidden. Re-enter them to keep them when replacing the
            connection.
          </p>
        )}
        {rows.map((id, index) => (
          <div key={id} className="flex flex-wrap items-end gap-2">
            <label className="grid min-w-0 gap-1">
              Header name {index + 1}
              <input
                name={"name-" + id}
                autoComplete="off"
                maxLength={64}
                required
                disabled={busy}
                className="min-w-0 rounded border border-border bg-surface p-1"
              />
            </label>
            <label className="grid min-w-0 gap-1">
              Header value {index + 1}
              <input
                name={"value-" + id}
                type="password"
                autoComplete="new-password"
                maxLength={512}
                required
                disabled={busy}
                className="min-w-0 rounded border border-border bg-surface p-1"
              />
            </label>
            <Tooltip tip={busyTip("Remove this header from the configuration.", busy)}>
              <button
                type="button"
                className={buttonClass("plain", true)}
                aria-disabled={busy || undefined}
                aria-label={"Remove header " + (index + 1)}
                onClick={() => {
                  if (!busy) setRows(rows.filter((r) => r !== id));
                }}
              >
                Remove
              </button>
            </Tooltip>
          </div>
        ))}
        <Tooltip
          tip={busyTip(
            rows.length >= 8
              ? "Up to eight headers are allowed."
              : "Send another header to the API provider.",
            busy,
          )}
        >
          <button
            type="button"
            className={buttonClass("plain", true)}
            aria-disabled={busy || rows.length >= 8 || undefined}
            onClick={() => {
              if (!busy && rows.length < 8) setRows([...rows, nextRow.current++]);
            }}
          >
            Add header
          </button>
        </Tooltip>
      </fieldset>
      <div className="flex flex-wrap items-center gap-2">
        <label>
          API key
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
            Connect provider
          </button>
        </Tooltip>
      </div>
    </form>
  );
}
