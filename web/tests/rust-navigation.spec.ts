import { expect, test } from "./fixtures";
import { ANALYSIS_ID } from "./support";

for (const [view, url] of [
  ["Files", `/analyses/${ANALYSIS_ID}/files#lines?file=src%2Frpc%2Fclient.rs&side=head&line=95`],
  ["Flows", `/analyses/${ANALYSIS_ID}#f1.2`],
] as const) {
  test(`${view} opens a Rust definition at its source line without moving the review`, async ({ page }) => {
    await page.goto(url);
    const word = page
      .getByRole("main")
      .locator('[data-side="head"][data-line="95"]')
      .getByRole("button", { name: "Inspect build_request" });
    const line = word.locator("xpath=ancestor::*[@data-line][1]");
    await expect(word).toHaveAttribute("tabindex", "-1");
    await line.locator("[data-line-action]").focus();
    await page.keyboard.press("F2");
    await expect(word).toBeFocused();
    await expect(page.getByRole("dialog", { name: "Rust definition" })).toHaveCount(0);
    await page.keyboard.press("Enter");
    await expect(page.getByRole("dialog", { name: "Rust definition" })).toContainText(
      "Builds the HTTP request for",
    );
    const original = page.url();
    const [opened] = await Promise.all([page.waitForEvent("popup"), word.click({ modifiers: ["Control"] })]);
    await expect(opened).toHaveURL(/\/files#lines\?file=src%2Frpc%2Fclient.rs&side=head&line=113$/);
    expect(page.url()).toBe(original);
    await opened.close();
  });
}
