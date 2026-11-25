import { test, expect } from "@playwright/test";

for (const width of [360, 1280]) {
  test(`Work discovery states and paging remain usable at ${width}px`, async ({
    page,
  }) => {
    await page.setViewportSize({ width, height: 900 });
    await page.goto("/tests/e2e/route-showcase.html?route=work");
    await expect(page.getByText("Queued board")).toBeVisible();
    await expect(page.getByText("Queued", { exact: true })).toBeVisible();
    await page.getByRole("button", { name: "Next page" }).click();
    await expect(page.getByText("Parked child")).toBeVisible();
    await expect(page.getByText("Needs attention")).toBeVisible();
    await expect(
      page.getByRole("button", { name: "Next page" }),
    ).toBeDisabled();
    await page.getByText(/File activity/).click();
    await expect(
      page.getByText(/Declared intent is not a file lock/),
    ).toBeVisible();
    await page.getByRole("button", { name: "First page" }).click();
    await expect(page.getByText("Queued board")).toBeVisible();
    expect(
      await page.evaluate(
        () => document.documentElement.scrollWidth <= innerWidth,
      ),
    ).toBe(true);
  });
}

test("Work stream gaps reset the shared bus projection without an HTTP snapshot", async ({
  page,
}) => {
  await page.goto("/tests/e2e/route-showcase.html?route=work&theme=light");
  await expect(page.getByText("Queued board")).toBeVisible();
  await page.evaluate(() =>
    (window as unknown as { __workBusGap: () => void }).__workBusGap(),
  );
  await expect(page.getByText("Fresh work")).toBeVisible();
  await expect(page.getByText("Queued board")).toHaveCount(0);
  await expect(page.getByRole("alert")).toHaveCount(0);
  const calls = await page.evaluate(
    () =>
      (
        window as unknown as {
          __routeShowcaseRequests: {
            path: string;
            method: string;
            body: { reset?: { topic: string }[] } | null;
          }[];
        }
      ).__routeShowcaseRequests,
  );
  expect(calls.filter(({ path }) => path === "/v1/event-bus")).toHaveLength(1);
  expect(
    calls.filter(
      ({ path, body }) =>
        path === "/v1/event-bus/control" &&
        body?.reset?.some(({ topic }) => topic === "work.overview"),
    ),
  ).toHaveLength(1);
  expect(calls.some(({ path }) => /^\/v1\/work(?:\/|$)/.test(path))).toBe(
    false,
  );
});
