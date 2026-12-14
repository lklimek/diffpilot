// Browser notifications when work finishes while the user looks elsewhere (owner request, 2026-11-19): an Ask
// answer, a flow analysed, review ready, an analysis finished or failed. Opt-in per browser; needs a secure context
// and the browser's permission, and an open diffpilot tab (no service worker). Screens feed their data.
import { useEffect, useRef, useSyncExternalStore } from "react";
import { api } from "../api/client";
import { useNavigate } from "react-router";
import type { AnalysisId, AnalysisSummary, AskQuestion, PrRef, Tour } from "../api/generated/types";
import { filesHash } from "../components/files/model";
import { rangeText } from "../components/section/format";
import type { NotificationSupport } from "../components/settings/NotificationsCard";
import { analysisPath, analysisProgressPath, commentsPath } from "../screens/pr/paths";
import { findStep } from "../screens/tour/sequence";
import { usePrDisplayId } from "./tabStatus";

/** localStorage key of the per-browser opt-in ("on" when chosen). */
export const NOTIFY_KEY = "diffpilot.notify-when-done";
const SEEN_KEY = "diffpilot.notified";
/** A tab not watched waits this long, so a tab watching the same work can claim the event first. */
export const NOTIFY_HANDOVER_MS = 1_500;
const PROFILE_TIMEOUT_MS = 5_000;
/** How long a tab's claim of an event holds: longer than the skew between tabs, shorter than any re-run. */
const SEEN_TTL_MS = 90_000;

/** Finished work worth a notification; `key` is the same in every tab. */
export interface WorkEvent {
  key: string;
  title: string;
  body: string;
  /** In-app path the click opens. */
  path: string;
}

/** Whether this browser can notify: not at all, not over http, blocked, not asked yet, or allowed. */
export function notifySupport(): NotificationSupport {
  if (!window.isSecureContext) return "insecure";
  if (typeof window.Notification !== "function") return "unsupported";
  return window.Notification.permission;
}

const storage = (): Storage | null => {
  try {
    return window.localStorage;
  } catch {
    return null;
  }
};

/** The opt-in is stored and the browser allows notifications. */
export function notificationsOn(): boolean {
  try {
    return notifySupport() === "granted" && storage()?.getItem(NOTIFY_KEY) === "on";
  } catch {
    return false;
  }
}

const listeners = new Set<() => void>();
const changed = () => listeners.forEach((l) => l());
const subscribe = (listener: () => void) => {
  listeners.add(listener);
  window.addEventListener("storage", listener);
  return () => {
    listeners.delete(listener);
    window.removeEventListener("storage", listener);
  };
};

/** Asks for permission (call from a user gesture) and stores the opt-in when granted. */
export async function enableNotifications(): Promise<NotificationSupport> {
  const support = notifySupport();
  let result = support;
  try {
    if (support === "default") result = await window.Notification.requestPermission();
    if (result === "granted") storage()?.setItem(NOTIFY_KEY, "on");
  } catch {
    // Blocked site data: the choice cannot be kept.
  }
  changed();
  return result;
}

/** Removes the opt-in. */
export function disableNotifications(): void {
  try {
    storage()?.removeItem(NOTIFY_KEY);
  } catch {
    // Blocked site data.
  }
  changed();
}

/** The Settings view of the opt-in (screens only). */
export function useNotifySetting(): {
  support: NotificationSupport;
  enabled: boolean;
  onChange: (enabled: boolean) => void;
  onCheck: () => void;
} {
  const state = useSyncExternalStore(subscribe, () => `${notifySupport()} ${notificationsOn()}`);
  const [support, enabled] = state.split(" ");
  const requesting = useRef(false);
  const onChange = async (on: boolean) => {
    if (!on) return disableNotifications();
    if (requesting.current) return;
    requesting.current = true;
    try {
      await enableNotifications();
    } finally {
      requesting.current = false;
    }
  };
  return {
    support: support as NotificationSupport,
    enabled: enabled === "true",
    onChange: (on) => void onChange(on),
    onCheck: changed,
  };
}

/** Records `key` as handled in every tab; false when a tab already did. */
function claim(key: string): boolean {
  const store = storage();
  if (!store) return true;
  try {
    const now = Date.now();
    const seen = JSON.parse(store.getItem(SEEN_KEY) ?? "{}") as Record<string, number>;
    if (seen[key] !== undefined && now - seen[key] < SEEN_TTL_MS) return false;
    const kept = Object.entries(seen).filter(([, at]) => now - at < SEEN_TTL_MS);
    store.setItem(SEEN_KEY, JSON.stringify(Object.fromEntries([...kept, [key, now]])));
    return true;
  } catch {
    return true;
  }
}

/** Runs `run` while holding the cross-tab lock, where the browser has one. */
const exclusively = (run: () => Promise<void>): Promise<void> =>
  navigator.locks ? navigator.locks.request("diffpilot.notify", run) : run();

/** Release the shared lock on timeout, even if the request is sleeping between retries. */
async function notificationSession() {
  const controller = new AbortController();
  let timer: ReturnType<typeof setTimeout> | undefined;
  const deadline = new Promise<null>((resolve) => {
    timer = setTimeout(() => {
      controller.abort();
      resolve(null);
    }, PROFILE_TIMEOUT_MS);
  });
  try {
    return await Promise.race([api.getBrowserSession(controller.signal), deadline]);
  } catch {
    return null;
  } finally {
    clearTimeout(timer);
  }
}

/**
 * Shows `event` when the opt-in is on and this tab is hidden or unfocused, once across tabs: a watching tab claims
 * it silently. A click focuses the tab and opens the event's path with `open`.
 */
export async function notifyWorkDone(
  event: WorkEvent,
  open: (path: string) => void,
  scope = api.currentSessionScope(),
): Promise<void> {
  if (!notificationsOn()) return;
  const watched = () => document.visibilityState === "visible" && document.hasFocus();
  if (!watched()) await new Promise((resolve) => setTimeout(resolve, NOTIFY_HANDOVER_MS));
  // Another tab can replace the cookie without changing this tab's in-memory scope.
  const withOrigin = async (act: (login: string) => void) => {
    if (scope !== api.currentSessionScope() || !notificationsOn()) return;
    const session = await notificationSession();
    if (
      session?.user &&
      session.sessionScope === scope &&
      api.currentSessionScope() === scope &&
      notificationsOn()
    )
      act(session.user.login);
  };
  await exclusively(() =>
    withOrigin((login) => {
      const key = JSON.stringify([login, event.key]);
      if (!claim(key) || watched()) return;
      try {
        const shown = new window.Notification(event.title, { body: event.body, tag: `diffpilot:${key}` });
        shown.onclick = (click) => {
          click.preventDefault();
          shown.close();
          return withOrigin(() => {
            window.focus();
            open(event.path);
          });
        };
      } catch {
        // Mobile browsers allow notifications from a service worker only.
      }
    }),
  );
}

const reviewPath = (pr: PrRef, id: AnalysisId, fragment?: string) =>
  `${analysisPath(pr, id)}${fragment ? `#${encodeURIComponent(fragment)}` : ""}`;

/**
 * The analysis finished or failed between `before` and `after`; a finish after a reopening counts again. Its
 * `finished_at` (the last finish) tells attempts apart in every tab.
 */
function analysisEnded(before: AnalysisSummary, after: AnalysisSummary, pr: string): WorkEvent[] {
  const id = after.id;
  const state = after.state.state;
  if (state !== "finished" && state !== "failed") return [];
  if (before.state.state === state && before.finished_at === after.finished_at) return [];
  const key = `${id}:${state}:${after.finished_at ?? ""}`;
  return [
    state === "finished"
      ? {
          key,
          title: `Analysis finished — ${pr}`,
          body: "The LLM analysis of this pull request finished.",
          path: reviewPath(after.pr, id),
        }
      : {
          key,
          title: `Analysis failed — ${pr}`,
          body: "Open diffpilot to see what failed and try again.",
          path: analysisProgressPath(after.pr, id),
        },
  ];
}

/** Flows analysed or failed, then the analysis finished or failed. */
export function tourEvents(before: Tour, after: Tour, pr: string): WorkEvent[] {
  const id = after.analysis.id;
  const flows = after.flows.flatMap((flow): WorkEvent[] => {
    const now = flow.analysis_status?.state;
    const was = before.flows.find((f) => f.id === flow.id)?.analysis_status;
    if (!was || was.state === now || (now !== "analysed" && now !== "failed")) return [];
    const n = flow.position;
    return [
      now === "analysed"
        ? {
            key: `${id}:flow:${flow.id}:analysed`,
            title: `Flow ${n} analysed — ${pr}`,
            body: `The LLM analysis of flow ${n} is ready.`,
            path: reviewPath(after.analysis.pr, id, flow.id),
          }
        : {
            key: `${id}:flow:${flow.id}:failed`,
            title: `Flow ${n} failed — ${pr}`,
            body: `The LLM analysis of flow ${n} failed. Open it for details.`,
            path: reviewPath(after.analysis.pr, id, flow.id),
          },
    ];
  });
  return [...flows, ...analysisEnded(before.analysis, after.analysis, pr)];
}

/** The user's own questions answered or failed since `before`; never the question or answer text. */
export function questionEvents(
  id: AnalysisId,
  before: readonly AskQuestion[],
  after: readonly AskQuestion[],
  tour: Tour,
  pr: string,
): WorkEvent[] {
  return after.flatMap((q): WorkEvent[] => {
    const was = before.find((b) => b.id === q.id)?.state;
    if (q.mine === false || (was !== "pending" && was !== "answering")) return [];
    if (q.state !== "answered" && q.state !== "failed") return [];
    const anchor = q.anchor;
    const stepId = q.step_id ?? (anchor?.kind === "step" ? anchor.step_id : undefined);
    const found = stepId === undefined ? undefined : findStep(tour, stepId);
    const flow = anchor?.kind === "flow" ? tour.flows.find((f) => f.id === anchor.flow_id) : undefined;
    // Lines of a file open in the Files view; the rest in Flows.
    const [where, path] = found
      ? [`flow ${found.flow.position}, step ${found.step.number}`, reviewPath(tour.analysis.pr, id, stepId)]
      : anchor?.kind === "flow"
        ? [flow ? `flow ${flow.position}` : "a flow", reviewPath(tour.analysis.pr, id, anchor.flow_id)]
        : anchor?.kind === "pr"
          ? ["the whole PR", reviewPath(tour.analysis.pr, id, "pr_context")]
          : anchor?.kind === "comment_item"
            ? ["a review comment", commentsPath(tour.analysis.pr)]
            : anchor?.kind === "lines"
              ? [
                  anchor.range ? `${anchor.path}:${rangeText(anchor.range)}` : anchor.path,
                  `${analysisPath(tour.analysis.pr, id, "files")}${filesHash({
                    file: anchor.path,
                    side: anchor.side,
                    ...(anchor.range ? { line: anchor.range.start_line, end: anchor.range.end_line } : {}),
                  })}`,
                ]
              : ["a step", reviewPath(tour.analysis.pr, id, stepId)];
    return [
      {
        key: `${id}:question:${q.id}:${q.state}`,
        title: q.state === "answered" ? `Answer ready — ${pr}` : `Question failed — ${pr}`,
        body:
          q.state === "answered"
            ? `LLM answer to your question on ${where}.`
            : `No LLM answer to your question on ${where}.`,
        path,
      },
    ];
  });
}

/** Review ready, or the analysis finished or failed, on the progress page. */
export function progressEvents(before: AnalysisSummary, after: AnalysisSummary, pr: string): WorkEvent[] {
  if (before.id !== after.id) return [];
  const id = after.id;
  const ended = analysisEnded(before, after, pr);
  if (ended.length) return ended;
  if (!before.review_ready && after.review_ready)
    return [
      {
        key: `${id}:review-ready`,
        title: `Review ready — ${pr}`,
        body: "Plan and PR context are ready.",
        path: reviewPath(after.pr, id),
      },
    ];
  return [];
}

/** Notifies of the events `diff` finds between the previous and the current `value` (none on the first). */
function useEvents<T>(value: T | undefined, diff: (before: T, after: T) => WorkEvent[]): void {
  const navigate = useNavigate();
  const scope = useSyncExternalStore(api.subscribeSession, api.currentSessionScope);
  const previous = useRef({ value, scope });
  useEffect(() => {
    const before = previous.current.scope === scope ? previous.current.value : undefined;
    previous.current = { value, scope };
    if (before === undefined || value === undefined || before === value) return;
    for (const event of diff(before, value)) void notifyWorkDone(event, (path) => void navigate(path), scope);
  }, [value, diff, navigate, scope]);
}

/** Notifications of the review screen: flows, the analysis's end and the user's Ask answers (screens only). */
export function useTourNotifications(tour: Tour, questions: readonly AskQuestion[] | undefined): void {
  const pr = usePrDisplayId(tour.analysis.pr) ?? "";
  useEvents(tour, (before, after) => tourEvents(before, after, pr));
  useEvents(questions, (before, after) => questionEvents(tour.analysis.id, before, after, tour, pr));
}

/** Notifications of the progress page: review ready and the analysis's end (screens only). */
export function useProgressNotifications(summary: AnalysisSummary | undefined): void {
  const pr = usePrDisplayId(summary?.pr);
  useEvents(summary, (before, after) => (pr ? progressEvents(before, after, pr) : []));
}
