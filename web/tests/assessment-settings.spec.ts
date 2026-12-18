import { expect, test } from "./fixtures";
import { expectTrustWording } from "./support";
import { expectAccessible } from "./screens-support";

test("link, observe the fake plan, and explicitly unlink from Settings", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 800 });
  const writes: string[] = [];
  page.on("request", (request) => {
    if (request.method() !== "GET" && request.url().includes("/api/"))
      writes.push(new URL(request.url()).pathname);
  });
  await page.goto("/settings/llm");
  const card = page.getByRole("region", { name: "Codex account" });
  await expect(card).toContainText("Linking may log your Codex out on other machines");
  await expect(card.getByRole("button", { name: "Link Codex account", exact: true })).toBeEnabled();
  expect(writes).not.toContain("/api/v1/settings/codex/link");
  await card.getByRole("button", { name: "Link Codex account", exact: true }).click();
  await expect(card).toContainText("FAKE-PLAN");
  await expect(card).toContainText("Linked: alice@example.invalid");
  expect(writes.filter((path) => path === "/api/v1/settings/codex/link")).toHaveLength(1);
  const plan = page.getByRole("region", { name: "Codex plan" });
  const meter = plan.getByRole("meter", { name: "Primary plan usage" });
  await expect(meter).toHaveAttribute("aria-valuetext", "50% used, 50% available");
  await expect(plan.getByText(/50% used, 50% available/)).toBeVisible();
  await expect(plan.getByRole("img", { name: /window start to reset/i })).toBeVisible();
  await expect(plan.getByText(/Projected exhaustion/)).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
  await card.getByRole("button", { name: "Unlink Codex account", exact: true }).click();
  await expect(card).toContainText("Running turns will end");
  await card.getByRole("button", { name: "Keep linked" }).click();
  await expect(card).toContainText("Linked: alice@example.invalid");
  await card.getByRole("button", { name: "Unlink Codex account", exact: true }).click();
  await card.getByRole("button", { name: "Confirm unlink" }).click();
  await expect(card.getByRole("button", { name: "Link Codex account", exact: true })).toBeEnabled();
  await expectTrustWording(page);
  await expectAccessible(page);
});

test("Comments page shows prompt_v4 and quota without A/B toggle; historical report stays read-only", async ({
  page,
}) => {
  const assessmentWrites: { path: string; body: unknown }[] = [];
  page.on("request", (request) => {
    const path = new URL(request.url()).pathname;
    // RC16 previews the current decision form without storing or scheduling work.
    if (request.method() !== "GET" && path.startsWith("/api/") && !path.endsWith("/comments/effects-preview"))
      assessmentWrites.push({ path, body: request.postDataJSON() });
  });
  await page.goto("/pr/acme/node-client/482/comments");
  await expect(page.getByText("Comment assessment uses prompt_v4.")).toBeVisible();
  await expect(page.getByRole("checkbox", { name: "Compare both methods on this PR" })).toHaveCount(0);
  const cards = page.getByRole("article");
  await expect(cards.first()).toBeVisible();
  const headings = await cards.getByRole("heading", { level: 2 }).allTextContents();
  const quotes = await cards.locator("[data-comment-text]").allTextContents();
  expect(headings.length).toBeGreaterThan(0);
  expect(quotes.length).toBeGreaterThan(0);
  const quota = page.getByText("79 of 80 daily passes remaining · resets at 19 Nov 2026, 00:00");
  await expect(quota).toBeVisible();
  expect(assessmentWrites).toEqual([{ path: "/api/v1/prs/acme/node-client/482/comments/visit", body: null }]);
  await page.getByText("Assessment report (read-only)", { exact: true }).click();
  const report = page.getByRole("region", { name: "Assessment comparison report" });
  await expect(report.getByRole("table", { name: "Assessment items" })).toBeVisible();
  await expect(report).toContainText("Method failed");
  await expect(report).toContainText("Unmatched point");
  await expect(report.getByRole("button")).toHaveCount(0);
  await expectTrustWording(page);
});

test("Settings Review loop shows prompt_v4 and quota without method selector or A/B fields", async ({
  page,
}) => {
  await page.goto("/settings/review-loop");
  const card = page.getByRole("region", { name: "Comment assessment" });
  await expect(card).toContainText("New comment assessments always use prompt_v4.");
  await expect(card).toContainText("79 of 80 daily passes remaining");
  await expect(card.getByLabel("Primary assessment method")).toHaveCount(0);
  await expect(card.getByLabel("Optional A/B deadline (UTC)")).toHaveCount(0);
  await expect(card.getByRole("button", { name: "Save assessment settings" })).toHaveCount(0);
  await expectTrustWording(page);
  await expectAccessible(page);
});

test("connect and remove a personal API key on mobile", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 800 });
  await page.goto("/settings/llm");
  const card = page.getByRole("region", { name: "Codex account" });
  await card.getByLabel("Provider").selectOption({ label: "Manual configuration" });
  await card.getByLabel("API base URL").fill("https://api.example.com/v1");
  await card.getByRole("button", { name: "Add header" }).click();
  await card.getByLabel("Header name 1").fill("X-Example");
  await card.getByLabel("Header value 1").fill("fake-value");
  await card.getByLabel("API key").fill("sk-fake-only");
  await card.getByRole("button", { name: "Connect provider" }).click();
  await expect(card).toContainText("Connected to manual provider.");
  await expect(card.getByLabel("API key")).toHaveValue("");
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
  await expectAccessible(page);
  await card.getByRole("button", { name: "Remove API key" }).click();
  await card.getByRole("button", { name: "Confirm removal" }).click();
  await expect(card.getByRole("button", { name: "Link Codex account", exact: true })).toBeFocused();
});
