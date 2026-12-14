import { act, fireEvent, render, renderHook, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import type { CommentTarget, CreateCommentResponse } from "../../api/generated/types";
import { CommentComposer, type CommentDrafts, type CommentLine } from "./CommentComposer";
import { beginDraftLogout, useCommentDrafts, useUnresolvedPosts } from "../../screens/tour/drafts";
import { answerComment } from "./prefill";

const target: CommentTarget = { path: "src/rpc/client.rs", side: "head", start_line: 96, line: 99 };
const line: CommentLine = {
  target,
  placement: "line",
  permalink: "https://github.com/a/b/blob/c/src/rpc/client.rs#L96",
};

function store(): CommentDrafts {
  return renderHook(() => useCommentDrafts("test", null)).result.current;
}

function Harness({
  prefill,
  drafts,
  onPrefilled,
  onCreate = vi.fn<() => Promise<CreateCommentResponse>>(),
  onTranslate,
  activeLine = line,
  postLogin = null,
}: {
  prefill: { text: string } | null;
  drafts: CommentDrafts;
  onPrefilled: () => void;
  onCreate?: () => Promise<CreateCommentResponse>;
  onTranslate?: (text: string, signal: AbortSignal) => Promise<string>;
  activeLine?: CommentLine;
  postLogin?: string | null;
}) {
  const [unresolved, setUnresolved] = useUnresolvedPosts("test", postLogin);
  return (
    <CommentComposer
      available
      line={activeLine}
      reanalyseHref="/pr/acme/repo/1"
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

it("keeps the original suggestion when translating both paragraphs around it", async () => {
  const drafts = store();
  const source = answerComment("Sprawdź.");
  const kept = answerComment("Check.");
  const translated = `Opening.\n\n${kept}\n\nClosing.`;
  const onTranslate = vi.fn().mockResolvedValueOnce("Check.").mockResolvedValueOnce(translated);
  const show = (text: string | null) => (
    <Harness
      prefill={text ? { text } : null}
      drafts={drafts}
      onPrefilled={() => {}}
      onTranslate={onTranslate}
    />
  );
  const view = render(show(null));
  fireEvent.change(field(), { target: { value: "Początek." } });
  view.rerender(show(source));
  await waitFor(() => expect(field()).toHaveValue("Początek.\n\n" + kept));
  fireEvent.change(field(), { target: { value: `Początek.\n\n${kept}\n\nKoniec.` } });
  await userEvent.click(translate());
  await waitFor(() => expect(field()).toHaveValue(translated));
  view.rerender(show(source));
  await act(async () => {});
  expect(onTranslate).toHaveBeenCalledTimes(2);
  expect(field()).toHaveValue(translated);
});

it("reuses each successful suggestion while its translation remains in the kept draft", async () => {
  const drafts = store();
  const onTranslate = vi
    .fn()
    .mockResolvedValueOnce("First.")
    .mockResolvedValueOnce("Second.")
    .mockResolvedValueOnce("On the other line.")
    .mockResolvedValueOnce("First again.");
  const onCreate = vi.fn();
  const first = answerComment("Pierwsza.");
  const second = answerComment("Druga.");
  const show = (text: string, activeLine = line) => (
    <Harness
      prefill={{ text }}
      drafts={drafts}
      onPrefilled={() => {}}
      onTranslate={onTranslate}
      onCreate={onCreate}
      activeLine={activeLine}
    />
  );
  const { rerender } = render(show(first));
  await waitFor(() => expect(field()).toHaveValue(answerComment("First.")));
  rerender(show(second));
  const both = `${answerComment("First.")}\n\n${answerComment("Second.")}`;
  await waitFor(() => expect(field()).toHaveValue(both));
  const user = userEvent.setup();
  await user.type(field(), " My note.");
  const other = { ...line, target: { ...target, line: 500 } };
  rerender(show(first, other));
  await waitFor(() => expect(field()).toHaveValue(answerComment("On the other line.")));
  rerender(show(first));
  await act(async () => {});
  expect(onTranslate).toHaveBeenCalledTimes(3);
  expect(field()).toHaveValue(`${both} My note.`);
  expect(onCreate).not.toHaveBeenCalled();
  await user.clear(field());
  rerender(show(first));
  await waitFor(() => expect(field()).toHaveValue(answerComment("First again.")));
  expect(onTranslate).toHaveBeenCalledTimes(4);
});

it("keeps translation identity when the screen reopens, and forgets a removed contribution", async () => {
  const storage = "diffpilot.comment-drafts.alice.reopen";
  const key = JSON.stringify([target.path, target.side, target.start_line, target.line]);
  const original = "My note already says Check.";
  window.sessionStorage.setItem(storage, JSON.stringify({ [key]: original }));
  const onTranslate = vi.fn().mockResolvedValueOnce("Check.").mockResolvedValueOnce("Check again.");
  function Page() {
    const drafts = useCommentDrafts("reopen", "alice");
    return (
      <Harness
        prefill={{ text: answerComment("Sprawdź.") }}
        drafts={drafts}
        onPrefilled={() => {}}
        onTranslate={onTranslate}
      />
    );
  }
  const first = render(<Page />);
  const both = `${original}\n\n${answerComment("Check.")}`;
  await waitFor(() => expect(field()).toHaveValue(both));
  first.unmount();
  const next = render(<Page />);
  await act(async () => {});
  expect(field()).toHaveValue(both);
  expect(onTranslate).toHaveBeenCalledTimes(1);
  fireEvent.change(field(), { target: { value: original } });
  next.unmount();
  render(<Page />);
  await waitFor(() => expect(field()).toHaveValue(`${original}\n\n${answerComment("Check again.")}`));
  expect(onTranslate).toHaveBeenCalledTimes(2);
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

it("retries the original source in place after writing another note and reopening the draft", async () => {
  const source = answerComment("Sprawdź.");
  const onTranslate = vi.fn().mockRejectedValueOnce(new Error("Busy")).mockResolvedValue("Check.");
  function Page() {
    const drafts = useCommentDrafts("retry", "alice");
    return (
      <Harness prefill={{ text: source }} drafts={drafts} onPrefilled={() => {}} onTranslate={onTranslate} />
    );
  }
  const first = render(<Page />);
  await screen.findByRole("alert");
  await userEvent.type(field(), " My note.");
  first.unmount();
  render(<Page />);
  await waitFor(() => expect(field()).toHaveValue(answerComment("Check.") + " My note."));
  expect(onTranslate.mock.calls.map(([text]) => text)).toEqual(["Sprawdź.", "Sprawdź."]);
});

it("does not replace a removed source inside another suggestion that begins with the same words", async () => {
  const drafts = store();
  const shorter = answerComment("Sprawdź");
  const longer = answerComment("Sprawdź ponownie");
  const onTranslate = vi
    .fn()
    .mockRejectedValueOnce(new Error("Busy"))
    .mockRejectedValueOnce(new Error("Busy"))
    .mockResolvedValue("Check");
  const page = (text: string | null) => (
    <Harness
      prefill={text ? { text } : null}
      drafts={drafts}
      onPrefilled={() => {}}
      onTranslate={onTranslate}
    />
  );
  const view = render(page(null));
  await userEvent.type(field(), "My note.");
  view.rerender(page(shorter));
  await screen.findByRole("alert");
  view.rerender(page(longer));
  await waitFor(() => expect(field()).toHaveValue(`My note.\n\n${shorter}\n\n${longer}`));
  await screen.findByRole("alert");
  fireEvent.change(field(), { target: { value: `My note.\n\n${longer}` } });
  view.rerender(page(shorter));
  await waitFor(() => expect(field()).toHaveValue(`My note.\n\n${longer}\n\n${answerComment("Check")}`));
});

it("adds a new suggestion separately when another suggestion quotes it at the end", async () => {
  const drafts = store();
  const inner = answerComment("Sprawdź.");
  const quote = answerComment("Quoted:\n\n" + inner);
  const onTranslate = vi.fn().mockRejectedValueOnce(new Error("Busy")).mockResolvedValue("Check.");
  const page = (text: string) => (
    <Harness prefill={{ text }} drafts={drafts} onPrefilled={() => {}} onTranslate={onTranslate} />
  );
  const view = render(page(quote));
  await screen.findByRole("alert");
  view.rerender(page(inner));
  await waitFor(() => expect(field()).toHaveValue(quote + "\n\n" + answerComment("Check.")));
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

it("offers the recovered version without replacing the comment being edited", async () => {
  const login = "recover-drafts";
  function Editor() {
    const drafts = useCommentDrafts("test", login);
    return <Harness prefill={null} drafts={drafts} postLogin={login} onPrefilled={() => {}} />;
  }
  const user = userEvent.setup();
  const first = render(<Editor />);
  await user.type(field(), "Alpha");
  first.unmount();
  let current = true;
  const logout = beginDraftLogout(login, () => current);
  current = false;
  const second = render(<Editor />);
  await user.type(field(), "Beta");
  expect(screen.queryByRole("button", { name: "Switch draft" })).toBeNull();
  act(() => logout.finish());
  expect(field()).toHaveValue("Beta");
  const change = () => user.click(screen.getByRole("button", { name: "Switch draft" }));
  expect(screen.getByRole("button", { name: "Switch draft" })).toHaveAccessibleDescription(
    /keeps your edits.*nothing is sent to GitHub/i,
  );
  await change();
  expect(field()).toHaveValue("Alpha");
  await user.type(field(), " edited");
  await change();
  expect(field()).toHaveValue("Beta");
  second.unmount();
  const third = render(<Editor />);
  await change();
  expect(field()).toHaveValue("Alpha edited");
  third.unmount();
  beginDraftLogout(login, () => true).revoke();
});

describe("a prefill while a post on the line is unsettled is kept (shown once the post settles)", () => {
  const unknown = () => Object.assign(new Error("GitHub did not answer."), { code: "github_unavailable" });
  const createdComment = {
    comment: { id: 1, kind: "line" },
    missed_by_llm_recorded: false,
  } as unknown as CreateCommentResponse;

  it.each([
    ["Retry", "Discard"],
    ["Discard", "Discard"],
    ["Refusal", "Retry"],
    ["Refusal", "Discard"],
  ] as const)("isolates recovered comments after %s then %s", async (first, second) => {
    const login = `attempts-${first}-${second}`;
    const user = userEvent.setup();
    const onCreate = vi.fn().mockResolvedValue(createdComment);
    if (first === "Refusal") {
      onCreate.mockRejectedValueOnce(
        Object.assign(new Error("Earlier head moved."), { code: "pr_head_changed" }),
      );
    }
    const key = JSON.stringify([target.path, target.side, target.start_line, target.line]);
    const pending = (body: string) => ({
      request: { body, target, idempotency_key: `original-${body}` },
      error: "Unconfirmed",
    });
    sessionStorage.setItem(
      `diffpilot.comment-posts.${login}.test`,
      JSON.stringify({
        [key]: [pending("Beta"), pending("Alpha")],
      }),
    );
    if (first === "Discard") {
      sessionStorage.setItem(`diffpilot.comment-drafts.${login}.test`, JSON.stringify({ [key]: "Ordinary" }));
    }
    function Editor({ prefill = null }: { prefill?: { text: string } | null }) {
      const drafts = useCommentDrafts("test", login);
      return (
        <Harness
          prefill={prefill}
          drafts={drafts}
          postLogin={login}
          onPrefilled={() => {}}
          onCreate={onCreate}
        />
      );
    }
    const action = (name: string) => user.click(screen.getByRole("button", { name }));
    let view = render(<Editor prefill={first === "Retry" ? { text: "Suggestion for Beta" } : null} />);
    expect(field()).toHaveValue("Beta");
    await action(first === "Refusal" ? "Retry" : first);
    expect(field()).toHaveValue("Alpha");
    expect(field()).toHaveAttribute("readonly");
    expect(screen.queryByRole("status")).toBeNull();
    expect(screen.queryByText("Earlier head moved.")).toBeNull();
    expect(screen.queryByRole("link", { name: "Analyse the new head" })).toBeNull();
    if (first === "Discard") {
      expect(screen.getByText(/another comment on this line/i)).toBeVisible();
      view.unmount();
      view = render(<Editor />);
    }
    await action(second);
    expect(field()).not.toHaveAttribute("readonly");
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.queryByRole("link", { name: "Analyse the new head" })).toBeNull();
    if (second === "Retry") {
      expect(onCreate).toHaveBeenLastCalledWith(pending("Alpha").request);
      expect(screen.getByRole("status")).toHaveTextContent("Added to your GitHub pending review");
      expect(field()).toHaveValue("Beta");
    } else {
      expect(screen.queryByRole("status")).toBeNull();
      expect(field()).toHaveValue("Alpha");
      await action("Switch draft");
      expect(field()).toHaveValue(first === "Retry" ? "Suggestion for Beta" : "Beta");
      if (first === "Discard") {
        await action("Switch draft");
        expect(field()).toHaveValue("Ordinary");
      }
      await action("Switch draft");
      expect(field()).toHaveValue("Alpha");
    }
    if (first !== "Discard") expect(onCreate).toHaveBeenNthCalledWith(1, pending("Beta").request);
    expect(onCreate).toHaveBeenCalledTimes(Number(first !== "Discard") + Number(second === "Retry"));
    view.unmount();
    beginDraftLogout(login, () => true).revoke();
  });

  it("retries each recovered comment on the same line with its own original key", async () => {
    const login = "recover-posts";
    const user = userEvent.setup();
    const onCreate = vi
      .fn()
      .mockRejectedValueOnce(unknown())
      .mockRejectedValueOnce(unknown())
      .mockResolvedValue(createdComment);
    const open = () =>
      render(
        <Harness
          prefill={null}
          drafts={store()}
          postLogin={login}
          onPrefilled={() => {}}
          onCreate={onCreate}
        />,
      );
    const send = async (text: string) => {
      await user.type(field(), text);
      await user.click(screen.getByRole("button", { name: "Add to GitHub pending review" }));
      await screen.findByRole("button", { name: "Retry" });
    };
    const first = open();
    await send("Alpha");
    first.unmount();
    let current = true;
    const logout = beginDraftLogout(login, () => current);
    current = false;
    const second = open();
    await send("Beta");
    act(() => logout.finish());
    second.unmount();
    const third = open();
    for (const [index, text] of [
      [1, "Beta"],
      [0, "Alpha"],
    ] as const) {
      expect(field()).toHaveAttribute("readonly");
      expect(field()).toHaveValue(text);
      await user.click(screen.getByRole("button", { name: "Retry" }));
      expect(onCreate.mock.calls.at(-1)).toEqual(onCreate.mock.calls[index]);
    }
    expect(onCreate).toHaveBeenCalledTimes(4);
    expect(field()).not.toHaveAttribute("readonly");
    third.unmount();
    beginDraftLogout(login, () => true).revoke();
  });
  const add = () => screen.getByRole("button", { name: "Add to GitHub pending review" });

  it.each(["refusal", "remounted Discard", "success"])(
    "retains suggestion identity only for the restored draft after %s",
    async (outcome) => {
      const source = answerComment("Pierwsza.");
      const second = answerComment("Druga.");
      const english = answerComment("First.");
      const secondEnglish = answerComment("Second.");
      const onTranslate = vi
        .fn()
        .mockResolvedValueOnce("First.")
        .mockResolvedValueOnce("Second.")
        .mockResolvedValue("Again.");
      let resolve!: (value: CreateCommentResponse) => void;
      let reject!: (err: Error) => void;
      const onCreate = vi.fn(
        () =>
          new Promise<CreateCommentResponse>((ok, fail) => {
            resolve = ok;
            reject = fail;
          }),
      );
      function Page({ prefill }: { prefill: { text: string } | null }) {
        const drafts = useCommentDrafts(outcome, "alice");
        return (
          <Harness
            drafts={drafts}
            postLogin={outcome}
            prefill={prefill}
            onPrefilled={() => {}}
            onCreate={onCreate}
            onTranslate={onTranslate}
          />
        );
      }
      let view = render(<Page prefill={{ text: source }} />);
      await waitFor(() => expect(field()).toHaveValue(english));
      fireEvent.change(field(), { target: { value: "  " + english + "   " } });
      await userEvent.click(add());
      view.rerender(<Page prefill={{ text: second }} />);
      await waitFor(() => expect(onTranslate).toHaveBeenCalledTimes(2));
      if (outcome === "success") {
        await act(async () => resolve(createdComment));
        expect(field()).toHaveValue(secondEnglish);
      } else {
        await act(async () =>
          reject(
            outcome === "refusal"
              ? Object.assign(new Error("Refused."), { code: "invalid_request" })
              : unknown(),
          ),
        );
        if (outcome === "remounted Discard") {
          view.unmount();
          view = render(<Page prefill={null} />);
          await userEvent.click(screen.getByRole("button", { name: "Discard" }));
        }
        expect(field()).toHaveValue(english + "\n\n" + secondEnglish);
      }
      view.rerender(<Page prefill={{ text: second }} />);
      await act(async () => {});
      expect(onTranslate).toHaveBeenCalledTimes(2);
      view.rerender(<Page prefill={{ text: source }} />);
      await act(async () => {});
      expect(onTranslate).toHaveBeenCalledTimes(outcome === "success" ? 3 : 2);
      expect(field()).toHaveValue(
        outcome === "success"
          ? secondEnglish + "\n\n" + answerComment("Again.")
          : english + "\n\n" + secondEnglish,
      );
      expect(onCreate).toHaveBeenCalledTimes(1);
    },
  );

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
