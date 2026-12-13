import { expect, test } from "@playwright/test";

for (const width of [960, 320, 240]) {
  test(`sent previews keep their place before and after decode at ${width}px`, async ({
    page,
  }) => {
    await page.setViewportSize({ width, height: 680 });
    await page.emulateMedia({ reducedMotion: "reduce" });
    await page.goto("/tests/e2e/trajectory-attachments.html");
    const scroller = page.locator("[data-virtuoso-scroller]");
    const bottom = () =>
      scroller.evaluate(
        (el) => el.scrollHeight - el.clientHeight - el.scrollTop,
      );
    const trigger = page.getByRole("button", { name: "Preview image.png" });
    const snippet = page.getByRole("button", { name: /Preview long-filename/ });
    await expect(trigger).toBeInViewport();
    await expect(snippet).toBeInViewport();
    await expect.poll(bottom).toBeLessThan(2);
    await page.evaluate(() => document.fonts.ready);
    const before = await trigger.boundingBox();
    const initialText = await snippet.boundingBox();
    await page.evaluate(() => window.dispatchEvent(new Event("release")));
    const image = trigger.locator("img");
    await expect(image).toBeVisible();
    await image.evaluate((el: HTMLImageElement) => el.decode());
    await expect(snippet).toContainText("<b>Plain text only</b>");
    await expect(snippet.locator("b")).toHaveCount(0);
    await expect(trigger).toContainText("image.png");
    await expect(page.getByRole("dialog")).toHaveCount(0);
    expect(await trigger.boundingBox()).toEqual(before);
    expect(await snippet.boundingBox()).toEqual(initialText);
    expect(await bottom()).toBeLessThan(2);
    expect(
      await scroller.evaluate((el) => el.scrollWidth - el.clientWidth),
    ).toBeLessThan(2);
    const bounds = await image.boundingBox();
    expect(bounds?.width).toBeGreaterThan(width >= 960 ? 260 : 120);
    expect(bounds?.height).toBeGreaterThan(90);
    expect(await image.evaluate((el) => getComputedStyle(el).objectFit)).toBe(
      "contain",
    );
    await image.click();
    const dialog = page.getByRole("dialog", { name: "image.png" });
    await expect(dialog.getByRole("img", { name: "image.png" })).toBeVisible();
    await expect(
      dialog.getByRole("button", { name: "Download" }),
    ).toBeEnabled();
    await page.keyboard.press("Escape");
    await expect(dialog).toHaveCount(0);
    await expect(image).toBeVisible();
  });
}
