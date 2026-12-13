import { expect } from "@playwright/test";
import {
  admin,
  button,
  chooseMenu,
  credentials,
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
        await expect(button(page, "Invite people")).toBeVisible();
      } finally {
        await context.close();
      }
    });
  });
}
