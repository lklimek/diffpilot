import { fireEvent, render, screen, waitFor } from "@testing-library/react";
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

it("looks up the exact UTF-8 column on focus, preserves text and renders safe source docs", async () => {
  const lookup = vi.fn(async () => ({ precise: true, candidates: [target] }));
  const { container } = render(
    <SymbolText text="/* Ł */ run();" tokens={undefined} side="base" line={21} lookup={lookup} />,
  );
  expect(lookup).not.toHaveBeenCalled();
  fireEvent.focus(screen.getByRole("button", { name: "Inspect run" }));
  expect(await screen.findByText("fn run()")).toBeVisible();
  expect(lookup).toHaveBeenCalledWith("base", 21, 9);
  expect(screen.getByText("Examples").tagName).toBe("STRONG");
  expect(container.querySelector("img")).toBeNull();
  expect(screen.getByRole("link", { name: /Open api::run/ })).toHaveAttribute("target", "_blank");
});

it("resolves a cold modified click in a fresh tab and never navigates the review", async () => {
  const tab = { opener: {}, location: { replace: vi.fn() }, close: vi.fn() };
  const open = vi.spyOn(window, "open").mockImplementation(() => tab as unknown as Window);
  try {
    const lookup = vi.fn(async () => ({ precise: true, candidates: [target] }));
    render(<SymbolText text="run()" tokens={undefined} side="head" line={8} lookup={lookup} />);
    fireEvent.click(screen.getByRole("button", { name: "Inspect run" }), { metaKey: true });
    await waitFor(() => expect(tab.location.replace).toHaveBeenCalledWith(target.href));
    expect(tab.opener).toBeNull();
  } finally {
    open.mockRestore();
  }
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
  fireEvent.focus(screen.getByRole("button", { name: "Inspect run" }));
  expect(await screen.findByRole("link", { name: /Open other::run/ })).toBeVisible();
  fireEvent.focus(screen.getByRole("button", { name: "Inspect next" }));
  expect(await screen.findByText(/lookup unavailable/i)).toBeVisible();
});
