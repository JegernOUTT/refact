import { expect, test, type Page } from "@playwright/test";
import { configureBuddyFixtureBus } from "./buddy-event-bus-fixture";

const ROUTE = "/tests/e2e/route-showcase.html?route=buddy&operator=enabled";

async function openApprovalsError(page: Page) {
  await configureBuddyFixtureBus(page, {
    "buddy.approvals": { status: "unavailable" },
  });
  await page.route("**/*", async (route) => {
    const url = new URL(route.request().url());
    if (url.pathname.startsWith("/v1/"))
      return route.fulfill({ status: 503, json: { detail: "fixture only" } });
    return route.continue();
  });
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto(ROUTE);
  await expect(page.getByTestId("buddy-home-approvals")).toBeVisible();
}

test.describe("Buddy native approval Retry reachability", () => {
  for (const width of [360, 1280]) {
    test(`Retry is clickable at ${width}px`, async ({ page }) => {
      await openApprovalsError(page);
      await page.setViewportSize({ width, height: 900 });

      const retry = page
        .getByTestId("buddy-home-approvals")
        .getByRole("button", { name: "Retry", exact: true });
      await expect(retry).toBeVisible();
      await retry.click({ trial: true });

      const hitTarget = await retry.evaluate((button) => {
        const rect = button.getBoundingClientRect();
        const target = document.elementFromPoint(
          rect.left + rect.width / 2,
          rect.top + rect.height / 2,
        );
        return target === button || button.contains(target);
      });
      expect(hitTarget).toBe(true);
    });
  }
});
