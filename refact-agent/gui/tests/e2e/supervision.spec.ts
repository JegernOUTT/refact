import { test, expect } from "@playwright/test";

for (const width of [340, 1280]) {
  test(`Attention remains reachable in all transcript modes at ${width}px`, async ({
    page,
  }) => {
    await page.setViewportSize({ width, height: 900 });
    await page.goto("/tests/e2e/route-showcase.html?route=chat&supervision=1");
    const agents = page.getByRole("button", { name: "Agents", exact: true });
    const display = page.getByTestId("chat-presentation-toggle");
    for (const mode of ["detailed", "focus", "standard"]) {
      await display.click();
      await page.getByTestId(`chat-presentation-${mode}`).click();
      await expect(display).toHaveAttribute("data-presentation", mode);
      await expect(agents).toBeVisible();
      await expect(
        page.getByRole("region", { name: "Agent activity" }),
      ).toHaveCount(0);
    }
    await agents.click();
    const primary = page.getByRole("button", {
      name: "Attention",
      exact: true,
    });
    await expect(primary).toHaveAccessibleDescription("2 waiting");
    await primary.click();
    const inbox = page.getByRole("region", { name: "Attention queue" });
    await expect(inbox).toBeVisible();
    const entries = inbox.locator("[data-question-id]");
    await expect(entries).toHaveCount(2);
    await expect(entries.first()).toContainText("Keep existing date formats?");
    await expect(entries.first()).toContainText("blocks 2 runs");
    await expect(
      entries.first().getByRole("button", { name: /Open question/ }),
    ).toBeEnabled();
    await expect(
      entries.last().getByRole("button", { name: /Open question/ }),
    ).toBeDisabled();
    await expect(primary).toBeVisible();
    await page
      .getByRole("button", { name: "Project work", exact: true })
      .click();
    await expect(
      page.getByText("Queued board", { exact: true }).first(),
    ).toBeVisible();
    const work = page.getByRole("region", { name: "Project work" });
    const search = work.getByRole("searchbox", { name: "Search loaded work" });
    await search.fill("nonexistent task");
    await expect(work.getByText("No loaded work matches")).toBeVisible();
    await search.clear();
    await work.getByRole("button", { name: "Investigate" }).click();
    const ladder = work.getByRole("list", { name: "Evidence ladder" });
    await expect(ladder.locator('[data-step="run"]')).toHaveAttribute(
      "data-status",
      "pending",
    );
    await expect(ladder.locator('[data-status="passed"]')).toHaveCount(0);
    await work.getByText("Timeline", { exact: true }).click();
    await expect(
      work.getByRole("region", { name: "Activity timeline" }),
    ).toContainText("Queued board");
    await primary.click();
    await expect(inbox).toBeVisible();
    const submissionRequests: string[] = [];
    page.on("request", (request) => {
      if (
        request.method() === "POST" &&
        request.postData()?.includes("submit_question_response")
      )
        submissionRequests.push(request.url());
    });
    await entries
      .first()
      .getByRole("button", { name: /Open question/ })
      .click();
    const card = page.locator(
      '[data-pending-question-chat-id="showcase-chat"][data-pending-question-tool-call-id="call-expiry"]',
    );
    await expect(card).toBeVisible();
    await expect(card).toContainText("Keep existing date formats?");
    await expect(card).toBeInViewport();
    expect(submissionRequests).toEqual([]);
    expect(
      await page.evaluate(
        () => document.documentElement.scrollWidth <= innerWidth,
      ),
    ).toBe(true);
  });
}
