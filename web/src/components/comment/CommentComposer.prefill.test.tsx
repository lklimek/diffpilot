import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useState } from "react";
import { describe, expect, it, vi } from "vitest";
import type { CommentTarget, CreateCommentResponse } from "../../api/generated/types";
import {
  CommentComposer,
  type CommentDrafts,
  type CommentLine,
  type UnresolvedPosts,
} from "./CommentComposer";
import { answerComment } from "./prefill";

const target: CommentTarget = { path: "src/rpc/client.rs", side: "head", start_line: 96, line: 99 };
const line: CommentLine = {
  target,
  placement: "line",
  permalink: "https://github.com/a/b/blob/c/src/rpc/client.rs#L96",
};

function store(initial: Record<string, string> = {}): CommentDrafts {
  const all = new Map(Object.entries(initial));
  return { get: (k) => all.get(k) ?? "", set: (k, t) => (t ? all.set(k, t) : all.delete(k)) };
}

function Harness({
  prefill,
  drafts,
  onPrefilled,
  onCreate = vi.fn<() => Promise<CreateCommentResponse>>(),
  onTranslate,
  activeLine = line,
}: {
  prefill: { text: string } | null;
  drafts: CommentDrafts;
  onPrefilled: () => void;
  onCreate?: () => Promise<CreateCommentResponse>;
  onTranslate?: (text: string, signal: AbortSignal) => Promise<string>;
  activeLine?: CommentLine;
}) {
  const [unresolved, setUnresolved] = useState<UnresolvedPosts>({});
  return (
    <CommentComposer
      available
      line={activeLine}
      comments={[]}
      onCreate={onCreate}
      onEdit={() => {}}
      onDelete={() => {}}
      onCancel={() => {}}
      unresolved={unresolved}
      onUnresolvedChange={setUnresolved}
      drafts={drafts}
      prefill={prefill}
      onPrefilled={onPrefilled}
      onTranslate={onTranslate}
    />
  );
}

const field = () => screen.getByRole("textbox", { name: /^Comment on src\/rpc\/client\.rs/ });
const translate = () => screen.getByRole("button", { name: "Translate to English" });

it("translates a new draft in place without submitting it", async () => {
  const user = userEvent.setup();
  const onCreate = vi.fn();
  const onTranslate = vi.fn().mockResolvedValue("Please check the result.");
  render(
    <Harness
      prefill={null}
      drafts={store()}
      onPrefilled={() => {}}
      onTranslate={onTranslate}
      onCreate={onCreate}
    />,
  );
  expect(translate()).toHaveAttribute("aria-disabled", "true");
  expect(translate()).toHaveAccessibleDescription("Enter a draft to translate.");
  translate().focus();
  await user.keyboard("{Enter}");
  expect(onTranslate).not.toHaveBeenCalled();
  await user.type(field(), "Sprawdź wynik.");
  await user.click(translate());
  expect(onTranslate).toHaveBeenCalledWith("Sprawdź wynik.", expect.any(AbortSignal));
  expect(field()).toHaveValue("Please check the result.");
  await user.type(field(), " Thanks.");
  expect(field()).toHaveValue("Please check the result. Thanks.");
  expect(onCreate).not.toHaveBeenCalled();
});

it("translates only the incoming suggestion and retains attribution and escaped references", async () => {
  const drafts = store();
  const user = userEvent.setup();
  let resolve!: (text: string) => void;
  const onTranslate = vi.fn(() => new Promise<string>((done) => (resolve = done)));
  const { rerender } = render(
    <Harness prefill={null} drafts={drafts} onPrefilled={() => {}} onTranslate={onTranslate} />,
  );
  await user.type(field(), "Moja uwaga.  ");
  rerender(
    <Harness
      prefill={{ text: answerComment("Sprawdź @alice i owner/repo#42.") }}
      drafts={drafts}
      onPrefilled={() => {}}
      onTranslate={onTranslate}
    />,
  );
  expect(await screen.findByRole("status")).toHaveTextContent("Translating");
  expect(onTranslate).toHaveBeenCalledWith("Sprawdź `@alice` i `owner/repo#42`.", expect.any(AbortSignal));
  expect(field()).toHaveValue(`Moja uwaga.  \n\n${answerComment("Sprawdź @alice i owner/repo#42.")}`);
  await act(async () => resolve("Check `@alice` and `owner/repo#42`."));
  expect(field()).toHaveValue(`Moja uwaga.  \n\n${answerComment("Check @alice and owner/repo#42.")}`);
});

it("keeps a failed translation editable and lets the user retry", async () => {
  const user = userEvent.setup();
  const onTranslate = vi
    .fn()
    .mockRejectedValueOnce(new Error("Service unavailable"))
    .mockResolvedValue("Check.");
  render(<Harness prefill={null} drafts={store()} onPrefilled={() => {}} onTranslate={onTranslate} />);
  await user.type(field(), "Sprawdź.");
  await user.click(translate());
  expect(await screen.findByRole("alert")).toHaveTextContent(/try again/i);
  expect(field()).toHaveValue("Sprawdź.");
  await user.click(translate());
  expect(field()).toHaveValue("Check.");
});

it("retries a failed suggestion without duplicating it or translating the earlier draft", async () => {
  const drafts = store();
  const own = "Moja uwaga.  ";
  const suggestion = answerComment("Sprawdź @alice.");
  const user = userEvent.setup();
  const onTranslate = vi
    .fn()
    .mockRejectedValueOnce(new Error("Service unavailable"))
    .mockResolvedValue("Check `@alice`.");
  const { rerender } = render(
    <Harness prefill={null} drafts={drafts} onPrefilled={() => {}} onTranslate={onTranslate} />,
  );
  await user.type(field(), own);
  rerender(
    <Harness
      prefill={{ text: suggestion }}
      drafts={drafts}
      onPrefilled={() => {}}
      onTranslate={onTranslate}
    />,
  );
  expect(await screen.findByRole("alert")).toHaveTextContent(/try again/i);
  expect(field()).toHaveValue(`${own}\n\n${suggestion}`);

  rerender(
    <Harness
      prefill={{ text: suggestion }}
      drafts={drafts}
      onPrefilled={() => {}}
      onTranslate={onTranslate}
    />,
  );
  await waitFor(() => expect(field()).toHaveValue(`${own}\n\n${answerComment("Check @alice.")}`));
  expect(onTranslate.mock.calls.map(([text]) => text)).toEqual(["Sprawdź `@alice`.", "Sprawdź `@alice`."]);
});

it("keeps a suggestion on the original target when that target cannot be commented on", async () => {
  const drafts = store();
  const prefill = { text: answerComment("Sprawdź ten plik.") };
  const onPrefilled = vi.fn();
  const onTranslate = vi.fn().mockResolvedValue("Check this file.");
  const unsupported: CommentLine = { ...line, placement: "not_in_diff" };
  const { rerender } = render(
    <Harness
      prefill={prefill}
      drafts={drafts}
      onPrefilled={onPrefilled}
      onTranslate={onTranslate}
      activeLine={unsupported}
    />,
  );
  await waitFor(() => expect(onPrefilled).toHaveBeenCalledOnce());
  expect(drafts.get(JSON.stringify([target.path, target.side, target.start_line, target.line]))).toBe(
    prefill.text,
  );

  const other = { ...line, target: { ...target, start_line: 101, line: 101 } };
  rerender(
    <Harness
      prefill={prefill}
      drafts={drafts}
      onPrefilled={onPrefilled}
      onTranslate={onTranslate}
      activeLine={other}
    />,
  );
  await act(async () => {});
  expect(field()).toHaveValue("");
  expect(onTranslate).not.toHaveBeenCalled();
});

it.each(["typing", "changing target"])("ignores an old translation after %s", async (change) => {
  const drafts = store();
  const user = userEvent.setup();
  let resolve!: (text: string) => void;
  const onTranslate = vi.fn(() => new Promise<string>((done) => (resolve = done)));
  const { rerender } = render(
    <Harness prefill={null} drafts={drafts} onPrefilled={() => {}} onTranslate={onTranslate} />,
  );
  await user.type(field(), "Sprawdź.");
  await user.click(translate());
  if (change === "typing") {
    await user.type(field(), " Nowa uwaga.");
  } else {
    const other = { ...line, target: { ...target, start_line: 101, line: 101 } };
    rerender(
      <Harness
        prefill={null}
        drafts={drafts}
        onPrefilled={() => {}}
        onTranslate={onTranslate}
        activeLine={other}
      />,
    );
    await user.type(field(), "Other line.");
  }
  await act(async () => resolve("Check."));
  expect(field()).toHaveValue(change === "typing" ? "Sprawdź. Nowa uwaga." : "Other line.");
  expect(drafts.get(JSON.stringify([target.path, target.side, target.start_line, target.line]))).toBe(
    change === "typing" ? "Sprawdź. Nowa uwaga." : "Sprawdź.",
  );
});

it("a prefill opens as an editable draft on the line, focused, and is never sent by itself", async () => {
  const onPrefilled = vi.fn();
  render(
    <Harness
      prefill={{ text: "LLM-suggested — review before posting\n\nX" }}
      drafts={store()}
      onPrefilled={onPrefilled}
    />,
  );
  await waitFor(() => expect(field()).toHaveValue("LLM-suggested — review before posting\n\nX"));
  expect(field()).toHaveFocus();
  expect(onPrefilled).toHaveBeenCalledOnce();
});

it("appends to a draft already open on the line after a blank line", async () => {
  const drafts = store();
  const { rerender } = render(<Harness prefill={null} drafts={drafts} onPrefilled={() => {}} />);
  const { default: userEvent } = await import("@testing-library/user-event");
  await userEvent.type(field(), "My own note");
  rerender(<Harness prefill={{ text: "Suggested" }} drafts={drafts} onPrefilled={() => {}} />);
  await waitFor(() => expect(field()).toHaveValue("My own note\n\nSuggested"));
});

describe("a prefill while a post on the line is unsettled is kept (shown once the post settles)", () => {
  const unknown = () => Object.assign(new Error("GitHub did not answer."), { code: "github_unavailable" });
  const createdComment = {
    comment: { id: 1, kind: "line" },
    missed_by_llm_recorded: false,
  } as unknown as CreateCommentResponse;
  const add = () => screen.getByRole("button", { name: "Add to GitHub pending review" });

  async function failedPost(onCreate: () => Promise<CreateCommentResponse>) {
    const drafts = store();
    const view = render(
      <Harness prefill={null} drafts={drafts} onPrefilled={() => {}} onCreate={onCreate} />,
    );
    const user = userEvent.setup();
    await user.type(field(), "Posted text");
    await user.click(add());
    return { ...view, drafts, user, onCreate };
  }

  it("Discard restores the posted text with the suggestion after it", async () => {
    const { rerender, drafts, user } = await failedPost(vi.fn().mockRejectedValue(unknown()));
    await screen.findByRole("button", { name: "Retry" });
    rerender(<Harness prefill={{ text: "Suggested" }} drafts={drafts} onPrefilled={() => {}} />);
    expect(field()).toHaveValue("Posted text");
    await user.click(screen.getByRole("button", { name: "Discard" }));
    expect(field()).toHaveValue("Posted text\n\nSuggested");
  });

  it("a successful Retry leaves the suggestion as the new draft and confirms the post", async () => {
    const onCreate = vi.fn().mockRejectedValueOnce(unknown()).mockResolvedValue(createdComment);
    const { rerender, drafts, user } = await failedPost(onCreate);
    await screen.findByRole("button", { name: "Retry" });
    rerender(
      <Harness prefill={{ text: "Suggested" }} drafts={drafts} onPrefilled={() => {}} onCreate={onCreate} />,
    );
    await user.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByRole("status")).toHaveTextContent("Added to your GitHub pending review");
    expect(field()).toHaveValue("Suggested");
  });

  it("a post in flight: after success the suggestion is the draft; after a refusal it follows the text", async () => {
    let answer!: (r: CreateCommentResponse) => void;
    const ok = vi.fn(() => new Promise<CreateCommentResponse>((resolve) => (answer = resolve)));
    const first = await failedPost(ok);
    first.rerender(
      <Harness prefill={{ text: "Suggested" }} drafts={first.drafts} onPrefilled={() => {}} onCreate={ok} />,
    );
    await act(async () => answer(createdComment));
    expect(await screen.findByRole("status")).toHaveTextContent("Added to your GitHub pending review");
    expect(field()).toHaveValue("Suggested");
    first.unmount();

    let refuse!: (e: Error) => void;
    const refused = vi.fn(() => new Promise<CreateCommentResponse>((_, reject) => (refuse = reject)));
    const second = await failedPost(refused);
    second.rerender(
      <Harness
        prefill={{ text: "Suggested" }}
        drafts={second.drafts}
        onPrefilled={() => {}}
        onCreate={refused}
      />,
    );
    await act(async () =>
      refuse(Object.assign(new Error("The comment is too long."), { code: "invalid_request" })),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent("The comment is too long.");
    expect(field()).toHaveValue("Posted text\n\nSuggested");
  });
});
