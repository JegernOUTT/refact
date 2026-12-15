import { expect, test, type Locator, type Page } from "@playwright/test";

type Pane = { width: number; height: number; device_scale_factor: number };
type Box = { x: number; y: number; width: number; height: number };

const SURFACE_STYLESHEET = "/ProjectBrowserTabSurface.module.css";
const EDGE = 0.5;

function removeStylesheet(suffix: string) {
  for (const style of document.querySelectorAll("style[data-vite-dev-id]"))
    if (style.getAttribute("data-vite-dev-id")?.endsWith(suffix))
      style.remove();
}

const sent = (page: Page) =>
  page.evaluate(() => {
    const fixture = window as unknown as {
      __browserToolbarResizes: Pane[];
      __browserToolbarSubscribes: unknown[];
    };
    return {
      resizes: [...fixture.__browserToolbarResizes],
      subscribes: fixture.__browserToolbarSubscribes.length,
    };
  });

const surfaceStylesheets = (page: Page) =>
  page.evaluate(
    (suffix) =>
      [...document.querySelectorAll("style[data-vite-dev-id]")].filter(
        (style) => style.getAttribute("data-vite-dev-id")?.endsWith(suffix),
      ).length,
    SURFACE_STYLESHEET,
  );

async function box(locator: Locator): Promise<Box> {
  const found = await locator.boundingBox();
  if (!found) throw new Error("element has no layout box");
  return found;
}

async function centerHit(locator: Locator) {
  return locator.evaluate((button) => {
    const rect = button.getBoundingClientRect();
    const x = rect.left + rect.width / 2;
    const y = rect.top + rect.height / 2;
    const hit = document.elementFromPoint(x, y);
    return {
      x,
      y,
      inside: button.contains(hit),
      hitButton: hit?.closest("button")?.getAttribute("aria-label"),
    };
  });
}

const inside = (inner: Box, outer: Box) =>
  inner.x >= outer.x - EDGE &&
  inner.y >= outer.y - EDGE &&
  inner.x + inner.width <= outer.x + outer.width + EDGE &&
  inner.y + inner.height <= outer.y + outer.height + EDGE;

const overlap = (a: Box, b: Box) =>
  Math.min(a.x + a.width, b.x + b.width) - Math.max(a.x, b.x) > EDGE &&
  Math.min(a.y + a.height, b.y + b.height) - Math.max(a.y, b.y) > EDGE;

/** The window always fits the pane (and its toolbar) with room to spare. */
const FIXTURE_VIEWPORT = { minWidth: 1000, margin: 40, height: 700 };

async function openPane(page: Page, width: number) {
  await page.setViewportSize({
    width: Math.max(FIXTURE_VIEWPORT.minWidth, width + FIXTURE_VIEWPORT.margin),
    height: FIXTURE_VIEWPORT.height,
  });
  await page.goto(`/tests/e2e/browser-toolbar.html?width=${width}`);
  const pane = page.getByTestId("fixture-pane");
  await pane.evaluate((element, size) => {
    (element as HTMLElement).style.width = `${size}px`;
  }, width);
  return pane;
}

test("narrow rich toolbar retains visible security and puts only collapsed controls in overflow", async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 700 });
  await page.goto("/tests/e2e/browser-toolbar.html?width=240&rich=1");
  const pane = page.getByTestId("fixture-pane");
  await pane.evaluate((element) => {
    element.style.width = "240px";
  });
  const toolbar = page.getByRole("toolbar", { name: "Browser toolbar" });
  const menuButton = toolbar.getByRole("button", { name: "Browser menu" });
  await expect(
    toolbar.getByRole("button", { name: "Not secure", exact: true }),
  ).toBeVisible();
  expect(
    (await box(toolbar.getByRole("combobox", { name: "Address" }))).width,
  ).toBeGreaterThanOrEqual(40);
  await menuButton.click();
  await expect(
    page.getByRole("menuitem", { name: "Site security: Not secure" }),
  ).toBeVisible();
  await page
    .getByRole("menuitem", { name: "Site security: Not secure" })
    .click();
  await expect(page.getByRole("dialog")).toContainText("Not secure");
  await page.keyboard.press("Escape");
  await expect(menuButton).toBeFocused();
  await pane.evaluate((element) => {
    element.style.width = "360px";
  });
  await expect(
    toolbar.getByRole("button", { name: "Zoom 125%" }),
  ).toBeVisible();
  expect(
    (await box(toolbar.getByRole("combobox", { name: "Address" }))).width,
  ).toBeGreaterThanOrEqual(40);
  await menuButton.click();
  await expect(
    page.getByRole("menuitem", { name: "Forward", exact: true }),
  ).toHaveCount(0);
  await expect(
    page.getByRole("menuitem", { name: "Downloads", exact: true }),
  ).toBeVisible();
  await expect(
    page.getByRole("menuitemcheckbox", { name: "Follow agent" }),
  ).toBeVisible();
  await page.keyboard.press("Escape");
  await page.setViewportSize({ width: 1000, height: 700 });
  await pane.evaluate((element) => {
    element.style.width = "600px";
  });
  await expect(
    toolbar.getByRole("button", { name: "Downloads", exact: true }),
  ).toBeVisible();
  await expect(
    toolbar.getByRole("button", { name: "Follow agent", exact: true }),
  ).toBeVisible();
  await menuButton.click();
  await expect(
    page.getByRole("menuitem", { name: /^Site security/ }),
  ).toHaveCount(0);
  await expect(
    page.getByRole("menuitem", { name: "Forward", exact: true }),
  ).toHaveCount(0);
});

for (const deviceScaleFactor of [1, 1.8]) {
  test.describe(`browser toolbar at device scale ${deviceScaleFactor}`, () => {
    test.use({ deviceScaleFactor });

    for (const width of [240, 320, 600]) {
      test(`docked ${width}px browser toolbar and pane controls are independently clickable`, async ({
        page,
      }) => {
        await page.setViewportSize({ width: 1280, height: 700 });
        await page.goto(
          `/tests/e2e/browser-toolbar.html?width=${width}&docked=1`,
        );
        const toolbar = page.getByRole("toolbar", { name: "Browser toolbar" });
        const pane = page.locator("[data-workspace-leaf-id]").filter({
          has: page.locator('[data-surface-key^="browser:"]'),
        });
        const original = pane.locator(
          '[data-surface-key="browser:tab-fixture"]',
        );
        await expect(original).toBeVisible();
        const menuButton = toolbar.getByRole("button", {
          name: "Browser menu",
        });
        const paneControls = pane.getByLabel("Workspace pane controls");
        const newTab = paneControls.getByRole("button", { name: "New tab" });
        const panels = pane.locator('[role="tabpanel"]');
        const operations = () =>
          page.evaluate(
            () =>
              (
                window as unknown as {
                  __browserToolbarTabOperations: unknown[];
                }
              ).__browserToolbarTabOperations,
          );
        await expect(newTab).toBeVisible();
        await expect(panels).toHaveCount(1);
        await expect
          .poll(async () => (await box(pane)).width)
          .toBeCloseTo(width, 0);
        await expect
          .poll(() => page.evaluate(() => devicePixelRatio))
          .toBeCloseTo(deviceScaleFactor);
        await pane.hover();

        const menuHit = await centerHit(menuButton);
        expect(menuHit).toMatchObject({
          inside: true,
          hitButton: "Browser menu",
        });
        await page.mouse.click(menuHit.x, menuHit.y);
        await expect(
          page.getByRole("menuitem", { name: "Find…" }),
        ).toBeVisible();
        await expect(panels).toHaveCount(1);
        expect(await operations()).toEqual([]);
        await page.keyboard.press("Escape");
        await expect(page.getByRole("menu")).toHaveCount(0);

        const paneBox = await box(pane);
        const toolbarBox = await box(toolbar);
        expect(inside(toolbarBox, paneBox)).toBe(true);
        expect(overlap(toolbarBox, await box(paneControls))).toBe(false);
        for (const control of await toolbar
          .getByRole("button")
          .or(toolbar.getByRole("combobox"))
          .all()) {
          expect(inside(await box(control), toolbarBox)).toBe(true);
        }

        const plusHit = await centerHit(newTab);
        expect(plusHit).toMatchObject({ inside: true, hitButton: "New tab" });
        await page.mouse.click(plusHit.x, plusHit.y);
        await expect
          .poll(operations)
          .toEqual([expect.objectContaining({ op: "new" })]);
        await expect(panels).toHaveCount(1);
        await expect(
          pane.getByRole("tabpanel", { name: "New tab", exact: true }),
        ).toBeVisible();
        await expect(
          page
            .getByRole("tablist", { name: "Workspace tabs" })
            .getByRole("tab"),
        ).toHaveCount(1);
        await expect(
          page.getByRole("tab", { name: "New tab", exact: true }),
        ).toHaveCount(0);
        await paneControls
          .getByRole("button", { name: "Switch tabs: New tab" })
          .click();
        const choices = page.getByRole("menuitem");
        await expect(choices).toHaveCount(2);
        await expect(
          page.getByRole("menuitem", { name: "New tab" }),
        ).toHaveAttribute("aria-current", "true");
        await page.getByRole("menuitem", { name: "Fixture page" }).click();
        await expect(original).toBeVisible();
        await expect(panels).toHaveCount(1);
        await expect(
          paneControls.getByRole("button", {
            name: "Switch tabs: Fixture page",
          }),
        ).toBeVisible();
        expect(await operations()).toEqual([
          expect.objectContaining({ op: "new" }),
        ]);

        const more = page.getByRole("button", { name: "More new actions" });
        const moreHit = await centerHit(more);
        expect(moreHit).toMatchObject({ inside: true });
        await page.mouse.click(moreHit.x, moreHit.y);
        await expect(
          page.getByRole("menuitem", { name: "New Task" }),
        ).toBeVisible();
        await page.keyboard.press("Escape");
        await expect(page.getByRole("menu")).toHaveCount(0);
      });
    }

    for (const width of [240, 320, 360, 600, 768, 1280]) {
      test(`no toolbar control clips or overflows in a ${width}px pane`, async ({
        page,
      }) => {
        const pane = await openPane(page, width);
        const toolbar = page.getByRole("toolbar", { name: "Browser toolbar" });
        const address = toolbar.getByRole("combobox", { name: "Address" });
        await expect(address).toHaveValue(/^example\.test\//);
        await expect(toolbar.getByRole("button", { name: "Go" })).toHaveCount(
          0,
        );
        await expect(
          toolbar.getByRole("button", { name: "Back" }),
        ).toBeDisabled();

        const paneBox = await box(pane);
        const toolbarBox = await box(toolbar);
        expect(paneBox.width).toBe(width);
        expect(inside(toolbarBox, paneBox)).toBe(true);

        const buttons = await toolbar.getByRole("button").all();
        expect(buttons.length).toBeGreaterThanOrEqual(3);
        for (const name of ["Back", /^(Reload|Stop)$/])
          await expect(toolbar.getByRole("button", { name })).toBeVisible();
        if (width >= 280)
          await expect(
            toolbar.getByRole("button", { name: "Forward" }),
          ).toBeVisible();
        const controls = [...buttons, address];
        const boxes: Box[] = [];
        for (const control of controls) {
          const controlBox = await box(control);
          expect(inside(controlBox, toolbarBox)).toBe(true);
          expect(controlBox.width).toBeGreaterThan(0);
          boxes.push(controlBox);
        }
        for (let a = 0; a < boxes.length; a += 1)
          for (let b = a + 1; b < boxes.length; b += 1)
            expect(overlap(boxes[a], boxes[b])).toBe(false);
        for (const button of buttons)
          expect(
            await button.evaluate((element) => [
              element.scrollWidth - element.clientWidth,
              element.scrollHeight - element.clientHeight,
            ]),
          ).toEqual([0, 0]);
        expect((await box(address)).width).toBeGreaterThanOrEqual(40);
        expect(
          await toolbar.evaluate(
            (element) => element.scrollWidth - element.clientWidth,
          ),
        ).toBeLessThanOrEqual(0);

        const surface = page.getByRole("region", { name: "Browser tab" });
        expect(
          await surface.evaluate(
            (element) => element.scrollWidth - element.clientWidth,
          ),
        ).toBeLessThanOrEqual(0);
        const surfaceBox = await box(surface);
        await expect
          .poll(async () => {
            const last = (await sent(page)).resizes.at(-1);
            return last ? [last.width, last.height] : null;
          })
          .toEqual([
            Math.round(surfaceBox.width),
            Math.round(surfaceBox.height - toolbarBox.height),
          ]);

        if (width < 280) {
          await expect(
            toolbar.getByRole("button", { name: "Forward" }),
          ).toHaveCount(0);
          await toolbar.getByRole("button", { name: "Browser menu" }).click();
          const menu = page.getByRole("menu");
          for (const name of ["Forward", "Site security: Secure"])
            await expect(menu.getByRole("menuitem", { name })).toBeVisible();
          await page.keyboard.press("Escape");
          await expect(menu).toHaveCount(0);
        }
      });
    }
  });
}

test("Enter in the address field navigates the tab", async ({ page }) => {
  await openPane(page, 320);
  const address = page
    .getByRole("toolbar", { name: "Browser toolbar" })
    .getByRole("combobox", { name: "Address" });
  await expect(address).toHaveValue(/^example\.test\//);
  await page.evaluate(() => {
    const fixture = window as unknown as {
      __browserToolbarNavigations: unknown[];
    };
    fixture.__browserToolbarNavigations = [];
    const inner = window.fetch;
    window.fetch = async (input, init) => {
      const request =
        input instanceof Request ? input : new Request(input, init);
      if (new URL(request.url).pathname === "/v1/browser/project/navigate")
        fixture.__browserToolbarNavigations.push(await request.clone().json());
      return inner(input, init);
    };
  });
  await address.click();
  await address.press("ControlOrMeta+a");
  await address.pressSequentially("example.org/next");
  await expect(address).toHaveValue("example.org/next");
  await address.press("Enter");
  await expect
    .poll(() =>
      page.evaluate(
        () =>
          (window as unknown as { __browserToolbarNavigations: unknown[] })
            .__browserToolbarNavigations,
      ),
    )
    .toEqual([
      expect.objectContaining({
        url: "https://example.org/next",
        tab_id: "tab-fixture",
        transition: "typed",
      }),
    ]);
  await expect(address).toHaveValue(/example\.test\/a\/rather\//);
  await expect(page.getByRole("alert")).toHaveCount(0);
});

test.describe("browser surface without its stylesheet at device scale 1.8", () => {
  test.use({ deviceScaleFactor: 1.8 });

  test("a surface that never had its stylesheet sends no resize and opens no stream", async ({
    page,
  }) => {
    await page.addInitScript((suffix) => {
      const strip = () => {
        for (const style of document.querySelectorAll(
          "style[data-vite-dev-id]",
        ))
          if (style.getAttribute("data-vite-dev-id")?.endsWith(suffix))
            style.remove();
      };
      new MutationObserver(strip).observe(document, {
        childList: true,
        subtree: true,
      });
    }, SURFACE_STYLESHEET);
    await page.setViewportSize({ width: 1000, height: 700 });
    await page.goto("/tests/e2e/browser-toolbar.html?width=600&frames=1");
    await expect(
      page.getByText("The browser view has no room to show the page."),
    ).toBeVisible();
    await page.waitForTimeout(2000);
    expect(await surfaceStylesheets(page)).toBe(0);
    expect(
      await page
        .getByRole("region", { name: "Browser tab" })
        .evaluate((surface) => getComputedStyle(surface).display),
    ).toBe("block");
    expect(await sent(page)).toEqual({ resizes: [], subscribes: 0 });
    await expect(page.getByRole("img", { name: "Browser page" })).toHaveCount(
      0,
    );
  });

  test("losing the stylesheet under a large painted frame never grows or re-sends the pane", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 1000, height: 700 });
    await page.goto("/tests/e2e/browser-toolbar.html?width=600&frames=1");
    await page.waitForFunction(
      () =>
        performance.getEntriesByName("fixture-browser-frame-published").length >
        0,
    );
    const frame = page.getByRole("img", { name: "Browser page" });
    await expect(frame).toBeVisible();
    const natural = await frame.evaluate((image) => [
      (image as HTMLImageElement).naturalWidth,
      (image as HTMLImageElement).naturalHeight,
    ]);
    expect(natural[0]).toBeGreaterThan(1000);
    const before = await sent(page);
    expect(before.resizes).toHaveLength(1);
    expect(Math.fround(before.resizes[0].device_scale_factor)).toBe(
      Math.fround(1.8),
    );
    expect(before.subscribes).toBe(1);

    expect(await surfaceStylesheets(page)).toBe(1);
    await page.evaluate(removeStylesheet, SURFACE_STYLESHEET);
    expect(await surfaceStylesheets(page)).toBe(0);
    await expect
      .poll(() =>
        frame.evaluate((image) => image.getBoundingClientRect().width),
      )
      .toBeGreaterThan(1000);
    await page.waitForTimeout(2000);

    const after = await sent(page);
    expect(after).toEqual(before);
    for (const pane of after.resizes) {
      expect(pane.width).toBeLessThanOrEqual(1000);
      expect(pane.height).toBeLessThanOrEqual(700);
    }
    await expect(frame).toBeVisible();
    await expect(
      page.getByText("The browser view has no room to show the page."),
    ).toBeVisible();
  });
});
