import { expect, test } from "@playwright/test";

const route =
  "/tests/e2e/route-showcase.html?route=chat&deferred-history-layout";

for (const width of [1000, 360]) {
  test(`loaded history uses the transcript column at ${width}px`, async ({
    page,
  }) => {
    await page.setViewportSize({ width, height: 900 });
    await page.goto(route);

    const thought = page.getByTestId("reasoning-content");
    const tool = page.getByTestId("exec-tool-card");
    const summary = page.getByTestId("summarization-card");
    for (const row of [thought, tool, summary]) {
      await expect(row).toBeVisible();
      const widthDifference = await row.evaluate((element) => {
        const column = element.closest('[data-testid="chat-virtuoso-item"]');
        if (!column) throw new Error("Expected a virtualized transcript row");
        return Math.abs(
          column.getBoundingClientRect().width -
            element.getBoundingClientRect().width,
        );
      });
      expect(widthDifference).toBeLessThan(1);
    }

    for (const row of [thought, tool]) {
      const target = row.getByTestId("transcript-target");
      const clipped = await target.evaluate(
        (element) => element.scrollWidth > element.clientWidth,
      );
      expect(clipped).toBe(width === 360);
    }
  });
}
