// The user's review state (ticks, last viewed block) per analysis, outliving the screen: what a GET confirmed,
// local changes not yet saved, and the single save queue. Local changes win over reads; nothing is written
// before a GET has read the stored state of that analysis.
import { useCallback, useEffect, useSyncExternalStore } from "react";
import type { AnalysisId, FlowId, ReviewState } from "./generated/types";
import { api, ApiError } from "./client";

/** What the screen sees of one analysis's review state. */
export interface ReviewStateView {
  /** The state to show: local changes over the last confirmed read; empty before any. */
  state: ReviewState;
  /** `loading` until the first read for this analysis finished; `ready` after a successful read. */
  status: "loading" | "ready" | "unreadable";
  /** Why the stored state could not be read (status `unreadable`): changes stay on this page until a read succeeds. */
  loadError: unknown;
  /** The last failed save; null once a save succeeded. */
  saveError: unknown;
}

interface Entry {
  /** Last state a GET or a successful PUT confirmed; null before a GET succeeded. */
  confirmed: ReviewState | null;
  /** A GET succeeded for this analysis: saving is allowed. */
  readOnce: boolean;
  /** Local state not yet confirmed by a PUT; null when none. */
  local: ReviewState | null;
  /** Bumped by every local change; a read started before a change is ignored. */
  version: number;
  /** Newest state waiting for the queue; null when none. */
  next: ReviewState | null;
  running: boolean;
  reading: boolean;
  /** A flow changed while the GET was outstanding; read its new ticks before merging. */
  readInvalidated: boolean;
  loadError: unknown;
  saveError: unknown;
  view: ReviewStateView;
  listeners: Set<() => void>;
}

const EMPTY: ReviewState = { ticked_steps: [], last_viewed: null };

const LOADING: ReviewStateView = { state: EMPTY, status: "loading", loadError: null, saveError: null };

/** `state` without the ticks of `flow` (exact `<flow>.` prefix); a last viewed step of it becomes its intro. */
function withoutFlow(state: ReviewState, flow: FlowId): ReviewState {
  const prefix = `${flow}.`;
  const viewed = state.last_viewed;
  return {
    ticked_steps: state.ticked_steps.filter((step) => !step.startsWith(prefix)),
    last_viewed:
      viewed?.block === "step" && viewed.step_id.startsWith(prefix)
        ? { block: "flow_intro", flow_id: flow }
        : viewed,
  };
}

/** The calls the store needs (the app's API client in production). */
export type ReviewStateClient = Pick<typeof api, "getReviewState" | "putReviewState" | "currentSessionScope">;

/** A store of review states per analysis over `client`. */
export function createReviewStateStore(client: ReviewStateClient) {
  const entries = new Map<string, Entry>();
  const key = (id: AnalysisId, scope: number) => JSON.stringify([id, scope]);
  const current = (scope: number) => scope === client.currentSessionScope();

  const entry = (id: AnalysisId, scope: number): Entry => {
    let e = entries.get(key(id, scope));
    if (!e) {
      e = {
        confirmed: null,
        readOnce: false,
        local: null,
        version: 0,
        next: null,
        running: false,
        reading: false,
        readInvalidated: false,
        loadError: null,
        saveError: null,
        view: LOADING,
        listeners: new Set(),
      };
      entries.set(key(id, scope), e);
    }
    return e;
  };

  const publish = (e: Entry) => {
    e.view = {
      state: e.local ?? e.confirmed ?? EMPTY,
      status: e.readOnce ? "ready" : e.loadError !== null ? "unreadable" : "loading",
      loadError: e.readOnce ? null : e.loadError,
      saveError: e.saveError,
    };
    for (const listener of e.listeners) listener();
  };

  // One queue per review and reader: requests in order, only the newest waiting state is sent. A state the server refuses
  // as naming steps no longer in the Tour (a flow analysed again) is dropped and the stored state read again.
  const drain = async (id: AnalysisId, scope: number, e: Entry) => {
    if (e.running) return;
    e.running = true;
    let stale = false;
    const live = () => current(scope) && entries.get(key(id, scope)) === e;
    while (live() && e.next) {
      const sent = e.next;
      e.next = null;
      try {
        await client.putReviewState(id, sent, scope);
        if (!live()) return;
        // A read that started before this write completed may hold the older state.
        e.version += 1;
        e.confirmed = sent;
        e.saveError = null;
        if (e.next === null && e.local === sent) e.local = null;
      } catch (error) {
        if (!live()) return;
        e.saveError = error;
        if (error instanceof ApiError && error.code === "invalid_request") {
          stale = true;
          e.local = null;
          e.next = null;
        }
      }
      publish(e);
    }
    e.running = false;
    if (stale) void read(id, scope, true);
  };

  /**
   * Reads the stored state. A result is used only when no local change and no write happened while it was read
   * and none is waiting. The first successful read merges changes made before it (ticks added, the local block
   * wins) and saves them. `background` keeps the view as it is while a failed first read is retried.
   */
  const read = async (id: AnalysisId, scope: number, background = false): Promise<void> => {
    if (!current(scope)) return;
    const e = entry(id, scope);
    if (e.reading) return;
    e.reading = true;
    e.readInvalidated = false;
    if (!background && !e.readOnce && e.loadError !== null) {
      // Retrying the first read on opening the screen: loading again, so it opens on what it finds.
      e.loadError = null;
      publish(e);
    }
    const version = e.version;
    try {
      const stored = await client.getReviewState(id, scope);
      if (e.readInvalidated || !current(scope) || entries.get(key(id, scope)) !== e) return;
      if (!e.readOnce) {
        e.readOnce = true;
        e.loadError = null;
        e.confirmed = stored;
        const made = e.local;
        if (made) {
          e.local = {
            ticked_steps: [
              ...stored.ticked_steps,
              ...made.ticked_steps.filter((step) => !stored.ticked_steps.includes(step)),
            ],
            last_viewed: made.last_viewed ?? stored.last_viewed,
          };
          e.version += 1;
          e.next = e.local;
          void drain(id, scope, e);
        }
      } else if (e.version === version && e.local === null && !e.running && e.next === null) {
        e.confirmed = stored;
      }
    } catch (error) {
      if (e.readInvalidated || !current(scope) || entries.get(key(id, scope)) !== e) return;
      if (!e.readOnce) e.loadError = error;
    } finally {
      e.reading = false;
      if (e.readInvalidated && current(scope) && entries.get(key(id, scope)) === e)
        void read(id, scope, true);
    }
    publish(e);
  };

  return {
    /** The current view (stable until the next change). */
    view: (id: AnalysisId, scope: number | undefined): ReviewStateView =>
      scope !== undefined && current(scope) ? entry(id, scope).view : LOADING,

    /** Calls `listener` on every change of the analysis's view; returns the unsubscribe function. */
    subscribe(id: AnalysisId, scope: number | undefined, listener: () => void): () => void {
      if (scope === undefined || !current(scope)) return () => {};
      const e = entry(id, scope);
      e.listeners.add(listener);
      return () => e.listeners.delete(listener);
    },

    read,

    /** Applies a local change; saved once the stored state was read (a change retries a failed first read). */
    change(id: AnalysisId, scope: number, update: (state: ReviewState) => ReviewState): void {
      if (!current(scope)) return;
      const e = entry(id, scope);
      const next = update(e.view.state);
      e.version += 1;
      e.local = next;
      if (e.readOnce) {
        e.next = next;
        void drain(id, scope, e);
      } else if (e.loadError !== null) {
        void read(id, scope, true);
      }
      publish(e);
    },

    /**
     * Forgets the ticks of `flow` after it is analysed again (the server removed them; its new steps reuse the
     * ids). Unsaved changes are saved without them.
     */
    forgetFlow(id: AnalysisId, scope: number, flow: FlowId): void {
      if (!current(scope)) return;
      const e = entry(id, scope);
      if (e.reading) e.readInvalidated = true;
      if (e.confirmed) e.confirmed = withoutFlow(e.confirmed, flow);
      if (e.local) {
        e.local = withoutFlow(e.local, flow);
        e.version += 1;
        if (e.readOnce) {
          e.next = e.local;
          void drain(id, scope, e);
        }
      }
      publish(e);
    },

    /** Retires the prior session's entries and subscribers together. */
    reset(): void {
      const previous = [...entries.values()];
      entries.clear();
      for (const e of previous) {
        for (const listener of e.listeners) listener();
      }
    },
  };
}

/** The app's review-state store. */
export const reviewStates = createReviewStateStore(api);
api.subscribeSession(reviewStates.reset);

/** The review state of an analysis; reads it again on every mount. */
export function useReviewStateStore(id: AnalysisId, scope: number | undefined) {
  const view = useSyncExternalStore(
    (listener) => reviewStates.subscribe(id, scope, listener),
    () => reviewStates.view(id, scope),
  );
  useEffect(() => {
    if (scope !== undefined) void reviewStates.read(id, scope);
  }, [id, scope]);
  const change = useCallback(
    (update: (state: ReviewState) => ReviewState) => {
      if (scope !== undefined) reviewStates.change(id, scope, update);
    },
    [id, scope],
  );
  return { ...view, change };
}
