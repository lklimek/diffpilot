import { checkPr, inspector, PR_PAGE_PATH, signIn, sql, startAnalysis } from "../support/app";
import { expect, test } from "../support/fixtures";

test.use({ reviewLoop: true });

const FILES_PATH = `${PR_PAGE_PATH}/files`;
const CODE_LINK = `${FILES_PATH}#lines?file=src%2Frpc%2Fclient.rs&side=head&line=96`;
const PENDING = "/api/v1/prs/acme/node-client/482/files/pending-review";

test("review changed files and GitHub pending comments before starting analysis", async ({ page, stack }) => {
  test.skip(!stack.stateDir, "requires an isolated fake GitHub and payer");
  await page.goto("/");
  await page.getByRole("link", { name: "Sign in with GitHub" }).click();
  await expect(page.getByRole("banner")).toContainText("alice");
  await page.goto("/settings/llm");
  const codex = page.getByRole("region", { name: "Codex account" });
  await codex.getByRole("button", { name: "Unlink Codex account", exact: true }).click();
  await codex.getByRole("button", { name: "Confirm unlink" }).click();
  await expect(codex.getByRole("button", { name: "Link Codex account", exact: true })).toBeEnabled();
  expect((await (await page.request.get("/api/v1/settings/codex")).json()).state).not.toBe("linked");
  const analysisRequests: string[] = [];
  page.on("request", (request) => {
    const path = new URL(request.url()).pathname;
    if (request.method() === "POST" && (path === "/api/v1/analyses" || path.endsWith("/comments/assess")))
      analysisRequests.push(path);
  });
  await checkPr(page);
  await page.getByRole("link", { name: "Open Files" }).click();
  await expect(page).toHaveURL(FILES_PATH);
  const files = page.getByRole("navigation", { name: "Files" });
  await expect(files).toBeVisible();
  await files.getByRole("button", { name: /client\.rs/ }).click({ timeout: 5000 });
  const current = page.getByRole("main");
  await expect(current.getByRole("button", { name: "Select line 96", exact: true })).toBeVisible();
  const viewed = files.getByRole("checkbox", { name: "Viewed: src/rpc/client.rs" });
  await viewed.click();
  await expect(viewed).toBeChecked();
  await expect(current.getByRole("button", { name: "Viewed", exact: true })).toHaveAttribute(
    "aria-pressed",
    "true",
  );
  await viewed.press("Space");
  await expect(viewed).not.toBeChecked();
  await expect(current.getByRole("button", { name: "Viewed", exact: true })).toHaveAttribute(
    "aria-pressed",
    "false",
  );

  const dock = inspector(page);
  await current.getByRole("button", { name: "Select line 96", exact: true }).click();
  await dock
    .getByRole("textbox", { name: "Comment on src/rpc/client.rs:96" })
    .fill("Can the attempt counter reset here?");
  await dock.getByRole("button", { name: "Add to GitHub pending review" }).click();
  await expect(
    dock.getByRole("status").filter({ hasText: "Added to your GitHub pending review" }),
  ).toContainText("as a line comment");
  const item = dock.getByRole("listitem").filter({ hasText: "Can the attempt counter reset here?" });
  await item.getByRole("button", { name: "Edit", exact: true }).click();
  const updated = "Is the attempt counter initialized for every call?";
  await dock.getByRole("textbox", { name: "Edit comment" }).fill(updated);
  await dock.getByRole("button", { name: "Save", exact: true }).click();

  const pending = async () => {
    const response = await page.request.get(PENDING);
    expect(response.ok(), await response.text()).toBe(true);
    return (await response.json()).comments as { path: string; line: number; body: string }[];
  };
  await expect.poll(pending).toMatchObject([{ path: "src/rpc/client.rs", line: 96, body: updated }]);
  const edited = dock.getByRole("listitem").filter({ hasText: updated });
  await edited.getByRole("button", { name: "Delete", exact: true }).click();
  await edited.getByRole("button", { name: "Delete from GitHub" }).click();
  await expect.poll(pending).toEqual([]);
  await page.reload();
  await expect(current.getByRole("heading", { name: "src/rpc/client.rs", exact: true })).toBeVisible();
  const recent = await page.request.get("/api/v1/analyses");
  expect(recent.ok()).toBe(true);
  expect((await recent.json()).analyses).toEqual([]);
  await page.goto(`${PR_PAGE_PATH}/comments`);
  await expect(page.getByRole("button", { name: "Assess comments", exact: true })).toBeVisible();
  await page.reload();
  await expect(page.getByRole("button", { name: "Assess comments", exact: true })).toBeVisible();
  await page.goto(PR_PAGE_PATH);
  await page.reload();
  await expect(page.getByRole("link", { name: "Open Files", exact: true })).toBeVisible();
  expect(sql(stack, "SELECT COUNT(*) FROM jobs")).toEqual(["0"]);
  expect(analysisRequests).toEqual([]);
});

test("a completed comment request can be replayed after the diff moves; a new write is refused", async ({
  page,
  stack,
}) => {
  test.skip(!stack.moveHead, "requires the local fake GitHub head control");
  await signIn(page);
  await page.goto(CODE_LINK);
  const current = page.getByRole("main");
  const dock = inspector(page);
  const comment = current.getByRole("button", { name: "Select line 96", exact: true });
  const editor = dock.getByRole("textbox", { name: "Comment on src/rpc/client.rs:96" });
  const add = dock.getByRole("button", { name: "Add to GitHub pending review" });
  const submitted = page.waitForRequest(
    (request) => request.method() === "POST" && new URL(request.url()).pathname === `${PENDING}/comments`,
  );
  await comment.click();
  await editor.fill("Verify the initial attempt counter.");
  await add.click();
  const first = await submitted;
  await expect(
    dock.getByRole("status").filter({ hasText: "Added to your GitHub pending review" }),
  ).toBeVisible();

  await stack.moveHead!();
  const { csrf_token } = await (await page.request.get("/api/v1/me")).json();
  const replay = await page.request.post(first.url(), {
    headers: { "X-CSRF-Token": csrf_token },
    data: first.postDataJSON(),
  });
  expect(replay.status(), await replay.text()).toBe(201);
  await editor.fill("This must wait for the latest diff.");
  await add.click();
  await expect(page.getByText("The pull request changed.", { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Reload Files" })).toBeEnabled();
  expect((await (await page.request.get(PENDING)).json()).comments).toHaveLength(1);
  await page.getByRole("button", { name: "Reload Files" }).click();
  await expect(page.getByText("The pull request changed.", { exact: true })).toBeHidden();
  await expect(comment).toBeVisible();
});

test("opens Files from a still-planning PR", async ({ page, stack }) => {
  test.skip(!stack.script, "requires the local fake provider script");
  stack.script!([{ id: "slow-plan", job: "plan", action: { replay: { step_delay_ms: 1000 } } }]);
  await signIn(page);
  await checkPr(page);
  await startAnalysis(page);
  await expect(page.getByRole("progressbar", { name: "Analysis progress" })).toBeVisible();
  await page.getByRole("link", { name: "Open Files" }).click();
  await expect(page).toHaveURL(FILES_PATH);
  await expect(page.getByRole("navigation", { name: "Files" })).toBeVisible();
});
