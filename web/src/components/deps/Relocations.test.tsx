import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { expect, it } from "vitest";
import type { RelocationRecommendation, Tour } from "../../api/generated/types";
import { seedFor } from "../../mocks/fixtures";
import { RelocationMarker, relocationKey } from "./Relocations";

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

it("names the external repository and links its own pinned revision", async () => {
  const {
    analysis: { pr },
  } = seedFor("default", "tour") as Tour;
  const revision = "a".repeat(40);
  const move: RelocationRecommendation = {
    source: { file: "src/rpc/client.rs", side: "head", line: 99 },
    destination: {
      evidence: null,
      proposed: null,
      external: {
        repo: { owner: "AcMe", name: "Node-SDK" },
        revision: revision.toUpperCase(),
        file: "src/Policy.rs",
        line: 2,
      },
    },
    responsibility: "Retry policy",
    reason: "The SDK owns retry policy for every consumer.",
    review_threads: [],
  };
  render(<RelocationMarker pr={pr} move={move} />);
  await userEvent.click(screen.getByRole("button", { name: /LLM relocation recommendation/ }));
  const popover = await screen.findByRole("dialog", { name: /Retry policy/ });
  expect(popover).toHaveTextContent("Destination AcMe/Node-SDK");
  expect(within(popover).getByRole("link", { name: "src/Policy.rs:2" })).toHaveAttribute(
    "href",
    `https://github.com/AcMe/Node-SDK/blob/${revision}/src/Policy.rs#L2`,
  );
});

it("keeps moves to distinct repositories, revisions, and proposed components separate", () => {
  const external = {
    repo: { owner: "acme", name: "node-sdk" },
    revision: "8".repeat(40),
    file: "src/policy.rs",
    line: 2,
  };
  const move: RelocationRecommendation = {
    source: { file: "src/rpc/client.rs", side: "head", line: 99 },
    destination: { evidence: null, proposed: null, external },
    responsibility: "Retry policy",
    reason: "The SDK owns retry policy for every consumer.",
    review_threads: [],
  };
  const targets = [
    move.destination,
    { ...move.destination, external: { ...external, repo: { owner: "acme", name: "rpc" } } },
    { ...move.destination, external: { ...external, revision: "9".repeat(40) } },
    { ...move.destination, proposed: "Transport policy" },
  ];
  expect(new Set(targets.map((destination) => relocationKey({ ...move, destination }))).size).toBe(4);
});
