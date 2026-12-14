import { expect, test, type Locator } from "@playwright/test";
const gap = (s: Locator) =>
  s.evaluate((el) => el.scrollHeight - el.clientHeight - el.scrollTop);
for (const resident of [false, true])
  test(`independent panes across 100096-message histories (${
    resident ? "large resident window" : "paged"
  })`, async ({ page }) => {
    await page.setViewportSize({ width: 1024, height: 740 });
    const errors: string[] = [];
    page.on("pageerror", (error) => errors.push(error.message));
    await page.goto(
      `/tests/e2e/trajectory-scale.html${resident ? "?resident" : ""}`,
    );
    const pane = (id: string) =>
      page.getByRole("region", { name: id, exact: true });
    const left = pane("left"),
      right = pane("right");
    const reader = left.locator("[data-virtuoso-scroller]"),
      following = right.locator("[data-virtuoso-scroller]");
    for (const side of [left, right]) {
      await expect(side.getByTestId("trajectory-tail")).toBeInViewport();
      expect(
        await side.locator("[data-chat-scroll-anchor-item]").count(),
      ).toBeLessThan(48);
    }
    const toggle = left
      .locator('[data-chat-scroll-anchor-key="run:left-100065"]')
      .getByTestId("tool-run-toggle");
    await expect(toggle).toHaveAccessibleName("14 calls · python ×14");
    await toggle.click();
    await expect(toggle).toHaveAttribute("aria-expanded", "true");
    await expect(
      left.getByRole("button", { name: "Follow stream" }),
    ).toBeVisible();
    await expect(
      right.getByRole("button", { name: "Follow stream" }),
    ).toHaveCount(0);
    await expect.poll(() => gap(reader)).toBeGreaterThan(400);
    const drift = await toggle.evaluate(async (node) => {
      await Promise.all(
        node
          .closest('[data-testid="tool-run-group"]')
          ?.getAnimations({ subtree: true })
          .filter((a) => a.effect?.getTiming().iterations === 1)
          .map((a) => a.finished) ?? [],
      );
      const start = node.getBoundingClientRect().top;
      let peak = 0;
      for (let i = 0; i < 32; i++) {
        window.dispatchEvent(new Event("scale-stream"));
        await new Promise(requestAnimationFrame);
        if (!node.isConnected) throw new Error("Expanded group unmounted");
        peak = Math.max(
          peak,
          Math.abs(node.getBoundingClientRect().top - start),
        );
      }
      return peak;
    });
    expect(drift).toBeLessThan(2);
    await expect(
      right.getByText("right update 33", { exact: true }),
    ).toBeInViewport();
    await expect.poll(() => gap(following)).toBeLessThan(2);
    await page
      .locator("main")
      .evaluate((el) => el.toggleAttribute("data-narrow"));
    await expect(toggle).toBeInViewport();
    await expect.poll(() => gap(following)).toBeLessThan(2);
    await reader.press("/");
    const search = page.getByRole("combobox", {
      name: "Search the conversation",
    });
    await expect(search).toBeFocused();
    await search.fill("left file 100066");
    await expect(page.getByRole("option").first()).toContainText(
      "Check left file 100066",
    );
    await search.press("Enter");
    await expect(left.locator("[data-trajectory-highlight]")).toBeFocused();
    await expect(right.locator("[data-trajectory-highlight]")).toHaveCount(0);
    await expect.poll(() => gap(following)).toBeLessThan(2);
    const old = await page.locator("body").getAttribute("data-right");
    await reader.press("Home");
    await expect
      .poll(
        async () =>
          Number(await page.locator("body").getAttribute("data-left")) ||
          Infinity,
      )
      .toBeLessThan(resident ? 96001 : 99840);
    expect(await page.locator("body").getAttribute("data-right")).toBe(old);
    await expect.poll(() => gap(following)).toBeLessThan(2);
    await left.getByRole("button", { name: "Follow stream" }).click();
    await expect.poll(() => gap(reader)).toBeLessThan(2);
    await expect(
      left.getByText("left update 33", { exact: true }),
    ).toBeInViewport();
    expect(errors).toEqual([]);
  });

for (const hidden of [false, true])
  test(`held run survives external snapshots ${
    hidden ? "while hidden, restored and resized" : "while sibling scrolls"
  }`, async ({ page }) => {
    await page.setViewportSize({ width: 1024, height: 740 });
    const errors: string[] = [];
    page.on("pageerror", (error) => errors.push(error.message));
    await page.goto("/tests/e2e/trajectory-scale.html");
    const left = page.locator('section[aria-label="left"]');
    const right = page.getByRole("region", { name: "right" });
    const sibling = right.locator("[data-virtuoso-scroller]");
    for (const pane of [left, right])
      await expect(pane.getByTestId("trajectory-tail")).toBeInViewport();
    const selector =
      '[data-chat-scroll-anchor-key="run:left-100065"] [data-testid="tool-run-toggle"]';
    const toggle = left.locator(selector);
    await expect(toggle).toHaveAccessibleName("14 calls · python ×14");
    await toggle.click();
    await expect(toggle).toHaveAttribute("aria-expanded", "true");
    const follow = left.getByRole("button", { name: "Follow stream" });
    await expect(follow).toBeVisible();
    await expect(toggle).toBeInViewport();
    const width = await left.evaluate((el) => el.clientWidth);
    const finish = await left.evaluateHandle(async (pane, selector) => {
      // Let the finite expansion correction finish before the external change.
      for (let i = 0; i < 24; i++) await new Promise(requestAnimationFrame);
      const measure = () => {
        const scroller = pane.querySelector("[data-virtuoso-scroller]");
        const run = pane.querySelector(`${selector}[aria-expanded="true"]`);
        if (!scroller || !run) return null;
        return (
          run.getBoundingClientRect().top - scroller.getBoundingClientRect().top
        );
      };
      const start = measure();
      if (start === null) throw new Error("Missing held group");
      const offsets: (number | null)[] = [];
      let refollowed = false;
      let active = true;
      const sample = () => {
        if (!active) return;
        // Sample after layout/ResizeObserver corrections, not during rAF.
        if (pane.clientHeight) {
          offsets.push(measure());
          if (!pane.querySelector('[aria-label="Follow stream"]'))
            refollowed = true;
        }
        requestAnimationFrame(() => setTimeout(sample, 0));
      };
      sample();
      return () => {
        active = false;
        return { start, offsets, final: measure(), refollowed };
      };
    }, selector);
    if (hidden) {
      await left.evaluate((el) => {
        el.style.display = "none";
      });
      await expect(left).toBeHidden();
    }
    await sibling.press("PageUp");
    await expect.poll(() => gap(sibling)).toBeGreaterThan(200);
    await page.evaluate(async () => {
      for (let i = 0; i < 16; i++) {
        await new Promise(requestAnimationFrame);
        if (i % 4 === 0) window.dispatchEvent(new Event("scale-snapshot"));
        window.dispatchEvent(new Event("scale-stream-right"));
      }
    });
    if (hidden) {
      await left.evaluate(async (el) => {
        await new Promise(requestAnimationFrame);
        el.style.removeProperty("display");
      });
      await expect(left).toBeVisible();
      await page.locator("main").evaluate(async (el) => {
        await new Promise(requestAnimationFrame);
        el.toggleAttribute("data-narrow");
      });
      expect(await left.evaluate((el) => el.clientWidth)).toBeLessThan(width);
    }
    await sibling.press("End");
    await expect(
      right.getByText("right update 17", { exact: true }),
    ).toBeInViewport();
    const samples = await finish.evaluate(async (stop) => {
      for (let i = 0; i < 12; i++) await new Promise(requestAnimationFrame);
      return stop();
    });
    const { start, offsets, final } = samples;
    const drift = (y: number | null) =>
      y === null ? Infinity : Math.abs(y - start);
    expect(offsets.length).toBeGreaterThan(3);
    expect
      .soft(Math.max(...offsets.map(drift)), JSON.stringify(samples))
      .toBeLessThan(2);
    expect.soft(drift(final)).toBeLessThan(2);
    expect.soft(samples.refollowed).toBe(false);
    await expect(toggle).toBeInViewport();
    await expect(toggle).toHaveAttribute("aria-expanded", "true");
    await expect(follow).toBeVisible();
    await expect(left.getByText("Above 4", { exact: true })).toBeVisible();
    await follow.click();
    await expect(
      left.getByText("left report 100127", { exact: true }),
    ).toBeInViewport();
    await expect(left.getByText("Below 4", { exact: true })).toBeVisible();
    expect(errors).toEqual([]);
  });
