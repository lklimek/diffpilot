import { fireEvent, render, screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { SymbolText } from "./Symbols";

const target = {
  path: "src/lib.rs",
  line: 9,
  column: 3,
  label: "api::run",
  signature: "fn run()",
  documentation: "**Examples** and `safe` <img src=x>",
  in_files: true,
  href: "/review#lines?file=src/lib.rs&line=9",
};

it("looks up the exact UTF-8 column on explicit activation, preserves text and renders safe source docs", async () => {
  const lookup = vi.fn(async () => ({ precise: true, candidates: [target] }));
  render(<SymbolText text="/* Ł */ run();" tokens={undefined} side="base" line={21} lookup={lookup} />);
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
  expect(screen.getByRole("link", { name: /Open api::run/ })).toHaveAttribute("target", "_blank");
});

it("requests direct navigation during the modified click", () => {
  const lookup = vi.fn(async () => ({ precise: true, candidates: [target] }));
  render(<SymbolText text="run()" tokens={undefined} side="head" line={8} lookup={lookup} />);
  fireEvent.click(screen.getByRole("button", { name: "Inspect run" }), { metaKey: true });
  expect(lookup).toHaveBeenCalledWith("head", 8, 0, true);
});

it("shows individual ambiguous candidates and explains an unavailable lookup", async () => {
  const lookup = vi
    .fn()
    .mockResolvedValueOnce({
      precise: false,
      candidates: [
        target,
        { ...target, label: "other::run", href: "https://github.com/acme/fork/blob/sha/src/lib.rs#L20" },
      ],
    })
    .mockRejectedValueOnce(new Error("offline"));
  render(<SymbolText text="run(); next()" tokens={undefined} side="head" line={1} lookup={lookup} />);
  fireEvent.keyDown(screen.getByRole("button", { name: "Inspect run" }), { key: "Enter" });
  expect(await screen.findByRole("link", { name: /Open other::run/ })).toBeVisible();
  fireEvent.keyDown(screen.getByRole("button", { name: "Inspect next" }), { key: "Enter" });
  expect(await screen.findByText(/lookup unavailable/i)).toBeVisible();
});

it("accepts assistive activation without requiring pointer hover", async () => {
  const lookup = vi.fn(async () => ({ precise: true, candidates: [target] }));
  render(<SymbolText text="run()" tokens={undefined} side="head" line={8} lookup={lookup} />);
  fireEvent.click(screen.getByRole("button", { name: "Inspect run" }), { detail: 0 });
  expect(await screen.findByText("fn run()")).toBeVisible();
  expect(lookup).toHaveBeenCalledWith("head", 8, 0, false);
});

it("skips nested Rust comments between a callable and its arguments", () => {
  const lookup = vi.fn();
  const text = "plain /* field */ + pick /* nested /* note */ */ (); next // more";
  render(<SymbolText text={text} tokens={undefined} side="head" line={1} lookup={lookup} />);
  expect(screen.queryByRole("button", { name: "Inspect plain" })).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Inspect pick" }), { ctrlKey: true });
  expect(lookup).toHaveBeenCalledWith("head", 1, text.indexOf("pick"), true);
  expect(screen.getByRole("button", { name: "Inspect next" })).toBeVisible();
});

it.each(['"note //"', 'r##"note /*"##', "/* nested /* note // */ ok */"])(
  "retains the UTF-8 call position after %s",
  (prefix) => {
    const lookup = vi.fn();
    const text = `/* Ł */ ${prefix}; pick /* doc */ ();`;
    render(<SymbolText text={text} tokens={undefined} side="head" line={2} lookup={lookup} />);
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

it.each(['world"', 'world"#'])("keeps the call after a multiline string ending in %s", (end) => {
  const text = `${end}; run("arg");`;
  const lookup = vi.fn();
  render(<SymbolText text={text} tokens={undefined} side="head" line={2} lookup={lookup} />);
  fireEvent.click(screen.getByRole("button", { name: "Inspect run" }), { ctrlKey: true });
  expect(lookup).toHaveBeenCalledWith("head", 2, text.indexOf("run"), true);
});

it("skips a whole non-call identifier before punctuation", () => {
  const text = `${"x".repeat(4000)} += r#run::<T>();`;
  const lookup = vi.fn();
  render(<SymbolText text={text} tokens={undefined} side="head" line={1} lookup={lookup} />);
  expect(screen.getAllByRole("button").map((el) => el.textContent)).toEqual(["r#run"]);
});
