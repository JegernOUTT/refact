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
  await expect(
    scroller(page, id).getByText(`${id} turn 79.`, { exact: true }),
  ).toBeInViewport();
  await expect(
    page.getByTestId(id).getByTestId("trajectory-follow"),
  ).toBeHidden();
}

function firstVisible(list: Locator) {
  return list.evaluate((el) => {
    const { top, bottom } = el.getBoundingClientRect();
    for (const row of el.querySelectorAll<HTMLElement>(
      "[data-chat-scroll-anchor-key]",
    )) {
      const rect = row.getBoundingClientRect();
      if (rect.bottom > top && rect.top < bottom) {
        return {
          key: row.dataset.chatScrollAnchorKey,
          offset: Math.round(rect.top - top),
        };
      }
    }
    return null;
  });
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
