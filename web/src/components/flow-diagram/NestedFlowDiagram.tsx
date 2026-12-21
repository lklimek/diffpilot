import { useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { FlowGraph, GraphEdge, GraphNode, StepId } from "../../api/generated/types";
import { Tooltip } from "../tooltip/Tooltip";
import type { FlowDiagramProps } from "./FlowDiagram";
import { KIND } from "./kinds";

interface DiagramStep {
  node: GraphNode;
  parent?: DiagramStep;
  children: DiagramStep[];
  next?: DiagramStep;
  forward: Transition[];
  entry: Transition[];
  links: Transition[];
}

interface Transition {
  edge: GraphEdge;
  target: DiagramStep;
  source: DiagramStep;
  index: number;
}

function buildDiagram(graph: FlowGraph) {
  const roots: DiagramStep[] = [];
  const byId = new Map<StepId, DiagramStep>();
  for (const node of [...graph.nodes].sort((a, b) => a.number - b.number)) {
    const parent = node.parent_step_id ? byId.get(node.parent_step_id) : undefined;
    const step: DiagramStep = { node, parent, children: [], forward: [], entry: [], links: [] };
    const siblings = parent?.children ?? roots;
    const previous = siblings.at(-1);
    if (previous) previous.next = step;
    siblings.push(step);
    byId.set(node.step_id, step);
  }

  graph.edges.forEach((edge, index) => {
    const source = byId.get(edge.from);
    const target = byId.get(edge.to);
    if (!source || !target) return;
    const transition = { edge, source, target, index };
    if (target === source.children[0]) {
      source.entry.push(transition);
      return;
    }
    // A subpath can finish at the next step of an enclosing lane. Keep that
    // continuation visible when the subpath is collapsed.
    for (let laneStep: DiagramStep | undefined = source; laneStep; laneStep = laneStep.parent) {
      if (laneStep.next === target) {
        laneStep.forward.push(transition);
        if (laneStep !== source) source.links.push(transition);
        return;
      }
    }
    source.links.push(transition);
  });

  return { roots, byId };
}

function withAncestors(expanded: Set<StepId>, step?: DiagramStep) {
  const next = new Set(expanded);
  for (let parent = step?.parent; parent; parent = parent.parent) next.add(parent.node.step_id);
  return next;
}

const CHIP =
  "block max-w-full cursor-pointer truncate rounded border border-border bg-surface px-1.5 py-0.5 text-left text-[11px] text-muted hover:border-accent hover:text-text";

function TransitionLabel({
  transition,
  endpoint,
  onSelect,
}: {
  transition: Transition;
  endpoint?: "source" | "target";
  onSelect: (id: StepId) => void;
}) {
  const { edge, source, target } = transition;
  const from = source.node.number;
  const to = target.node.number;
  const description = `Step ${from} to step ${to}${edge.label ? `: ${edge.label}` : ""}`;
  if (!endpoint && !edge.label) return <span className="sr-only">{description}</span>;
  const step = endpoint === "source" ? `From step ${from}` : `→ Step ${to}`;
  return (
    <Tooltip tip={<span className="break-words">{description}</span>} className="block min-w-0" scrollable>
      <button type="button" className={CHIP} onClick={() => onSelect(edge.to)}>
        {endpoint && (
          <span>
            {step}
            {edge.label ? " · " : ""}
          </span>
        )}
        {edge.label}
      </button>
    </Tooltip>
  );
}

/** A vertical lane per responsibility. Only expanded child lanes take up horizontal space. */
export function NestedFlowDiagram({
  graph,
  title,
  currentStepId,
  onSelectStep,
  decisions = {},
  locations = {},
}: FlowDiagramProps) {
  const id = useId();
  const scroller = useRef<HTMLDivElement>(null);
  const cards = useRef(new Map<StepId, HTMLButtonElement>());
  const revealBranch = useRef<StepId | undefined>(undefined);
  const { roots, byId } = useMemo(() => buildDiagram(graph), [graph]);
  const selected = currentStepId ? byId.get(currentStepId) : undefined;
  const [disclosure, setDisclosure] = useState(() => ({
    currentStepId,
    expanded: withAncestors(new Set(), selected),
  }));
  if (disclosure.currentStepId !== currentStepId) {
    setDisclosure({ currentStepId, expanded: withAncestors(disclosure.expanded, selected) });
  }
  const { expanded } = disclosure;

  function toggle(step: DiagramStep, open: boolean) {
    const next = new Set(expanded);
    if (open) {
      next.delete(step.node.step_id);
    } else {
      next.add(step.node.step_id);
      revealBranch.current = step.children[0]?.node.step_id;
    }
    setDisclosure({ currentStepId, expanded: next });
  }

  useLayoutEffect(() => {
    const targetId = revealBranch.current;
    revealBranch.current = undefined;
    const view = scroller.current;
    const card = targetId ? cards.current.get(targetId) : undefined;
    if (!view || !card) return;
    const target = card.getBoundingClientRect();
    const right = view.getBoundingClientRect().right;
    if (target.right > right) view.scrollLeft += target.right - right + 8;
  }, [expanded]);

  useLayoutEffect(() => {
    const view = scroller.current;
    const card = currentStepId ? cards.current.get(currentStepId) : undefined;
    if (!view || !card) return;
    const target = card.getBoundingClientRect();
    const horizontal = view.getBoundingClientRect();
    if (target.left < horizontal.left) view.scrollLeft += target.left - horizontal.left - 4;
    else if (target.right > horizontal.right) view.scrollLeft += target.right - horizontal.right + 4;
    const pane = view.closest<HTMLElement>("[data-diagram-body]");
    if (!pane) return;
    const vertical = pane.getBoundingClientRect();
    if (target.top < vertical.top) pane.scrollTop += target.top - vertical.top - 4;
    else if (target.bottom > vertical.bottom) pane.scrollTop += target.bottom - vertical.bottom + 4;
  }, [currentStepId]);

  function lane(steps: DiagramStep[], name: string) {
    return (
      <ol role="list" aria-label={name} className="m-0 list-none p-0">
        {steps.map((step) => {
          const { node, children, forward, links, entry } = step;
          const kind = KIND[node.kind];
          const open = expanded.has(node.step_id);
          const branchId = `${id}-${node.step_id}`;
          const location = locations[node.step_id];
          const decision = decisions[node.step_id];
          return (
            <li key={node.step_id} className="grid grid-cols-[min(16rem,75vw)_max-content] items-start">
              <div className="flex min-w-0 flex-col self-stretch">
                <div
                  className={`flex items-center rounded-md border ${kind.card} ${currentStepId === node.step_id ? "ring-2 ring-accent" : ""}`}
                >
                  <Tooltip
                    className="block min-w-0 flex-1"
                    scrollable
                    tip={
                      <>
                        <span className="block break-words font-semibold">{node.label}</span>
                        {location && <code className="block break-all">{location}</code>}
                        {decision && <span className="block break-words">{decision}</span>}
                      </>
                    }
                  >
                    <button
                      ref={(button) => {
                        if (button) cards.current.set(node.step_id, button);
                        else cards.current.delete(node.step_id);
                      }}
                      type="button"
                      data-step={node.step_id}
                      aria-label={`Step ${node.number}, ${kind.word}: ${node.label}`}
                      aria-current={currentStepId === node.step_id ? "step" : undefined}
                      onClick={() => onSelectStep(node.step_id)}
                      className="flex min-h-11 w-full min-w-0 cursor-pointer items-center gap-2 rounded-md p-2 text-left text-[12px] leading-snug text-text hover:text-accent"
                    >
                      <span aria-hidden className="shrink-0 rounded bg-surface px-1 font-mono font-semibold">
                        {kind.glyph} {node.number}
                      </span>
                      <span className="line-clamp-3 min-w-0 break-words font-semibold">{node.label}</span>
                    </button>
                  </Tooltip>
                  {children.length > 0 && (
                    <Tooltip
                      className="mr-1.5 shrink-0"
                      tip={
                        open ? "Hides this step’s details." : "Shows this step’s details in the next column."
                      }
                    >
                      <button
                        type="button"
                        aria-expanded={open}
                        aria-controls={branchId}
                        aria-label={`${open ? "Collapse" : "Expand"} substeps of step ${node.number}`}
                        className="h-7 w-7 cursor-pointer rounded border border-border bg-surface text-accent hover:border-accent"
                        onClick={() => toggle(step, open)}
                      >
                        {open ? "−" : "+"}
                      </button>
                    </Tooltip>
                  )}
                </div>
                {links.length > 0 && (
                  <div className="grid gap-1 py-1 pl-6">
                    {links.map((transition) => (
                      <TransitionLabel
                        key={transition.index}
                        transition={transition}
                        onSelect={onSelectStep}
                        endpoint="target"
                      />
                    ))}
                  </div>
                )}
                {forward.length > 0 ? (
                  <div className="relative ml-5 grid min-h-8 flex-1 content-end gap-1 border-l border-muted/60 py-1.5 pl-2.5 after:absolute after:bottom-0.5 after:-left-[4px] after:size-[7px] after:rotate-45 after:border-r after:border-b after:border-muted/60">
                    {forward.map((transition) => (
                      <TransitionLabel
                        key={transition.index}
                        transition={transition}
                        endpoint={transition.source === step ? undefined : "source"}
                        onSelect={onSelectStep}
                      />
                    ))}
                  </div>
                ) : (
                  step.next && <div className="h-3" />
                )}
              </div>
              {children.length > 0 && (
                <div
                  id={branchId}
                  hidden={!open}
                  className={`relative ml-7 rounded-lg border border-border bg-surface-2 p-2 before:absolute before:top-5 before:-left-7 before:w-7 before:border-t before:border-dashed before:border-muted/60 ${forward.length > 0 ? "mb-8" : "mb-2"}`}
                >
                  {open && (
                    <>
                      <p className="m-0 mb-1 text-[11px] font-semibold text-muted">
                        Substeps of step {node.number}
                      </p>
                      {entry.length > 0 && (
                        <div className="mb-1 grid max-w-60 gap-1">
                          {entry.map((transition) => (
                            <TransitionLabel
                              key={transition.index}
                              transition={transition}
                              onSelect={onSelectStep}
                            />
                          ))}
                        </div>
                      )}
                      {lane(children, `Substeps of step ${node.number}`)}
                    </>
                  )}
                </div>
              )}
            </li>
          );
        })}
      </ol>
    );
  }

  return (
    <div role="group" aria-label={`Flow diagram: ${title}, ${byId.size} steps`}>
      <p className="m-0 mb-1.5 text-[11px] text-muted">
        {Object.values(KIND)
          .map(({ glyph, word }) => `${glyph} ${word}`)
          .join(" · ")}
        . Step kinds are LLM analysis.
      </p>
      <div ref={scroller} className="overflow-x-auto p-1">
        <div className="w-max">
          <p className="m-0 mb-1.5 text-[11px] font-semibold text-muted">Main flow</p>
          {lane(roots, "Main flow")}
        </div>
      </div>
    </div>
  );
}
