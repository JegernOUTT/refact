import { expect, type Page } from "@playwright/test";
import {
  admin,
  credentials,
  join,
  share,
  startChat,
  test,
  workspace,
} from "./multiuser";

function terminal(page: Page, chatId: string) {
  return page.getByRole("region", {
    name: `Terminal workbench for ${chatId}`,
    exact: true,
  });
}

for (const daemon of [false, true]) {
  test.describe(daemon ? "daemon" : "standalone", () => {
    test.use({ daemon });

    test("admins can reattach and control terminal tabs but members sharing the chat cannot", async ({
      owner,
      remote,
      engine,
    }) => {
      const base = engine.origin + engine.mount;
      const guest = await remote();
      await join(owner, guest);
      const text = "Review the terminal example.";
      const id = await startChat(owner, admin, text);
      const url = `${base}#/chat/${id}`;
      await share(owner, guest, "chat", id, true);
      const host = terminal(owner, id);
      const spawn = `${base}v1/exec/spawn`;
      const [opened] = await Promise.all([
        owner.waitForResponse(spawn),
        host
          .locator("header")
          .getByRole("button", { name: "New terminal" })
          .click(),
      ]);
      expect(opened.status()).toBe(200);
      const first = (await opened.json()) as { process_id: string };
      await expect(host.getByRole("tab")).toHaveCount(1);

      const page = await remote();
      await page.goto(base);
      await credentials(page, admin, "Sign in");
      await workspace(page, admin);
      await page.goto(url);
      const panel = terminal(page, id);
      const tabs = panel.getByRole("tab");
      await expect(tabs).toHaveCount(1);
      const [resized] = await Promise.all([
        page.waitForResponse(`${base}v1/exec/${first.process_id}/resize`),
        tabs.click(),
      ]);
      expect(resized.status()).toBe(200);
      await expect(panel.locator("[data-terminal-process-id]")).toHaveAttribute(
        "data-terminal-process-id",
        first.process_id,
      );
      const [created] = await Promise.all([
        page.waitForResponse(spawn),
        panel.getByRole("button", { name: "New terminal" }).click(),
      ]);
      expect(created.status()).toBe(200);
      const second = (await created.json()) as { process_id: string };
      expect(second.process_id).not.toBe(first.process_id);
      await expect(tabs).toHaveCount(2);
      await expect(host.getByRole("tab")).toHaveCount(2);
      await page.reload();
      await expect(tabs).toHaveCount(2);

      await guest.goto(url);
      await expect(guest.getByText(text, { exact: true })).toBeVisible();
      await expect(terminal(guest, id)).toHaveCount(0);
      const status = await guest.evaluate(async (chatId) => {
        const response = await fetch("v1/exec/spawn", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ chat_id: chatId, pty: true }),
        });
        return response.status;
      }, id);
      expect(status).toBe(403);

      const processUrl = `${base}v1/exec/${second.process_id}`;
      const [ready] = await Promise.all([
        page.waitForResponse(`${processUrl}/resize`),
        tabs.last().click(),
      ]);
      expect(ready.status()).toBe(200);
      const input = panel.locator(".xterm-helper-textarea");
      await input.focus();
      const [written] = await Promise.all([
        page.waitForResponse(`${processUrl}/stdin`),
        page.keyboard.insertText(
          process.platform === "win32"
            ? "Write-Output ('tab-' + 'ready')"
            : "printf 'tab-%s\\n' ready",
        ),
      ]);
      expect(written.status()).toBe(200);
      await input.press("Enter");
      await panel.getByRole("button", { name: "Search terminal" }).click();
      const search = panel.getByLabel("Find in terminal");
      await search.fill("tab-ready");
      await expect
        .poll(async () => {
          await search.press("Enter");
          return input.evaluate((element) => {
            const clipboardData = new DataTransfer();
            element.dispatchEvent(
              new ClipboardEvent("copy", { bubbles: true, clipboardData }),
            );
            return clipboardData.getData("text/plain");
          });
        })
        .toBe("tab-ready");
      await search.press("Escape");
      await expect(search).toHaveCount(0);
      await expect(input).toBeFocused();
      await expect(guest.getByText("tab-ready", { exact: false })).toHaveCount(
        0,
      );
      const [exit] = await Promise.all([
        page.waitForResponse(`${processUrl}/stdin`),
        page.keyboard.insertText("exit"),
      ]);
      expect(exit.status()).toBe(200);
      const [reattached] = await Promise.all([
        page.waitForResponse(`${base}v1/exec/${first.process_id}/resize`),
        input.press("Enter"),
      ]);
      expect(reattached.status()).toBe(200);
      await expect(tabs).toHaveCount(1);
      await expect(host.getByRole("tab")).toHaveCount(1);
      await expect(panel.locator("[data-terminal-process-id]")).toHaveAttribute(
        "data-terminal-process-id",
        first.process_id,
      );
      await expect(search).toHaveCount(0);
      await expect(input).toBeFocused();
      await expect(input).toBeEditable();
      const [resumed] = await Promise.all([
        page.waitForResponse(`${base}v1/exec/${first.process_id}/stdin`),
        page.keyboard.insertText("echo resumed"),
      ]);
      expect(resumed.status()).toBe(200);
      page.once("dialog", (dialog) => void dialog.accept());
      const [closed] = await Promise.all([
        page.waitForResponse(
          `${base}v1/exec/${first.process_id}/kill?chat_id=${id}`,
        ),
        panel.getByRole("button", { name: /^Close / }).click(),
      ]);
      expect(closed.status()).toBe(200);
      await expect(tabs).toHaveCount(0);
      await expect(host.getByRole("tab")).toHaveCount(0);
    });
  });
}
