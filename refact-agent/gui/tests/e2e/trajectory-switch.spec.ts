import {
  expect,
  test,
  type Locator,
  type Page,
  type Route,
} from "@playwright/test";

const scroller = (page: Page, id: string) =>
  page.getByTestId(id).locator("[data-virtuoso-scroller]");
const switchTo = (page: Page, name: string) =>
  page.getByRole("button", { name, exact: true }).click();

async function latest(page: Page, id: string) {
  await expect(page.getByTestId(id).getByTestId("chat-loading")).toHaveCount(0);
  await expect(
    scroller(page, id).getByText(`${id} turn 79.`, { exact: true }),
  ).toBeInViewport();
  await expect(
    page.getByTestId(id).getByTestId("trajectory-follow"),
  ).toBeHidden();
}

function firstVisible(list: Locator, switchAway = false) {
  return list.evaluate((el, leave) => {
    const { top, bottom } = el.getBoundingClientRect();
    for (const row of el.querySelectorAll<HTMLElement>(
      "[data-chat-scroll-anchor-key]",
    )) {
      const rect = row.getBoundingClientRect();
      if (rect.bottom > top && rect.top < bottom) {
        if (leave) {
          const tab = Array.from(document.querySelectorAll("nav button")).find(
            (button) => button.textContent === "B",
          );
          if (!(tab instanceof HTMLButtonElement))
            throw new Error("Missing tab B");
          tab.click();
        }
        const offset = Math.round(rect.top - top);
        return {
          key: row.dataset.chatScrollAnchorKey,
          offset: Object.is(offset, -0) ? 0 : offset,
        };
      }
    }
    return null;
  }, switchAway);
}

async function readUp(page: Page, id: string, pixels: number) {
  const list = scroller(page, id);
  await list.hover();
  await page.mouse.wheel(0, -pixels);
  await expect(
    page.getByTestId(id).getByRole("button", { name: "Follow stream" }),
  ).toBeVisible();
  await expect.poll(() => firstVisible(list)).not.toBeNull();
  // Wait for the wheel and the newly mounted virtual rows to settle.
  await page.evaluate(async () => {
    for (let i = 0; i < 6; i++) await new Promise(requestAnimationFrame);
  });
  const position = await firstVisible(list);
  expect(position?.key).toBeTruthy();
  return position;
}

test.use({ colorScheme: "dark" });
test.beforeEach(async ({ page }) => {
  await page.route("**/v1/**", (route) => route.fulfill({ json: {} }));
});

for (const scenario of ["remount", "reuse&split"]) {
  test(`A → B → A restores the same row and pixel offset (${scenario})`, async ({
    page,
  }) => {
    await page.goto(`/tests/e2e/trajectory-switch.html?${scenario}`);
    await latest(page, "A");
    const split = scenario.includes("split");
    if (split) await latest(page, "C");
    const c = split && (await readUp(page, "C", 913));
    const a = await readUp(page, "A", 1837);
    await switchTo(page, "B");
    await latest(page, "B");
    const b = await readUp(page, "B", 641);
    await switchTo(page, "Stream");
    await switchTo(page, "A");
    await expect.poll(() => firstVisible(scroller(page, "A"))).toEqual(a);
    await switchTo(page, "Stream");
    await expect(
      page.getByTestId("A").getByTestId("trajectory-follow"),
    ).toBeVisible();
    expect(await firstVisible(scroller(page, "A"))).toEqual(a);
    await scroller(page, "A").press("End");
    await expect(
      page.getByTestId("A").getByTestId("trajectory-follow"),
    ).toBeHidden();
    await switchTo(page, "B");
    await expect.poll(() => firstVisible(scroller(page, "B"))).toEqual(b);
    if (split) expect(await firstVisible(scroller(page, "C"))).toEqual(c);
    await switchTo(page, "A");
    await expect
      .poll(() =>
        scroller(page, "A").evaluate(
          (el) => el.scrollHeight - el.scrollTop - el.clientHeight,
        ),
      )
      .toBeLessThan(2);
    await expect(
      page.getByTestId("A").getByTestId("trajectory-follow"),
    ).toBeHidden();
  });
}

function startStream(page: Page) {
  return page
    .getByRole("button", { name: "Stream", exact: true })
    .evaluateHandle((button) => {
      if (!(button instanceof HTMLButtonElement))
        throw new Error("Missing stream control");
      let frame = 0;
      let updates = 0;
      const tick = () => {
        button.click();
        updates++;
        frame = requestAnimationFrame(tick);
      };
      tick();
      return { count: () => updates, stop: () => cancelAnimationFrame(frame) };
    });
}

for (const scenario of ["without switching", "after a slow chat switch"]) {
  test(`streaming cannot rewind a downward scroll ${scenario}`, async ({
    page,
  }) => {
    const list = scroller(page, "A");
    await page.goto("/tests/e2e/trajectory-switch.html?live");
    await latest(page, "A");
    const bookmark = await readUp(page, "A", 335);
    await expect
      .poll(() =>
        list.evaluate((el) => el.scrollHeight - el.clientHeight - el.scrollTop),
      )
      .toBe(335);
    if (scenario === "after a slow chat switch") {
      await switchTo(page, "B");
      await latest(page, "B");
      await scroller(page, "B").hover();

      // A busy webview can run timers before the next animation frame.
      const now = new Date("2026-06-12T09:00:00Z");
      await page.clock.install({ time: now });
      await page.clock.pauseAt(new Date(now.getTime() + 1000));
      await page
        .getByRole("button", { name: "A", exact: true })
        .dispatchEvent("click");
      await list.waitFor({ state: "attached" });
      await page.clock.fastForward(300);
      await page.clock.resume();
    }
    const stream = await startStream(page);
    await expect.poll(() => firstVisible(list)).toEqual(bookmark);
    await expect(page.getByTestId("chat-loading")).toHaveCount(0);
    const rewinds = await list.evaluateHandle((el) => {
      // Two opposite writes in one frame are invisible to a scroll listener.
      const backwards: number[] = [];
      const tail = el.querySelector('[data-chat-scroll-anchor-key="row-79"]');
      if (!tail) throw new Error("Missing live reply");
      const start = tail.getBoundingClientRect().top;
      let top = start;
      let frames = 0;
      let frame = 0;
      const sample = () => {
        const next = tail.getBoundingClientRect().top;
        if (!tail.isConnected || next > top + 1) backwards.push(next - top);
        frames++;
        top = next;
        frame = requestAnimationFrame(sample);
      };
      sample();
      const check = (before: number) => {
        if (el.scrollTop < before - 1) backwards.push(before - el.scrollTop);
      };
      const scrollTo = el.scrollTo.bind(el);
      el.scrollTo = (x?: number | ScrollToOptions, y?: number) => {
        const before = el.scrollTop;
        if (typeof x === "number") scrollTo(x, y ?? 0);
        else scrollTo(x);
        check(before);
      };
      const scrollTop = Object.getOwnPropertyDescriptor(
        Element.prototype,
        "scrollTop",
      );
      if (!scrollTop?.get || !scrollTop.set)
        throw new Error("Missing scrollTop");
      const write = scrollTop.set.bind(el);
      Object.defineProperty(el, "scrollTop", {
        configurable: true,
        get: scrollTop.get,
        set(value: number) {
          const before = el.scrollTop;
          write(value);
          check(before);
        },
      });
      return () => {
        cancelAnimationFrame(frame);
        Reflect.deleteProperty(el, "scrollTop");
        Reflect.deleteProperty(el, "scrollTo");
        return { backwards, frames, distance: start - top };
      };
    });
    for (let i = 0; i < 8; i++) await page.mouse.wheel(0, 110);
    await page.mouse.wheel(0, 5000);
    await expect(page.getByTestId("trajectory-follow")).toBeHidden();
    await page.evaluate(async () => {
      for (let i = 0; i < 8; i++) await new Promise(requestAnimationFrame);
    });
    await stream.evaluate((live) => live.stop());
    await expect(
      list.getByText("Continued.", { exact: true }).last(),
    ).toBeInViewport();
    const motion = await rewinds.evaluate((finish) => finish());
    expect(motion.frames).toBeGreaterThan(8);
    expect(motion.distance).toBeGreaterThan(0);
    expect(motion.backwards).toEqual([]);
  });
}

test("a deep bookmark mounts its reply before applying the pixel offset", async ({
  page,
}) => {
  await page.goto("/tests/e2e/trajectory-switch.html?deep");
  await latest(page, "A");
  const list = scroller(page, "A");
  await readUp(page, "A", 2100);
  const bookmark = await readUp(page, "A", 2600);
  expect(bookmark?.key).toBe("row-41");
  expect(bookmark?.offset).toBeLessThan(-2500);
  await switchTo(page, "B");
  await latest(page, "B");
  await switchTo(page, "A");
  await expect.poll(() => firstVisible(list)).toEqual(bookmark);
});

function watchReturn(page: Page, key: string) {
  return page.evaluateHandle((key) => {
    const offsets: (number | null)[] = [];
    let running = true;
    const sample = () => {
      if (!running) return;
      const list = document.querySelector(
        '[data-testid="A"] [data-virtuoso-scroller]',
      );
      if (!list || document.querySelector('[data-testid="chat-loading"]')) {
        if (offsets.length) offsets.push(null);
      } else {
        const row = list.querySelector(
          `[data-chat-scroll-anchor-key="${key}"]`,
        );
        offsets.push(
          row && getComputedStyle(row).visibility === "visible"
            ? Math.round(
                row.getBoundingClientRect().top -
                  list.getBoundingClientRect().top,
              )
            : null,
        );
      }
      requestAnimationFrame(() => setTimeout(sample, 0));
    };
    sample();
    return () => {
      running = false;
      return offsets;
    };
  }, key);
}

for (const width of [390, 960]) {
  test(`rich streaming stress: rapid reversals and exact tab returns at ${width}px`, async ({
    page,
  }) => {
    test.setTimeout(90_000);
    await page.setViewportSize({ width, height: 790 });
    const errors: string[] = [];
    page.on("pageerror", (error) => errors.push(error.message));
    const requests = new Set<string>();
    let hold = false;
    const pending: Route[] = [];
    const deliver = async (route: Route) => {
      const id = route.request().url().split("/").at(-1)!;
      await route.fulfill({
        json: {
          role: "assistant",
          message_id: id,
          content: `Detail ${id}.\n\n` + "Long report.\n\n".repeat(7),
        },
      });
    };
    await page.route("**/v1/chats/A/messages/*", async (route) => {
      requests.add(route.request().url());
      if (hold) {
        pending.push(route);
        return;
      }
      await page.evaluate(async () => {
        for (let i = 0; i < 3; i++) await new Promise(requestAnimationFrame);
      });
      await deliver(route);
    });
    await page.goto(
      `/tests/e2e/trajectory-switch.html?stress${
        width === 390 ? "&reuse" : ""
      }`,
    );
    const list = scroller(page, "A");
    const loading = page.getByTestId("chat-loading");
    await expect(list.getByText("Live report.")).toBeInViewport();
    await expect(loading).toHaveCount(0);
    await expect(list.getByTestId("mermaid-canvas").first()).toBeVisible({
      timeout: 30000,
    });
    await expect(
      list.locator('iframe[title="HTML Preview"]').first(),
    ).toBeVisible();
    await expect(
      list.locator("svg title").filter({ hasText: "Trend" }).first(),
    ).toBeAttached();
    await expect(list.locator("pre code").first()).toBeVisible();
    await expect(
      list.getByRole("link", { name: "Details" }).first(),
    ).toBeVisible();
    await expect(list.getByText(/^Detail row-/).first()).toBeVisible();
    const live = await startStream(page);
    const count = () => live.evaluate((run) => run.count());
    await expect(list.getByText("Update 2.", { exact: true })).toBeAttached();
    const steps = 7;
    const wheel = async (delta: number) => {
      const index = async () =>
        Number((await firstVisible(list))?.key?.slice(4));
      const before = await index();
      for (let i = 0; i < steps; i++) await page.mouse.wheel(0, delta);
      await expect
        .poll(async () => Math.sign((await index()) - before))
        .toBe(Math.sign(delta));
    };
    const hover = () => list.hover({ position: { x: 8, y: 300 } });
    await hover();
    for (const delta of [-1250, 990, -1580, 1270, -1860, 1420, -900])
      await wheel(delta);
    await expect(list.getByText("Live report.")).toHaveCount(0);
    expect(requests.size).toBeGreaterThan(12);
    for (const cold of [false, true]) {
      await expect(list.getByText("Loading message…")).toHaveCount(0);
      if (cold) {
        const target = await list.evaluate((el) => {
          const top = el.getBoundingClientRect().top;
          const rows = Array.from(
            el.querySelectorAll<HTMLElement>("[data-chat-scroll-anchor-key]"),
          );
          const detail = rows
            .filter((row) => row.textContent?.includes("Detail row-"))
            .sort(
              (a, b) =>
                Math.abs(a.getBoundingClientRect().top - top) -
                Math.abs(b.getBoundingClientRect().top - top),
            )[0];
          if (!detail) throw new Error("No hydrated row near the reader");
          return {
            key: detail.dataset.chatScrollAnchorKey!,
            delta: Math.round(detail.getBoundingClientRect().top - top) + 17,
          };
        });
        await page.mouse.wheel(0, target.delta);
        await expect
          .poll(async () => (await firstVisible(list))?.key)
          .toBe(target.key);
      }
      const bookmark = await firstVisible(list, true);
      if (!bookmark?.key) throw new Error("No visible bookmark");
      expect(Number(bookmark.key.slice(4))).toBeLessThan(1000);
      const before = await count();
      await latest(page, "B");
      if (cold) {
        await switchTo(page, "Revise");
        hold = true;
      }
      await expect.poll(count).toBeGreaterThan(before);
      const samples = await watchReturn(page, bookmark.key);
      await switchTo(page, "A");
      await expect(list).toBeVisible();
      await expect(loading).toHaveCount(0);
      await expect.poll(() => firstVisible(list)).toEqual(bookmark);
      if (cold) {
        await expect
          .poll(() =>
            pending.some((route) =>
              route.request().url().endsWith(`/${bookmark.key}`),
            ),
          )
          .toBe(true);
        hold = false;
        await Promise.all(pending.splice(0).map(deliver));
      }
      await expect(list.getByText("Loading message…")).toHaveCount(0);
      if (cold)
        await expect(
          list.getByText(`Detail ${bookmark.key}.`, { exact: true }),
        ).toBeAttached();
      const resumed = await count();
      await expect.poll(count).toBeGreaterThan(resumed + 12);
      const offsets = await samples.evaluate((stop) => stop());
      console.log({
        width,
        cold,
        bookmark,
        requests: requests.size,
        updates: await count(),
        frames: offsets.length,
        offsets: [...new Set(offsets)],
      });
      expect(offsets.length).toBeGreaterThan(3);
      expect([...new Set(offsets)]).toEqual([bookmark.offset]);
      expect(await firstVisible(list)).toEqual(bookmark);
      await expect(page.getByTestId("trajectory-follow")).toBeVisible();
      await hover();
      await wheel(500);
      const reverse = -600;
      const delivered = await list.evaluateHandle((el, distance) => {
        if (!(el instanceof HTMLElement)) throw new Error("Missing scroller");
        let remaining = distance;
        const onWheel = (event: WheelEvent) => {
          if (event.deltaY >= 0) return;
          remaining += event.deltaY;
          if (remaining <= 0) el.removeEventListener("wheel", onWheel);
        };
        el.addEventListener("wheel", onWheel, { passive: true });
        return () => remaining;
      }, -reverse * steps);
      await wheel(reverse);
      await expect.poll(() => delivered.evaluate((read) => read())).toBe(0);
      await delivered.dispose();
      // Wheel delivery can precede the compositor scroll and row measurement.
      await page.evaluate(async () => {
        await new Promise(requestAnimationFrame);
        await new Promise(requestAnimationFrame);
      });
    }
    await list.press("End");
    const atEnd = await count();
    await expect.poll(count).toBeGreaterThan(atEnd + 10);
    await live.evaluate((run) => run.stop());
    await expect(
      list.getByText(`Update ${(await count()) + 2}.`, { exact: true }),
    ).toBeInViewport();
    await expect(list.getByText("Loading message…")).toHaveCount(0);
    await page.unrouteAll({ behavior: "wait" });
    expect(errors).toEqual([]);
  });
}

for (const scenario of ["one page", "two pages", "cancel", "unavailable"])
  test(`restores a warm archived row instantly or handles a cold revision (${scenario})`, async ({
    page,
  }) => {
    const pending: Route[] = [];
    await page.route("**/v1/chats/A/history**", (route) => {
      pending.push(route);
    });
    const deliver = async (expected: number) => {
      await expect.poll(() => pending.length).toBeGreaterThan(0);
      const route = pending.shift()!;
      const before = Number(
        new URL(route.request().url()).searchParams.get("before"),
      );
      expect(before).toBe(expected);
      const start = before - 40;
      await route.fulfill({
        json: {
          start,
          revision: "r",
          messages: Array.from({ length: 40 }, (_, i) => ({
            role: i % 2 ? "assistant" : "user",
            message_id: `old-${start + i}`,
            content: `Older ${start + i}.`,
          })),
        },
      });
    };
    await page.goto("/tests/e2e/trajectory-switch.html?archive");
    await latest(page, "A");
    const list = scroller(page, "A");
    await list.press("Home");
    await deliver(264);
    await expect(list.getByText("Older 263.", { exact: true })).toBeAttached();
    if (scenario === "two pages") {
      await list.press("Home");
      await deliver(224);
      await expect(
        list.getByText("Older 223.", { exact: true }),
      ).toBeAttached();
    }
    const a = await readUp(page, "A", 821);
    expect(a?.key).toContain("old-");
    await switchTo(page, "B");
    await latest(page, "B");
    if (scenario === "one page" || scenario === "two pages") {
      await switchTo(page, "A");
      await expect.poll(() => firstVisible(list)).toEqual(a);
      await expect(page.getByTestId("trajectory-follow")).toBeVisible();
      expect(pending).toHaveLength(0);
      return;
    }
    await switchTo(page, "Revise");
    await switchTo(page, "A");
    await expect(page.getByTestId("chat-loading")).toBeVisible();
    await expect.poll(() => pending.length).toBe(1);
    await expect(page.getByTestId("A").getByRole("button")).toHaveCount(0);
    if (scenario === "cancel") {
      await page.getByTestId("chat-loading").hover();
      await page.mouse.wheel(0, 300);
    } else await pending.shift()!.fulfill({ status: 404 });
    await latest(page, "A");
    if (scenario === "cancel") await deliver(264);
    await switchTo(page, "Stream");
    await expect
      .poll(() =>
        list.evaluate((el) => el.scrollHeight - el.clientHeight - el.scrollTop),
      )
      .toBeLessThan(2);
    await expect(page.getByTestId("chat-loading")).toHaveCount(0);
  });

test("a remounted Trace keeps the selected JSON row without affecting the next chat", async ({
  page,
}) => {
  await page.goto("/tests/e2e/trajectory-switch.html");
  await latest(page, "A");
  await switchTo(page, "Chat options");
  await page.getByRole("menuitem", { name: "Trace" }).click();
  await expect(
    scroller(page, "A").locator("[data-trace-message]").last(),
  ).toBeInViewport();
  const a = await readUp(page, "A", 1802);
  expect(a?.key).not.toBe("row-79");
  await switchTo(page, "B");
  await latest(page, "B");
  await expect(page.locator("[data-trace-message]")).toHaveCount(0);
  await switchTo(page, "A");
  await expect(
    scroller(page, "A").locator("[data-trace-message]").first(),
  ).toBeAttached();
  await expect.poll(() => firstVisible(scroller(page, "A"))).toEqual(a);
});
