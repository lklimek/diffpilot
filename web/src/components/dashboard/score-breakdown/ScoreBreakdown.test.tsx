import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { expectTagsWithTips } from "../../../__tests__/provenance";
import { ITEMS, NOW, PROVISIONAL_ITEMS } from "../test-fixtures";
import { ScoreTip } from "./ScoreTip";
import { ScoreBreakdown } from "./ScoreBreakdown";

describe("ScoreBreakdown", () => {
  it("retains the change explanation while a stale assessment is judged again", () => {
    const changed = PROVISIONAL_ITEMS.find((item) => item.llm?.inherited)!;
    const item = {
      ...changed,
      judgement: {
        state: "judging",
        judged_at: changed.llm!.judged_at,
        outdated_because: "facts_changed",
      } as const,
    };
    render(
      <>
        <ScoreTip item={item} />
        <ScoreBreakdown item={item} now={NOW} />
      </>,
    );
    expect(screen.getByText(/changed since the .* judgement/)).toBeVisible();
    for (const note of screen.getAllByText(/from .*, provisional/)) {
      expect(note).toHaveAccessibleDescription(/before the item changed/);
    }
  });

  it("the LLM tag of each LLM-judged part takes keyboard focus and shows its tip (brief §4 rule 3)", () => {
    const item = ITEMS.find((i) =>
      i.score.parts.some((p) => p.source === "llm" && p.status !== "estimated"),
    )!;
    render(<ScoreBreakdown item={item} now={NOW} />);
    const tagged = [...document.querySelectorAll<HTMLElement>("tr[data-part] [data-source]")].filter((cell) =>
      cell.querySelector("[data-provenance]"),
    );
    expect(tagged.length).toBeGreaterThan(0);
    for (const cell of tagged) expectTagsWithTips(cell, 1);
  });
});
