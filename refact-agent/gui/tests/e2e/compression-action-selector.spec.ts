import { expect, test } from "@playwright/test";

test("the compression selector fits a narrow pane and works by keyboard", async ({
  page,
}, testInfo) => {
  await page.setViewportSize({ width: 280, height: 800 });
  await page.route("**/v1/**", (route) => route.abort());
  await page.goto("/tests/e2e/compression-action-selector.html");
  const trigger = page.getByRole("button", {
    name: "Rebuild context",
    exact: true,
  });
  await trigger.focus();
  await page.keyboard.press("Enter");

  const dialog = page.getByRole("dialog");
  const selector = dialog.getByRole("combobox", { name: "Compression action" });
  await expect(dialog.getByRole("tablist")).toHaveCount(0);
  await expect(selector).toBeFocused();
  await expect(selector).toHaveValue("llm-compress");
  await page.keyboard.press("ArrowDown");
  await expect(selector).toHaveValue("new-chat");
  await expect(selector).toBeFocused();
  await expect(
    dialog.getByRole("button", { name: "Continue in a new chat" }),
  ).toBeVisible();

  expect(
    await selector.evaluate((element: HTMLSelectElement) => {
      const rect = element.getBoundingClientRect();
      const style = getComputedStyle(element);
      const text = document.createElement("canvas").getContext("2d")!;
      text.font = `${style.fontWeight} ${style.fontSize} ${style.fontFamily}`;
      return (
        rect.left >= 0 &&
        rect.right <= window.innerWidth &&
        text.measureText(element.selectedOptions[0].text).width <=
          element.clientWidth -
            parseFloat(style.paddingLeft) -
            parseFloat(style.paddingRight) -
            24 // Reserve space for the native disclosure indicator.
      );
    }),
  ).toBe(true);
  const screenshot = testInfo.outputPath("compression-at-280px.png");
  await dialog.screenshot({ path: screenshot });
  await testInfo.attach("compression-at-280px", {
    path: screenshot,
    contentType: "image/png",
  });

  await page.keyboard.press("ArrowUp");
  await expect(selector).toHaveValue("llm-compress");
  await page.keyboard.press("ArrowUp");
  await expect(selector).toHaveValue("compress");
  await page.keyboard.press("Tab");
  await expect(
    dialog.getByRole("checkbox", { name: "Drop all context files" }),
  ).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(dialog).toBeHidden();
  await expect(trigger).toBeFocused();
});
