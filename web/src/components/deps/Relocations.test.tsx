import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { expect, it } from "vitest";
import type { RelocationRecommendation, Tour } from "../../api/generated/types";
import { seedFor } from "../../mocks/fixtures";
import { RelocationMarker } from "./Relocations";

it("opens the recommendation and its reviewed source and proposed parent for a marker", async () => {
  const {
    analysis: { pr },
  } = seedFor("default", "tour") as Tour;
  const move: RelocationRecommendation = {
    source: { file: "src/rpc/client.rs", side: "head", line: 99 },
    destination: {
      evidence: { file: "src/rpc/transport.rs", side: "head", line: 40 },
      proposed: "Retry policy module",
      external: null,
    },
    responsibility: "Retry policy",
    reason: "The transport decides which operation can be safely retried.",
    review_threads: ["thread-1"],
  };
  render(<RelocationMarker pr={pr} move={move} />);
  await userEvent.click(screen.getByRole("button", { name: /LLM relocation recommendation/ }));
  const popover = await screen.findByRole("dialog", { name: /Retry policy/ });
  expect(popover).toHaveTextContent("Proposed Retry policy module");
  expect(within(popover).getByRole("link", { name: "src/rpc/client.rs:99" })).toHaveAttribute(
    "href",
    expect.stringContaining(`/blob/${pr.head_sha}/`),
  );
  expect(within(popover).getByRole("link", { name: "src/rpc/transport.rs:40" })).toHaveAttribute(
    "href",
    expect.stringContaining(`/blob/${pr.head_sha}/`),
  );
});
