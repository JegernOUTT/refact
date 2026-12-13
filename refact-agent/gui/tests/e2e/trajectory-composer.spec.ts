import { expect, test } from "@playwright/test";

for (const [width, theme] of [
  [240, "dark"],
  [768, "light"],
] as const) {
  test(`sender avatar sits before the first input line at ${width}px`, async ({
    page,
  }) => {
    await page.setViewportSize({ width, height: 720 });
    await page.goto(`/tests/e2e/trajectory-composer.html?${theme}`);
    const input = page.getByTestId("chat-form-textarea");
    const avatar = page.getByRole("img", { name: "Sending as Alice" });
    await expect(avatar).toBeVisible();
    await expect(page.getByText("Sending as Alice")).toHaveCount(0);
    for (const value of ["", "First line\nSecond line"]) {
      if (value) await input.fill(value);
      await expect
        .poll(() =>
          input.evaluate((element) => {
            const avatar = element.previousElementSibling;
            const editor = element.parentElement?.parentElement;
            if (!avatar || !editor) return false;
            const box = element.getBoundingClientRect();
            const icon = avatar.getBoundingClientRect();
            const style = getComputedStyle(element);
            const firstLine =
              box.top +
              parseFloat(style.paddingTop) +
              parseFloat(style.lineHeight) / 2;
            return (
              icon.width <= 20 &&
              icon.right < box.left + parseFloat(style.paddingLeft) &&
              Math.abs(icon.top + icon.height / 2 - firstLine) < 1 &&
              Math.abs(box.top - editor.getBoundingClientRect().top) < 1 &&
              document.documentElement.scrollWidth <= window.innerWidth
            );
          }),
        )
        .toBe(true);
    }
  });
}
