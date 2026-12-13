import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { CreateCommentRequest } from "../../api/generated/types";
import { beginDraftLogout, DRAFT_WRITE_MS, useCommentDrafts, useUnresolvedPosts } from "./drafts";

beforeEach(() => vi.useFakeTimers());
afterEach(() => {
  vi.useRealTimers();
  window.sessionStorage.clear();
  vi.restoreAllMocks();
});

const stored = () => JSON.stringify({ ...window.sessionStorage });

it("keeps drafts per user and analysis in sessionStorage; a new page reads them back; empty removes", () => {
  const first = renderHook(() => useCommentDrafts("a1", "alice"));
  act(() => first.result.current.set("k96", "unsent"));
  expect(first.result.current.get("k96")).toBe("unsent");
  first.unmount();
  expect(renderHook(() => useCommentDrafts("a1", "alice")).result.current.get("k96")).toBe("unsent");
  expect(renderHook(() => useCommentDrafts("a2", "alice")).result.current.get("k96")).toBe("");
  expect(renderHook(() => useCommentDrafts("a1", "bob")).result.current.get("k96")).toBe("");
  const again = renderHook(() => useCommentDrafts("a1", "alice"));
  act(() => again.result.current.set("k96", ""));
  again.unmount();
  expect(renderHook(() => useCommentDrafts("a1", "alice")).result.current.get("k96")).toBe("");
});

it("carries a pending edit through a warm Files to Flows transition before cleanup", () => {
  const files = renderHook(() => useCommentDrafts("a1", "alice"));
  act(() => files.result.current.set("first", "pending"));
  expect(stored()).toBe("{}");
  const flows = renderHook(() => useCommentDrafts("a1", "alice"));
  expect(flows.result.current.get("first")).toBe("pending");
  files.unmount();
  act(() => flows.result.current.set("second", "another edit"));
  flows.unmount();
  const reload = renderHook(() => useCommentDrafts("a1", "alice"));
  expect(reload.result.current.get("first")).toBe("pending");
  expect(reload.result.current.get("second")).toBe("another edit");
});

it("recovers a translated contribution from a draft saved without positions", () => {
  const contribution = "LLM-suggested — review before posting\n\nCheck.";
  window.sessionStorage.setItem(
    "diffpilot.comment-drafts.alice.a1",
    JSON.stringify({
      k: { text: "Note.\n\n" + contribution, suggestions: [{ source: "Sprawdź.", contribution }] },
    }),
  );
  const { result } = renderHook(() => useCommentDrafts("a1", "alice"));
  expect(result.current.suggestions("k")).toEqual([{ source: "Sprawdź.", contribution, start: 7 }]);
});

it("keeps the draft text when stored suggestion metadata is stale or damaged", () => {
  window.sessionStorage.setItem(
    "diffpilot.comment-drafts.alice.a1",
    JSON.stringify({
      k: { text: "Still here.", suggestions: [null, { source: "stale", contribution: "Gone." }] },
    }),
  );
  const { result } = renderHook(() => useCommentDrafts("a1", "alice"));
  expect(result.current.get("k")).toBe("Still here.");
  expect(result.current.suggestions("k")).toEqual([]);
});

it("forgets an ambiguous or partial suggestion after both surrounding paragraphs change", () => {
  const { result } = renderHook(() => useCommentDrafts("a1", null));
  const contribution = "LLM-suggested — review before posting\n\nCheck.";
  const before = "Opening.\n\n";
  const suggestion = { source: "Sprawdź.", contribution, start: before.length };
  for (const replacement of [
    contribution + "\n\n" + contribution,
    "A quote: " + contribution,
    contribution + " More.",
  ]) {
    act(() => result.current.set("k", before + contribution + "\n\nClosing.", suggestion));
    act(() => result.current.set("k", "New opening.\n\n" + replacement + "\n\nNew closing."));
    expect(result.current.suggestions("k")).toEqual([]);
  }
});

it("writes the storage once after typing pauses, not on every key press", () => {
  const write = vi.spyOn(Storage.prototype, "setItem");
  const { result } = renderHook(() => useCommentDrafts("a1", "alice"));
  for (const text of ["I", "Is", "Is i", "Is it"]) act(() => result.current.set("k", text));
  expect(write).not.toHaveBeenCalled();
  act(() => vi.advanceTimersByTime(DRAFT_WRITE_MS));
  expect(write).toHaveBeenCalledTimes(1);
  expect(stored()).toContain("Is it");
});

it("writes a pending change when the page is left", () => {
  const { result } = renderHook(() => useCommentDrafts("a1", "alice"));
  act(() => result.current.set("k", "half"));
  window.dispatchEvent(new Event("pagehide"));
  expect(stored()).toContain("half");
});

it("without a signed-in user keeps drafts in memory only", () => {
  window.sessionStorage.setItem("diffpilot.comment-drafts.alice.a1", JSON.stringify({ k: "alice's" }));
  const { result, unmount } = renderHook(() => useCommentDrafts("a1", null));
  expect(result.current.get("k")).toBe("");
  act(() => result.current.set("k", "anonymous"));
  unmount();
  expect(stored()).not.toContain("anonymous");
});

it("sign-out clears that login's drafts and posts only; a store from before does not write them back", () => {
  window.sessionStorage.setItem("diffpilot.comment-drafts.bob.a2", JSON.stringify({ k: "bob's" }));
  window.sessionStorage.setItem("diffpilot.comment-posts.alice.a3", JSON.stringify({}));
  window.sessionStorage.setItem("diffpilot.layout", "kept");
  const { result, unmount } = renderHook(() => useCommentDrafts("a1", "alice"));
  act(() => result.current.set("k", "alice's"));
  beginDraftLogout("alice", () => true).revoke();
  unmount();
  expect(stored()).not.toContain("alice");
  expect(stored()).toContain("bob's");
  expect(window.sessionStorage.getItem("diffpilot.layout")).toBe("kept");
});

const request: CreateCommentRequest = {
  idempotency_key: "0b0e7d5c-5c2a-4c55-9a0e-2a7b8f7d1c11",
  target: { path: "src/a.rs", side: "head", start_line: null, line: 5 },
  body: "Is it bounded?",
};

it("keeps unconfirmed posts per user and analysis; one still in flight comes back as not confirmed", () => {
  const first = renderHook(() => useUnresolvedPosts("a1", "alice"));
  act(() => first.result.current[1]((all) => ({ ...all, k: { request, error: null } })));
  first.unmount();
  const [posts] = renderHook(() => useUnresolvedPosts("a1", "alice")).result.current;
  expect(posts.k?.request).toEqual(request);
  expect(posts.k?.error).toMatch(/left before GitHub answered/);
  expect(renderHook(() => useUnresolvedPosts("a1", "bob")).result.current[0]).toEqual({});
  const again = renderHook(() => useUnresolvedPosts("a1", "alice"));
  act(() => again.result.current[1](() => ({})));
  again.unmount();
  expect(renderHook(() => useUnresolvedPosts("a1", "alice")).result.current[0]).toEqual({});
});

it.each([
  ["alice", "other-review"],
  ["bob", "a1"],
])("a completion belongs to the original owner when the mounted scope becomes %s/%s", (login, id) => {
  const view = renderHook(({ login, id }) => useUnresolvedPosts(id, login), {
    initialProps: { login: "alice", id: "a1" },
  });
  const updateOriginal = view.result.current[1];
  const original = {
    request,
    error: null,
    suggestions: [{ source: "Source", contribution: request.body, start: 0 }],
  };
  act(() => updateOriginal(() => ({ line: original })));
  view.rerender({ login, id });
  const own = { request: { ...request, body: "Current draft" }, error: "Unconfirmed" };
  act(() => view.result.current[1](() => ({ line: own })));
  act(() => updateOriginal(() => ({ line: { ...original, error: "Original response" } })));
  expect(view.result.current[0]).toEqual({ line: own });
  act(() => updateOriginal(() => ({})));
  expect(view.result.current[0]).toEqual({ line: own });
  expect(JSON.parse(window.sessionStorage.getItem(`diffpilot.comment-posts.${login}.${id}`)!)).toEqual({
    line: own,
  });
  view.rerender({ login: "alice", id: "a1" });
  expect(view.result.current[0].line?.request).toEqual(request);
  expect(view.result.current[0].line?.suggestions).toEqual(original.suggestions);
  expect(view.result.current[0].line?.error).toMatch(/left before GitHub answered/);
});

it("an outstanding completion cannot recreate records after explicit sign-out", () => {
  const { result } = renderHook(() => useUnresolvedPosts("a1", "alice"));
  const update = result.current[1];
  act(() => update(() => ({ k: { request, error: null } })));
  beginDraftLogout("alice", () => true).revoke();
  act(() => update(() => ({ k: { request, error: "Unconfirmed" } })));
  expect(window.sessionStorage.getItem("diffpilot.comment-posts.alice.a1")).toBeNull();
});

it("keeps the active account's draft and pending writes usable when clearing another account", () => {
  const drafts = renderHook(() => useCommentDrafts("a1", "bob"));
  const posts = renderHook(() => useUnresolvedPosts("a1", "bob"));
  beginDraftLogout("alice", () => true).revoke();
  act(() => {
    drafts.result.current.set("line", "Own draft");
    posts.result.current[1](() => ({ line: { request, error: "Unconfirmed" } }));
  });
  drafts.unmount();
  expect(window.sessionStorage.getItem("diffpilot.comment-drafts.bob.a1")).toContain("Own draft");
  expect(posts.result.current[0].line?.request).toEqual(request);
});

it("ignores damaged stored posts", () => {
  window.sessionStorage.setItem(
    "diffpilot.comment-posts.alice.a1",
    JSON.stringify({ a: { request: { body: 1 } }, b: "x", c: { request, error: "GitHub did not answer." } }),
  );
  const [posts] = renderHook(() => useUnresolvedPosts("a1", "alice")).result.current;
  expect(Object.keys(posts)).toEqual(["c"]);
});

it("without storage (or with damaged data) the drafts still live in memory", () => {
  window.sessionStorage.setItem("diffpilot.comment-drafts.alice.a1", "not json");
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
    throw new Error("quota");
  });
  const { result } = renderHook(() => useCommentDrafts("a1", "alice"));
  expect(result.current.get("k")).toBe("");
  act(() => result.current.set("k", "text"));
  act(() => vi.advanceTimersByTime(DRAFT_WRITE_MS));
  expect(result.current.get("k")).toBe("text");
});

it.each([true, false])(
  "keeps same-line draft versions after failed logout (edited before failure: %s)",
  (early) => {
    const open = () => renderHook(() => useCommentDrafts("same", "alice"));
    const first = open();
    const suggestion = { source: "First", contribution: "Alpha", start: 0 };
    act(() => first.result.current.set("line", "Alpha", suggestion));
    first.unmount();
    let current = true;
    const logout = beginDraftLogout("alice", () => current);
    current = false;
    const editor = open();
    expect(editor.result.current.get("line")).toBe("");
    if (early) act(() => editor.result.current.set("line", "Beta"));
    act(() => logout.finish());
    expect(editor.result.current.hasRecovered?.("line")).toBe(true);
    if (!early) act(() => editor.result.current.set("line", "Beta"));
    editor.unmount();
    const restored = open();
    expect(restored.result.current.get("line")).toBe("Beta");
    act(() => restored.result.current.set("other", "Unrelated"));
    restored.unmount();
    const again = open();
    expect(again.result.current.get("line")).toBe("Beta");
    act(() => again.result.current.nextDraft?.("line"));
    expect(again.result.current.get("line")).toBe("Alpha");
    expect(again.result.current.suggestions("line")).toEqual([suggestion]);
    act(() => again.result.current.set("line", ""));
    act(() => again.result.current.nextDraft?.("line"));
    expect(again.result.current.get("line")).toBe("Beta");
    expect(again.result.current.hasRecovered?.("line")).toBe(false);
    expect(renderHook(() => useCommentDrafts("same", "bob")).result.current.get("line")).toBe("");
    again.unmount();
    beginDraftLogout("alice", () => true).revoke();
  },
);

it.each([true, false])(
  "recovers both requests on one line after failed logout (posted before failure: %s)",
  (early) => {
    const open = () => renderHook(() => useUnresolvedPosts("same", "alice"));
    const first = open();
    act(() => first.result.current[1](() => ({ line: { request, error: "Unknown" } })));
    first.unmount();
    let current = true;
    const logout = beginDraftLogout("alice", () => current);
    current = false;
    const replacement = open();
    const next = { ...request, body: "Second", idempotency_key: "second" };
    const start = () => replacement.result.current[1](() => ({ line: { request: next, error: null } }));
    if (early) act(start);
    act(() => logout.finish());
    if (!early) {
      expect(replacement.result.current[0].line?.request).toEqual(request);
      act(start);
    }
    expect(replacement.result.current[0].line?.request).toEqual(next);
    expect(replacement.result.current[0].line?.error).toBeNull();
    act(() => replacement.result.current[1](() => ({ line: { request: next, error: "Still unknown" } })));
    replacement.unmount();
    const restored = open();
    expect(restored.result.current[0].line?.request).toEqual(next);
    act(() => restored.result.current[1]((posts) => ({ ...posts, other: { request, error: "Other" } })));
    restored.unmount();
    const again = open();
    const complete = () => again.result.current[1]((posts) => ({ other: posts.other! }));
    act(complete);
    expect(again.result.current[0].line?.request).toEqual(request);
    expect(again.result.current[0].line?.error).toBe("Unknown");
    act(complete);
    expect(again.result.current[0].line).toBeUndefined();
    expect(again.result.current[0].other).toBeDefined();
    expect(renderHook(() => useUnresolvedPosts("same", "bob")).result.current[0]).toEqual({});
    again.unmount();
    beginDraftLogout("alice", () => true).revoke();
  },
);

it("keeps both generations after an unconfirmed logout and ignores a duplicate confirmation", () => {
  const write = (target: string, text: string) => {
    const view = renderHook(() => useCommentDrafts("a1", "alice"));
    act(() => view.result.current.set(target, text));
    view.unmount();
  };
  write("first", "old draft");
  let current = true;
  const first = beginDraftLogout("alice", () => current);
  current = false;
  write("second", "new draft");
  first.finish();
  const recovered = renderHook(() => useCommentDrafts("a1", "alice"));
  expect(recovered.result.current.get("first")).toBe("old draft");
  expect(recovered.result.current.get("second")).toBe("new draft");
  recovered.unmount();
  const confirmed = beginDraftLogout("alice", () => true);
  const duplicate = beginDraftLogout("alice", () => false);
  confirmed.revoke();
  write("current", "after sign-in");
  duplicate.revoke();
  expect(renderHook(() => useCommentDrafts("a1", "alice")).result.current.get("current")).toBe(
    "after sign-in",
  );
});
