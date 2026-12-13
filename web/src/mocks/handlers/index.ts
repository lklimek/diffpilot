import { settingsV14Handlers } from "./settings-v14";
import { getLlmActivity } from "./llm-activity";
import { assessmentHandlers } from "./assessment-settings";
import { requestFlow, setBackgroundAnalysis } from "./flow-work";
import { setAskEffort, setJudgeEffort, setLlm, setLlmJobSlots } from "./set-llm";
import { pauseAnalysis } from "./pause-analysis";
import { resumeAnalysis } from "./resume-analysis";
import { analysisEvents } from "./analysis-events";
import { askAnchored } from "./ask-anchored";
import { askQuestion } from "./ask-question";
import { cancelAnalysis } from "./cancel-analysis";
import { createAnalysis } from "./create-analysis";
import { createComment } from "./create-comment";
import {
  cancelDashboardRefresh,
  dashboardRefreshEvents,
  getDashboard,
  hideDashboardMention,
  getDashboardRefresh,
  listDashboardItems,
  rankDashboardRefresh,
  snoozeDashboardItem,
  suppressDashboardP0,
  restoreDashboardP0,
  startDashboardRefresh,
  wakeDashboardItem,
  watchDashboardPr,
  unwatchDashboardPr,
  rejudgeItem,
} from "./dashboard";
import {
  createAccessToken,
  getDashboardSettings,
  listAccessTokens,
  revokeAccessToken,
  setDashboardSettings,
  setDashboardTimeZone,
} from "./dashboard-settings";
import { deleteComment } from "./delete-comment";
import { deleteFeedback } from "./delete-feedback";
import { getAnalysis } from "./get-analysis";
import { getDiff } from "./get-diff";
import { getDependencies } from "./get-dependencies";
import { getFiles } from "./get-files";
import { getSymbol } from "./get-symbol";
import { getLines } from "./get-lines";
import { authLogout, getMe } from "./get-me";
import { getPendingReview } from "./get-pending-review";
import { getRepoSettings } from "./get-repo-settings";
import { getReviewState } from "./get-review-state";
import { getSettings } from "./get-settings";
import { getTour } from "./get-tour";
import { listFeedback } from "./list-feedback";
import { listMyAnalyses } from "./list-my-analyses";
import { listQuestions } from "./list-questions";
import { postFeedback } from "./post-feedback";
import { putReviewState } from "./put-review-state";
import { resolvePr } from "./resolve-pr";
import { reviewLoopHandlers } from "./review-loop";
import { getPrHistory } from "./pr-history";
import { retryAnalysis } from "./retry-analysis";
import { setControlledOwners } from "./set-controlled-owners";
import { setFileViewed } from "./set-file-viewed";
import { setLanguage } from "./set-language";
import { updateComment } from "./update-comment";
import { HttpResponse } from "msw";
import { route } from "./common";
import type { LineAnnotations, PrAnalysisWork, PrWorkRow } from "../../api/generated/types";
import { prPage } from "../review-loop";

/** Handlers of the mocked endpoints (fixtures/pr-482 seed and screen scenarios), one file per endpoint. */
export const handlers = [
  ...assessmentHandlers,
  requestFlow,
  setBackgroundAnalysis,
  setLlm,
  setLlmJobSlots,
  pauseAnalysis,
  resumeAnalysis,
  getMe,
  authLogout,
  resolvePr,
  createAnalysis,
  listMyAnalyses,
  getPrHistory,
  getAnalysis,
  getTour,
  getLines,
  getSymbol,
  getDiff,
  getReviewState,
  putReviewState,
  listQuestions,
  askQuestion,
  askAnchored,
  getFiles,
  route("getLineAnnotations", () =>
    HttpResponse.json({
      state: "idle",
      requested: false,
      completed_lines: 0,
      total_lines: 0,
      detail: null,
      lines: [],
    } satisfies LineAnnotations),
  ),
  route("getPrAnalysisWork", () => {
    const empty: PrWorkRow = { selected: false, can_withdraw: false, state: "idle", detail: null };
    const page = prPage();
    return HttpResponse.json({
      head: page.head,
      analysis_id: null,
      review_ready: false,
      initial: empty,
      flows: empty,
      flow_rows: [],
      comments: empty,
      annotations: empty,
    } satisfies PrAnalysisWork);
  }),
  setFileViewed,
  getDependencies,
  listFeedback,
  postFeedback,
  deleteFeedback,
  getPendingReview,
  createComment,
  route("translateComment", async ({ request }) => {
    const { text } = (await request.json()) as { text: string };
    return HttpResponse.json({ text });
  }),
  updateComment,
  deleteComment,
  analysisEvents,
  cancelAnalysis,
  retryAnalysis,
  getSettings,
  ...settingsV14Handlers,
  getLlmActivity,
  setLanguage,
  setControlledOwners,
  getRepoSettings,
  getDashboard,
  hideDashboardMention,
  snoozeDashboardItem,
  suppressDashboardP0,
  restoreDashboardP0,
  wakeDashboardItem,
  listDashboardItems,
  startDashboardRefresh,
  getDashboardRefresh,
  cancelDashboardRefresh,
  rankDashboardRefresh,
  dashboardRefreshEvents,
  getDashboardSettings,
  setDashboardSettings,
  setDashboardTimeZone,
  setJudgeEffort,
  setAskEffort,
  listAccessTokens,
  createAccessToken,
  revokeAccessToken,
  watchDashboardPr,
  unwatchDashboardPr,
  rejudgeItem,
  ...reviewLoopHandlers,
];
