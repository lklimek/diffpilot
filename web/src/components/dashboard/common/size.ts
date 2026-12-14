import { SIZE_MARKS, type ChangeSizeMark, type SizeMark } from "../../../api/generated/types";

/** Every size class, in order. */
export const ALL_SIZES: SizeMark[] = SIZE_MARKS.map(([, size]) => size);

/** `10 000`; smaller counts without a separator. */
const lines = (n: number) => (n >= 10_000 ? n.toLocaleString("en-US").replaceAll(",", " ") : String(n));

/** Human-readable range of one size class. */
export function sizeRange(index: number): string {
  const from = SIZE_MARKS[index]![0];
  const next = SIZE_MARKS[index + 1]?.[0];
  if (index === 0 && next !== undefined) return `< ${lines(next)}`;
  return next === undefined ? `≥ ${lines(from)}` : `${lines(from)}–${lines(next - 1)}`;
}

/** Changed-line ranges shown in the size tooltip. */
export const SIZE_RULE = `${SIZE_MARKS.map(([, size], i) => `${size} ${sizeRange(i)}`).join(", ")} changed lines`;

/** Changed lines of a mark. */
export const changedLines = (mark: ChangeSizeMark) => mark.additions + mark.deletions;
