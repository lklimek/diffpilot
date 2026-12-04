import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { AskLauncher } from "./AskLauncher";

describe("AskLauncher (proposal AC1)", () => {
  it("opens the chat; its name carries the new answers and an answer being written", async () => {
    const onOpen = vi.fn();
    render(<AskLauncher unread={2} busy onOpen={onOpen} />);
    const button = screen.getByRole("button", { name: /^Ask 2 new answers: open your private chat/ });
    expect(button).toHaveAccessibleName(/an answer is being written/);
    await userEvent.setup().click(button);
    expect(onOpen).toHaveBeenCalled();
  });

  it("shows queued questions until they start and keeps the unread count", () => {
    const onOpen = vi.fn();
    const { rerender } = render(<AskLauncher unread={2} busy={false} queued onOpen={onOpen} />);
    const button = screen.getByRole("button", { name: /^Ask 2 new answers/ });
    expect(button).toHaveAccessibleName(/question queued/i);
    expect(button).toHaveTextContent("⌛");
    rerender(<AskLauncher unread={2} busy queued onOpen={onOpen} />);
    expect(button).toHaveAccessibleName(/an answer is being written/);
    expect(button).not.toHaveTextContent("⌛");
    rerender(<AskLauncher unread={2} busy={false} onOpen={onOpen} />);
    expect(button).not.toHaveAccessibleName(/question queued|being written/i);
  });

  it("without news it is just Ask", () => {
    render(<AskLauncher unread={0} busy={false} onOpen={() => {}} />);
    expect(screen.getByRole("button", { name: /^Ask: open your private chat about this PR$/ })).toBeVisible();
  });
});
