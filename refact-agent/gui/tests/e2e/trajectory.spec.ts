import { expect, test, type Page } from "@playwright/test";

async function open(page: Page, width: number, light = false) {
  await page.setViewportSize({ width, height: 844 });
  await page.goto(`/tests/e2e/trajectory.html${light ? "?light" : ""}`);
  await expect(
    page.getByText("The isolated case passed.", { exact: false }),
  ).toBeVisible();
}
async function search(page: Page, text: string) {
  await page.keyboard.press("/");
  const input = page.getByRole("combobox", { name: "Search the conversation" });
  await expect(input).toBeFocused();
  await input.fill(text);
  await expect(page.getByRole("option").first()).toContainText(text);
  await input.press("Enter");
}
const child = '[data-nested-call-id="audit-4_0"]';
async function stream(page: Page) {
  await page.evaluate(() =>
    window.dispatchEvent(new Event("trajectory-stream")),
  );
}
for (const reducedMotion of ["reduce", "no-preference"] as const) {
  test(`Find reveals an early nested call and holds the reading anchor (${reducedMotion})`, async ({
    page,
  }) => {
    await page.emulateMedia({ reducedMotion });
    await open(page, 390);
    const scroller = page.locator("[data-virtuoso-scroller]");
    const target = page.locator(child);
    await expect(target).toHaveCount(0);
    await search(page, "openai_chat.rs");
    await expect(target).toBeFocused();
    await expect(target.locator(":scope > button")).toHaveAttribute(
      "aria-expanded",
      "true",
    );
    await expect(target).toContainText("lines 74–91");
    const top = () => target.evaluate((el) => el.getBoundingClientRect().top);
    const before = await top();
    expect(before).toBeGreaterThanOrEqual(30);
    expect(before).toBeLessThan(90);
    const peakDrift = await target.evaluate(async (node, start) => {
      let peak = 0;
      for (let frame = 0; frame < 30; frame++) {
        if (frame < 12) window.dispatchEvent(new Event("trajectory-stream"));
        await new Promise(requestAnimationFrame);
        if (!node.isConnected) throw new Error("Selected call was recycled");
        peak = Math.max(
          peak,
          Math.abs(node.getBoundingClientRect().top - start),
        );
      }
      return peak;
    }, before);
    expect(peakDrift).toBeLessThan(1.5);
    expect(Math.abs((await top()) - before)).toBeLessThan(1.5);
    await page
      .getByRole("button", { name: "Return to previous location" })
      .click();
    await expect(
      page.getByText("Workspace tests are still running.").last(),
    ).toBeInViewport();
    await expect
      .poll(() =>
        scroller.evaluate(
          (el) => el.scrollHeight - el.scrollTop - el.clientHeight,
        ),
      )
      .toBeLessThan(2);
  });
}

for (const reducedMotion of ["reduce", "no-preference"] as const) {
  test(`The live strip and caret follow real stream state (${reducedMotion})`, async ({
    page,
  }) => {
    await page.emulateMedia({ reducedMotion });
    await open(page, 390);
    const scroller = page.locator('[data-virtuoso-scroller="true"]');
    const tail = page.getByTestId("trajectory-tail");
    const follow = page.getByTestId("trajectory-follow");
    const caret = page.locator(
      "[data-assistant-prose][data-streaming] > div > p:last-child",
    );
    await expect(tail).toBeInViewport();
    await expect(tail).toContainText("sage-09 · Writing a reply");
    await expect(caret).toHaveCount(1);
    const motion = reducedMotion === "no-preference";
    expect(
      await caret.evaluate(
        (el) => getComputedStyle(el, "::after").animationPlayState,
      ),
    ).toBe(motion ? "running" : "paused");
    const animated = () =>
      tail.evaluate((el) =>
        el
          .getAnimations({ subtree: true })
          .some((animation) => animation.playState === "running"),
      );
    expect(await animated()).toBe(motion);
    const gap = () =>
      scroller.evaluate(
        (el) => el.scrollHeight - el.clientHeight - el.scrollTop,
      );
    await stream(page);
    await expect(caret).toContainText("Workspace tests are still running.");
    await expect.poll(gap).toBeLessThan(2);
    await scroller.hover();
    await page.mouse.wheel(0, -420);
    await expect(follow).toBeVisible();
    await expect(follow).toContainText("sage-09 · Writing a reply");
    await expect.poll(gap).toBeGreaterThan(350);
    const top = await scroller.evaluate((el) => el.scrollTop);
    await stream(page);
    await expect.poll(gap).toBeGreaterThan(650);
    expect(
      Math.abs((await scroller.evaluate((el) => el.scrollTop)) - top),
    ).toBeLessThan(2);
    await follow.getByRole("button", { name: "Follow stream" }).click();
    await expect.poll(gap).toBeLessThan(2);
    await expect(follow).toHaveCount(0);
    await stream(page);
    await expect(tail).toBeInViewport();
    await scroller.hover();
    await page.mouse.wheel(0, -430);
    await expect(follow).toBeVisible();
    await page.evaluate(() =>
      window.dispatchEvent(new Event("trajectory-finish")),
    );
    await expect(tail).toHaveCount(0);
    await expect(caret).toHaveCount(0);
    await expect(follow).toContainText("Latest messages");
    await expect(follow.getByTestId("logo-animation")).toHaveCount(0);
    await follow.getByRole("button", { name: "Jump to latest" }).click();
    await expect.poll(gap).toBeLessThan(2);
  });
}
test("retiring the streaming indicator does not move the last reply", async ({
  page,
}) => {
  await open(page, 390);
  const last = page.locator('[data-chat-scroll-anchor-key="tail"]');
  await expect(last).toBeInViewport();
  await expect(page.getByTestId("trajectory-tail")).toBeInViewport();
  await page.evaluate(async () => {
    for (let i = 0; i < 12; i++) await new Promise(requestAnimationFrame);
  });
  const samples = await last.evaluate(async (node) => {
    const top = () => node.getBoundingClientRect().bottom;
    const positions = [top()];
    window.dispatchEvent(new Event("trajectory-finish"));
    for (let n = 0; n < 15; n++) {
      await new Promise(requestAnimationFrame);
      positions.push(top());
    }
    return positions;
  });
  await expect(page.getByTestId("trajectory-tail")).toHaveCount(0);
  expect(
    Math.max(...samples) - Math.min(...samples),
    JSON.stringify(samples),
  ).toBeLessThan(2);
});

test("scroll gestures cannot detach a short conversation before it overflows", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1080, height: 1150 });
  await page.goto("/tests/e2e/trajectory.html");
  const scroller = page.locator('[data-virtuoso-scroller="true"]');
  const tail = page.getByTestId("trajectory-tail");
  await expect(tail).toBeInViewport({ ratio: 1 });
  expect(
    await scroller.evaluate((el) => el.scrollHeight - el.clientHeight),
  ).toBe(0);
  await scroller.hover();
  await page.mouse.wheel(0, -200);
  await scroller.press("PageUp");
  await expect(page.getByTestId("trajectory-follow")).toHaveCount(0);
  await stream(page);
  await expect(
    page.getByText("Workspace tests are still running.").last(),
  ).toBeInViewport();
  await expect(tail).toBeInViewport({ ratio: 1 });
  await expect
    .poll(() =>
      scroller.evaluate(
        (el) => el.scrollHeight - el.scrollTop - el.clientHeight,
      ),
    )
    .toBeLessThan(2);
});
test("streamed thought becomes a static disclosure once the reply begins", async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto("/tests/e2e/trajectory.html?thinking");
  const row = page.getByTestId("reasoning-content");
  await expect(row.getByTestId("transcript-verb")).toHaveText("Thinking");
  await expect(row.getByTestId("logo-animation")).toHaveCount(1);
  await row.getByTestId("transcript-toggle").click();
  await expect(row.locator("[data-streaming-thought]")).toBeVisible();
  await stream(page);
  await expect(row.getByTestId("transcript-verb")).toHaveText("Thought");
  await expect(row.locator("[data-streaming-thought]")).toHaveCount(0);
  await expect(row.getByTestId("logo-animation")).toHaveCount(0);
  await expect(page.getByTestId("trajectory-tail")).toContainText(
    "Writing a reply",
  );
});

test("one row at small widths; real activity, roster and search controls are reachable", async ({
  page,
}) => {
  await open(page, 1024, true);
  const bar = page.locator('header[aria-label="Chat activity"]');
  await expect(bar).toContainText(/1h 01m \d+s/);
  await expect(bar).not.toContainText(
    /Paperclip attachments|Examples|Expand all|Timings|Agents|Terminals/u,
  );
  for (const width of [1024, 501, 500, 390, 320]) {
    await page.setViewportSize({ width, height: 844 });
    const layout = await bar.evaluate((el) => {
      const buttons = Array.from(el.querySelectorAll("button"), (button) =>
        button.getBoundingClientRect(),
      );
      return {
        height: el.clientHeight,
        overflow: el.scrollWidth - el.clientWidth,
        overlap: buttons.some(
          (rect, index) => index > 0 && buttons[index - 1].right > rect.left,
        ),
        centers: new Set(
          buttons.map((rect) => Math.round(rect.y + rect.height / 2)),
        ).size,
      };
    });
    expect(layout.height).toBeLessThanOrEqual(40);
    expect(layout.overflow).toBe(0);
    expect(layout.overlap).toBe(false);
    expect(layout.centers).toBe(1);
  }
  await bar.getByRole("button", { name: "Active agents: 1" }).click();
  await expect(page.getByRole("dialog")).toContainText(
    "Check the workspace build",
  );
  await page.getByRole("button", { name: "Close", exact: true }).click();
  await bar.getByRole("button", { name: "Active terminals: 1" }).click();
  await expect(page.getByRole("dialog")).toContainText("cargo test --lib");
  await page.keyboard.press("Escape");
  await bar.getByRole("button", { name: "Chat options" }).click();
  await page.getByRole("menuitem", { name: "Participants" }).click();
  const dialog = page.getByRole("dialog");
  for (const name of ["jules", "sam", "swift-51", "sage-09"])
    await expect(dialog).toContainText(name);
  await page.keyboard.press("Escape");
  await bar.getByRole("button", { name: "Find or jump" }).click();
  await expect(page.getByRole("option").first()).toContainText("Request · sam");
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Enter");
  await expect(page.locator("[data-trajectory-highlight]")).toContainText(
    "The paperclip now accepts files",
  );
});

test("sharing stays in the toolbar and uses the existing admin-only dialog", async ({
  page,
}) => {
  await page.setViewportSize({ width: 320, height: 844 });
  await page.goto("/tests/e2e/trajectory.html?session=admin");
  const bar = page.locator('header[aria-label="Chat activity"]');
  const link = bar.getByRole("button", { name: "Public link to this chat" });
  await expect(link).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Public link to this chat" }),
  ).toHaveCount(1);
  await expect(bar.getByRole("button", { name: "Share chat" })).toBeVisible();
  await link.click();
  await expect(page.getByRole("dialog", { name: "Public link" })).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(link).toBeFocused();
  await search(page, "openai_chat.rs");
  await expect(
    bar.getByRole("button", { name: "Return to previous location" }),
  ).toBeVisible();
  await expect(link).toBeInViewport();
  for (const width of [240, 320, 390, 501, 600]) {
    await page.setViewportSize({ width, height: 844 });
    const timer = bar.getByRole("button", { name: /Current work/ });
    await expect(timer).toHaveAccessibleName(/1h \d+m \d+s/);
    await expect(timer).toHaveText(width === 240 ? "1h" : /1h \d+m \d+s/, {
      useInnerText: true,
    });
    expect(
      await timer.evaluate((el) =>
        Array.from(el.querySelectorAll("span")).every(
          (span) => span.scrollWidth <= span.clientWidth + 1,
        ),
      ),
    ).toBe(true);
  }
  await page.setViewportSize({ width: 320, height: 844 });
  expect(
    await bar.evaluate((el) => {
      const buttons = Array.from(el.querySelectorAll("button"), (button) =>
        button.getBoundingClientRect(),
      );
      return (
        el.scrollWidth <= el.clientWidth &&
        buttons.every((rect, i) => !i || buttons[i - 1].right <= rect.left)
      );
    }),
  ).toBe(true);
  await page.goto("/tests/e2e/trajectory.html?session=member");
  await expect(bar).toBeVisible();
  await expect(link).toHaveCount(0);
  await expect(bar.getByRole("button", { name: "Share chat" })).toHaveCount(0);
});

test("jumping to prose leaves unrelated reasoning closed", async ({ page }) => {
  await open(page, 390);
  await search(page, "The isolated case passed");
  await expect(
    page.locator("[data-assistant-prose][data-trajectory-highlight]"),
  ).toBeFocused();
  await expect(page.getByTestId("reasoning-content")).toHaveAttribute(
    "data-open",
    "false",
  );
});

test("Show in trace focuses the same script near the end of a long chat", async ({
  page,
}) => {
  await open(page, 320);
  await page.getByTestId("tool-run-toggle").last().press("Enter");
  const script = page.locator('[data-trajectory-tool="recheck"]').first();
  await script.getByTestId("transcript-toggle").press("Enter");
  await script
    .getByRole("button", { name: "Script and output" })
    .press("Enter");
  await script.getByRole("button", { name: "Show in trace" }).click();
  const record = page
    .locator("pre[data-trace-message]")
    .filter({ hasText: '"message_id": "recheck"' });
  await expect(record).toBeFocused();
  await expect(record).toBeInViewport();
  await expect(record).toContainText('"tool_calls"');
  await expect(script).toHaveCount(0);
  await expect(page.getByTestId("tool-run-group")).toHaveCount(0);
});

test("Trace, Back and latest retain the selected conversation", async ({
  page,
}) => {
  await open(page, 800);
  await search(page, "openai_chat.rs");
  const target = page.locator(child);
  await expect(target).toBeFocused();
  const top = () =>
    target.first().evaluate((el) => el.getBoundingClientRect().top);
  const before = await top();
  await page.getByRole("button", { name: "Chat options" }).click();
  await page.getByRole("menuitem", { name: "Trace" }).click();
  await expect(page.getByTestId("tool-run-group")).toHaveCount(0);
  await expect(target).toHaveCount(0);
  await expect(
    page
      .locator("pre[data-trace-message]")
      .filter({ hasText: '"message_id": "audit-4"' }),
  ).toBeInViewport();
  await page
    .getByRole("button", { name: "Return to previous location" })
    .click();
  await expect(page.getByTestId("tool-run-group").first()).toBeVisible();
  await expect(target.first()).toBeInViewport();
  await expect
    .poll(async () => Math.abs((await top()) - before))
    .toBeLessThan(2);
  await page.getByRole("button", { name: "Find or jump" }).click();
  await page.getByRole("button", { name: "Jump to latest" }).click();
  await expect(
    page.getByText("The isolated case passed.", { exact: false }),
  ).toBeInViewport();
});
