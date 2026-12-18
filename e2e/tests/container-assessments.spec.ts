import { PR_PAGE_PATH, signIn, sql } from "../support/app";
import { expect, test } from "../support/fixtures";

test.use({ reviewLoop: true });

test("the fake container runtime completes one prompt_v4 run for a new assessment", async ({
  page,
  stack,
}) => {
  test.skip(!stack.stateDir, "needs an isolated fake stack");
  await signIn(page);
  await page.goto(PR_PAGE_PATH);
  const comments = page.getByRole("region", { name: "Process PR comments" });
  await comments.getByRole("link", { name: "Open Comments →" }).click();
  const assess = page.getByRole("button", { name: "Assess comments", exact: true });
  await expect(assess).toBeEnabled();
  expect(sql(stack, "SELECT COUNT(*) FROM assessment_method_runs")).toEqual(["0"]);
  await assess.click();
  // A continuation can already be running when we poll. Check the first pass.
  const first = "(SELECT id FROM assessment_passes ORDER BY rowid LIMIT 1)";
  await expect
    .poll(
      () =>
        sql(
          stack,
          `SELECT r.method, r.status, p.paired, json_extract(j.result, '$.assessment.method')
           FROM assessment_method_runs r
           JOIN assessment_passes p ON p.id = r.pass_id
           JOIN jobs j ON j.id = r.job_id
           WHERE p.id = ${first}`,
        ),
      { timeout: 60_000 },
    )
    .toEqual(["prompt_v4|succeeded|0|prompt_v4"]);
  expect(
    sql(stack, `SELECT DISTINCT method FROM assessment_comparison_items WHERE pass_id = ${first}`),
  ).toEqual(["prompt_v4"]);
});
