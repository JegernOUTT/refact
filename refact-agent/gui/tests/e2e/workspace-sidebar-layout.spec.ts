import { expect, test } from "@playwright/test";

const fixture = "/tests/e2e/route-showcase.html?route=workspace-chrome";

test.beforeEach(async ({ page }) => {
  await page.addInitScript(() => localStorage.clear());
});

test("the compact rail keeps its workspace icons large", async ({ page }) => {
  await page.goto("/tests/e2e/daemon-console.html?theme=dark&rail=true");
  const rail = page.getByRole("navigation", { name: "Workspace sections" });
  await expect(rail).toHaveCSS("width", "40px");

  for (const name of [
    "Home",
    "Files",
    "Git",
    "Agents",
    "Active chats",
    "Python workspace",
    "Apps",
    "Browser",
  ]) {
    const icon = rail.getByRole("button", { name, exact: true }).locator("svg");
    await expect(icon).toBeVisible();
    await expect(icon).toHaveCSS("width", "18px");
    await expect(icon).toHaveCSS("height", "18px");
  }
});

test("rail and dock reach the shell top beside the content toolbar", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto(
    "/tests/e2e/route-showcase.html?route=chat-dnd&toolbar_alignment&unsplit",
  );
  await page.getByRole("button", { name: "Files", exact: true }).click();
  const shell = page.getByTestId("workspace-shell");
  const rail = page.getByRole("navigation", { name: "Workspace sections" });
  const dock = page.getByTestId("workspace-dock");
  const toolbar = page.getByRole("toolbar").first();
  await expect(dock).toBeVisible();
  const [s, r, d, t] = await Promise.all(
    [shell, rail, dock, toolbar].map((element) => element.boundingBox()),
  );
  expect(r!.y).toBe(s!.y);
  expect(d!.y).toBe(s!.y);
  expect(t!.y).toBe(s!.y);
  expect(t!.x).toBeGreaterThanOrEqual(d!.x + d!.width - 1);
  await expect(page.getByRole("toolbar")).toHaveCount(1);
});

test("dragging the middle of the dock splitter resizes the dock", async ({
  page,
}) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await page.setViewportSize({ width: 1450, height: 960 });
  await page.goto(fixture);
  const dock = page.getByTestId("workspace-dock");
  const splitter = page.getByRole("separator", {
    name: "Resize workspace dock",
  });
  await expect(splitter).toBeVisible();
  const { x, y, width, height } = (await splitter.boundingBox())!;
  const initialWidth = (await dock.boundingBox())!.width;
  await page.mouse.move(x + width / 2, y + height / 2);
  await page.mouse.down();
  await page.mouse.move(x + width / 2 + 100, y + height / 2, { steps: 5 });
  await page.mouse.up();
  await expect
    .poll(async () => (await dock.boundingBox())?.width)
    .toBe(initialWidth + 100);
});

test("narrow entry closes once, manual reopen fills the viewport, widening stays closed", async ({
  page,
}) => {
  await page.emulateMedia({ reducedMotion: "no-preference" });
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto(fixture);
  await expect(page.getByTestId("workspace-dock")).toBeVisible();
  await page.setViewportSize({ width: 600, height: 800 });
  await expect(page.getByRole("dialog")).toHaveCount(0);
  await page.getByRole("button", { name: "Files", exact: true }).click();
  const sheet = page.getByRole("dialog", { name: "Workspace dock" });
  await expect(sheet).toBeVisible();
  await expect.poll(async () => (await sheet.boundingBox())?.x).toBe(0);
  const box = (await sheet.boundingBox())!;
  expect(box).toMatchObject({ x: 0, y: 0, width: 600, height: 800 });
  const close = sheet.getByRole("button", { name: "Close workspace panel" });
  expect((await close.boundingBox())!.x).toBeGreaterThan(550);
  expect(
    await sheet.evaluate((el) => getComputedStyle(el).animationName),
  ).toContain("dock-sheet-in");
  const exit = await sheet.evaluateHandle((el) => {
    const events: string[] = [];
    for (const type of ["animationstart", "animationend", "animationcancel"]) {
      el.addEventListener(type, (event) => {
        if (
          event.target === el &&
          (event as AnimationEvent).animationName.includes("dock-sheet-out")
        )
          events.push(event.type);
      });
    }
    return events;
  });
  await close.click();
  await expect(sheet).toHaveCount(0);
  expect(await exit.jsonValue()).toEqual(["animationstart", "animationend"]);
  await page.setViewportSize({ width: 1280, height: 900 });
  await expect(page.getByTestId("workspace-dock")).toHaveCount(0);
  await page.getByRole("button", { name: "Files", exact: true }).click();
  await expect(page.getByTestId("workspace-dock")).toBeVisible();
});

test("Escape after reopening an exiting dock restores the new rail button", async ({
  page,
}) => {
  await page.emulateMedia({ reducedMotion: "no-preference" });
  await page.setViewportSize({ width: 600, height: 800 });
  await page.goto(fixture);
  const files = page.getByRole("button", { name: "Files", exact: true });
  const git = page.getByRole("button", { name: "Git", exact: true });
  await files.focus();
  await page.keyboard.press("Enter");
  const sheet = page.getByRole("dialog", { name: "Workspace dock" });
  const close = sheet.getByRole("button", { name: "Close workspace panel" });
  await expect(close).toBeFocused();
  await expect.poll(async () => (await sheet.boundingBox())?.x).toBe(0);
  const exiting = await sheet.evaluateHandle((el) => {
    const observer = new MutationObserver(() => {
      const motion = el
        .getAnimations()
        .find(
          (a) =>
            a instanceof CSSAnimation &&
            a.animationName.includes("dock-sheet-out"),
        );
      if (!motion?.effect) return;
      observer.disconnect();
      motion.pause();
      motion.currentTime =
        Number(motion.effect.getComputedTiming().endTime) - 1;
    });
    observer.observe(el, { attributeFilter: ["class"] });
    return el;
  });
  await page.keyboard.press("Escape");
  await git.click();
  await expect(page.getByTestId("workspace-dock-section")).toHaveAttribute(
    "data-section",
    "git",
  );
  expect(await sheet.evaluate((el, previous) => el === previous, exiting)).toBe(
    true,
  );
  await close.focus();
  await page.keyboard.press("Escape");
  await expect(sheet).toHaveCount(0);
  await expect(git).toBeFocused();
});

test("initial narrow hydration stays closed and reduced-motion reopen supports Escape", async ({
  page,
}) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto(fixture);
  await expect(page.getByTestId("workspace-shell")).toBeVisible();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  const files = page.getByRole("button", { name: "Files", exact: true });
  await files.focus();
  await page.keyboard.press("Enter");
  const sheet = page.getByRole("dialog", { name: "Workspace dock" });
  await expect(sheet).toBeVisible();
  expect(await sheet.evaluate((el) => getComputedStyle(el).animationName)).toBe(
    "none",
  );
  expect((await sheet.boundingBox())!.width).toBe(390);
  await page.keyboard.press("Escape");
  await expect(sheet).toHaveCount(0);
  await expect(files).toBeFocused();
});
