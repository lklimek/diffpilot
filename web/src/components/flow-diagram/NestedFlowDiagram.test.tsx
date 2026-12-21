import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { expect, it, vi } from "vitest";
import type { FlowGraph } from "../../api/generated/types";
import { FlowDiagram } from "./FlowDiagram";

const caption = "Continue only after the derived changes have been written to the preview store";
const graph: FlowGraph = {
  nodes: [
    { step_id: "a", number: 1, kind: "changed", label: "Prepare preview" },
    { step_id: "b", number: 2, kind: "added", label: "Collect changes", parent_step_id: "a" },
    { step_id: "c", number: 3, kind: "added", label: "Filter files", parent_step_id: "b" },
    { step_id: "d", number: 4, kind: "changed", label: "Publish preview" },
  ],
  edges: [
    { from: "a", to: "b", label: "Read changed paths" },
    { from: "b", to: "c", label: null },
    { from: "c", to: "d", label: caption },
    { from: "c", to: "b", label: "Retry if the index changed" },
  ],
};

const step = (name: string) => screen.getByRole("button", { name: new RegExp(name, "i") });
const toggle = (action: string, number: number) =>
  screen.getByRole("button", { name: new RegExp(`^${action} substeps of step ${number}$`, "i") });

it("discloses each nested lane and retains the selection and transition targets", async () => {
  const user = userEvent.setup();
  const onSelectStep = vi.fn();
  render(
    <FlowDiagram
      graph={graph}
      title="Preview"
      currentStepId={null}
      onSelectStep={onSelectStep}
      locations={{ c: "src/preview/filter.ts:47–58" }}
    />,
  );
  expect(screen.queryByRole("list", { name: "Substeps of step 1" })).toBeNull();
  expect(screen.getByText(caption)).toBeVisible();
  await user.click(toggle("Expand", 1));
  const firstLane = screen.getByRole("list", { name: "Substeps of step 1" });
  expect(within(firstLane).getByRole("button", { name: /Collect changes/ })).toBeVisible();
  expect(screen.queryByRole("list", { name: "Substeps of step 2" })).toBeNull();
  toggle("Expand", 2).focus();
  await user.keyboard("{Enter}");
  const detail = screen.getByRole("list", { name: "Substeps of step 2" });
  expect(firstLane).toContainElement(detail);
  expect(step("From step 3")).toHaveTextContent(caption);
  expect(step("→ Step 4")).toHaveTextContent(caption);
  const filter = step("Filter files");
  await user.hover(filter);
  expect(screen.getByRole("tooltip", { name: /src\/preview\/filter\.ts:47–58/ })).toBeVisible();
  await user.unhover(filter);
  await user.click(filter);
  expect(onSelectStep).toHaveBeenLastCalledWith("c");
  await user.click(step("Retry if the index changed"));
  expect(onSelectStep).toHaveBeenLastCalledWith("b");
  await user.click(toggle("Collapse", 1));
  expect(detail).not.toBeInTheDocument();
  await user.click(toggle("Expand", 1));
  expect(step("Filter files")).toBeVisible();
});

it("reveals the ancestor lanes when a step is selected from outside the diagram", () => {
  const props = { graph, title: "Preview", onSelectStep: vi.fn() };
  const view = render(<FlowDiagram {...props} currentStepId="a" />);
  view.rerender(<FlowDiagram {...props} currentStepId="c" />);
  expect(step("Filter files")).toHaveAttribute("aria-current", "step");
  expect(toggle("Collapse", 1)).toHaveAttribute("aria-expanded", "true");
  expect(toggle("Collapse", 2)).toHaveAttribute("aria-expanded", "true");
});

it("identifies which step exits a collapsed subpath even when its edge has no label", async () => {
  const user = userEvent.setup();
  const edges = graph.edges.map((edge) => (edge.to === "d" ? { ...edge, label: null } : edge));
  render(
    <FlowDiagram graph={{ ...graph, edges }} title="Preview" currentStepId={null} onSelectStep={vi.fn()} />,
  );
  expect(step("From step 3")).toBeVisible();
  await user.click(toggle("Expand", 1));
  await user.click(toggle("Expand", 2));
  expect(step("From step 3")).toBeVisible();
  expect(step("→ Step 4")).toBeVisible();
});
