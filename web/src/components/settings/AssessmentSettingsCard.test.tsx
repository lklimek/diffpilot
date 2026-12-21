import { render, screen } from "@testing-library/react";
import { expect, it } from "vitest";
import { AssessmentSettingsCard } from "./AssessmentSettingsCard";
import { dateTimeText } from "../format/time";
import { AssessmentControls } from "../comments/AssessmentControls";

const settings = {
  revision: "initial",
  config: { primary_method: "prompt_v4" as const, ab_prs: [], ab_until: null },
  quota: { remaining: 79, resets_at: "2026-11-19T00:00:00Z" },
};

it("shows prompt_v4 and daily quota without method selection or A/B controls", () => {
  render(<AssessmentSettingsCard settings={settings} />);
  expect(screen.getByText(/New comment assessments always use prompt_v4/)).toBeVisible();
  expect(
    screen.getByText(`79 of 80 daily passes remaining · resets at ${dateTimeText(settings.quota.resets_at)}`),
  ).toBeVisible();
  expect(screen.queryByLabelText("Primary assessment method")).toBeNull();
  expect(screen.queryByLabelText("Optional A/B deadline (UTC)")).toBeNull();
  expect(screen.queryByRole("button", { name: "Save assessment settings" })).toBeNull();
  expect(screen.queryByText(/claudius_host/)).toBeNull();
  expect(screen.queryByText(/roughly 2×/)).toBeNull();
});

it("does not expose claudius_host or A/B controls even when passed a legacy settings payload", () => {
  render(
    <AssessmentSettingsCard
      settings={{
        ...settings,
        config: {
          primary_method: "claudius_host",
          ab_prs: ["acme/node-client#482"],
          ab_until: "2099-01-01T00:00:00Z",
        },
      }}
    />,
  );
  expect(screen.getByText(/New comment assessments always use prompt_v4/)).toBeVisible();
  expect(screen.queryByText(/claudius_host/)).toBeNull();
  expect(screen.queryByText(/acme\/node-client#482/)).toBeNull();
  expect(screen.queryByRole("combobox")).toBeNull();
});

it("shows prompt_v4 and quota on the PR comments controls without an A/B toggle", () => {
  render(<AssessmentControls settings={settings} />);
  expect(screen.getByText("Comment assessment uses prompt_v4.")).toBeVisible();
  expect(
    screen.getByText(`79 of 80 daily passes remaining · resets at ${dateTimeText(settings.quota.resets_at)}`),
  ).toBeVisible();
  expect(screen.queryByRole("checkbox")).toBeNull();
  expect(screen.queryByText(/claudius_host/)).toBeNull();
  expect(screen.queryByText(/A\/B/)).toBeNull();
});
