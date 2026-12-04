import { expect, test } from "./fixtures";
import { ANALYSIS_ID } from "./support";

const flow = `/analyses/${ANALYSIS_ID}?scenario=ask-thread#f1.5`;
const launcher = /^Ask.*: open your private chat/;

test("position can be dragged, restored, moved by keyboard or chosen from the menu", async ({ page }) => {
  await page.goto(flow);
  await page.getByRole("button", { name: launcher }).click();
  const chat = page.getByRole("dialog", { name: "Ask" });
  const barBottom = async () => {
    const bar = (await page.getByRole("banner").boundingBox())!;
    return bar.y + bar.height;
  };
  const grip = chat.getByRole("button", { name: /^Move the Ask window/ });
  const start = (await chat.boundingBox())!;
  await grip.press("ArrowLeft");
  await grip.press("Shift+ArrowUp");
  const moved = (await chat.boundingBox())!;
  expect(moved.x).toBe(start.x - 10);
  expect(moved.y).toBe(start.y - 50);

  const handle = (await grip.boundingBox())!;
  await page.mouse.move(handle.x + 10, handle.y + 10);
  await page.mouse.down();
  await page.mouse.move(1, 1);
  await page.mouse.up();
  const dragPosition = (await chat.boundingBox())!;
  expect(dragPosition.x).toBeLessThan(moved.x);
  expect(dragPosition.y).toBeGreaterThanOrEqual(await barBottom());
  await chat.getByRole("separator", { name: /^Chat height/ }).press("ArrowDown");
  const dragged = (await chat.boundingBox())!;
  expect(dragged.height).toBe(dragPosition.height + 20);
  expect(dragged.y).toBe(dragPosition.y);

  await page.reload();
  await expect(chat).toBeVisible();
  expect(await chat.boundingBox()).toEqual(dragged);
  await page.setViewportSize({ width: 700, height: 480 });
  const clamped = (await chat.boundingBox())!;
  expect(clamped.x).toBeGreaterThanOrEqual(0);
  expect(clamped.y).toBeGreaterThanOrEqual(0);
  expect(clamped.x + clamped.width).toBeLessThanOrEqual(700);
  expect(clamped.y + clamped.height).toBeLessThanOrEqual(480);
  await page.setViewportSize({ width: 1440, height: 900 });
  const position = chat.getByRole("button", { name: "Position" });
  await position.press("ArrowDown");
  await page.keyboard.press("Escape");
  await expect(position).toBeFocused();
  await position.click();
  await chat.getByRole("menuitemradio", { name: "Top left" }).click();
  expect((await chat.boundingBox())!.x).toBeLessThan(20);
  expect((await chat.boundingBox())!.y).toBeGreaterThanOrEqual(await barBottom());
  await position.click();
  await chat.getByRole("menuitemradio", { name: "Top right" }).click();
  const topRight = (await chat.boundingBox())!;
  expect(topRight.x + topRight.width).toBeGreaterThan(1420);
  expect(topRight.y).toBeGreaterThanOrEqual(await barBottom());
  await position.click();
  await chat.getByRole("menuitemradio", { name: "Top left" }).click();
  await chat.getByRole("button", { name: "Full height" }).click();
  expect((await chat.boundingBox())!.x).toBeLessThan(20);
  expect((await chat.boundingBox())!.y).toBeGreaterThanOrEqual(await barBottom());
  await grip.press("Home");
  expect((await chat.boundingBox())!.x).toBe(start.x);
  await grip.dblclick();
  expect(await chat.boundingBox()).toEqual(start);
});

test("resizing at a top-left preset moves the right and bottom edges", async ({ page }) => {
  await page.goto(flow);
  await page.getByRole("button", { name: launcher }).click();
  const chat = page.getByRole("dialog", { name: "Ask" });
  await chat.getByRole("button", { name: "Position" }).click();
  await chat.getByRole("menuitemradio", { name: "Top left" }).click();
  const before = (await chat.boundingBox())!;
  const width = chat.getByRole("separator", { name: /^Chat width/ });
  const height = chat.getByRole("separator", { name: /^Chat height/ });
  expect((await width.boundingBox())!.x).toBeCloseTo(before.x + before.width - 5, 0);
  expect((await height.boundingBox())!.y).toBeCloseTo(before.y + before.height - 5, 0);
  await width.press("ArrowRight");
  await height.press("ArrowDown");
  expect(await chat.boundingBox()).toEqual({
    ...before,
    width: before.width + 20,
    height: before.height + 20,
  });
  const corner = (await chat.locator("[data-resize-corner]").boundingBox())!;
  await page.mouse.move(corner.x + corner.width / 2, corner.y + corner.height / 2);
  await page.mouse.down();
  await page.mouse.move(corner.x + corner.width / 2 + 20, corner.y + corner.height / 2 + 20);
  await page.mouse.up();
  expect(await chat.boundingBox()).toEqual({
    ...before,
    width: before.width + 40,
    height: before.height + 40,
  });
});

test("the unread badge persists until an out-of-view answer is reached", async ({ page }) => {
  await page.addInitScript((id) => {
    localStorage.setItem(`diffpilot.askChat.seen.alice.${id}`, JSON.stringify({ ids: ["t2", "t3"] }));
    localStorage.setItem("diffpilot.ask.geometry", JSON.stringify({ height: 240, width: 460, full: false }));
  }, ANALYSIS_ID);
  await page.goto(flow);
  const badge = page.getByRole("button", { name: /^Ask 1 new answer: open your private chat/ });
  const chat = page.getByRole("dialog", { name: "Ask" });
  const jump = chat.getByRole("button", { name: "↓ New answer" });
  const hide = chat.getByRole("button", { name: "Hide the Ask chat" });
  await badge.click();
  await expect(jump).toBeVisible();
  await hide.click();
  await expect(badge).toBeVisible();
  await badge.click();
  await jump.click();
  await expect(chat.getByText("2. The client retries.")).toBeInViewport();
  await expect(jump).toBeHidden();
  await hide.click();
  await expect(page.getByRole("button", { name: launcher })).toBeVisible();
  await expect(badge).toBeHidden();
});

test.describe("on a phone", () => {
  test.use({ isMobile: true, hasTouch: true, viewport: { width: 390, height: 844 } });

  test("the phone sheet opens at half height and expands without desktop controls", async ({ page }) => {
    await page.goto(flow);
    await page.getByRole("button", { name: launcher }).tap();
    const chat = page.getByRole("dialog", { name: "Ask" });
    const half = (await chat.boundingBox())!;
    expect(half).toMatchObject({ x: 0, width: 390, height: 422 });
    await expect(chat.getByRole("button", { name: "Position" })).toHaveCount(0);
    await expect(chat.getByRole("button", { name: /^Move the Ask window/ })).toHaveCount(0);
    await chat.getByRole("button", { name: "Full", exact: true }).tap();
    expect((await chat.boundingBox())!.height).toBeGreaterThan(half.height);
    await chat.getByRole("button", { name: "Half", exact: true }).tap();
    expect(await chat.boundingBox()).toEqual(half);
  });
});

test("the Ask tooltip at phone width leaves the launcher accessible to a mouse and keyboard", async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto(flow);
  const ask = page.getByRole("button", { name: launcher });
  const chat = page.getByRole("dialog", { name: "Ask" });
  await ask.hover();
  await expect(page.getByRole("tooltip").filter({ hasText: "Your private Ask chat" })).toBeVisible();
  await ask.click();
  await expect(chat).toBeVisible();
  await chat.getByRole("button", { name: "Hide the Ask chat" }).click();
  await expect(ask).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(chat).toBeVisible();
});

for (const view of ["Flows", "Files"] as const) {
  test(`opening Ask from a remark in ${view} prefills a private draft and requires a question`, async ({
    page,
  }) => {
    const files = `/analyses/${ANALYSIS_ID}/files?scenario=ask-thread#lines?file=src/rpc/client.rs&side=head&line=99`;
    await page.goto(view === "Flows" ? flow : files);
    const posts: unknown[] = [];
    page.on("request", (r) => {
      if (r.method() === "POST" && r.url().includes("/questions")) posts.push(r.postDataJSON());
    });
    const marker = page.getByRole("main").getByRole("button", { name: /^LLM remark at line 99: Red flag/ });
    await marker.click();
    const remark = page.getByRole("dialog", { name: /^LLM remark at line 99: Red flag/ });
    await remark.getByRole("button", { name: "Ask about this remark" }).click();
    const chat = page.getByRole("dialog", { name: "Ask" });
    const field = chat.getByRole("textbox", { name: "Your question" });
    const context = chat.getByRole("textbox", { name: "Attached context" });
    await expect(field).toBeFocused();
    await expect(field).toHaveValue("");
    await expect(context).toHaveValue(
      /^LLM remark \(Red flag, line 99\)\nAnchor: src\/rpc\/client\.rs:99 \(head\)/,
    );
    const draft = await context.inputValue();
    for (const section of ["Basis:", "Title:", "Scenario:", "\n1. ", "\n2. ", "Not checked:", "Evidence:"])
      expect(draft).toContain(section);
    expect(await field.evaluate((el: HTMLTextAreaElement) => el.selectionStart)).toBe(0);
    await field.press("Enter");
    await expect(chat.getByRole("alert")).toHaveText("Write a question first.");
    expect(posts).toEqual([]);
    await field.fill("Why does it matter?");
    await context.fill(`${draft}\nReviewer context addition.`);
    await chat.getByRole("button", { name: "Hide the Ask chat" }).click();
    await marker.click();
    await remark.getByRole("button", { name: /^Show in Inspector/ }).click();
    await page
      .getByRole("complementary", { name: "Inspector" })
      .locator('[data-annotation-id="f1.5.a1"]')
      .getByRole("button", { name: "Ask about this remark" })
      .click();
    await expect(context).toHaveValue(/^LLM remark \(Behaviour, line 99\)[\s\S]*\nWas:[\s\S]*\nIs:/);
    await expect(field).toHaveValue("Why does it matter?");
    await chat.getByRole("button", { name: "Hide the Ask chat" }).click();
    await marker.click();
    await remark.getByRole("button", { name: "Ask about this remark" }).click();
    await expect(context).toHaveValue(draft);
    await expect(field).toHaveValue("Why does it matter?");
    expect(posts).toEqual([]);
    await context.fill(`${draft}\nKeep this edit.`);
    await field.press("Enter");
    await expect
      .poll(() => posts)
      .toEqual([
        {
          text: "Why does it matter?",
          context: `${draft}\nKeep this edit.`,
          anchor:
            view === "Flows"
              ? { kind: "step", step_id: "f1.5", lines: { start_line: 99, end_line: 99 } }
              : {
                  kind: "lines",
                  path: "src/rpc/client.rs",
                  side: "head",
                  range: { start_line: 99, end_line: 99 },
                },
        },
      ]);
    const anchor = chat
      .locator("[data-thread]")
      .last()
      .getByRole("button", {
        name: /^Remark · line 99.*src\/rpc\/client\.rs:99/,
      });
    await expect(anchor).toBeVisible();
    await expect(anchor).toHaveAccessibleDescription(/src\/rpc\/client\.rs:99/);
    await anchor.focus();
    await expect(chat.getByRole("tooltip").filter({ hasText: "src/rpc/client.rs:99" })).toBeVisible();
    await chat.getByRole("button", { name: "Hide the Ask chat" }).click();
    await expect(marker).toBeFocused();
    await marker.click();
    const id = await marker.getAttribute("data-annotation");
    await remark.getByRole("button", { name: /^Show in Inspector/ }).click();
    const inspector = page.getByRole("complementary", { name: "Inspector" });
    await inspector
      .locator(`[data-annotation-id="${id}"]`)
      .getByRole("button", { name: "Ask about this remark" })
      .click();
    await expect(context).toHaveValue(draft);
    await expect(field).toHaveValue("");
    await expect(field).toBeFocused();
    expect(posts).toHaveLength(1);
  });
}

for (const location of ["Flows", "Comments without analysis"] as const) {
  test(`${location}: new question and follow-up options survive reload`, async ({ page }) => {
    await page.goto(
      location === "Flows"
        ? flow
        : "/pr/acme/node-client/482/comments?item=C11&scenario=comments-no-analysis",
    );
    const opener = location === "Flows" ? launcher : "Ask about this comment";
    await page.getByRole("button", { name: opener }).click();
    const chat = page.getByRole("dialog", { name: "Ask" });
    const composer = chat.getByRole("form", { name: "New question" });
    await composer.getByRole("button", { name: "Ask options" }).press("Enter");
    await composer.getByLabel("Answer language").selectOption("pl");
    await composer.getByLabel("Reasoning effort").selectOption("high");
    const first = "Draft a review comment in English.";
    const field = composer.getByRole("textbox", { name: "Your question" });
    await field.fill(first);
    await field.press("Enter");
    const thread = chat.getByRole("listitem", { name: `Question: ${first}` });
    await expect(thread).toBeVisible();
    await page.reload();
    const followup = thread.getByRole("button", { name: /^Follow up on / });
    await followup.click();
    await thread.getByRole("button", { name: "Ask options" }).click();
    await expect(thread.getByLabel("Answer language")).toHaveValue("pl");
    await expect(thread.getByLabel("Reasoning effort")).toHaveValue("high");
    await thread.getByLabel("Answer language").selectOption("ru");
    await thread.getByLabel("Reasoning effort").selectOption("");
    await thread.getByRole("textbox").fill("What about teardown?");
    await thread.getByRole("button", { name: "Send follow-up" }).click();
    await expect(thread.getByText("What about teardown?")).toBeVisible();
    await page.reload();
    await followup.click();
    await thread.getByRole("button", { name: "Ask options" }).click();
    await expect(thread.getByLabel("Answer language")).toHaveValue("ru");
    await expect(thread.getByLabel("Reasoning effort")).toHaveValue("");
    await composer.getByRole("button", { name: "Ask options" }).click();
    await expect(composer.getByLabel("Answer language")).toHaveValue("");
    await expect(composer.getByLabel("Reasoning effort")).toHaveValue("");
  });
}
