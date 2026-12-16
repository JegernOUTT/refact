import { expect, test, type Page } from "@playwright/test";

test("the standalone entry shows immediate progress before React loads and respects reduced motion", async ({
  page,
}) => {
  await page.route("**/src/main.tsx*", (route) =>
    route.fulfill({ contentType: "text/javascript", body: "" }),
  );
  await page.goto("/", { waitUntil: "domcontentloaded" });
  const status = page.getByRole("status");
  await expect(status).toHaveText("Loading chat…");
  await expect(status).toBeInViewport();
  await expect
    .poll(() => status.evaluate((el) => el.getAnimations().length))
    .toBe(1);
  await page.emulateMedia({ reducedMotion: "reduce" });
  await expect
    .poll(() => status.evaluate((el) => el.getAnimations().length))
    .toBe(0);
});

async function observeOpening(page: Page) {
  await page.addInitScript(() => {
    const frames: number[][] = [];
    Object.assign(window, { framesAtOpen: frames });
    const inspect = () => {
      const scroller = document.querySelector<HTMLElement>(
        "[data-virtuoso-scroller]",
      );
      if (scroller && !document.querySelector('[data-testid="chat-loading"]')) {
        const {
          clientHeight: height,
          scrollHeight: total,
          scrollTop: top,
        } = scroller;
        const latest = scroller.querySelector(
          '[data-chat-scroll-anchor-key="latest"]',
        );
        const visible =
          latest && getComputedStyle(latest).visibility === "visible";
        const list = scroller.querySelector<HTMLElement>(
          "[data-chat-virtualized-rows]",
        )!;
        frames.push([
          visible ? Math.round(latest.getBoundingClientRect().bottom) : -1,
          total - height - top,
          Math.round((height * height) / total),
          total,
          Math.round((height * top) / total),
          parseInt(list.style.paddingTop),
          parseInt(list.style.paddingBottom),
          list.childElementCount,
          Number(list.firstElementChild?.getAttribute("data-known-size")),
          Number(list.lastElementChild?.getAttribute("data-known-size")),
        ]);
      }
      if (frames.length < 300) requestAnimationFrame(inspect);
    };
    requestAnimationFrame(inspect);
  });
}

function tools(before: number, count: number) {
  return Array.from({ length: count }, (_, i) => {
    const id = `step-${before - 3 * (count - i)}`;
    return [
      {
        role: "assistant",
        message_id: id,
        content: i === count - 1 ? "Checking the next batch." : "",
        tool_calls: [
          {
            id,
            index: 0,
            function: {
              name: "python",
              arguments: JSON.stringify({ description: `Check ${id}` }),
            },
          },
        ],
      },
      {
        role: "tool",
        message_id: `result-${id}`,
        tool_call_id: id,
        content: `Result for ${id}`,
      },
      { role: "cd_instruction", message_id: `instruction-${id}`, content: "" },
    ];
  }).flat();
}

test("a long uninterrupted run keeps loading automatically with a stationary edge shimmer", async ({
  page,
}) => {
  let n = 0;
  let release: (() => void) | undefined;
  const paused = new Promise<void>((resolve) => {
    release = resolve;
  });
  await page.route("**/v1/**", async (route) => {
    const url = new URL(route.request().url());
    if (!url.pathname.endsWith("/large/history"))
      return route.fulfill({ json: {} });
    const before = Number(url.searchParams.get("before"));
    n++;
    const messages =
      n <= 10
        ? tools(before, 2)
        : Array.from({ length: 48 }, (_, i) => ({
            role: "user",
            message_id: `earlier-${i}`,
            content: `Early request ${i}`,
          }));
    if (n === 9) await paused;
    await route.fulfill({
      json: { start: before - messages.length, revision: "original", messages },
    });
  });
  await page.goto("/tests/e2e/trajectory-large.html?case=opening");
  await expect.poll(() => n).toBe(9);
  const progress = page.getByRole("status", {
    name: "Loading earlier messages",
  });
  await expect(progress).toBeInViewport();
  await expect(page.getByRole("button", { name: /Load earlier/i })).toHaveCount(
    0,
  );
  const motion = () =>
    progress.evaluate((el) =>
      el
        .getAnimations({ subtree: true })
        .some((a) => a.playState === "running"),
    );
  await expect.poll(motion).toBe(true);
  await page.emulateMedia({ reducedMotion: "reduce" });
  await expect.poll(motion).toBe(false);
  const report = page.getByText("Latest report", { exact: true });
  const offset = () => report.evaluate((el) => el.getBoundingClientRect().top);
  const top = await offset();
  release?.();
  await expect(
    page.getByText("Early request 47", { exact: true }),
  ).toBeInViewport();
  await expect(progress).toHaveCount(0);
  await expect(page.getByTestId("tool-run-toggle")).toHaveAccessibleName(
    "20 calls · python ×20",
  );
  expect(Math.abs((await offset()) - top)).toBeLessThan(2);
  expect(n).toBe(11);
});

for (const motion of ["no-preference", "reduce"] as const)
  test(`a large work block grows in place and mounts only nearby details (${motion})`, async ({
    page,
  }) => {
    await page.emulateMedia({ reducedMotion: motion });
    const count = 480;
    await page.route("**/v1/**", async (route) => {
      const url = new URL(route.request().url());
      if (!url.pathname.endsWith("/large/history"))
        return route.fulfill({ json: {} });
      const before = Number(url.searchParams.get("before"));
      const messages =
        before === 12133
          ? tools(before, count)
          : Array.from({ length: 48 }, (_, i) => ({
              role: "user",
              message_id: `u-${i}`,
              content: `Earlier ${i}`,
            }));
      await route.fulfill({
        json: {
          start: before - messages.length,
          revision: "original",
          messages,
        },
      });
    });
    await page.goto("/tests/e2e/trajectory-large.html?case=opening");
    await expect(
      page.getByText("Earlier 47", { exact: true }),
    ).toBeInViewport();
    const toggle = page.getByTestId("tool-run-toggle");
    await expect(toggle).toBeInViewport();
    const frames = await toggle.evaluate(async (el) => {
      const group = el.closest("section");
      if (!(el instanceof HTMLElement) || !group)
        throw new Error("Missing run");
      const top = el.getBoundingClientRect().top;
      const start = performance.now();
      el.click();
      const frames = [];
      for (let i = 0; i < 26; i++) {
        await new Promise(requestAnimationFrame);
        const panel = group.querySelector<HTMLElement>("[data-tool-run-panel]");
        if (!panel || !el.isConnected) throw new Error("Lost run");
        frames.push({
          ms: Math.round(performance.now() - start),
          height: panel.offsetHeight,
          drift: Math.abs(el.getBoundingClientRect().top - top),
          mounted: panel.querySelectorAll("[data-member-key]").length,
          animations: panel.getAnimations().length,
        });
      }
      return frames;
    });
    console.log(motion, JSON.stringify([...frames.slice(0, 6), frames.at(-1)]));
    expect(Math.max(...frames.map((f) => f.drift))).toBeLessThan(2);
    expect(Math.max(...frames.map((f) => f.mounted))).toBeLessThan(96);
    expect(frames.at(-1)?.height).toBeGreaterThan(10000);
    if (motion === "reduce")
      expect(frames.some((f) => f.animations)).toBe(false);
    else
      expect(
        new Set(
          frames
            .filter((f) => f.height > 0 && f.height < 720)
            .map((f) => f.height),
        ).size,
      ).toBeGreaterThan(1);
    const scroller = page.locator("[data-virtuoso-scroller]");
    const samples = await scroller.evaluateHandle((el) => {
      const missing: number[] = [];
      const tick = () => {
        const rect = el.getBoundingClientRect();
        const hit = document.elementFromPoint(
          rect.left + rect.width / 2,
          rect.top + rect.height / 2,
        );
        if (
          hit?.closest('[data-testid="tool-run-members"]') &&
          !hit.closest("[data-member-key]")
        )
          missing.push(el.scrollTop);
        frame = requestAnimationFrame(tick);
      };
      let frame = requestAnimationFrame(tick);
      return () => {
        cancelAnimationFrame(frame);
        return missing;
      };
    });
    await scroller.hover();
    const before = await scroller.evaluate((el) => el.scrollTop);
    for (let i = 0; i < 6; i++) await page.mouse.wheel(0, 1750);
    await expect
      .poll(() => scroller.evaluate((el) => el.scrollTop))
      .toBeGreaterThan(before + 9000);
    expect(await samples.evaluate((stop) => stop())).toEqual([]);
    await scroller.press("End");
    await expect(
      page.locator('[data-member-key="step-12130"]'),
    ).toBeInViewport();
    await scroller.press("/");
    const search = page.getByRole("combobox", {
      name: "Search the conversation",
    });
    await search.fill("Check step-11413");
    await search.press("Enter");
    const focused = page.locator(
      '[data-member-key="step-11413"] [data-trajectory-highlight]',
    );
    await expect(focused).toBeInViewport();
    await expect(focused).toBeFocused();
    await toggle.scrollIntoViewIfNeeded();
    await toggle.click();
    await expect(page.locator("[data-tool-run-panel]")).toHaveCount(0);
  });

for (const tall of [false, true])
  test(`opening a saved chat keeps the ${
    tall ? "tall" : "short"
  } report and scrollbar still across delayed tool pages`, async ({ page }) => {
    await page.setViewportSize({ width: 480, height: 720 });
    await observeOpening(page);
    const requests: number[] = [];
    await page.route("**/v1/**", async (route) => {
      const url = new URL(route.request().url());
      if (!url.pathname.endsWith("/large/history"))
        return route.fulfill({ json: {} });
      const before = Number(url.searchParams.get("before"));
      requests.push(before);
      const messages =
        !tall && requests.length <= 3
          ? tools(before, 12)
          : Array.from({ length: 48 }, (_, i) => ({
              role: "user",
              message_id: `earlier-${before}-${i}`,
              content: `Request ${before}-${i}`,
            }));
      await page.evaluate(async () => {
        for (let i = 0; i < 9; i++) await new Promise(requestAnimationFrame);
      });
      await route.fulfill({
        json: {
          start: before - messages.length,
          revision: "original",
          messages,
        },
      });
    });
    await page.goto(
      `/tests/e2e/trajectory-large.html?case=${tall ? "tall" : "opening"}`,
      { waitUntil: "domcontentloaded" },
    );
    const latest = page.getByText("Latest report", { exact: true });
    await expect(latest).toBeVisible();
    await expect(page.getByTestId("chat-loading")).toHaveCount(0);
    await expect(latest).toBeInViewport();
    if (tall)
      await expect(
        page.getByText("Request 12133-47", { exact: true }),
      ).toBeAttached();
    else
      await expect(
        page.getByText("Request 12025-47", { exact: true }),
      ).toBeInViewport();
    const frames = await page.evaluate(async () => {
      for (let i = 0; i < 12; i++) await new Promise(requestAnimationFrame);
      return (window as Window & { framesAtOpen: number[][] }).framesAtOpen;
    });
    const changes = frames.filter(
      (frame, i) => !i || frame.some((n, j) => n !== frames[i - 1][j]),
    );
    console.log(JSON.stringify({ requests, changes }));
    expect(frames.length).toBeGreaterThan(10);
    expect
      .soft(Math.max(...frames.map(([y]) => Math.abs(y - frames.at(-1)![0]))))
      .toBeLessThan(2);
    expect
      .soft(Math.max(...frames.map(([, gap]) => Math.abs(gap))))
      .toBeLessThan(2);
    const scrollable = frames.filter(
      ([, , size, total, , , , rows]) => size < total && (!tall || rows > 1),
    );
    expect(scrollable.length).toBeGreaterThan(4);
    for (const col of [2, 4])
      expect
        .soft(
          Math.max(
            ...scrollable.map((f) =>
              Math.abs(f[col] - scrollable.at(-1)![col]),
            ),
          ),
        )
        .toBeLessThan(2);
    expect
      .soft(requests)
      .toEqual(tall ? [12133] : [12133, 12097, 12061, 12025]);
    await expect(page.getByTestId("script-card")).toHaveCount(0);
    await expect(page.getByTestId("tool-run-toggle")).toHaveCount(tall ? 0 : 1);
    if (!tall) {
      const group = page.getByTestId("tool-run-group");
      await expect(group.locator("[data-tool-run-count]")).toHaveText(
        "36 calls",
      );
      await expect(group.getByTestId("tool-run-toggle")).toHaveAccessibleName(
        "36 calls · python ×36",
      );
      await expect(group.getByTestId("tool-run-toggle")).not.toContainText(
        "Check step",
      );
      await group.getByTestId("tool-run-toggle").click();
      await expect(group.locator("[data-member-key]")).toHaveCount(36);
      await expect(group.getByTestId("script-card")).toHaveCount(36);
    }
  });
