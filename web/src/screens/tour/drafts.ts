// Unsent comment texts and unconfirmed posts of one user and analysis: kept in memory and in sessionStorage, so
// neither navigation nor a reload loses one. Drafts live outside React state: typing re-renders only the composer.
import { useEffect, useMemo, useState } from "react";
import type { AnalysisId, CreateCommentRequest } from "../../api/generated/types";
import type {
  CommentDrafts,
  DraftSuggestion,
  UnresolvedPost,
  UnresolvedPosts,
} from "../../components/comment/CommentComposer";

const PREFIX = "diffpilot.comment-drafts.";
const POSTS_PREFIX = "diffpilot.comment-posts.";
const storageKey = (login: string, id: AnalysisId) => `${PREFIX}${login}.${id}`;
const postsKey = (login: string, id: AnalysisId) => `${POSTS_PREFIX}${login}.${id}`;

/** Error of a post whose request was still running when the page was left: its outcome is unknown. */
const LEFT_IN_FLIGHT = "the page was left before GitHub answered.";

/** Delay of the storage write after the last change. */
export const DRAFT_WRITE_MS = 300;

// Bumped by `clearCommentDrafts`: stores from before it no longer write.
let generation = 0;

interface KeptDraft {
  text: string;
  suggestions: DraftSuggestion[];
}

function readSuggestions(text: string, values: unknown): DraftSuggestion[] {
  if (!Array.isArray(values)) return [];
  const suggestions: DraftSuggestion[] = [];
  for (const value of values) {
    if (typeof value?.source !== "string" || typeof value.contribution !== "string" || !value.contribution)
      continue;
    const { source, contribution } = value;
    let start = value.start;
    if (start === undefined) {
      // Older translations have no position. Recover only an unambiguous complete contribution.
      start = text.indexOf(contribution);
      if (start !== text.lastIndexOf(contribution) || (start > 0 && !text.slice(0, start).endsWith("\n\n")))
        continue;
    }
    if (Number.isSafeInteger(start) && start >= 0 && text.startsWith(contribution, start)) {
      suggestions.push({ source, contribution, start, ...(value.pending === true && { pending: true }) });
    }
  }
  return suggestions;
}

/** Keep ranges wholly before or after a text edit; a change inside a suggestion releases it to the user. */
function afterEdit(draft: KeptDraft, text: string): DraftSuggestion[] {
  const prior = draft.text;
  if (prior === text) return draft.suggestions;
  const delta = text.length - prior.length;
  const trimShift =
    prior.trim() === text.trim() ? delta + prior.trimStart().length - text.trimStart().length : null;
  const changedAtStart = text.endsWith(prior) || prior.endsWith(text);
  const suggestions: DraftSuggestion[] = [];
  for (const s of draft.suggestions) {
    let start = s.start;
    if (trimShift !== null) {
      start += trimShift;
    } else if (changedAtStart) {
      start += delta;
    } else if (!text.startsWith(prior.slice(0, start + s.contribution.length))) {
      if (!text.endsWith(prior.slice(start))) continue;
      start += delta;
    }
    if (start >= 0 && text.startsWith(s.contribution, start)) suggestions.push({ ...s, start });
  }
  // Deleting a shorter suggestion can leave its text inside a longer, still intact contribution.
  return suggestions.filter(
    (s) =>
      !suggestions.some(
        (other) =>
          other.contribution.length > s.contribution.length &&
          other.start <= s.start &&
          other.start + other.contribution.length >= s.start + s.contribution.length,
      ),
  );
}

function read(key: string | null): Map<string, KeptDraft> {
  const drafts = new Map<string, KeptDraft>();
  if (key === null) return drafts;
  try {
    const raw: unknown = JSON.parse(window.sessionStorage.getItem(key) ?? "{}");
    if (typeof raw !== "object" || raw === null || Array.isArray(raw)) return drafts;
    for (const [target, value] of Object.entries(raw)) {
      // Text-only entries are also written by older versions.
      const entry = typeof value === "string" ? { text: value } : value;
      if (typeof entry?.text === "string" && entry.text !== "") {
        drafts.set(target, { text: entry.text, suggestions: readSuggestions(entry.text, entry.suggestions) });
      }
    }
  } catch {
    // Storage unavailable or damaged: keep this page's drafts in memory.
  }
  return drafts;
}

/**
 * Removes `login`'s comment drafts and unconfirmed posts from this tab: for an explicit sign-out of that user.
 * An ended session keeps them (the key has the login), so the same user gets them back after signing in.
 */
export function clearCommentDrafts(login: string): void {
  generation += 1;
  const own = [storageKey(login, ""), postsKey(login, "")];
  try {
    const keys = Array.from({ length: window.sessionStorage.length }, (_, i) => window.sessionStorage.key(i));
    for (const key of keys) {
      if (key !== null && own.some((prefix) => key.startsWith(prefix))) window.sessionStorage.removeItem(key);
    }
  } catch {
    // Storage unavailable: nothing was kept there.
  }
}

interface DraftStore extends CommentDrafts {
  /** Writes a pending change now. */
  flush: () => void;
}

function createStore(key: string | null): DraftStore {
  const born = generation;
  const drafts = read(key);
  let timer: ReturnType<typeof setTimeout> | undefined;
  const flush = () => {
    if (timer === undefined) return;
    clearTimeout(timer);
    timer = undefined;
    if (key === null || born !== generation) return;
    try {
      const entries = Array.from(drafts, ([target, draft]) => [
        target,
        draft.suggestions.length ? draft : draft.text,
      ]);
      window.sessionStorage.setItem(key, JSON.stringify(Object.fromEntries(entries)));
    } catch {
      // Storage unavailable or full: the drafts stay in memory for this page.
    }
  };
  return {
    get: (target) => drafts.get(target)?.text ?? "",
    suggestions: (target) => drafts.get(target)?.suggestions ?? [],
    set: (target, text, ...updates) => {
      const current = drafts.get(target);
      if ((current?.text ?? "") === text && !updates.length) return;
      if (text === "") drafts.delete(target);
      else {
        const updated = readSuggestions(text, updates);
        const retained = current ? afterEdit(current, text) : [];
        const suggestions = retained
          .filter((s) => !updated.some((change) => change.source === s.source))
          .concat(updated);
        drafts.set(target, { text, suggestions });
      }
      clearTimeout(timer);
      timer = setTimeout(flush, DRAFT_WRITE_MS);
    },
    flush,
  };
}

/** Comment drafts of `login` on analysis `id`; without a login they live in memory only. */
export function useCommentDrafts(id: AnalysisId, login: string | null): CommentDrafts {
  const store = useMemo(() => createStore(login === null ? null : storageKey(login, id)), [id, login]);
  useEffect(() => {
    window.addEventListener("pagehide", store.flush);
    return () => {
      window.removeEventListener("pagehide", store.flush);
      store.flush();
    };
  }, [store]);
  return store;
}

const isRequest = (value: unknown): value is CreateCommentRequest => {
  const r = value as Partial<CreateCommentRequest> | null;
  return (
    typeof r === "object" &&
    r !== null &&
    typeof r.idempotency_key === "string" &&
    typeof r.body === "string" &&
    typeof r.target === "object" &&
    r.target !== null
  );
};

function readPosts(key: string | null): UnresolvedPosts {
  if (key === null) return {};
  try {
    const raw = JSON.parse(window.sessionStorage.getItem(key) ?? "{}") as unknown;
    if (typeof raw !== "object" || raw === null || Array.isArray(raw)) return {};
    const posts: Record<string, UnresolvedPost> = {};
    for (const [target, value] of Object.entries(raw)) {
      const post = value as Partial<UnresolvedPost> | null;
      if (typeof post !== "object" || post === null || !isRequest(post.request)) continue;
      posts[target] = {
        request: post.request,
        suggestions: readSuggestions(post.request.body, post.suggestions),
        error: typeof post.error === "string" ? post.error : LEFT_IN_FLIGHT,
      };
    }
    return posts;
  } catch {
    return {};
  }
}

/**
 * Posts of `login` on analysis `id` whose outcome is not known yet, kept in this tab: after a reload they come
 * back locked (Retry with the same idempotency key, or Discard). Without a login they live in memory only.
 */
export function useUnresolvedPosts(
  id: AnalysisId,
  login: string | null,
): [UnresolvedPosts, (update: (posts: UnresolvedPosts) => UnresolvedPosts) => void] {
  const key = login === null ? null : postsKey(login, id);
  const [state, setState] = useState(() => ({ key, posts: readPosts(key) }));
  if (state.key !== key) setState({ key, posts: readPosts(key) });
  useEffect(() => {
    if (state.key === null) return;
    try {
      if (Object.keys(state.posts).length === 0) window.sessionStorage.removeItem(state.key);
      else window.sessionStorage.setItem(state.key, JSON.stringify(state.posts));
    } catch {
      // Storage unavailable or full: the posts stay in memory for this page.
    }
  }, [state]);
  const update = (change: (posts: UnresolvedPosts) => UnresolvedPosts) =>
    setState((current) => ({ key: current.key, posts: change(current.posts) }));
  return [state.posts, update];
}
