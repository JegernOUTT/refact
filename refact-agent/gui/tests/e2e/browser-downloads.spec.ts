import { expect, test } from "@playwright/test";

const paneWidth = 240;
test.use({ deviceScaleFactor: 1.8 });

test("overflow opens and keeps downloads visible in a 240 px browser pane", async ({
  page,
}) => {
  await page.route("**/v1/**", (route) => route.abort());
  await page.goto("/tests/e2e/browser-downloads.html");
  const toolbar = page.getByRole("toolbar", { name: "Browser toolbar" });
  const menu = toolbar.getByRole("button", {
    name: "Browser menu",
    exact: true,
  });
  await expect(menu).toBeVisible();
  expect(await page.evaluate(() => window.devicePixelRatio)).toBeCloseTo(1.8);
  expect((await page.getByTestId("fixture-pane").boundingBox())?.width).toBe(
    paneWidth,
  );
  await expect(
    toolbar.getByRole("button", { name: "Downloads", exact: true }),
  ).toHaveCount(0);
  expect(await toolbar.evaluate((el) => el.scrollWidth - el.clientWidth)).toBe(
    0,
  );

  await menu.click();
  await page.getByRole("menuitem", { name: "Downloads", exact: true }).click();
  await expect(page.getByRole("menu")).toHaveCount(0);
  const bubble = page.getByRole("region", { name: "Downloads", exact: true });
  await expect(bubble.getByText("sample.pdf", { exact: true })).toBeVisible();
  await expect(
    bubble.getByRole("button", { name: "Close downloads" }),
  ).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(bubble).toHaveCount(0);
  await expect(menu).toBeFocused();
});

test("the overflow menu gets focus back even when the toolbar Downloads trigger is visible", async ({
  page,
}) => {
  await page.route("**/v1/**", (route) => route.abort());
  await page.goto("/tests/e2e/browser-downloads.html?wide");
  const menu = page.getByRole("button", { name: "Browser menu", exact: true });
  await expect(
    page.getByRole("button", { name: "Downloads", exact: true }),
  ).toBeVisible();
  await menu.click();
  await page.getByRole("menuitem", { name: "Downloads", exact: true }).click();
  await expect(page.getByText("sample.pdf", { exact: true })).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(menu).toBeFocused();
});

test("the first snapshot does not announce old completed downloads", async ({
  page,
}) => {
  await page.route("**/v1/**", (route) => route.abort());
  await page.goto("/tests/e2e/browser-downloads.html?wide");
  const downloads = page.getByRole("button", {
    name: "Downloads",
    exact: true,
  });
  await expect(downloads).toBeVisible();
  await expect(downloads).not.toHaveAccessibleDescription(/new completed/);
});

test("Find from the overflow menu focuses the search field and Escape returns focus", async ({
  page,
}) => {
  await page.route("**/v1/**", (route) => route.abort());
  await page.goto("/tests/e2e/browser-downloads.html");
  const menu = page.getByRole("button", { name: "Browser menu", exact: true });
  await menu.click();
  await page.getByRole("menuitem", { name: "Find…", exact: true }).click();
  const searchbox = page.getByRole("searchbox", { name: "Find in page" });
  await expect(searchbox).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(searchbox).toHaveCount(0);
  await expect(menu).toBeFocused();
});
