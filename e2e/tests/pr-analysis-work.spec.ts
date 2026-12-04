import { checkPr, PR_PAGE_PATH, signIn, sql } from "../support/app";
import { expect, test } from "../support/fixtures";

test.use({ reviewLoop: true });

const WORK = "/api/v1/prs/acme/node-client/482/analysis-work";

interface FlowWork {
  id: string;
  title: string;
  work: { selected: boolean; state: string };
}

test("flow demand waits for an explicit initial analysis and withdrawn flows stay idle", async ({
  page,
  stack,
}) => {
  test.skip(!stack.script, "requires the local fake provider script");
  stack.script!([{ id: "delay-context", job: "pr_context", action: { replay: { step_delay_ms: 1600 } } }]);
  await signIn(page);
  const writes: string[] = [];
  page.on("request", (request) => {
    const path = new URL(request.url()).pathname;
    if (path === WORK && request.method() === "PUT") writes.push(path);
  });
  await checkPr(page);
  const table = page.getByRole("table", { name: "Analysis requests" });
  const sections = page.getByRole("navigation", { name: "Review sections" });
  await expect(sections.getByRole("button", { name: "Flows" })).toHaveAttribute("aria-disabled", "true");
  await expect(sections.getByRole("button", { name: "Dependencies" })).toHaveAttribute(
    "aria-disabled",
    "true",
  );
  await expect(sections.getByRole("link", { name: "Open Files" })).toHaveAttribute(
    "href",
    `${PR_PAGE_PATH}/files`,
  );
  await expect(sections.getByRole("link", { name: "Comments" })).toHaveAttribute(
    "href",
    `${PR_PAGE_PATH}/comments`,
  );
  const desktop = page.viewportSize()!;
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(sections.getByRole("link", { name: "Open Files" })).toBeInViewport();
  await expect(sections.getByRole("link", { name: "Comments" })).toBeInViewport();
  await expect(sections.getByRole("button", { name: "Flows" })).toBeInViewport();
  await expect(sections.getByRole("button", { name: "Dependencies" })).toBeInViewport();
  await page.setViewportSize(desktop);
  const all = table.getByRole("checkbox", { name: "Flow analysis", exact: true });
  const initial = table.getByRole("checkbox", { name: "Initial analysis", exact: true });
  await expect(all).toBeEnabled();
  expect(writes).toEqual([]);
  await all.click();
  await expect(all).toBeChecked();
  await expect(table.getByRole("row").filter({ hasText: "Waiting for Initial analysis." })).toBeVisible();
  expect((await (await page.request.get("/api/v1/analyses")).json()).analyses).toEqual([]);

  const other = await page.context().newPage();
  await other.goto(PR_PAGE_PATH);
  await expect(other.getByRole("checkbox", { name: "Flow analysis", exact: true })).toBeChecked();
  await other.close();

  await initial.click();
  await table.getByRole("button", { name: "Choose flows" }).click({ timeout: 45_000 });
  const current = async (): Promise<FlowWork[]> => {
    const response = await page.request.get(WORK);
    expect(response.ok(), await response.text()).toBe(true);
    return (await response.json()).flow_rows;
  };
  const planned = await current();
  expect(planned.length).toBeGreaterThan(1);
  const withdrawn = planned.at(-1)!;
  const checkbox = table.getByRole("checkbox", { name: withdrawn.title, exact: true });
  await expect(checkbox).toBeChecked();
  await checkbox.click();
  await expect(checkbox).not.toBeChecked();
  await expect(all).toHaveAttribute("aria-checked", "mixed");
  await expect
    .poll(() =>
      sql(stack, "SELECT COUNT(*) FROM jobs WHERE kind='pr_context' AND state IN ('claimed','running')"),
    )
    .toEqual(["1"]);
  for (const [label, jobKind] of [
    ["Comment assessment", "verify_comments"],
    ["File line annotations", "explain_lines"],
  ] as const) {
    const row = table.getByRole("row").filter({ hasText: label });
    const selection = row.getByRole("checkbox");
    await selection.click();
    await expect(selection).toBeChecked();
    await expect(row).toContainText("Queued");
    await selection.click();
    await expect(selection).not.toBeChecked();
    expect(sql(stack, `SELECT COUNT(*) FROM jobs WHERE kind='${jobKind}' AND state<>'cancelled'`)).toEqual([
      "0",
    ]);
    expect(
      Number(
        sql(
          stack,
          `SELECT COUNT(*) FROM jobs WHERE kind='${jobKind}' AND state='cancelled' AND attempt=0`,
        )[0],
      ),
    ).toBeGreaterThan(0);
  }
  await expect(sections.getByRole("link", { name: "Flows" })).toBeVisible({ timeout: 45_000 });
  await expect(sections.getByRole("link", { name: "Dependencies" })).toBeVisible();
  await expect
    .poll(
      async () => (await current()).filter((flow) => flow.id !== withdrawn.id).map((flow) => flow.work.state),
      {
        timeout: 100_000,
      },
    )
    .toEqual(planned.slice(0, -1).map(() => "ready"));
  const last = (await current()).find((flow) => flow.id === withdrawn.id);
  expect(last?.work).toMatchObject({ selected: false, state: "idle" });
  expect(writes).toHaveLength(7);
});

test("the PR table requests comment assessment without opening Comments", async ({ page, stack }) => {
  test.skip(!stack.stateDir, "requires the local fake GitHub and LLM provider");
  await signIn(page);
  const before = sql(stack, "SELECT COUNT(*) FROM assessment_passes");
  await page.goto(PR_PAGE_PATH);
  const row = page.getByRole("row").filter({ hasText: "Comment assessment" });
  await expect(row).toContainText("Not requested");
  expect(sql(stack, "SELECT COUNT(*) FROM assessment_passes")).toEqual(before);
  await row.getByRole("checkbox").click();
  await expect(row.getByRole("checkbox")).toBeChecked();
  await expect(row).toContainText("Complete", { timeout: 90_000 });
  await page
    .getByRole("navigation", { name: "Review sections" })
    .getByRole("link", { name: "Comments" })
    .click();
  await expect(page.getByRole("heading", { name: /acme\/node-client #482/, level: 1 })).toBeVisible();
  const passes = Number(sql(stack, "SELECT COUNT(*) FROM assessment_passes")[0]);
  expect(passes).toBeGreaterThan(Number(before[0]));
  await page.reload();
  await expect(page.getByRole("heading", { name: /acme\/node-client #482/, level: 1 })).toBeVisible();
  expect(Number(sql(stack, "SELECT COUNT(*) FROM assessment_passes")[0])).toBe(passes);
});
