import { useId, useState } from "react";
import type { AskOptions, LlmLanguage, ReasoningEffort } from "../../../api/generated/types";
import { buttonClass } from "../../button/button";
import { LANGUAGE_OPTION } from "../../language-tag/LanguageTag";
import { Tooltip } from "../../tooltip/Tooltip";

const DEFAULT_OPTIONS: AskOptions = { language: null, effort: null };
const EFFORTS: Record<ReasoningEffort, string> = { low: "Low", medium: "Medium", high: "High" };
const SELECT = "min-h-6 rounded border border-border bg-surface px-1 text-[12px]";

export function AskOptionsControl({
  value = DEFAULT_OPTIONS,
  onChange,
}: {
  value?: AskOptions;
  onChange: (options: AskOptions) => void;
}) {
  const id = useId();
  const [open, setOpen] = useState(false);
  return (
    <div className="flex min-w-0 flex-wrap items-center gap-1.5">
      <Tooltip tip="Answer language and reasoning effort for this thread">
        <button
          type="button"
          aria-label="Ask options"
          aria-expanded={open}
          aria-controls={id}
          className={`${buttonClass("plain", true)} min-h-6 min-w-6 justify-center`}
          onClick={() => setOpen(!open)}
        >
          <span aria-hidden="true">⚙</span>
        </button>
      </Tooltip>
      <div id={id} hidden={!open} className={open ? "flex flex-wrap gap-1.5" : undefined}>
        <label className="flex items-center gap-1">
          Answer language
          <select
            className={SELECT}
            value={value.language ?? ""}
            onChange={(event) =>
              onChange({ ...value, language: (event.target.value as LlmLanguage) || null })
            }
          >
            <option value="">Default</option>
            {Object.entries(LANGUAGE_OPTION).map(([code, name]) => (
              <option key={code} value={code}>
                {name}
              </option>
            ))}
          </select>
        </label>
        <label className="flex items-center gap-1">
          Reasoning effort
          <select
            className={SELECT}
            value={value.effort ?? ""}
            onChange={(event) =>
              onChange({ ...value, effort: (event.target.value as ReasoningEffort) || null })
            }
          >
            <option value="">Default</option>
            {Object.entries(EFFORTS).map(([code, label]) => (
              <option key={code} value={code}>
                {label}
              </option>
            ))}
          </select>
        </label>
      </div>
    </div>
  );
}
