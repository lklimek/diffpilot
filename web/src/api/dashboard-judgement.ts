import type { JudgementState } from "./generated/types";

export const awaitingLanguage = (state?: JudgementState) =>
  state === "needs_assessment" || state === "localizing";

export const judgementRunning = (state?: JudgementState) => state === "judging" || state === "localizing";

export const requestedJudgement = (state: JudgementState): "localizing" | "judging" =>
  awaitingLanguage(state) ? "localizing" : "judging";
