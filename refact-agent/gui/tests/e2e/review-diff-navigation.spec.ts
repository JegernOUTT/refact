import { expect, test } from "@playwright/test";

test("Review diff fills its pane and exposes keyboard hunk and comment navigation", async ({
  page,
}) => {
  await page.goto("/tests/e2e/review-canvas.html");
  await page.getByRole("radio", { name: /^Changes/ }).press("Space");
  const host = page
    .getByTestId("review-diff-editors")
    .filter({ visible: true });
  await expect(host).toBeVisible();
  await expect(
    page.getByRole("list", { name: "Changed files" }).getByRole("button"),
  ).toHaveCount(1);
  await expect(
    page.getByRole("group", { name: "Diff hunks" }).getByRole("status"),
  ).toHaveText("1 / 2 changes");
  await page
    .getByRole("button", { name: "Next change", exact: true })
    .press("Enter");
  await expect(
    page.getByRole("group", { name: "Diff hunks" }).getByRole("status"),
  ).toHaveText("2 / 2 changes");
  await page
    .getByRole("button", { name: "Previous change", exact: true })
    .press("Enter");
  await expect(
    page.getByRole("group", { name: "Diff hunks" }).getByRole("status"),
  ).toHaveText("1 / 2 changes");
  const geometry = await host.evaluate((node) => {
    const pane = node.parentElement!.parentElement!;
    return {
      bottom: node.getBoundingClientRect().bottom,
      paneBottom: pane.getBoundingClientRect().bottom,
      height: node.getBoundingClientRect().height,
      paneHeight: pane.getBoundingClientRect().height,
    };
  });
  expect(geometry.height).toBeGreaterThan(geometry.paneHeight * 0.65);
  expect(Math.abs(geometry.bottom - geometry.paneBottom)).toBeLessThan(2);
  await page
    .getByRole("button", { name: "Next comment", exact: true })
    .press("Enter");
  await expect(
    page.locator('[data-review-thread-id="thread-1"][data-active="true"]'),
  ).toBeVisible();
  await page.evaluate(() => window.__reviewFixture?.publishTopic());
  await expect(page.getByRole("radio", { name: /^Changes/ })).toBeChecked();
});

test("unchanged files remain separate from changed files when shown and selected", async ({
  page,
}) => {
  await page.goto("/tests/e2e/review-canvas.html");
  await page.getByRole("radio", { name: /^Changes/ }).press("Space");
  const changed = page.getByRole("list", {
    name: "Changed files",
    exact: true,
  });
  const unchanged = page.getByRole("list", {
    name: "Unchanged files",
    exact: true,
  });
  await expect(changed.getByRole("button")).toHaveCount(1);
  await expect(unchanged).toHaveCount(0);
  await page.getByRole("button", { name: "More review options" }).click();
  await page.getByRole("menuitem", { name: "Show unchanged files" }).click();
  await expect(changed.getByRole("button")).toHaveCount(1);
  await expect(changed.getByRole("button")).toHaveAttribute(
    "aria-label",
    "src/parse.ts",
  );
  await expect(unchanged.getByRole("button")).toHaveCount(1);
  const readme = unchanged.getByRole("button", {
    name: "README.md",
    exact: true,
  });
  await readme.click();
  await expect(readme).toHaveAttribute("aria-current", "true");
  await page.getByRole("button", { name: "More review options" }).click();
  await page.getByRole("menuitem", { name: "Hide unchanged files" }).click();
  await expect(unchanged).toHaveCount(0);
  await expect(
    page.getByRole("heading", { name: "Unchanged files" }),
  ).toHaveCount(0);
  await expect(changed.getByRole("button")).toHaveCount(1);
  await expect(changed.getByRole("button")).toHaveAttribute(
    "aria-current",
    "true",
  );
  await expect(page.locator('[class*="_filePath_"]')).toHaveText(
    "src/parse.ts",
  );
  await expect(
    page.getByTestId("review-diff-editors").filter({ visible: true }),
  ).toBeVisible();
});

test("long files restore scroll and traverse cross-file and historical comments", async ({
  page,
}) => {
  await page.goto("/tests/e2e/review-canvas.html?diffNavigation=1");
  await page.getByRole("radio", { name: /^Changes/ }).press("Space");
  await page.getByRole("radio", { name: "Split" }).locator("..").click();
  const files = page.getByRole("list", { name: "Changed files" });
  await expect(files.getByRole("button")).toHaveCount(2);
  const host = page
    .getByTestId("review-diff-editors")
    .filter({ visible: true });
  const shared = () => host.locator(".cm-mergeView");

  await expect(host.getByText("97 unchanged lines").first()).toBeVisible();
  await expect(host.getByRole("deletion").first()).toBeInViewport();
  await files
    .getByRole("button", { name: "src/parse.ts", exact: true })
    .click();
  await expect
    .poll(() => shared().evaluate((node) => node.scrollTop))
    .toBeGreaterThan(800);
  const beforeWheel = await shared().evaluate((node) => node.scrollTop);
  await shared().hover();
  await page.mouse.wheel(0, -700);
  await expect
    .poll(() => shared().evaluate((node) => node.scrollTop))
    .toBeLessThan(beforeWheel);
  const savedTop = await shared().evaluate(
    (node) =>
      new Promise<number>((resolve) => {
        let previous = node.scrollTop;
        let stableFrames = 0;
        const measure = () => {
          const top = node.scrollTop;
          stableFrames = top === previous ? stableFrames + 1 : 0;
          previous = top;
          if (stableFrames >= 5) resolve(top);
          else requestAnimationFrame(measure);
        };
        requestAnimationFrame(measure);
      }),
  );
  await files.getByRole("button", { name: "README.md", exact: true }).click();
  await expect(
    files.getByRole("button", { name: "README.md", exact: true }),
  ).toHaveAttribute("aria-current", "true");
  await expect(host.getByText("97 unchanged lines").first()).toBeVisible();
  await files
    .getByRole("button", { name: "src/parse.ts", exact: true })
    .click();
  await expect
    .poll(() => shared().evaluate((node) => node.scrollTop))
    .toBe(savedTop);
  await page.evaluate(() => window.__reviewFixture?.publishTopic());
  await expect
    .poll(() => shared().evaluate((node) => node.scrollTop))
    .toBe(savedTop);
  const settled = await host.evaluate(
    (root) =>
      new Promise<{ shared: number; panes: number[] }>((resolve) => {
        let frames = 5;
        const measure = () => {
          if (--frames === 0)
            resolve({
              shared:
                root.querySelector<HTMLElement>(".cm-mergeView")?.scrollTop ??
                -1,
              panes: Array.from(
                root.querySelectorAll<HTMLElement>(".cm-scroller"),
                (node) => node.scrollTop,
              ),
            });
          else requestAnimationFrame(measure);
        };
        requestAnimationFrame(measure);
      }),
  );
  expect(settled).toEqual({ shared: savedTop, panes: [0, 0] });
  await page
    .getByRole("button", { name: "Next change", exact: true })
    .press("Enter");
  await expect(
    page.getByRole("group", { name: "Diff hunks" }).getByRole("status"),
  ).toHaveText("2 / 2 changes");
  await page
    .getByRole("button", { name: "Next comment", exact: true })
    .press("Enter");
  await expect(
    files.getByRole("button", { name: "README.md", exact: true }),
  ).toHaveAttribute("aria-current", "true");
  await expect(
    page.locator(
      '[data-review-thread-id="readme-comment"][data-active="true"]',
    ),
  ).toBeVisible();
  await page
    .getByRole("button", { name: "Next comment", exact: true })
    .press("Enter");
  await expect(
    page.getByRole("region", { name: "Historical comment" }),
  ).toContainText("without guessing a line");
  await expect(
    page.locator(
      '[data-review-thread-id="stalled-comment"][data-active="true"]',
    ),
  ).toBeVisible();
  await page
    .getByRole("button", { name: "Next comment", exact: true })
    .press("Enter");
  await expect(
    files.getByRole("button", { name: "src/parse.ts", exact: true }),
  ).toHaveAttribute("aria-current", "true");
  await expect(
    page.locator('[data-review-thread-id="thread-1"][data-active="true"]'),
  ).toBeVisible();
});

test("shows an empty unchanged-files item when every file changed", async ({
  page,
}) => {
  await page.goto("/tests/e2e/review-canvas.html?diffNavigation=1");
  await page.getByRole("radio", { name: /^Changes/ }).press("Space");
  await page.getByRole("button", { name: "More review options" }).click();
  await page.getByRole("menuitem", { name: "Show unchanged files" }).click();
  const unchanged = page.getByRole("list", {
    name: "Unchanged files",
    exact: true,
  });
  await expect(unchanged.getByRole("listitem")).toHaveText(
    "No unchanged files.",
  );
  await expect(unchanged.getByRole("button")).toHaveCount(0);
});

test("split panes share wheel, hunk and discussion scrolling", async ({
  page,
}) => {
  await page.goto("/tests/e2e/review-canvas.html?diffNavigation=1");
  await page.getByRole("radio", { name: /^Changes/ }).press("Space");
  await page.getByRole("radio", { name: "Split" }).locator("..").click();
  const host = page
    .getByTestId("review-diff-editors")
    .filter({ visible: true });
  const panes = host.locator(".cm-scroller");
  await expect(panes).toHaveCount(2);
  await page.getByRole("button", { name: "Expand all", exact: true }).click();
  await expect(
    page.getByRole("button", { name: "Collapse unchanged", exact: true }),
  ).toBeVisible();
  const shared = host.locator(".cm-mergeView");
  const top = () => shared.evaluate((node) => node.scrollTop);
  const base = host.getByRole("textbox", { name: /^Base/ });
  const head = host.getByRole("textbox", { name: /^Head/ });
  const together = async (label: string) => {
    await expect
      .poll(() =>
        panes.evaluateAll((nodes) => nodes.map((node) => node.scrollTop)),
      )
      .toEqual([0, 0]);
    console.log(`${label}: ${await top()}`);
  };
  await expect
    .poll(() =>
      shared.evaluate((node) => node.scrollHeight > node.clientHeight),
    )
    .toBe(true);
  await shared.evaluate((node) => {
    node.scrollTop = 0;
  });
  await expect.poll(top).toBe(0);
  await together("expanded");
  const box = await shared.boundingBox();
  if (!box) throw new Error("the shared diff scroller has no layout box");
  await page.mouse.move(box.x + box.width * 0.75, box.y + box.height / 2);
  await page.mouse.wheel(0, 600);
  await expect.poll(top).toBeGreaterThan(0);
  await together("right wheel");
  const afterRight = await top();
  await page.mouse.move(box.x + box.width * 0.25, box.y + box.height / 2);
  await page.mouse.wheel(0, -300);
  await expect.poll(top).toBeLessThan(afterRight);
  await expect.poll(top).toBeGreaterThan(0);
  await together("left wheel");
  const removed = base.getByRole("deletion").filter({ hasText: "remove" });
  const added = head.getByRole("insertion").filter({ hasText: "added" });
  await expect(added).not.toBeInViewport();
  await page.getByRole("button", { name: "Next change", exact: true }).click();
  await expect(
    page.getByRole("group", { name: "Diff hunks" }).getByRole("status"),
  ).toHaveText("2 / 2 changes");
  await expect(removed).toBeInViewport();
  await expect(added).toBeInViewport();
  await together("next change");
  await page
    .getByRole("button", { name: "Previous change", exact: true })
    .click();
  await expect(
    page.getByRole("group", { name: "Diff hunks" }).getByRole("status"),
  ).toHaveText("1 / 2 changes");
  await expect(
    base.getByRole("deletion").filter({ hasText: "old" }),
  ).toBeInViewport();
  await expect(
    head.getByRole("insertion").filter({ hasText: "new" }),
  ).toBeInViewport();
  await together("previous change");
  await shared.evaluate((node) => {
    node.scrollTop = 0;
  });
  const discussion = page.locator('[data-review-thread-id="readme-comment"]');
  await expect(discussion.first()).not.toBeInViewport();
  await page.getByRole("button", { name: "Next comment", exact: true }).click();
  await expect(
    page.locator(
      '[data-review-thread-id="readme-comment"][data-active="true"]',
    ),
  ).toBeInViewport();
  await together("discussion");
});

test("expand and collapse keep keyboard focus on the toggle", async ({
  page,
}) => {
  await page.goto("/tests/e2e/review-canvas.html?diffNavigation=1");
  await page.getByRole("radio", { name: /^Changes/ }).press("Space");
  const host = page
    .getByTestId("review-diff-editors")
    .filter({ visible: true });
  await expect(host.getByText("97 unchanged lines").first()).toBeVisible();
  await page.getByRole("button", { name: "Expand all", exact: true }).focus();
  await page.keyboard.press("Enter");
  await expect(
    page.getByRole("button", { name: "Collapse unchanged", exact: true }),
  ).toBeFocused();
  await expect(host.getByText("97 unchanged lines")).toHaveCount(0);
  await page.keyboard.press("Enter");
  await expect(
    page.getByRole("button", { name: "Expand all", exact: true }),
  ).toBeFocused();
  await expect(host.getByText("97 unchanged lines").first()).toBeVisible();
});
