import { expect } from "@playwright/test";
import {
  admin,
  button,
  chooseMenu,
  credentials,
  dialogLink,
  member,
  startChat,
  test,
  workspace,
} from "./multiuser";
import { restrictToEngine } from "./ownedBrowser";

test.use({
  launchOptions: {
    executablePath: process.env.REFACT_TEST_CHROMIUM,
    args: [
      "--disable-background-networking",
      "--no-proxy-server",
      "--host-resolver-rules=MAP refact-browser.test 127.0.0.1, MAP * ~NOTFOUND",
    ],
  },
});

for (const daemon of [false, true]) {
  test.describe(daemon ? "daemon" : "standalone", () => {
    test.use({ daemon });

    test("the project signs in the new admin under its own hostname", async ({
      engine,
      browser,
      viewport,
    }) => {
      const url = new URL(engine.mount, engine.origin);
      url.hostname = "refact-browser.test";
      const context = await browser.newContext({
        viewport,
        serviceWorkers: "block",
      });
      try {
        await restrictToEngine(context, url.origin);
        const page = await context.newPage();
        const [identity] = await Promise.all([
          page.waitForResponse(new URL("v1/auth/whoami", url).href),
          page.goto(url.href),
        ]);
        expect(await identity.json()).toMatchObject({
          mode: "off",
          setupAllowed: true,
        });
        if (daemon) {
          await expect(button(page, "Reload workspace")).toBeVisible();
          await expect(button(page, "New Chat")).toHaveCount(0);
        } else {
          await chooseMenu(page, "Users");
        }
        await button(page, "Turn on multi-user mode…").click();
        const account = { ...admin, password: "x" };
        await credentials(page, account, "Turn on and sign in");
        await workspace(page, account);
        await page.reload();
        await workspace(page, account);
        await chooseMenu(page, "Users");
        await button(page, "Invite people").click();
        await page
          .getByRole("dialog")
          .getByText("Admin", { exact: true })
          .click();
        await expect(page.getByRole("radio", { name: "Admin" })).toBeChecked();
        await button(page, "Create link").click();
        const invite = await dialogLink(page, "Invite link", "invite");
        expect(await page.evaluate(() => window.isSecureContext)).toBe(false);
        const checkCopy = async (link: string, notice: string) => {
          await button(page, "Copy link").click();
          await expect(page.getByText(notice, { exact: true })).toBeVisible();
          const paste = await page
            .getByRole("dialog")
            .evaluateHandle((dialog) => {
              const input = document.createElement("input");
              dialog.append(input);
              input.focus();
              return input;
            });
          await page.keyboard.press("ControlOrMeta+v");
          expect(
            await paste.evaluate(
              (input, expected) => input.value === expected,
              link,
            ),
          ).toBe(true);
          await paste.dispose();
          await button(page, "Done").click();
        };
        await checkCopy(invite, "Invite link copied.");
        const other = await browser.newContext({
          viewport,
          serviceWorkers: "block",
        });
        try {
          await restrictToEngine(other, url.origin);
          const guest = await other.newPage();
          await guest.goto(invite);
          await credentials(guest, member, "Create account and sign in");
          await expect(button(guest, "New Chat")).toBeVisible();
        } finally {
          await other.close();
        }
        await page.bringToFront();
        await button(page, "Back").click();
        await chooseMenu(page, "Users");
        await button(page, `More actions for ${member.username}`).click();
        await page
          .getByRole("menuitem", { name: "Create password reset link…" })
          .click();
        await checkCopy(
          await dialogLink(page, "Reset link", "reset"),
          "Reset link copied.",
        );
        await button(page, "Back").click();
        await startChat(page, account, "Share these meeting notes.");
        await button(page, "Public link to this chat").click();
        await page
          .getByRole("dialog", { name: "Public link" })
          .getByRole("button", { name: "Create link" })
          .click();
        await checkCopy(
          await dialogLink(page, "Public link", "share"),
          "Link copied.",
        );
      } finally {
        await context.close();
      }
    });
  });
}
