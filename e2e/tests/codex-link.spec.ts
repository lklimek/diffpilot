import { expect, test } from "../support/fixtures";

test("Settings links and relinks a plan through the isolated fake gateway", async ({ page, stack }) => {
  test.skip(!stack.stateDir, "requires an isolated fake stack");
  // The dev stack bootstraps a synthetic payer; all link/unlink operations here use its fake gateway.
  await page.goto("/");
  await page.getByRole("link", { name: "Sign in with GitHub" }).click();
  await expect(page.getByRole("banner")).toContainText("alice");
  await page.goto("/settings/llm");
  const card = page.getByRole("region", { name: "Codex account" });
  await expect(card).toContainText("Linking may log your Codex out on other machines");
  await card.getByRole("button", { name: "Unlink Codex account", exact: true }).click();
  await card.getByRole("button", { name: "Confirm unlink" }).click();
  await expect(card.getByRole("button", { name: "Link Codex account", exact: true })).toBeEnabled();
  await card.getByRole("button", { name: "Link Codex account", exact: true }).click();
  await expect(card).toContainText("Linked: Fake payer");
  await expect(card).toContainText("Plan: fake");
  await card.getByRole("button", { name: "Relink Codex account", exact: true }).click();
  await expect(card).toContainText("Linked: Fake payer");
  await expect(card.getByRole("button", { name: "Relink Codex account", exact: true })).toBeEnabled();
  await card.getByRole("button", { name: "Unlink Codex account", exact: true }).click();
  await card.getByRole("button", { name: "Confirm unlink" }).click();
  await expect(card.getByRole("button", { name: "Link Codex account", exact: true })).toBeEnabled();
  const status = await (await page.request.get("/api/v1/settings/codex")).json();
  expect(status.state).toBe("relink_needed");
  expect(JSON.stringify(status)).not.toMatch(/access_token|refresh_token|id_token|api_key/);
});

test("assessment settings accept prompt_v4 and reject legacy options and stale revisions", async ({
  page,
}) => {
  await page.goto("/");
  await page.getByRole("link", { name: "Sign in with GitHub" }).click();
  await expect(page.getByRole("banner")).toContainText("alice");
  const route = "/api/v1/settings/comment-assessment";
  const initial = await (await page.request.get(route)).json();
  const me = await (await page.request.get("/api/v1/me")).json();
  const config = { primary_method: "prompt_v4", ab_prs: [], ab_until: null };
  expect(initial.config).toEqual(config);
  const headers = { "X-CSRF-Token": me.csrf_token };
  const saved = await page.request.put(route, {
    headers,
    data: { revision: initial.revision, config },
  });
  expect(saved.status(), await saved.text()).toBe(200);
  expect((await saved.json()).config).toEqual(config);
  for (const legacy of [
    { ...config, primary_method: "claudius_host" },
    { ...config, ab_prs: ["acme/first#1"] },
  ]) {
    const rejected = await page.request.put(route, {
      headers,
      data: { revision: initial.revision, config: legacy },
    });
    expect(rejected.status(), await rejected.text()).toBe(400);
    expect((await rejected.json()).code).toBe("invalid_request");
  }
  const stale = await page.request.put(route, {
    headers,
    data: { revision: "stale", config },
  });
  expect(stale.status(), await stale.text()).toBe(409);
  const current = await (await page.request.get(route)).json();
  expect(current.config).toEqual(config);
  expect(current.revision).toBe(initial.revision);
  expect(current.quota).toEqual(initial.quota);
});
