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

interface DraftNamespace {
  name: string;
  index: number;
  revoked: boolean;
}

// Expiry keeps the login's drafts. Only a new reader during an explicit logout needs separate writes.
const tabNamespaces = new Map<string, DraftNamespace[]>();
const pendingLogouts = new Set<{ origins: DraftNamespace[]; isCurrent: () => boolean }>();
const namespace = (login: string, index: number): DraftNamespace => ({
  name: index ? `${login}@${index}` : login,
  index,
  revoked: false,
});

function activeNamespaces(login: string): DraftNamespace[] {
  let all = tabNamespaces.get(login);
  if (!all) {
    const indices = new Set([0]);
    try {
      for (const key of Object.keys(window.sessionStorage)) {
        const prefix = [PREFIX, POSTS_PREFIX].find((kind) => key.startsWith(kind + login + "@"));
        if (!prefix) continue;
        const index = key.slice(prefix.length + login.length + 1).split(".", 1)[0];
        if (index && /^\d+$/.test(index) && Number.isSafeInteger(Number(index))) indices.add(Number(index));
      }
    } catch {
      // Storage is optional; the tab still tracks its in-memory writers.
    }
    all = [...indices].sort((a, b) => a - b).map((index) => namespace(login, index));
    tabNamespaces.set(login, all);
  }
  const visible = all.filter(
    (owner) => ![...pendingLogouts].some((logout) => logout.origins.includes(owner) && !logout.isCurrent()),
  );
  if (visible.length) return visible;
  const next = namespace(login, all.at(-1)!.index + 1);
  all.push(next);
  return [next];
}

/** Capture the generations covered by this request, including drafts recovered after expiry. */
export function beginDraftLogout(login: string, isCurrent: () => boolean) {
  const logout = { origins: activeNamespaces(login), isCurrent };
  pendingLogouts.add(logout);
  return {
    revoke() {
      if (!pendingLogouts.delete(logout)) return;
      for (const owner of logout.origins) {
        if (owner.revoked) continue;
        owner.revoked = true;
        clearDraftNamespace(owner.name);
      }
      const kept = tabNamespaces.get(login)?.filter((owner) => !owner.revoked);
      if (kept?.length) tabNamespaces.set(login, kept);
      else tabNamespaces.delete(login);
    },
    finish: () => pendingLogouts.delete(logout),
  };
}

function draftStorage(login: string | null, id: AnalysisId, keyOf: typeof storageKey) {
  if (login === null) return null;
  const owners = activeNamespaces(login);
  return { owner: owners.at(-1)!, keys: owners.map(({ name }) => keyOf(name, id)) };
}
type DraftStorage = ReturnType<typeof draftStorage>;

function records(storage: DraftStorage): Record<string, unknown> {
  const entries = Object.create(null) as Record<string, unknown>;
  for (const key of storage?.keys ?? []) {
    try {
      const row: unknown = JSON.parse(window.sessionStorage.getItem(key) ?? "{}");
      if (row && typeof row === "object" && !Array.isArray(row)) Object.assign(entries, row);
    } catch {
      // Damaged or inaccessible entries do not hide drafts from another generation.
    }
  }
  return entries;
}

// After a failed logout or a reload before confirmation, both generations are recoverable.
// Consolidate them on a successful write, with newer edits winning for the same target.
function persist(storage: DraftStorage, value: string | null) {
  if (!storage || storage.owner.revoked) return;
  try {
    const current = storage.keys.at(-1)!;
    if (value === null) window.sessionStorage.removeItem(current);
    else window.sessionStorage.setItem(current, value);
    for (const key of storage.keys.slice(0, -1)) window.sessionStorage.removeItem(key);
  } catch {
    // When storage is unavailable or full, keep the page's drafts in memory.
  }
}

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

/** An attributed suggestion still stands alone between paragraphs after a whole-draft rewrite. */
function paragraphStart(text: string, contribution: string): number {
  const start = text.indexOf(contribution);
  if (start < 0 || start !== text.lastIndexOf(contribution)) return -1;
  const end = start + contribution.length;
  return (start === 0 || text.slice(0, start).endsWith("\n\n")) &&
    (end === text.length || text.startsWith("\n\n", end))
    ? start
    : -1;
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
      if (text.endsWith(prior.slice(start))) start += delta;
      else if (!s.pending && paragraphStart(prior, s.contribution) === start)
        start = paragraphStart(text, s.contribution);
      else continue;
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

function read(storage: DraftStorage): Map<string, KeptDraft> {
  const drafts = new Map<string, KeptDraft>();
  for (const [target, value] of Object.entries(records(storage))) {
    // Text-only entries are also written by older versions.
    const entry = typeof value === "string" ? { text: value } : (value as Partial<KeptDraft> | null);
    if (typeof entry?.text === "string" && entry.text !== "") {
      drafts.set(target, { text: entry.text, suggestions: readSuggestions(entry.text, entry.suggestions) });
    }
  }
  return drafts;
}

/**
 * Retire the captured namespace and its writers on confirmed sign-out.
 */
function clearDraftNamespace(login: string): void {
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
  /** Tracks page exits and retires this store when its owner leaves. */
  listen: () => () => void;
}

function createStore(id: AnalysisId, login: string | null): DraftStore {
  const storage = draftStorage(login, id, storageKey);
  let active = true;
  const drafts = read(storage);
  let timer: ReturnType<typeof setTimeout> | undefined;
  const flush = () => {
    if (timer === undefined) return;
    clearTimeout(timer);
    timer = undefined;
    if (!storage || storage.owner.revoked) return;
    const entries = Array.from(drafts, ([target, draft]) => [
      target,
      draft.suggestions.length ? draft : draft.text,
    ]);
    persist(storage, JSON.stringify(Object.fromEntries(entries)));
  };
  return {
    get: (target) => drafts.get(target)?.text ?? "",
    suggestions: (target) => drafts.get(target)?.suggestions ?? [],
    set: (target, text, ...updates) => {
      if (!active || storage?.owner.revoked) return;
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
    listen: () => {
      active = true;
      window.addEventListener("pagehide", flush);
      return () => {
        window.removeEventListener("pagehide", flush);
        flush();
        active = false;
      };
    },
  };
}

/** Comment drafts of `login` on analysis `id`; without a login they live in memory only. */
export function useCommentDrafts(id: AnalysisId, login: string | null): CommentDrafts {
  const store = useMemo(() => createStore(id, login), [id, login]);
  useEffect(() => store.listen(), [store]);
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

function readPosts(storage: DraftStorage): UnresolvedPosts {
  const posts: Record<string, UnresolvedPost> = {};
  for (const [target, value] of Object.entries(records(storage))) {
    const post = value as Partial<UnresolvedPost> | null;
    if (typeof post !== "object" || post === null || !isRequest(post.request)) continue;
    posts[target] = {
      request: post.request,
      suggestions: readSuggestions(post.request.body, post.suggestions),
      error: typeof post.error === "string" ? post.error : LEFT_IN_FLIGHT,
    };
  }
  return posts;
}

/**
 * Posts of `login` on analysis `id` whose outcome is not known yet, kept in this tab: after a reload they come
 * back locked (Retry with the same idempotency key, or Discard). Without a login they live in memory only.
 */
export function useUnresolvedPosts(
  id: AnalysisId,
  login: string | null,
): [UnresolvedPosts, (update: (posts: UnresolvedPosts) => UnresolvedPosts) => void] {
  const owner = useMemo(() => ({ storage: draftStorage(login, id, postsKey) }), [id, login]);
  const [state, setState] = useState(() => ({ owner, posts: readPosts(owner.storage) }));
  if (state.owner !== owner) setState({ owner, posts: readPosts(owner.storage) });
  useEffect(() => {
    persist(state.owner.storage, Object.keys(state.posts).length ? JSON.stringify(state.posts) : null);
  }, [state]);
  const update = (change: (posts: UnresolvedPosts) => UnresolvedPosts) =>
    setState((current) =>
      current.owner === owner && !owner.storage?.owner.revoked
        ? { owner, posts: change(current.posts) }
        : current,
    );
  return [state.posts, update];
}
