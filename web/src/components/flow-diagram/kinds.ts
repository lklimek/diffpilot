import type { NodeKind } from "../../api/generated/types";

/** Step kind is conveyed by a glyph, colour, and border style. */
export const KIND: Record<
  NodeKind,
  { glyph: string; word: string; look: string; card: string; dash?: string }
> = {
  added: {
    glyph: "+",
    word: "added",
    look: "fill-add-bg stroke-add-bd stroke-[2.5]",
    card: "border-add-bd bg-add-bg",
  },
  changed: {
    glyph: "~",
    word: "changed",
    look: "fill-chg-bg stroke-chg-bd stroke-2",
    card: "border-dashed border-chg-bd bg-chg-bg",
    dash: "7 3",
  },
  unchanged: {
    glyph: "=",
    word: "unchanged context",
    look: "fill-surface-2 stroke-mv-bd stroke-2",
    card: "border-dotted border-mv-bd bg-surface-2",
    dash: "2 3",
  },
};
