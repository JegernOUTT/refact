import { expect, test, type Page } from "@playwright/test";

const fixture = "/tests/e2e/trajectory-selection.html";
const pane = (page: Page) => page.getByRole("region", { name: "alpha" });
const triggers = (page: Page) =>
  pane(page).getByRole("button", { name: "Message actions", exact: true });
const actions = (page: Page) =>
  page.getByRole("group", { name: "Message actions" });
const copy = (page: Page) =>
  actions(page).getByRole("button", { name: "Copy message" });
const copyTip = (page: Page) =>
  page.getByRole("tooltip", { name: "Copy message" });

async function expectPointerOpen(page: Page) {
  await expect(copy(page)).toBeVisible();
  await expect(
    page.getByRole("dialog").filter({ has: actions(page) }),
  ).toBeFocused();
  await expect(copyTip(page)).toHaveCount(0);
}

async function load(page: Page, query = "") {
  await page.goto(fixture + query);
  // Wait for both chat panes to finish mounting and highlighting the code.
  await expect(page.locator("pre code > .line")).toHaveCount(6);
}

test("mouse opens without a tooltip; hovering Copy shows it and Edit focuses the composer", async ({
  page,
}) => {
  await load(page);
  await triggers(page).first().click();
  await expectPointerOpen(page);
  await copy(page).hover();
  await expect(copyTip(page)).toBeVisible();
  await actions(page).getByRole("button", { name: "Edit message" }).click();
  await expect(actions(page)).toHaveCount(0);
  const composer = pane(page).getByTestId("chat-form-textarea");
  await expect(composer).toHaveValue("Prompt in alpha");
  await expect(composer).toBeFocused();
});

test("Escape restores focus and keyboard reopening focuses Copy without scrolling", async ({
  page,
}) => {
  await load(page, "?scroll");
  const scroll = pane(page).locator("[data-virtuoso-scroller]");
  await scroll.evaluate((el) => {
    el.scrollTop = 32;
  });
  const trigger = triggers(page).last();
  await expect(trigger).toBeInViewport();
  const top = () => scroll.evaluate((el) => el.scrollTop);
  const before = await top();
  expect(before).toBeGreaterThan(0);
  await trigger.click();
  await expectPointerOpen(page);
  expect(await top()).toBe(before);
  await page.keyboard.press("Escape");
  await expect(actions(page)).toHaveCount(0);
  await expect(trigger).toBeFocused();
  expect(await top()).toBe(before);
  await page.keyboard.press("Enter");
  await expect(copy(page)).toBeFocused();
  await expect(copyTip(page)).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(copyTip(page)).toHaveCount(0);
  await expect(copy(page)).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(actions(page)).toHaveCount(0);
  await expect(trigger).toBeFocused();
  expect(await top()).toBe(before);
});

test("Escape dismisses Copy on its first render without closing message actions", async ({
  page,
}) => {
  await load(page);
  const trigger = triggers(page).last();
  await trigger.focus();
  const escapes = await page.evaluateHandle(() => {
    const handled: boolean[] = [];
    const observer = new MutationObserver(() => {
      const focused = document.activeElement;
      if (focused?.getAttribute("aria-label") !== "Copy message") return;
      const tip = document.getElementById(
        focused.getAttribute("aria-describedby") ?? "",
      );
      if (tip?.role !== "tooltip" || !tip.getClientRects().length) return;
      observer.disconnect();
      const escape = new KeyboardEvent("keydown", {
        key: "Escape",
        bubbles: true,
        cancelable: true,
      });
      handled.push(!focused.dispatchEvent(escape));
    });
    observer.observe(document.body, {
      childList: true,
      subtree: true,
      attributeFilter: ["aria-describedby"],
    });
    return handled;
  });
  await page.keyboard.press("Enter");
  await expect.poll(() => escapes.jsonValue()).toEqual([true]);
  await expect(copyTip(page)).toHaveCount(0);
  await expect(copy(page)).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(actions(page)).toHaveCount(0);
  await expect(trigger).toBeFocused();
});

test("Thread info is under the chat ellipsis and reflects the selected pane", async ({
  page,
}) => {
  await load(page);
  for (const name of ["beta", "alpha"]) {
    const side = page.getByRole("region", { name, exact: true });
    await side.getByTestId("chat-form-textarea").click();
    await expect(side.getByRole("button", { name: "Thread info" })).toHaveCount(
      0,
    );
    const menu = side.getByRole("button", { name: "Chat options" });
    await menu.click();
    await page.getByRole("menuitem", { name: "Thread info" }).click();
    const info = page.getByRole("dialog", { name: /Thread info/ });
    await expect(info.getByText(name, { exact: true })).toBeVisible();
    await expect(info.getByText("JSON path")).toBeVisible();
    await expect(info.getByText("Copy thread as JSON")).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(menu).toBeFocused();
  }
});

test("an empty thread still has Thread info in its ellipsis", async ({
  page,
}) => {
  await page.goto(fixture + "?empty");
  await pane(page)
    .getByRole("button", { name: "Chat options" })
    .click({ timeout: 5000 });
  await page.getByRole("menuitem", { name: "Thread info" }).click();
  await expect(
    page
      .getByRole("dialog", { name: /Thread info/ })
      .getByText("alpha", { exact: true }),
  ).toBeVisible();
});

test.describe("touch", () => {
  test.use({ hasTouch: true });
  test("tap opens without showing Copy's tooltip", async ({ page }) => {
    await load(page);
    await triggers(page).last().tap();
    await expectPointerOpen(page);
    await actions(page)
      .getByRole("button", { name: "Close message actions" })
      .tap();
    await expect(actions(page)).toHaveCount(0);
  });
});
