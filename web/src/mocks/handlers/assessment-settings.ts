import { HttpResponse } from "msw";
import type {
  AssessmentSettingsUpdate,
  CredentialStatus,
  LlmCallOutcome,
  LlmTestResult,
} from "../../api/generated/types";
import { assessmentComparison, assessmentSettings, unlinkedCodex } from "../assessment";
import { route } from "./common";
import { savedSelection } from "./set-llm";
let config = structuredClone(assessmentSettings.config);
let codex: CredentialStatus = { ...unlinkedCodex };
let testedCall: LlmCallOutcome | null | undefined;
let polls = 0;
/** Latest mocked LLM call status updated by local Test LLM / link lifecycle actions. */
export function mockTestedLlmStatus(): LlmCallOutcome | null | undefined {
  return testedCall;
}
/** Fresh mock session for component and route tests. */
export function resetAssessmentSettings() {
  config = structuredClone(assessmentSettings.config);
  codex = { ...unlinkedCodex };
  testedCall = undefined;
  polls = 0;
}
/** Token-free local fixtures; no upstream authentication calls. */
export const assessmentHandlers = [
  route("getAssessmentSettings", () =>
    HttpResponse.json({ ...assessmentSettings, config, revision: JSON.stringify(config) }),
  ),
  route("setAssessmentSettings", async ({ request }) => {
    const update = (await request.json()) as AssessmentSettingsUpdate;
    if (
      update.config.primary_method !== "prompt_v4" ||
      update.config.ab_prs.length > 0 ||
      update.config.ab_until !== null
    )
      return HttpResponse.json(
        {
          code: "invalid_request",
          message: "Only prompt_v4 comment assessment without A/B comparison is supported.",
        },
        { status: 400 },
      );
    if (update.revision !== JSON.stringify(config))
      return HttpResponse.json(
        { code: "conflict", message: "Settings changed in another tab. Reload and try again." },
        { status: 409 },
      );
    config = update.config;
    return HttpResponse.json({ ...assessmentSettings, config, revision: JSON.stringify(config) });
  }),
  route("getAssessmentComparison", () => HttpResponse.json(assessmentComparison)),
  route("getCodex", () => HttpResponse.json(codex)),
  route("setSub2Api", () => {
    codex = { ...unlinkedCodex, mode: "sub2api", state: "linked", relink_reason: null };
    testedCall = null;
    return new HttpResponse(null, { status: 204 });
  }),
  route("linkCodex", () => {
    polls = 0;
    codex = { ...unlinkedCodex, state: "linking", relink_reason: null };
    const challenge = {
      user_code: "FAKE-PLAN",
      verification_url: "http://127.0.0.1/fake-device",
      expires_at: new Date(Date.now() + 300_000).toISOString(),
    };
    codex.challenge = challenge;
    return HttpResponse.json(challenge);
  }),
  route("getCodexLink", () => {
    if (codex.state !== "linking" || polls++ === 0) return HttpResponse.json(codex);
    const observed = Date.now();
    codex = {
      ...codex,
      challenge: null,
      state: "linked",
      telemetry: {
        ...codex.telemetry,
        primary: {
          used_percent: 50,
          resets_at: new Date(observed + 3 * 3_600_000).toISOString(),
          window_minutes: 300,
          observed_at: new Date(observed).toISOString(),
        },
      },
      label: "alice@example.invalid",
      plan: "fake",
      relink_reason: null,
      last_call: null,
    };
    testedCall = null;
    return HttpResponse.json(codex);
  }),
  route("deleteCodex", () => {
    codex = { ...unlinkedCodex };
    testedCall = null;
    return new HttpResponse(null, { status: 204 });
  }),
  route("testLlm", () => {
    if (codex.state !== "linked") {
      return HttpResponse.json(
        {
          code: "conflict",
          message: "Link your Codex account or configure a manual provider before testing.",
        },
        { status: 409 },
      );
    }
    const at = new Date().toISOString();
    const result: LlmTestResult = {
      at,
      mode: codex.mode,
      model: savedSelection?.current.model ?? "gpt-6.1-sol",
      duration_ms: 120,
      status: { state: "working" },
    };
    const outcome: LlmCallOutcome = { at, status: result.status };
    codex = { ...codex, last_call: outcome };
    testedCall = outcome;
    return HttpResponse.json(result);
  }),
];
