import { expect, test } from "@playwright/test";
import { readFile } from "node:fs/promises";
import { createHash } from "node:crypto";

test("denied clipboard downloads the entire large snapshot without mounting it", async ({
  page,
}) => {
  const pageErrors: string[] = [];
  page.on("pageerror", (error) => pageErrors.push(error.message));
  await page.goto("/tests/e2e/review-handoff-large.html");
  await page.getByRole("button", { name: "Copy review as Markdown" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog).toBeVisible();
  await expect(dialog.locator("textarea")).toHaveCount(0);
  const [download] = await Promise.all([
    page.waitForEvent("download"),
    dialog.getByRole("button", { name: "Download .md" }).click(),
  ]);
  const path = await download.path();
  expect(path).not.toBeNull();
  const bytes = await readFile(path!);
  const expected = Buffer.from("é🦊\n" + "x".repeat(20 * 1024 * 1024));
  expect(bytes.length).toBe(expected.length);
  const sha256 = createHash("sha256").update(bytes).digest("hex");
  expect(sha256).toBe(createHash("sha256").update(expected).digest("hex"));
  expect(download.suggestedFilename()).toBe("review.md");
  await expect(page.locator('a[href^="blob:"]')).toHaveCount(0);
  await expect(
    page.getByText("Review Markdown copied", { exact: true }),
  ).toHaveCount(0);
  await dialog
    .getByRole("button", { name: "Close", exact: true })
    .click({ timeout: 2000 });
  await expect(dialog).not.toBeVisible({ timeout: 2000 });
  await page
    .getByRole("button", { name: "Copy review as Markdown" })
    .click({ timeout: 2000 });
  await expect(dialog).toBeVisible({ timeout: 2000 });
  await expect(page.locator("textarea")).toHaveCount(0);
  await expect(
    dialog.getByRole("button", { name: "Show full Markdown for manual copy" }),
  ).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(dialog).not.toBeVisible({ timeout: 2000 });
  await expect(
    page.getByRole("button", { name: "Copy review as Markdown" }),
  ).toBeFocused();
  await expect
    .poll(() =>
      page.evaluate(() => {
        const stats = (
          window as unknown as {
            handoffStats: {
              created: string[];
              revoked: string[];
              writes: number;
            };
          }
        ).handoffStats;
        return {
          writes: stats.writes,
          cleaned:
            stats.created.length === 1 &&
            stats.created.every((url) => stats.revoked.includes(url)),
        };
      }),
    )
    .toEqual({ writes: 2, cleaned: true });
  expect(pageErrors).toEqual([]);
  console.log(
    JSON.stringify({
      bytes: bytes.length,
      sha256,
      closeAndReopen: "passed",
      blobCleanup: "passed",
    }),
  );
});
