import { buttonClass, busyTip } from "../button/button";
import { Tooltip } from "../tooltip/Tooltip";

export type ManualConfig = { base_url: string; api_key: string; image_actor: boolean };

export function ManualProviderForm({
  currentUrl,
  imageActor,
  busy,
  onConnect,
}: {
  imageActor?: boolean;
  currentUrl?: string | null;
  busy: boolean;
  onConnect: (key: ManualConfig) => Promise<void>;
}) {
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
        await onConnect({
          api_key: value,
          base_url: String(form.get("baseUrl")).trim().replace(/\/+$/, ""),
          image_actor: form.has("imageActor"),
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
      <label className="break-all">
        <input type="checkbox" name="imageActor" disabled={busy} defaultChecked={imageActor ?? false} /> Send
        x-openai-actor-authorization = local-image-extension
      </label>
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
