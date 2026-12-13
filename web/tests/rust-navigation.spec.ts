import { expect, test } from "./fixtures";
import { ANALYSIS_ID } from "./support";

for (const view of ["Files", "Flows"] as const) {
  for (const side of ["base", "head"] as const) {
    for (const classic of [false, true]) {
      test(`${view} ${classic ? "classic diff" : "code"} opens the pinned ${side} definition`, async ({
        page,
      }) => {
        const base = side === "base";
        const line = base ? 54 : 95;
        await page.goto(
          view === "Files"
            ? `/analyses/${ANALYSIS_ID}/files#lines?file=src%2Frpc%2Fclient.rs&side=${side}&line=${line}`
            : `/analyses/${ANALYSIS_ID}#${base ? "f4.1" : "f1.2"}`,
        );
        const main = page.getByRole("main");
        if (classic) await main.getByRole("button", { name: /Show old code/ }).click();
        const row = classic
          ? main
              .getByRole("region", { name: "Classic diff of src/rpc/client.rs" })
              .locator(`[data-ask-side="${side}"][data-ask-number="${line}"]`)
              .first()
          : main.locator(`[data-side="${side}"][data-line="${line}"]`).first();
        const word = row.getByRole("button", { name: "Inspect build_request" });
        await expect(word).toHaveAttribute("tabindex", "-1");
        await row.locator("[data-line-action]").first().focus();
        await page.keyboard.press("F2");
        await expect(word).toBeFocused();
        await expect(page.getByRole("dialog", { name: "Rust definition" })).toHaveCount(0);
        await page.keyboard.press("Enter");
        await expect(page.getByRole("dialog", { name: "Rust definition" })).toContainText(
          "Builds the HTTP request for",
        );
        const original = page.url();
        const [opened] = await Promise.all([
          page.waitForEvent("popup"),
          word.click({ modifiers: ["Control"] }),
        ]);
        await expect(opened).toHaveURL(
          new RegExp(`/files#lines\\?file=src%2Frpc%2Fclient.rs&side=${side}&line=${base ? 174 : 113}$`),
        );
        expect(page.url()).toBe(original);
        await opened.close();
      });
    }
  }
}
