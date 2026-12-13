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
        // Annotate the synthetic line in both public read responses without changing its byte column.
        await page.addInitScript((raw) => {
          const fetch = window.fetch.bind(window);
          window.fetch = async (...args) => {
            const response = await fetch(...args);
            const path = new URL(response.url, location.href).pathname;
            if (path.endsWith("/symbol")) {
              const data = await response.json();
              for (const candidate of data.candidates) candidate.signature += " ".padEnd(72, "x");
              return Response.json(data);
            }
            if (!/\/(?:lines|diff)$/.test(path)) return response;
            const source = JSON.parse(await response.text(), (_, text: unknown) =>
              typeof text !== "string"
                ? text
                : text
                    .replace(
                      /attempt \+= 1;|pub async fn send_once.*?\{/,
                      (s) => s + (raw ? ' let _ = r#"prefix' : " /* note"),
                    )
                    .replace(
                      /^(\s*let http = )self\.build_request\(&req\)/,
                      (_, prefix: string) =>
                        (raw ? 'tail"#;' : " // */").padEnd(prefix.length) +
                        "self.build_request /* call */ (&req)",
                    ),
            );
            return Response.json(source);
          };
        }, !classic);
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
        await expect(row).toContainText("build_request /* call */ (&req)");
        const word = row.getByRole("button", { name: "Inspect build_request" });
        await expect(word).toHaveAttribute("tabindex", "-1");
        await word.evaluate((el) => {
          el.style.position = "relative";
          el.style.left = `${innerWidth - el.getBoundingClientRect().right - 20}px`;
        });
        await row.locator("[data-line-action]").first().focus();
        await page.keyboard.press("F2");
        await expect(word).toBeFocused();
        await expect(page.getByRole("dialog", { name: "Rust definition" })).toHaveCount(0);
        await page.keyboard.press("Enter");
        await expect(page.getByRole("dialog", { name: "Rust definition" })).toContainText(
          "Builds the HTTP request for",
        );
        const panel = page.getByRole("dialog", { name: "Rust definition" });
        const inside = () => panel.evaluate((el) => el.getBoundingClientRect().right <= innerWidth - 7);
        await expect.poll(inside).toBe(true);
        await page.keyboard.press("Enter");
        await expect(panel.getByRole("link")).toBeFocused();
        await page.setViewportSize({ width: 1100, height: 800 });
        await expect.poll(inside).toBe(true);
        const scroll = await word.evaluate((el) => {
          let scroller = el.parentElement;
          while (
            scroller &&
            !(
              scroller.scrollHeight > scroller.clientHeight + 20 &&
              /auto|scroll/.test(getComputedStyle(scroller).overflowY)
            )
          )
            scroller = scroller.parentElement;
          scroller ??= document.scrollingElement as HTMLElement;
          const before = scroller.scrollTop;
          scroller.scrollTop += before > 12 ? -12 : 12;
          return scroller.scrollTop - before;
        });
        expect(scroll).not.toBe(0);
        await expect
          .poll(async () => {
            const anchor = (await word.boundingBox())!;
            const box = (await panel.boundingBox())!;
            return Math.min(
              Math.abs(box.y - anchor.y - anchor.height),
              Math.abs(anchor.y - box.y - box.height),
            );
          })
          .toBeLessThan(9);
        await page.keyboard.press("Escape");
        await word.hover();
        await expect(page.getByRole("dialog", { name: "Rust definition" })).toContainText(
          "Builds the HTTP request",
        );
        const original = page.url();
        const activate = () => {
          if (!classic) return word.click({ modifiers: ["Control"] });
          const candidate = panel.getByRole("link");
          return base ? candidate.click({ button: "middle" }) : candidate.press("Enter");
        };
        const [opened] = await Promise.all([page.waitForEvent("popup"), activate()]);
        await expect(opened).toHaveURL(
          new RegExp(`/files#lines\\?file=src%2Frpc%2Fclient.rs&side=${side}&line=${base ? 174 : 113}$`),
        );
        expect(await opened.evaluate(() => [document.referrer, window.opener, history.length])).toEqual([
          "",
          null,
          1,
        ]);
        expect(page.url()).toBe(original);
        await opened.close();
      });
    }
  }
}

test("returns to the Rust symbol for keyboard retry when the browser blocks a tab", async ({ page }) => {
  await page.addInitScript(() => {
    window.open = () => null;
  });
  await page.goto(`/analyses/${ANALYSIS_ID}/files#lines?file=src%2Frpc%2Fclient.rs&side=head&line=95`);
  const row = page.getByRole("main").locator('[data-side="head"][data-line="95"]').first();
  const word = row.getByRole("button", { name: "Inspect build_request" });
  const panel = page.getByRole("dialog", { name: "Rust definition" });
  const link = panel.getByRole("link");
  await word.press("Enter");
  await expect(link).toHaveCSS("cursor", "pointer");
  await expect(link).toHaveCSS("text-align", "left");
  await page.keyboard.press("Enter");
  await expect(link).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(panel).toContainText("Source lookup unavailable.");
  await expect(word).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(link).toBeVisible();
});
