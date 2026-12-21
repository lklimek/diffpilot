import { expect, test } from "./fixtures";
import { ANALYSIS_ID } from "./support";

test("nested flow takes a new column and grows the main row as details open", async ({ page }) => {
  await page.goto(`/analyses/${ANALYSIS_ID}?scenario=nested-diagram#f1.1`);
  const pane = page.getByRole("region", { name: "Flow diagram", exact: true });
  await pane.getByRole("button", { name: /Show flow diagram/ }).click();
  const node = (id: string) => pane.locator(`[data-step="f1.${id}"]`);
  const box = async (id: string) => (await node(id).boundingBox())!;
  const mainDistance = async () => (await box("4")).y - (await box("3")).y;

  const collapsedDistance = await mainDistance();
  await expect(node("5")).toHaveCount(0);
  await pane.getByRole("button", { name: "Expand substeps of step 3" }).click();
  expect((await box("5")).x).toBeGreaterThan((await box("3")).x);
  const expandedDistance = await mainDistance();
  expect(expandedDistance).toBeGreaterThan(collapsedDistance);

  await pane.getByRole("button", { name: "Expand substeps of step 5" }).press("Enter");
  expect((await box("6")).x).toBeGreaterThan((await box("5")).x);
  expect(await mainDistance()).toBeGreaterThan(expandedDistance);

  const edge = pane.getByRole("button", { name: /Retry only when the configured attempt limit/ });
  expect(await edge.evaluate((element) => element.scrollWidth > element.clientWidth)).toBe(true);
  await edge.hover();
  await expect(
    pane.getByRole("tooltip").filter({ hasText: "remaining request deadline both allow another attempt" }),
  ).toBeVisible();
  await node("6").hover();
  await expect(pane.getByRole("tooltip").filter({ hasText: /src\/rpc\/client\.rs:\d+/ })).toBeVisible();
  await node("6").click();
  await expect(node("6")).toHaveAttribute("aria-current", "step");
  await expect(page).toHaveURL(/#f1\.6/);

  await pane.getByRole("button", { name: "Collapse substeps of step 3" }).click();
  await expect(node("6")).toHaveCount(0);
  expect(await mainDistance()).toBeCloseTo(collapsedDistance);
});
