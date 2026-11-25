import { expect, test, type Locator, type Page } from "@playwright/test";

type Box = { x: number; y: number; width: number; height: number };

async function box(locator: Locator): Promise<Box> {
  const found = await locator.boundingBox();
  if (!found) throw new Error("element has no layout box");
  return found;
}

const overlap = (a: Box, b: Box) =>
  Math.min(a.x + a.width, b.x + b.width) - Math.max(a.x, b.x) > 0.5 &&
  Math.min(a.y + a.height, b.y + b.height) - Math.max(a.y, b.y) > 0.5;

async function openFind(page: Page) {
  await page.evaluate(() =>
    (
      window as unknown as {
        __overlayCommands: { dispatch: (command: string) => boolean };
      }
    ).__overlayCommands.dispatch("find"),
  );
  const find = page.getByRole("group", { name: "Find controls" });
  await expect(find).toBeVisible();
  return find;
}

async function hitsItself(control: Locator) {
  await control.scrollIntoViewIfNeeded();
  return control.evaluate((element) => {
    const rect = element.getBoundingClientRect();
    const hit = document.elementFromPoint(
      rect.left + rect.width / 2,
      rect.top + rect.height / 2,
    );
    return hit !== null && element.contains(hit);
  });
}

const requests = (page: Page) =>
  page.evaluate(
    () =>
      (window as unknown as { __overlayRequests: { path: string }[] })
        .__overlayRequests,
  );

test("Find and the info bars share the overlay of a 240 px pane without covering each other", async ({
  page,
}) => {
  await page.setViewportSize({ width: 800, height: 600 });
  await page.goto("/tests/e2e/browser-shell-overlay.html");
  const upload = page.getByRole("group", { name: "File upload request" });
  const agent = page.getByRole("group", { name: "Agent activity" });
  await expect(upload).toBeVisible();
  await expect(agent).toBeVisible();
  const find = await openFind(page);

  await expect(
    find.getByRole("button", { name: "Find options" }),
  ).toBeVisible();
  await expect(find.getByRole("button", { name: "Match case" })).toBeHidden();

  const bars = [find, agent, upload];
  const boxes = await Promise.all(bars.map(box));
  for (let a = 0; a < boxes.length; a += 1)
    for (let b = a + 1; b < boxes.length; b += 1)
      expect(overlap(boxes[a], boxes[b])).toBe(false);
  expect(boxes[0].y).toBeLessThan(boxes[1].y);

  for (const control of [
    find.getByRole("searchbox", { name: "Find in page" }),
    find.getByRole("button", { name: "Close find" }),
    agent.getByRole("button", { name: "Take over" }),
    upload.getByRole("button", { name: "Choose files…" }),
    upload.getByRole("button", { name: "Cancel" }),
  ])
    expect(await hitsItself(control)).toBe(true);

  await upload.getByRole("button", { name: "Cancel" }).click();
  await expect
    .poll(async () => (await requests(page)).map((request) => request.path))
    .toContain("/v1/browser/project/chooser/cancel");
  await find.getByRole("button", { name: "Close find" }).click();
  await expect(find).toHaveCount(0);
});

test("Find shows its options inline in a wide pane", async ({ page }) => {
  await page.setViewportSize({ width: 800, height: 600 });
  await page.goto("/tests/e2e/browser-shell-overlay.html?width=600");
  const find = await openFind(page);
  await expect(find.getByRole("button", { name: "Match case" })).toBeVisible();
  await expect(find.getByRole("button", { name: "Find options" })).toBeHidden();
  const findBox = await box(find);
  const agentBox = await box(
    page.getByRole("group", { name: "Agent activity" }),
  );
  expect(overlap(findBox, agentBox)).toBe(false);
  expect(findBox.x + findBox.width).toBeGreaterThan(
    agentBox.x + agentBox.width - 16,
  );
});

test("the overlay stays inside a short pane and scrolls to its last notice", async ({
  page,
}) => {
  await page.setViewportSize({ width: 800, height: 600 });
  await page.goto("/tests/e2e/browser-shell-overlay.html?notices=12");
  await openFind(page);
  const last = page.getByText("Fixture notice 12");
  await expect(last).toBeAttached();
  const overlay = last.locator(
    "xpath=ancestor::div[contains(@class, 'overlay')][1]",
  );
  const content = overlay.locator("xpath=..");
  const overlayBox = await box(overlay);
  const contentBox = await box(content);
  expect(overlayBox.y).toBeGreaterThanOrEqual(contentBox.y - 0.5);
  expect(overlayBox.y + overlayBox.height).toBeLessThanOrEqual(
    contentBox.y + contentBox.height + 0.5,
  );
  const scroll = await overlay.evaluate((element) => ({
    height: element.scrollHeight,
    client: element.clientHeight,
  }));
  expect(scroll.height).toBeGreaterThan(scroll.client);
  await overlay.evaluate((element) => {
    element.scrollTop = element.scrollHeight;
  });
  const lastBox = await box(last);
  expect(lastBox.y + lastBox.height).toBeLessThanOrEqual(
    contentBox.y + contentBox.height + 0.5,
  );
  expect(lastBox.y).toBeGreaterThanOrEqual(contentBox.y - 0.5);
});
