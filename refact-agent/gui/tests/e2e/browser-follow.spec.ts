import { expect, test, type Locator, type Page } from "@playwright/test";

type Box = { x: number; y: number; width: number; height: number };

const EDGE = 0.5;

async function box(locator: Locator): Promise<Box> {
  const found = await locator.boundingBox();
  if (!found) throw new Error("element has no layout box");
  return found;
}

const inside = (inner: Box, outer: Box) =>
  inner.x >= outer.x - EDGE &&
  inner.y >= outer.y - EDGE &&
  inner.x + inner.width <= outer.x + outer.width + EDGE &&
  inner.y + inner.height <= outer.y + outer.height + EDGE;

const overlap = (a: Box, b: Box) =>
  Math.min(a.x + a.width, b.x + b.width) - Math.max(a.x, b.x) > EDGE &&
  Math.min(a.y + a.height, b.y + b.height) - Math.max(a.y, b.y) > EDGE;

async function openPane(page: Page, width: number, state: string) {
  await page.setViewportSize({ width: 1000, height: 700 });
  await page.goto(
    `/tests/e2e/browser-follow.html?width=${width}&state=${state}`,
  );
  const pane = page.getByTestId("fixture-pane");
  await pane.evaluate((element, size) => {
    (element as HTMLElement).style.width = `${size}px`;
  }, width);
  return pane;
}

async function expectBarFits(pane: Locator, bar: Locator) {
  await expect(bar).toBeVisible();
  const paneBox = await box(pane);
  const barBox = await box(bar);
  expect(inside(barBox, paneBox)).toBe(true);
  expect(
    await bar.evaluate((element) => element.scrollWidth - element.clientWidth),
  ).toBeLessThanOrEqual(0);
  const buttons = await bar.getByRole("button").all();
  expect(buttons.length).toBeGreaterThan(0);
  const boxes: Box[] = [];
  for (const button of buttons) {
    await expect(button).toBeVisible();
    const buttonBox = await box(button);
    expect(inside(buttonBox, barBox)).toBe(true);
    expect(
      await button.evaluate((element) => [
        element.scrollWidth - element.clientWidth,
        element.scrollHeight - element.clientHeight,
      ]),
    ).toEqual([0, 0]);
    boxes.push(buttonBox);
  }
  for (let a = 0; a < boxes.length; a += 1)
    for (let b = a + 1; b < boxes.length; b += 1)
      expect(overlap(boxes[a], boxes[b])).toBe(false);
  const surface = pane.getByRole("region", { name: "Browser tab" });
  expect(
    await surface.evaluate(
      (element) => element.scrollWidth - element.clientWidth,
    ),
  ).toBeLessThanOrEqual(0);
}

for (const width of [240, 320, 600]) {
  test.describe(`follow-the-agent bars in a ${width}px pane`, () => {
    test("the activity bar keeps its actions inside the pane", async ({
      page,
    }) => {
      const pane = await openPane(page, width, "acting");
      const bar = page.getByRole("group", { name: "Agent activity" });
      await expectBarFits(pane, bar);
      await expect(
        bar.getByRole("button", { name: "Stop following" }),
      ).toBeVisible();
      await expect(
        bar.getByRole("button", { name: "Take over" }),
      ).toBeVisible();
      const text = bar.getByText(/^Agent: clicking the/);
      expect(inside(await box(text), await box(bar))).toBe(true);
    });

    test("the take over bar keeps Give back inside the pane", async ({
      page,
    }) => {
      const pane = await openPane(page, width, "taken");
      const bar = page.getByRole("group", { name: "Agent access" });
      await expectBarFits(pane, bar);
      await expect(
        bar.getByRole("button", { name: "Give back" }),
      ).toBeVisible();
    });

    test("the jump bar cuts a long tab title and keeps Jump inside the pane", async ({
      page,
    }) => {
      const pane = await openPane(page, width, "jump");
      const bar = page
        .getByRole("status")
        .filter({ hasText: "Agent moved to" });
      await expectBarFits(pane, bar);
      await expect(bar.getByRole("button", { name: "Jump" })).toBeVisible();
      const text = bar.getByText(/^Agent moved to An unreasonably/);
      expect(inside(await box(text), await box(bar))).toBe(true);
    });
  });
}

for (const width of [240, 360, 600]) {
  test(`the follow switch sits inside the toolbar or folds away in a ${width}px pane`, async ({
    page,
  }) => {
    const pane = await openPane(page, width, "acting");
    const toolbar = page.getByRole("toolbar", { name: "Browser toolbar" });
    const toggle = toolbar.getByRole("button", { name: "Follow agent" });
    if (width < 360) {
      await expect(toggle).toBeHidden();
      return;
    }
    await expect(toggle).toBeVisible();
    await expect(toggle).toHaveAttribute("aria-pressed", "true");
    const toolbarBox = await box(toolbar);
    expect(inside(await box(pane), toolbarBox)).toBe(false);
    expect(inside(await box(toggle), toolbarBox)).toBe(true);
    for (const other of await toolbar.getByRole("button").all()) {
      if ((await other.getAttribute("aria-label")) === "Follow agent") continue;
      expect(overlap(await box(toggle), await box(other))).toBe(false);
    }
    expect(
      await toolbar.evaluate(
        (element) => element.scrollWidth - element.clientWidth,
      ),
    ).toBeLessThanOrEqual(0);
  });
}
