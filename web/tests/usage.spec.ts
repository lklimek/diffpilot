import { expect, test } from "./fixtures";
import { ANALYSIS_ID } from "./support";
import { analyze, expectAccessible, startAnalysis } from "./screens-support";

const usage = "LLM usage so far: 1.2 M input (0.9 M cached), 45 k output tokens in 7 jobs";

test("usage appears in progress, PR-context facts and Settings with its provider source", async ({
  page,
}) => {
  await page.goto(`/analyses/${ANALYSIS_ID}/progress?scenario=usage-progress`);
  await expect(page.getByText(usage)).toHaveAccessibleDescription(/Reported by the provider/);
  await page.goto(`/analyses/${ANALYSIS_ID}?scenario=usage#pr_context`);
  await expect(page.getByRole("region", { name: "Facts" }).getByText(usage)).toBeVisible();
  await page.goto("/settings/llm?scenario=usage");
  await expect(
    page.getByText("Today: 1.2 M input (0.9 M cached), 45 k output tokens in 7 jobs"),
  ).toBeVisible();
  await expect(
    page.getByText("Last 7 days: 3.4 M input (2.9 M cached), 120 k output tokens in 23 jobs"),
  ).toBeVisible();
  await expectAccessible(page);
});

test("large PR has one warning before analysis starts", async ({ page }) => {
  await page.goto("/prs?scenario=large-pr");
  await analyze(page);
  await expect(page.getByRole("note")).toContainText("Large PR: 27 081 changed lines in 371 files.");
  await expect(page.getByRole("note")).toContainText("rough estimate from changed lines in recent runs");
  await expect(page.getByRole("dialog")).toHaveCount(0);
  await expect(page).toHaveURL("/pr/acme/node-client/482?scenario=large-pr");
  await expect(page.getByRole("region", { name: "Analysis progress" })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Start analysis", exact: true })).toHaveAccessibleDescription(
    /27 081 changed lines/,
  );
  await expect(page.getByRole("checkbox", { name: "Initial analysis" })).toHaveAccessibleDescription(
    /27 081 changed lines/,
  );
  await startAnalysis(page);
  await expect(page).toHaveURL("/pr/acme/node-client/482?scenario=large-pr");
});

test("without history the large-PR note makes no timing claim", async ({ page }) => {
  await page.goto("/prs?scenario=large-pr-no-history");
  await analyze(page);
  await expect(page.getByRole("note")).toContainText("No time estimate yet.");
  await expect(page.getByRole("note")).not.toContainText("Based on recent runs");
  await expect(page.getByRole("button", { name: "Start analysis", exact: true })).toBeEnabled();
});
