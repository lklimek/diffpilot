// Unsent comment texts and unconfirmed posts of one user and analysis: kept in memory and in sessionStorage, so
// neither navigation nor a reload loses one. Drafts live outside React state: typing re-renders only the composer.
import { useEffect, useMemo, useReducer, useState } from "react";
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
const recoveryListeners = new Set<(login: string) => void>();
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
    finish() {
      if (pendingLogouts.delete(logout)) {
        for (const recover of recoveryListeners) recover(login);
      }
    },
  };
}

function draftStorage(login: string | null, id: AnalysisId, keyOf: typeof storageKey) {
  if (login === null) return null;
  const owners = activeNamespaces(login);
  const key = ({ name }: DraftNamespace) => keyOf(name, id);
  return { login, owner: owners.at(-1)!, key, keys: owners.map(key) };
}
type DraftStorage = ReturnType<typeof draftStorage>;

/** A failed sign-out can make older generations available to an already mounted editor. */
function onRecovery(storage: DraftStorage, restore: (keys: string[]) => void) {
  if (!storage) return;
  const recover = (login: string) => {
    if (login !== storage.login || storage.owner.revoked) return;
    const owners = activeNamespaces(login);
    if (owners.at(-1) !== storage.owner) return;
    const keys = owners.map(storage.key).filter((key) => !storage.keys.includes(key));
    if (!keys.length) return;
    storage.keys = [...keys, ...storage.keys];
    restore(keys);
  };
  recoveryListeners.add(recover);
  recover(storage.login);
  return () => {
    recoveryListeners.delete(recover);
  };
}

/** A target normally has a single record. Keep collisions newest first, including across reloads. */
function records(keys: string[] = []) {
  const entries: [string, unknown][] = [];
  for (const key of [...keys].reverse()) {
    try {
      const row: unknown = JSON.parse(window.sessionStorage.getItem(key) ?? "{}");
      if (!row || typeof row !== "object" || Array.isArray(row)) continue;
      for (const [target, value] of Object.entries(row)) {
        for (const entry of Array.isArray(value) ? value : [value]) entries.push([target, entry]);
      }
    } catch {
      // Damaged or inaccessible entries do not hide drafts from another generation.
    }
  }
  return entries;
}

function persist(storage: DraftStorage, rows: Map<string, unknown[]>, keys = storage?.keys) {
  if (!storage || !keys || storage.owner.revoked) return;
  try {
    const current = keys.at(-1)!;
    const entries = Array.from(rows, ([target, values]) => [
      target,
      values.length === 1 ? values[0] : values,
    ]);
    if (entries.length) window.sessionStorage.setItem(current, JSON.stringify(Object.fromEntries(entries)));
    else window.sessionStorage.removeItem(current);
    // Retire old copies only after all versions have been saved together.
    for (const key of keys.slice(0, -1)) window.sessionStorage.removeItem(key);
  } catch {
    // When storage is unavailable or full, keep the page's drafts in memory.
  }
}

interface KeptDraft {
  text: string;
  suggestions: DraftSuggestion[];
  /** The only pending request allowed to merge with this prefill after a refusal or discard. */
  postKey?: string;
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

function read(keys?: string[]) {
  const drafts = new Map<string, KeptDraft[]>();
  for (const [target, value] of records(keys)) {
    // Text-only entries are also written by older versions.
    const entry = typeof value === "string" ? { text: value } : (value as Partial<KeptDraft> | null);
    if (typeof entry?.text === "string" && entry.text !== "") {
      const versions = drafts.get(target) ?? [];
      versions.push({
        text: entry.text,
        suggestions: readSuggestions(entry.text, entry.suggestions),
        postKey: typeof entry.postKey === "string" ? entry.postKey : undefined,
      });
      drafts.set(target, versions);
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
  listen: (refresh: () => void) => () => void;
}

// A warm route can render before the outgoing editor's effect flushes its pending write.
// Key by the owner object so a new login generation cannot inherit a retired writer.
type DraftSnapshot = () => Map<string, KeptDraft[]>;
const pendingDrafts = new WeakMap<DraftNamespace, Map<AnalysisId, DraftSnapshot>>();

function createStore(id: AnalysisId, login: string | null): DraftStore {
  const storage = draftStorage(login, id, storageKey);
  let active = true;
  const drafts = new Map<string, KeptDraft>();
  const pending = storage && pendingDrafts.get(storage.owner)?.get(id);
  const recovered = pending ? pending() : read(storage?.keys);
  for (const [target, versions] of recovered) drafts.set(target, versions.shift()!);
  let timer: ReturnType<typeof setTimeout> | undefined;
  const snapshot: DraftSnapshot = () => {
    const rows = new Map<string, KeptDraft[]>();
    for (const target of new Set([...drafts.keys(), ...recovered.keys()])) {
      const current = drafts.get(target);
      const older = recovered.get(target) ?? [];
      if (current || older.length) rows.set(target, current ? [current, ...older] : [...older]);
    }
    return rows;
  };
  const flush = () => {
    if (timer === undefined) return;
    clearTimeout(timer);
    timer = undefined;
    if (!storage || storage.owner.revoked) return;
    const writers = pendingDrafts.get(storage.owner);
    if (writers?.get(id) !== snapshot) return;
    writers.delete(id);
    const rows = new Map<string, unknown[]>();
    for (const [target, versions] of snapshot()) {
      rows.set(
        target,
        versions.map((draft) => (draft.postKey || draft.suggestions.length ? draft : draft.text)),
      );
    }
    persist(storage, rows);
  };
  const schedule = () => {
    clearTimeout(timer);
    if (storage) {
      const writers = pendingDrafts.get(storage.owner) ?? new Map<AnalysisId, DraftSnapshot>();
      writers.set(id, snapshot);
      pendingDrafts.set(storage.owner, writers);
    }
    timer = setTimeout(flush, DRAFT_WRITE_MS);
  };
  return {
    hasRecovered: (target) => Boolean(recovered.get(target)?.length),
    nextDraft: (target) => {
      if (!active || storage?.owner.revoked) return;
      const versions = recovered.get(target);
      if (!versions?.length) return;
      const next = versions.shift()!;
      const previous = drafts.get(target);
      if (previous) versions.push(previous);
      drafts.set(target, next);
      schedule();
    },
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
        drafts.set(target, { text, suggestions, postKey: current?.postKey });
      }
      schedule();
    },
    preparePost: (target, postKey) => {
      if (!active || storage?.owner.revoked) return;
      const previous = drafts.get(target);
      if (previous?.postKey === postKey) return;
      const versions = recovered.get(target) ?? [];
      const index = versions.findIndex((version) => version.postKey === postKey);
      const matching = index < 0 ? undefined : versions.splice(index, 1)[0];
      if (previous) versions.unshift(previous);
      recovered.set(target, versions);
      drafts.set(target, matching ?? { text: "", suggestions: [], postKey });
    },
    finishPost: (target, postKey) => {
      if (!active || storage?.owner.revoked) return;
      const current = drafts.get(target);
      if (current?.postKey !== postKey) return;
      delete current.postKey;
      // Save the editable copy before the pending queue drops the request.
      schedule();
      flush();
    },
    listen: (refresh) => {
      active = true;
      const unsubscribe = onRecovery(storage, (keys) => {
        // Never overwrite text being edited. The composer lets the reader switch drafts explicitly.
        for (const [target, versions] of read(keys)) {
          recovered.set(target, [...(recovered.get(target) ?? []), ...versions]);
        }
        refresh();
      });
      window.addEventListener("pagehide", flush);
      return () => {
        unsubscribe?.();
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
  const [, refresh] = useReducer((version: number) => version + 1, 0);
  useEffect(() => store.listen(refresh), [store]);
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

type PostQueues = Map<string, UnresolvedPost[]>;

function readPosts(keys?: string[]) {
  const posts: PostQueues = new Map();
  for (const [target, value] of records(keys)) {
    const post = value as Partial<UnresolvedPost> | null;
    if (!isRequest(post?.request)) continue;
    const request = post.request;
    const queue = posts.get(target) ?? [];
    if (queue.some((entry) => entry.request.idempotency_key === request.idempotency_key)) continue;
    queue.push({
      request,
      suggestions: readSuggestions(request.body, post.suggestions),
      error: typeof post.error === "string" ? post.error : LEFT_IN_FLIGHT,
    });
    posts.set(target, queue);
  }
  return posts;
}

/** One visible retry at a time. Resolving it reveals the next exact request for this target. */
function visiblePosts(queues: PostQueues): UnresolvedPosts {
  return Object.fromEntries(Array.from(queues, ([target, queue]) => [target, queue[0]!]));
}

function updateQueues(queues: PostQueues, next: UnresolvedPosts) {
  const updated: PostQueues = new Map();
  for (const target of new Set([...queues.keys(), ...Object.keys(next)])) {
    const queue = queues.get(target) ?? [];
    const post = next[target];
    const remaining = post
      ? [post, ...queue.filter((old) => old.request.idempotency_key !== post.request.idempotency_key)]
      : queue.slice(1);
    if (remaining.length) updated.set(target, remaining);
  }
  return updated;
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
  const initial = () => ({ owner, keys: owner.storage?.keys, queues: readPosts(owner.storage?.keys) });
  const [state, setState] = useState(initial);
  if (state.owner !== owner) setState(initial());
  useEffect(() => {
    // A render started before recovery may only retire the generations it actually read.
    persist(state.owner.storage, state.queues, state.keys);
  }, [state]);
  useEffect(
    () =>
      onRecovery(owner.storage, (keys) => {
        const recovered = readPosts(keys);
        const mergedKeys = owner.storage?.keys;
        setState((current) => {
          if (current.owner !== owner) return current;
          const queues = new Map(current.queues);
          for (const [target, older] of recovered) {
            const queue = queues.get(target) ?? [];
            const seen = new Set(queue.map((post) => post.request.idempotency_key));
            queues.set(target, [
              ...queue,
              ...older.filter((post) => !seen.has(post.request.idempotency_key)),
            ]);
          }
          return { owner, keys: mergedKeys, queues };
        });
      }),
    [owner],
  );
  const update = (change: (posts: UnresolvedPosts) => UnresolvedPosts) =>
    setState((current) =>
      current.owner === owner && !owner.storage?.owner.revoked
        ? { ...current, queues: updateQueues(current.queues, change(visiblePosts(current.queues))) }
        : current,
    );
  return [visiblePosts(state.queues), update];
}
