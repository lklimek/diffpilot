import { act, fireEvent, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { expect, it, vi } from "vitest";
import type { ComponentProps } from "react";
import { rustSymbolCode, rustSymbolRows } from "./rustSymbolCode";
import { SymbolText } from "./Symbols";

function SingleLine(props: Omit<ComponentProps<typeof SymbolText>, "lexical">) {
  return <SymbolText {...props} lexical={rustSymbolCode(props.text, props.line)} />;
}

const target = {
  path: "src/lib.rs",
  line: 9,
  column: 3,
  label: "api::run",
  signature: "fn run()",
  documentation: "**Examples** and `safe` <img src=x>",
  in_files: true,
  open: vi.fn(async () => {}),
};

it("keeps the next row inspectable after a line comment describing delimiters in a partial hunk", () => {
  const lines = ['// The block ends with */ and a string begins with a " character.', "pub fn target() {}"];
  const lookup = vi.fn();
  const lexical = rustSymbolRows([{ from: 20, side: "head", lines }]);
  render(
    <SymbolText
      text={lines[1]!}
      lexical={lexical.get("head:21")}
      tokens={undefined}
      side="head"
      line={21}
      lookup={lookup}
    />,
  );
  fireEvent.click(screen.getByRole("button", { name: "Inspect target" }), { ctrlKey: true });
  expect(lookup).toHaveBeenCalledWith("head", 21, 7, true);
});

it("recovers a carried block comment only once and skips the following line comment", () => {
  const text = "// old() */ run(); // docs */ hidden()";
  const mask = rustSymbolCode(text, 20);
  expect(mask).toBe(
    " ".repeat(text.indexOf("run")) + "run(); " + " ".repeat(text.length - text.indexOf("// docs")),
  );
  expect(rustSymbolCode(text, 1)).toBe(" ".repeat(text.length));
});

it("keeps a call after a multiline string opened past a carried comment terminator", () => {
  const lines = ['// note */ let value = "first', 'second"; pick();'];
  const lexical = rustSymbolRows([{ from: 20, side: "base", lines }]);
  render(
    <SymbolText
      text={lines[1]!}
      lexical={lexical.get("base:21")}
      tokens={undefined}
      side="base"
      line={21}
      lookup={vi.fn(async () => ({ precise: false, candidates: [] }))}
    />,
  );
  expect(screen.getByRole("button", { name: "Inspect pick" })).toBeVisible();
});

it("inspects a call separated from its arguments by a comment in one reading of a partial hunk", async () => {
  const lines = ['// note */ let value = "first', 'sęcond"; pick /* " note */ (); // hidden()'];
  const lexical = rustSymbolRows([{ from: 20, side: "base", lines }]);
  const lookup = vi.fn(async () => ({ precise: true, candidates: [target] }));
  render(
    <SymbolText
      text={lines[1]!}
      lexical={lexical.get("base:21")}
      tokens={undefined}
      side="base"
      line={21}
      lookup={lookup}
    />,
  );
  expect(screen.queryByRole("button", { name: "Inspect hidden" })).toBeNull();
  const pick = screen.getByRole("button", { name: "Inspect pick" });
  fireEvent.mouseEnter(pick);
  expect(await screen.findByText("fn run()")).toBeVisible();
  expect(lookup).toHaveBeenLastCalledWith("base", 21, 10, false);
  fireEvent.click(pick, { ctrlKey: true });
  expect(lookup).toHaveBeenLastCalledWith("base", 21, 10, true);
});

it("examines an ambiguous line comment at most once per interpretation", () => {
  const text = "// docs */ // note */ // text */ // end */";
  const exec = RegExp.prototype.exec;
  let scanned = 0;
  const spy = vi.spyOn(RegExp.prototype, "exec").mockImplementation(function (this: RegExp, input: string) {
    const match = exec.call(this, input);
    if (match?.[0].startsWith("//")) scanned += match[0].length;
    return match;
  });
  try {
    rustSymbolCode(text, 20);
  } finally {
    spy.mockRestore();
  }
  expect(scanned).toBeLessThanOrEqual(2 * text.length);
});

it("keeps the 4096-character line limit and resumes on the next eligible row", () => {
  const line = "pick()".padStart(4096);
  const masks = rustSymbolRows([{ from: 20, side: "base", lines: [line, " " + line, "next()"] }]);
  expect([...masks.values()]).toEqual([line, "", "next()"]);
});

it("keeps whitespace inspection linear across a partial range of comments", () => {
  const lines = [...Array<string>(64).fill("// notes"), 'tail"#; run();'];
  const trim = String.prototype.trim;
  let inspected = 0;
  const spy = vi.spyOn(String.prototype, "trim").mockImplementation(function (this: string) {
    inspected += this.length;
    return trim.call(this);
  });
  let mask;
  try {
    mask = rustSymbolRows([{ from: 2, side: "head", lines }]).get("head:66");
  } finally {
    spy.mockRestore();
  }
  expect(mask).toBe("~~~~~~; run();");
  expect(inspected).toBeLessThanOrEqual(lines.join("\n").length * 2);
});

it("looks up the exact UTF-8 column on explicit activation, preserves text and renders safe source docs", async () => {
  const lookup = vi.fn(async () => ({ precise: true, candidates: [target] }));
  render(<SingleLine text="/* Ł */ run();" tokens={undefined} side="base" line={21} lookup={lookup} />);
  expect(lookup).not.toHaveBeenCalled();
  const word = screen.getByRole("button", { name: "Inspect run" });
  expect(word.tabIndex).toBe(-1);
  fireEvent.focus(word);
  expect(lookup).not.toHaveBeenCalled();
  fireEvent.keyDown(word, { key: "Enter" });
  expect(await screen.findByText("fn run()")).toBeVisible();
  expect(lookup).toHaveBeenCalledWith("base", 21, 9, false);
  expect(screen.getByText("Examples").tagName).toBe("STRONG");
  const dialog = screen.getByRole("dialog", { name: "Rust definition" });
  expect(dialog).toHaveTextContent("Examples and safe <img src=x>");
  expect(dialog.querySelector("img")).toBeNull();
  expect(screen.getByRole("link", { name: /Open api::run/ })).not.toHaveAttribute("href");
});

it("requests direct navigation during the modified click", () => {
  const lookup = vi.fn(async () => ({ precise: true, candidates: [target] }));
  render(<SingleLine text="run()" tokens={undefined} side="head" line={8} lookup={lookup} />);
  fireEvent.click(screen.getByRole("button", { name: "Inspect run" }), { metaKey: true });
  expect(lookup).toHaveBeenCalledWith("head", 8, 0, true);
});

it("shows individual ambiguous candidates and explains an unavailable lookup", async () => {
  const lookup = vi
    .fn()
    .mockResolvedValueOnce({
      precise: false,
      candidates: [target, { ...target, label: "other::run", line: 20 }],
    })
    .mockRejectedValueOnce(new Error("offline"));
  render(<SingleLine text="run(); next()" tokens={undefined} side="head" line={1} lookup={lookup} />);
  fireEvent.keyDown(screen.getByRole("button", { name: "Inspect run" }), { key: "Enter" });
  expect(await screen.findByRole("link", { name: /Open other::run/ })).toBeVisible();
  fireEvent.keyDown(screen.getByRole("button", { name: "Inspect next" }), { key: "Enter" });
  expect(await screen.findByText(/lookup unavailable/i)).toBeVisible();
});

it.each(["{Enter}", "[Space]"])("returns focus and retries with %s after a failed open", async (retry) => {
  const user = userEvent.setup();
  const open = vi.fn().mockRejectedValue(Error("offline"));
  const lookup = vi.fn(async () => ({ precise: true, candidates: [{ ...target, open }] }));
  render(<SingleLine text="run()" tokens={undefined} side="head" line={1} lookup={lookup} />);
  const word = screen.getByRole("button", { name: "Inspect run" });
  word.focus();
  await user.keyboard("{Enter}{Enter}");
  expect(screen.getByRole("link")).toHaveFocus();
  await user.keyboard("{Enter}");
  expect(await screen.findByText("Source lookup unavailable.")).toBeVisible();
  expect(word).toHaveFocus();
  await user.keyboard(retry);
  expect(lookup).toHaveBeenCalledTimes(2);
  expect(screen.getByRole("link")).toBeVisible();
  expect(open).toHaveBeenCalledOnce();
});

it("keeps the second candidate focused when the first open fails late", async () => {
  const user = userEvent.setup();
  let fail!: (reason: Error) => void;
  const first = new Promise<void>((_, reject) => {
    fail = reject;
  });
  const second = vi.fn(async () => {});
  const lookup = async () => ({
    precise: false,
    candidates: [
      { ...target, open: () => first },
      { ...target, label: "other::run", line: 20, open: second },
    ],
  });
  render(<SingleLine text="run()" tokens={undefined} side="head" line={1} lookup={lookup} />);
  screen.getByRole("button", { name: "Inspect run" }).focus();
  await user.keyboard("{Enter}{Enter}{Enter}{Tab}{Enter}");
  const link = screen.getByRole("link", { name: /Open other::run/ });
  expect(second).toHaveBeenCalledOnce();
  expect(link).toHaveFocus();
  await act(async () => fail(Error("offline")));
  expect(link).toHaveFocus();
  expect(screen.queryByText("Source lookup unavailable.")).toBeNull();
});

it.each([false, true])(
  "reports an open failure only for the current result (changed: %s)",
  async (changed) => {
    let fail!: (reason: Error) => void;
    const opening = new Promise<void>((_, reject) => {
      fail = reject;
    });
    const lookup = vi
      .fn()
      .mockResolvedValueOnce({ precise: true, candidates: [{ ...target, open: () => opening }] })
      .mockResolvedValueOnce({ precise: true, candidates: [{ ...target, label: "api::next" }] });
    render(<SingleLine text="run(); next()" tokens={undefined} side="head" line={1} lookup={lookup} />);
    fireEvent.click(screen.getByRole("button", { name: "Inspect run" }));
    const link = await screen.findByRole("link", { name: /Open api::run/ });
    link.focus();
    fireEvent.click(link);
    const next = screen.getByRole("button", { name: "Inspect next" });
    next.focus();
    if (changed) {
      fireEvent.click(next);
      await screen.findByRole("link", { name: /Open api::next/ });
    }
    await act(async () => fail(Error("offline")));
    expect(next).toHaveFocus();
    if (changed) expect(screen.getByRole("link", { name: /Open api::next/ })).toBeVisible();
    else expect(screen.getByText("Source lookup unavailable.")).toBeVisible();
  },
);

it("accepts assistive activation without requiring pointer hover", async () => {
  const lookup = vi.fn(async () => ({ precise: true, candidates: [target] }));
  render(<SingleLine text="run()" tokens={undefined} side="head" line={8} lookup={lookup} />);
  fireEvent.click(screen.getByRole("button", { name: "Inspect run" }), { detail: 0 });
  expect(await screen.findByText("fn run()")).toBeVisible();
  expect(lookup).toHaveBeenCalledWith("head", 8, 0, false);
});

it("skips nested Rust comments between a callable and its arguments", () => {
  const lookup = vi.fn();
  const text = "plain /* field */ + pick /* nested /* note */ */ (); next // more";
  render(<SingleLine text={text} tokens={undefined} side="head" line={1} lookup={lookup} />);
  expect(screen.queryByRole("button", { name: "Inspect plain" })).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Inspect pick" }), { ctrlKey: true });
  expect(lookup).toHaveBeenCalledWith("head", 1, text.indexOf("pick"), true);
  expect(screen.getByRole("button", { name: "Inspect next" })).toBeVisible();
});

it.each(['end"#', " // */", '"note //"', 'r##"note /*"##', "/* nested /* note // */ ok */"])(
  "retains the UTF-8 call position after %s",
  (prefix) => {
    const lookup = vi.fn();
    const text = `/* Ł */ ${prefix}; pick /* doc */ ();`;
    render(<SingleLine text={text} tokens={undefined} side="head" line={2} lookup={lookup} />);
    expect(screen.queryByRole("button", { name: "Inspect note" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Inspect pick" }), { ctrlKey: true });
    expect(lookup).toHaveBeenCalledWith(
      "head",
      2,
      new TextEncoder().encode(text.split("pick")[0]).length,
      true,
    );
  },
);

it.each([
  ['r##"', '"##'],
  ['"', '"'],
  ["/* outer /* nested", "*/ // */"],
])("resumes code after %s across a contiguous revision", (open, close) => {
  const text = `ignored() ${close}; pick();`;
  render(
    <SymbolText
      text={text}
      lexical={rustSymbolRows([{ side: "base", from: 1, lines: [open, text] }]).get("base:2")}
      tokens={undefined}
      side="base"
      line={2}
      lookup={vi.fn(async () => ({ precise: false, candidates: [] }))}
    />,
  );
  expect(screen.queryByRole("button", { name: "Inspect ignored" })).toBeNull();
  expect(screen.getByRole("button", { name: "Inspect pick" })).toBeVisible();
});

it("keeps a possible call whose arguments begin on the next line of a partial hunk", () => {
  const lookup = vi.fn(async () => ({ precise: false, candidates: [] }));
  render(
    <SingleLine
      text={'tail"#; split /* next line */'}
      tokens={undefined}
      side="head"
      line={42}
      lookup={lookup}
    />,
  );
  expect(screen.getByRole("button", { name: "Inspect split" })).toBeVisible();
});

it.each(['world"', 'world"#'])("keeps the call after a multiline string ending in %s", (end) => {
  const text = `${end}; run("arg");`;
  const lookup = vi.fn();
  render(<SingleLine text={text} tokens={undefined} side="head" line={2} lookup={lookup} />);
  fireEvent.click(screen.getByRole("button", { name: "Inspect run" }), { ctrlKey: true });
  expect(lookup).toHaveBeenCalledWith("head", 2, text.indexOf("run"), true);
});

it("skips a whole non-call identifier before punctuation", () => {
  const text = `${"x".repeat(4000)} += r#run::<T>();`;
  const lookup = vi.fn();
  render(<SingleLine text={text} tokens={undefined} side="head" line={1} lookup={lookup} />);
  expect(screen.getAllByRole("button").map((el) => el.textContent)).toEqual(["r#run"]);
});

it.each([
  [1, "parse::  <u8>()"],
  [1, "parse:: /* type */ <u8>()"],
  [1, "parse:: // generic arguments on next line"],
  [42, 'tail"#; parse:: /* nested /* type */ */ <u8>()'],
  [42, 'tail"#; parse::'],
])("activates a generic call on line %i of %s", (line, text) => {
  const lookup = vi.fn(async () => ({ precise: false, candidates: [] }));
  render(<SingleLine text={text} tokens={undefined} side="head" line={line} lookup={lookup} />);
  fireEvent.keyDown(screen.getByRole("button", { name: "Inspect parse" }), { key: "Enter" });
  expect(lookup).toHaveBeenCalledWith("head", line, text.indexOf("parse"), false);
});

it.each([
  ["// generic arguments", "::<u8>();"],
  ['// quoted "argument"', "::<u8>();"],
  ["/* generic arguments", "*/ ::<u8>();"],
  ["/* outer /* nested */", "*/ ::<u8>();"],
])("activates a partial-hunk call before %s and a next-line turbofish", (comment, next) => {
  const lookup = vi.fn(async () => ({ precise: false, candidates: [] }));
  const text = `tail"#; parse ${comment}`;
  const rows = rustSymbolRows([{ side: "head", from: 42, lines: [text, next] }]);
  render(
    <>
      {[text, next].map((line, i) => (
        <SymbolText
          key={i}
          text={line}
          lexical={rows.get(`head:${42 + i}`)}
          tokens={undefined}
          side="head"
          line={42 + i}
          lookup={lookup}
        />
      ))}
    </>,
  );
  const word = screen.getByRole("button", { name: "Inspect parse" });
  fireEvent.keyDown(word, { key: "Enter" });
  fireEvent.click(word, { ctrlKey: true });
  expect(lookup.mock.calls).toEqual([
    ["head", 42, text.indexOf("parse"), false],
    ["head", 42, text.indexOf("parse"), true],
  ]);
});
