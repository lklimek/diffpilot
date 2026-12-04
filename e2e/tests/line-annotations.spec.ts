import { PR_PAGE_PATH, signIn } from "../support/app";
import { expect, test } from "../support/fixtures";

const FILES = `${PR_PAGE_PATH}/files`;
const clientFile = `${FILES}#lines?file=src%2Frpc%2Fclient.rs&side=head&line=96`;
const deletedFile = `${FILES}#lines?file=tests%2Fsend_once.rs&side=base`;

test("generates once for the complete diff and keeps both sides anchored across displays", async ({
  page,
  stack,
}) => {
  test.skip(!stack.moveHead, "requires the local fake GitHub and LLM provider");
  await signIn(page);
  const requests: string[] = [];
  page.on("request", (request) => {
    if (request.method() === "PUT" && new URL(request.url()).pathname.endsWith("/files/annotations"))
      requests.push(request.url());
  });
  await page.goto(clientFile);
  const controls = page.getByRole("region", { name: "Line annotations" });
  const generate = controls.getByRole("button", { name: "Generate line annotations" });
  const show = controls.getByRole("button", { name: "Show line annotations" });
  const hide = controls.getByRole("button", { name: "Hide line annotations" });
  const code = page.getByRole("main");
  const explanations = code.locator("[data-line-explanation]");
  await expect(generate).toBeEnabled();
  await expect(explanations).toHaveCount(0);
  await page.reload();
  await expect(generate).toBeEnabled();
  expect(requests).toEqual([]);

  await generate.click();
  await expect(controls.getByRole("status")).toContainText("Ready", { timeout: 145_000 });
  await expect(explanations).toHaveCount(0);
  await show.click();
  const additions = code.locator("[data-line-explanation] + [data-changed][data-side=head]");
  const removals = code.locator("[data-line-explanation] + [data-removed][data-side=base]");
  await expect(additions.first()).toBeVisible();
  await expect(removals.first()).toBeVisible();
  await expect(
    code.locator("[data-line-explanation] + [data-line]:not([data-changed], [data-removed])"),
  ).toHaveCount(0);
  await code.getByRole("button", { name: "Show old code" }).click();
  await expect(code.locator("[data-line-explanation] + [data-diff-line=added]").first()).toBeVisible();
  await expect(code.locator("[data-line-explanation] + [data-diff-line=removed]").first()).toBeVisible();
  await hide.click();
  await expect(explanations).toHaveCount(0);

  await page.goto(deletedFile);
  await code.getByRole("button", { name: "Show old code" }).click();
  await show.click();
  await expect(code.getByRole("heading", { name: "tests/send_once.rs", exact: true })).toBeVisible();
  await expect(
    code.locator("[data-line-explanation] + [data-changed][data-side=base]").first(),
  ).toBeVisible();
  expect(requests).toHaveLength(1);

  const landing = await page.context().newPage();
  await landing.goto(PR_PAGE_PATH);
  const row = landing.getByRole("row").filter({ hasText: "File line annotations" });
  await expect(row).toContainText("Complete");
  await stack.moveHead!();
  await page.bringToFront();
  await page.reload();
  await expect(generate).toBeEnabled();
  await expect(explanations).toHaveCount(0);
  expect(requests).toHaveLength(1);

  await landing.bringToFront();
  await expect(
    landing.getByText("The PR head changed. Reload this page before requesting analysis."),
  ).toBeVisible({
    timeout: 20_000,
  });
  await expect(row.getByRole("checkbox")).toBeDisabled();
  await landing.reload();
  await expect(row).toContainText("Outdated");
  await row.getByRole("checkbox").click();
  await expect(row.getByRole("checkbox")).toBeChecked();
  await page.bringToFront();
  await expect(controls.getByRole("status")).toContainText("Ready", { timeout: 145_000 });
  await expect(row).toContainText("Complete", { timeout: 15_000 });
  expect(requests).toHaveLength(1);
});
