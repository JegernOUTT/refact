import { expect, test, type Page } from "@playwright/test";

const button = (page: Page, name: string) =>
  page.getByRole("button", { name, exact: true });

async function afterPaint(page: Page) {
  await page.evaluate(
    () =>
      new Promise<void>((resolve) =>
        requestAnimationFrame(() => requestAnimationFrame(() => resolve())),
      ),
  );
}

test.beforeEach(async ({ page }) => {
  await page.goto("/tests/e2e/route-showcase.html?route=named-workspaces");
  await expect(button(page, "Active chats")).toBeVisible();
});

test("rail hints are compact, click-through and gone on the first move off the trigger", async ({
  page,
}) => {
  await button(page, "Active chats").hover();
  const tip = page.getByRole("tooltip", { name: /Active chats/ });
  await expect(tip).toBeVisible();
  const box = await tip.evaluate(async (node) => {
    const body = node.parentElement;
    const wrapper = body?.parentElement;
    if (!body || !wrapper) throw new Error("Missing tooltip surface");
    await Promise.all(
      body.getAnimations().map((animation) => animation.finished),
    );
    const { left, top, width, height } = body.getBoundingClientRect();
    const x = left + width / 2;
    const y = top + height / 2;
    return {
      x,
      y,
      height,
      blocksPointer: wrapper.contains(document.elementFromPoint(x, y)),
    };
  });
  expect.soft(box.height).toBeLessThanOrEqual(28);
  expect.soft(box.blocksPointer).toBe(false);
  await page.mouse.move(box.x, box.y);
  await afterPaint(page);
  expect(await tip.count()).toBe(0);
});

test("switching windows or cancelling a pointer clears both pending and visible hints", async ({
  page,
}) => {
  const trigger = button(page, "Active chats");
  const tip = page.getByRole("tooltip", { name: /Active chats/ });
  await page.clock.install();
  await trigger.hover();
  await page.evaluate(() => window.dispatchEvent(new Event("blur")));
  await page.clock.fastForward(1000);
  await afterPaint(page);
  expect.soft(await tip.count()).toBe(0);
  await page.mouse.move(500, 500);
  await trigger.hover();
  await expect(tip).toBeVisible();
  await page.evaluate(() => window.dispatchEvent(new Event("blur")));
  await afterPaint(page);
  expect.soft(await tip.count()).toBe(0);
  await page.mouse.move(500, 500);
  await trigger.hover();
  await expect(tip).toBeVisible();
  await trigger.dispatchEvent("pointercancel", { pointerType: "mouse" });
  await afterPaint(page);
  expect(await tip.count()).toBe(0);
});

test("an interrupted hover starts a fresh delay even inside the same button", async ({
  page,
}) => {
  const trigger = button(page, "Active chats");
  const tip = page.getByRole("tooltip", { name: /Active chats/ });
  const box = await trigger.boundingBox();
  if (!box) throw new Error("Missing rail button");
  const x = box.x + box.width / 2;
  const y = box.y + box.height / 2;
  const now = new Date("2026-01-01T12:00:00Z");
  await page.clock.install({ time: now });
  await page.clock.pauseAt(new Date(now.getTime() + 5000));
  await page.mouse.move(x, y);
  await page.clock.runFor(240);
  await page.evaluate(() => window.dispatchEvent(new Event("blur")));
  await page.mouse.move(x + 1, y);
  await page.clock.runFor(170);
  expect.soft(await tip.count()).toBe(0);
  await page.clock.runFor(240);
  await expect(tip).toBeVisible();
  await trigger.dispatchEvent("pointercancel", { pointerType: "mouse" });
  await expect(tip).toHaveCount(0);
  await page.mouse.move(500, 500);
  await page.clock.runFor(500);
  await page.mouse.move(x, y);
  await page.clock.runFor(50);
  expect(await tip.count()).toBe(0);
  await page.clock.runFor(350);
  await expect(tip).toBeVisible();
});

test("a tab preview only captures the pointer when it overflows and needs scrolling", async ({
  page,
}) => {
  await button(page, "Default, 3 chats").click();
  const tab = page.getByRole("tab", { name: /Checkout flow/ });
  const tip = page.getByRole("tooltip", { name: /Checkout flow/ });
  await tab.hover();
  await expect(tip).toBeVisible();
  const surface = tip.locator("..");
  await expect(surface).toHaveCSS("pointer-events", "none");
  await page.mouse.move(500, 500);
  await expect(tip).toHaveCount(0);
  await page.setViewportSize({ width: 780, height: 120 });
  await tab.hover();
  await expect(tip).toBeVisible();
  await expect
    .poll(() =>
      surface.evaluate((node) => node.scrollHeight > node.clientHeight),
    )
    .toBe(true);
  await expect(surface).toHaveCSS("pointer-events", "auto");
  await surface.hover();
  await page.mouse.wheel(0, 60);
  await expect
    .poll(() => surface.evaluate((node) => node.scrollTop))
    .toBeGreaterThan(0);
  await page.mouse.move(700, 110);
  await afterPaint(page);
  expect(await tip.count()).toBe(0);
});

test("keyboard hints support Escape and give way to the pointer without closing menus", async ({
  page,
}) => {
  const trigger = button(page, "More new actions");
  const tip = page.getByRole("tooltip", { name: "More new actions" });
  await trigger.focus();
  await expect(tip).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(tip).toHaveCount(0);
  await expect(trigger).toBeFocused();
  await trigger.press("Enter");
  const menu = page.getByRole("menu");
  await expect(menu).toBeVisible();
  await page.mouse.move(500, 500);
  await expect(menu).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(menu).toHaveCount(0);
  await expect(trigger).toBeFocused();
  await expect(tip).toBeVisible();
  await page.mouse.move(520, 520);
  await afterPaint(page);
  expect(await tip.count()).toBe(0);
  await expect(trigger).toBeFocused();
});

test("a quick pointer click does not rearm a label that consumes Escape", async ({
  page,
}) => {
  await button(page, "Default, 3 chats").click();
  const zoom = button(page, "Zoom chat");
  await expect(zoom).toBeVisible();
  const now = new Date("2026-01-01T12:00:00Z");
  await page.clock.install({ time: now });
  await page.clock.pauseAt(new Date(now.getTime() + 5000));
  const box = await zoom.boundingBox();
  if (!box) throw new Error("Missing zoom button");
  await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
  await page.clock.runFor(500);
  await expect(button(page, "Restore layout")).toBeFocused();
  expect.soft(await page.getByRole("tooltip").count()).toBe(0);
  await page.keyboard.press("Escape");
  await expect(zoom).toBeVisible();
});

test("a mouse dismissal restores menu focus without spawning a label under a parked pointer", async ({
  page,
}) => {
  const trigger = button(page, "More new actions");
  await trigger.click();
  await expect(page.getByRole("menu")).toBeVisible();
  await page.mouse.click(500, 500);
  await expect(page.getByRole("menu")).toHaveCount(0);
  await expect(trigger).toBeFocused();
  await afterPaint(page);
  expect(await page.getByRole("tooltip").count()).toBe(0);
  await trigger.hover();
  await expect(
    page.getByRole("tooltip", { name: "More new actions" }),
  ).toBeVisible();
});

test("long workspace hints wrap within a narrow viewport", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  const name = "x".repeat(64);
  await button(page, "New workspace").click();
  await page.getByLabel("Workspace name").fill(name);
  await button(page, "Create").click();
  await button(page, "Workspaces").hover();
  const tip = page.getByRole("tooltip", { name: `Workspaces · ${name}` });
  await expect(tip).toBeVisible();
  const fits = await tip.evaluate((node) => {
    const body = node.parentElement;
    if (!body) throw new Error("Missing tooltip surface");
    const { left, right } = body.getBoundingClientRect();
    return (
      left >= 0 && right <= innerWidth && body.scrollWidth <= body.clientWidth
    );
  });
  expect(fits).toBe(true);
});
