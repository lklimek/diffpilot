import { HttpResponse } from "msw";
import type { AnchoredAskRequest, AskQuestion, AskRequest } from "../../api/generated/types";
import { ANSWER_MS, publishQuestion, readStore, updateStore } from "../review-store";
import { scenario } from "../scenarios";
import { forAnalysis, route } from "./common";

const ANSWER =
  "Mock answer: I read the lines of this step and their callers. Does any caller rely on the earlier behaviour?";

/**
 * Stores a pending question about `anchor` (a follow-up of `parent`'s thread) and answers it after the scenario's
 * delay; returns it pending.
 */
export function answerLater({ anchor, text, context, options, parent_id }: AnchoredAskRequest): AskQuestion {
  const previous = parent_id
    ? readStore("questions").findLast((q) => q.id === parent_id || q.parent_id === parent_id)
    : undefined;
  const question: AskQuestion = {
    id: crypto.randomUUID(),
    anchor,
    ...(anchor.kind === "step" ? { step_id: anchor.step_id } : {}),
    parent_id,
    context,
    options: options ?? previous?.options,
    text,
    state: "pending",
    mine: true,
    asked_by: "alice",
    answer: null,
    failure: null,
    created_at: new Date().toISOString(),
  };
  // The store and the event stream carry the generated shape; the chat's extra fields ride along.
  const save = (q: AskQuestion) =>
    updateStore((store) => {
      store.questions = [...store.questions.filter((x) => x.id !== q.id), q as AskQuestion];
    });
  save(question);
  setTimeout(() => {
    // A previous test's timer must not insert its answer into a fresh store.
    if (!readStore("questions").some((q) => q.id === question.id && q.state === "pending")) return;
    const answered: AskQuestion = {
      ...question,
      state: "answered",
      answer: { answer: ANSWER, evidence: [] },
      answered_at: new Date().toISOString(),
    };
    save(answered);
    publishQuestion(answered as AskQuestion);
  }, scenario().answerMs ?? ANSWER_MS);
  return question as AskQuestion;
}

/** `POST /api/v1/analyses/{id}/steps/{step_id}/questions`: 202 pending; the answer follows on the event stream. */
export const askQuestion = route(
  "askQuestion",
  forAnalysis(async ({ request, params }) => {
    const body = (await request.json()) as AskRequest;
    const question = answerLater({
      ...body,
      anchor: { kind: "step", step_id: String(params.step_id), lines: null },
    });
    return HttpResponse.json(question, { status: 202 });
  }),
);
