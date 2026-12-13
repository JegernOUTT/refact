import { expect, test, type Locator, type Page } from "@playwright/test";

const actions = (page: Page) => page.locator("[data-selection-toolbar]");
const pane = (page: Page, id: string) =>
  page.getByRole("region", { name: id, exact: true });
const input = (page: Page, id: string) =>
  pane(page, id).getByTestId("chat-form-textarea");
async function select(locator: Locator) {
  await locator.evaluate((el) => {
    const range = document.createRange();
    range.selectNodeContents(el);
    if (el.matches("code")) {
      // Start after the header, exactly at the indentation on the next line.
      const text = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
      let node = text.nextNode();
      while (node && !node.textContent?.includes("    line one"))
        node = text.nextNode();
      if (!(node instanceof Text)) throw new Error("Missing indented code");
      range.setStart(node, node.data.indexOf("    line one"));
    }
    window.getSelection()?.removeAllRanges();
    window.getSelection()?.addRange(range);
  });
}
const answer = (page: Page, id = "beta") =>
  pane(page, id).getByText(`Answer in ${id}`, { exact: true });

test.beforeEach(async ({ page }) => {
  // Never touch the runner's clipboard, even if a fallback runs unexpectedly.
  await page.addInitScript(() => {
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: undefined,
    });
    document.execCommand = () => false;
  });
  await page.goto("/tests/e2e/trajectory-selection.html");
  await expect(answer(page)).toBeVisible();
  // Shiki replaces the initial plain-text DOM; test the final selectable range.
  await expect(page.locator("pre code > .line")).toHaveCount(6);
});

test("Quote targets only its own real composer and focuses the committed end", async ({
  page,
}) => {
  const left = input(page, "alpha");
  const right = input(page, "beta");
  await left.fill("untouched");
  await right.fill("draft\n");
  await right.blur();
  await select(answer(page));
  await expect(actions(page)).toHaveCount(1);
  const quote = actions(page).getByRole("button", { name: "Quote" });
  await quote.click();
  const once = "draft\n\n> Answer in beta\n\n";
  await expect(right).toHaveValue(once);
  await expect(right).toBeFocused();
  await expect(left).toHaveValue("untouched");
  await expect(actions(page)).toHaveCount(0);
  await select(pane(page, "beta").locator("pre code"));
  await quote.click();
  await expect(right).toHaveValue(`${once}>     line one\n>   line two\n\n`);
  await expect(right).toBeFocused();
  await page.keyboard.type("reply");
  await expect(right).toHaveValue(
    `${once}>     line one\n>   line two\n\nreply`,
  );
  await expect(left).toHaveValue("untouched");
});

test("Copy preserves whitespace, confirms a completed write and dismisses", async ({
  page,
}) => {
  await page.evaluate(() =>
    Object.defineProperty(navigator, "clipboard", {
      value: {
        writeText: (text: string) =>
          new Promise<void>((resolve) => {
            document.body.dataset.written = text;
            window.addEventListener("wrote", () => resolve(), { once: true });
          }),
      },
    }),
  );
  await select(pane(page, "beta").locator("pre code"));
  const text = await page.evaluate(() => window.getSelection()?.toString());
  expect(text).toContain("    line one\n  line two");
  await actions(page).getByRole("button", { name: "Copy" }).click();
  expect(await page.evaluate(() => document.body.dataset.written)).toBe(text);
  const copy = actions(page).getByRole("button", { name: "Copy" });
  await expect(copy).toBeDisabled();
  await input(page, "alpha").evaluate((el) =>
    el.dispatchEvent(new Event("selectionchange", { bubbles: true })),
  );
  await expect(copy).toBeDisabled();
  const copied = page.getByRole("status").filter({ hasText: "Copied" });
  await expect(copied).toHaveCount(0);
  await page.evaluate(() => window.dispatchEvent(new Event("wrote")));
  await expect(copied).toBeVisible();
  await expect(actions(page)).toHaveCount(0);
  expect(await page.evaluate(() => window.getSelection()?.isCollapsed)).toBe(
    true,
  );
  await expect(copied).toHaveCount(0);
});

test("Copy confirms at the current position after scrolling the selection", async ({
  page,
}) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await page.goto("/tests/e2e/trajectory-selection.html?scroll");
  await page.evaluate(() =>
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText: () => Promise.resolve() },
    }),
  );
  const scroll = pane(page, "beta").locator("[data-virtuoso-scroller]");
  await expect(page.locator("pre code > .line")).toHaveCount(6);
  const code = pane(page, "beta").locator("pre code");
  await code.scrollIntoViewIfNeeded();
  await select(code);
  await expect(actions(page)).toBeVisible();
  const y = () =>
    actions(page).evaluate((el) => el.getBoundingClientRect().top);
  const before = await y();
  await scroll.evaluate((el) => {
    el.scrollTop = el.scrollTop > 40 ? el.scrollTop - 40 : el.scrollTop + 40;
  });
  await expect
    .poll(async () => Math.abs((await y()) - before))
    .toBeGreaterThan(25);
  const top = await y();
  await actions(page).getByRole("button", { name: "Copy" }).click();
  const confirmation = page.getByText("Copied", { exact: true });
  await expect(confirmation).toBeVisible();
  expect(
    Math.abs(
      (await confirmation.evaluate((el) => el.getBoundingClientRect().top)) -
        top,
    ),
  ).toBeLessThan(3);
});

for (const api of ["missing", "denied"] as const) {
  test(`HTTP clipboard API ${api}: fallback checks the result and permits retry`, async ({
    page,
  }) => {
    await page.evaluate((api) => {
      if (api === "denied")
        Object.defineProperty(navigator, "clipboard", {
          value: {
            writeText: () =>
              Promise.reject(new DOMException("Denied", "NotAllowedError")),
          },
        });
      let success = false;
      document.execCommand = (command) => {
        if (command !== "copy") throw new Error(command);
        const clipboardData = new DataTransfer();
        const handled = !document.dispatchEvent(
          new ClipboardEvent("copy", { cancelable: true, clipboardData }),
        );
        if (success && handled) {
          document.body.dataset.fallback = clipboardData.getData("text/plain");
          return true;
        }
        success = true;
        return false;
      };
    }, api);
    await select(answer(page));
    const copy = actions(page).getByRole("button", { name: "Copy" });
    await copy.click();
    await expect(actions(page).getByRole("alert")).toContainText("Copy failed");
    await expect(page.getByText("Copied", { exact: true })).toHaveCount(0);
    expect(await page.evaluate(() => window.getSelection()?.toString())).toBe(
      "Answer in beta",
    );
    await copy.click();
    await expect(page.getByText("Copied", { exact: true })).toBeVisible();
    expect(await page.evaluate(() => document.body.dataset.fallback)).toBe(
      "Answer in beta",
    );
    await expect(actions(page)).toHaveCount(0);
  });
}

test("Mouse drag shows one animated widget inside the owning scroller only after release", async ({
  page,
}) => {
  await page.emulateMedia({ reducedMotion: "no-preference" });
  const text = await answer(page).evaluate((el) => {
    const range = document.createRange();
    range.selectNodeContents(el);
    const rect = range.getBoundingClientRect();
    return {
      left: rect.left,
      right: rect.right,
      y: rect.top + rect.height / 2,
    };
  });
  await page.mouse.move(text.left + 1, text.y);
  await page.mouse.down();
  await page.mouse.move(text.right - 1, text.y, { steps: 6 });
  await expect(actions(page)).toHaveCount(0);
  await page.mouse.up();
  await expect(actions(page)).toHaveCount(1);
  const box = await actions(page).evaluate((el) => {
    const node = el.parentElement!;
    const { left, right, top, bottom } = node.getBoundingClientRect();
    return {
      left,
      right,
      top,
      bottom,
      animation: getComputedStyle(node).animationName,
    };
  });
  expect(box.animation).not.toBe("none");
  const bounds = await pane(page, "beta")
    .locator("[data-virtuoso-scroller]")
    .boundingBox();
  if (!bounds) throw new Error("Missing scroller bounds");
  expect(box.left).toBeGreaterThanOrEqual(bounds.x);
  expect(box.right).toBeLessThanOrEqual(bounds.x + bounds.width);
  expect(box.top).toBeGreaterThanOrEqual(bounds.y);
  expect(box.bottom).toBeLessThanOrEqual(bounds.y + bounds.height);
  await actions(page).getByRole("button", { name: "Quote" }).click();
  await expect(input(page, "beta")).toHaveValue("> Answer in beta\n\n");
});

test("Keyboard selection stays in the pane, is dismissible and does not animate with reduced motion", async ({
  page,
}) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await page.setViewportSize({ width: 720, height: 700 });
  await select(answer(page, "alpha"));
  await expect(actions(page)).toBeVisible();
  expect(
    await actions(page).evaluate(
      (el) => getComputedStyle(el.parentElement!).animationName,
    ),
  ).toBe("none");
  await page.keyboard.press("Escape");
  await expect(actions(page)).toHaveCount(0);
  await select(answer(page));
  await expect(actions(page)).toBeVisible();
  await page.keyboard.press("Tab");
  await expect(
    actions(page).getByRole("button", { name: "Copy" }),
  ).toBeFocused();
  await page.keyboard.press("Tab");
  await expect(
    actions(page).getByRole("button", { name: "Quote" }),
  ).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(input(page, "beta")).toHaveValue("> Answer in beta\n\n");
  await expect(input(page, "alpha")).toHaveValue("");
});

test("Ignores cross-pane and editable selections; an old write cannot clear a new selection after switching", async ({
  page,
}) => {
  await select(answer(page));
  await expect(actions(page)).toBeVisible();
  await page.evaluate(() => {
    const [left, right] = document.querySelectorAll(
      "[data-virtuoso-scroller] code",
    );
    window.getSelection()?.setBaseAndExtent(left, 0, right, 1);
  });
  await expect(actions(page)).toHaveCount(0);
  await select(answer(page, "alpha"));
  await expect(actions(page)).toBeVisible();
  const composer = input(page, "alpha");
  await composer.fill("not a transcript selection");
  await composer.selectText();
  await expect(actions(page)).toHaveCount(0);
  await select(answer(page, "alpha"));
  await expect(actions(page)).toBeVisible();
  const editable = pane(page, "alpha").locator("pre code");
  await editable.evaluate((el) => el.setAttribute("contenteditable", "true"));
  await select(editable);
  await expect(actions(page)).toHaveCount(0);
  await page.evaluate(() =>
    Object.defineProperty(navigator, "clipboard", {
      value: {
        writeText: () =>
          new Promise<void>((resolve) =>
            window.addEventListener("wrote", () => resolve(), { once: true }),
          ),
      },
    }),
  );
  await select(answer(page));
  await actions(page).getByRole("button", { name: "Copy" }).click();
  await page.evaluate(() => window.dispatchEvent(new Event("switch-chat")));
  await expect(answer(page, "gamma")).toBeVisible();
  await expect(pane(page, "gamma").locator("pre code > .line")).toHaveCount(3);
  await expect(actions(page)).toHaveCount(0);
  await select(answer(page, "gamma"));
  await expect(actions(page)).toHaveCount(1);
  await page.evaluate(() => window.dispatchEvent(new Event("wrote")));
  await actions(page).getByRole("button", { name: "Quote" }).click();
  await expect(input(page, "gamma")).toHaveValue("> Answer in gamma\n\n");
});

test.describe("touch selection", () => {
  test.use({ hasTouch: true });
  test("Quote respects disabled inputs and never appends while editing history", async ({
    page,
  }) => {
    const right = input(page, "beta");
    await right.fill("draft");
    await right.evaluate((el: HTMLTextAreaElement) => {
      el.disabled = true;
    });
    await select(answer(page));
    const quote = actions(page).getByRole("button", { name: "Quote" });
    await quote.tap();
    await expect(right).toHaveValue("draft");
    await right.evaluate((el: HTMLTextAreaElement) => {
      el.disabled = false;
    });
    await quote.tap();
    await expect(right).toHaveValue("draft\n\n> Answer in beta\n\n");
    await pane(page, "beta").getByText("Prompt in beta", { exact: true }).tap();
    await expect(right).toHaveValue("Prompt in beta");
    await select(answer(page));
    await expect(quote).toBeDisabled();
    await expect(right).toHaveValue("Prompt in beta");
  });
});
