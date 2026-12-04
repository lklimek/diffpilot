/** Keep the explanation separate from the line's numbers, selections and review markers. */
export function LineExplanation({ text }: { text: string }) {
  return (
    <div
      role="note"
      aria-label="LLM line explanation"
      data-line-explanation
      className="sticky left-0 my-px max-w-[min(72ch,64vw)] border-l-2 border-border bg-surface-2 px-3 py-1 font-sans text-xs leading-snug text-muted"
    >
      <span className="mr-2 font-semibold text-llm">LLM</span> {text}
    </div>
  );
}
