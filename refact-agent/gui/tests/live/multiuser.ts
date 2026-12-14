import { expect, type BrowserContext, type Page } from "@playwright/test";
import { live, restrictToEngine } from "./ownedBrowser";

export const admin = { username: "alice", password: "Fixture-admin-only-1" };
export const member = { username: "bob", password: "Fixture-member-only-2" };
export const reply = "first-turn-receipt-acknowledged";

export const button = (page: Page, name: string) =>
  page.getByRole("button", { name, exact: true });

export async function chooseMenu(page: Page, name: string) {
  await button(page, "Menu").click();
  await page.getByRole("menuitem", { name, exact: true }).click();
}

export async function whoami(page: Page) {
  return page.evaluate(async () => {
    const response = await fetch("/v1/auth/whoami", {
      cache: "no-store",
      redirect: "error",
    });
    if (!response.ok) throw new Error(`whoami: ${response.status}`);
    return (await response.json()) as {
      mode: string;
      caller: {
        kind: string;
        account?: { username: string; role: string; id: string };
      };
    };
  });
}

export async function credentials(
  page: Page,
  account: typeof admin,
  submit: string,
) {
  const username = page.getByLabel("Username", { exact: true });
  const password = page.getByLabel("Password", { exact: true });
  await expect(username).toHaveAttribute("autocomplete", "username");
  await expect(password).toHaveAttribute(
    "autocomplete",
    submit === "Sign in" ? "current-password" : "new-password",
  );
  await username.fill(account.username);
  await password.fill(account.password);
  const [posted] = await Promise.all([
    page.waitForResponse((res) => {
      const req = res.request();
      return req.isNavigationRequest() && req.method() === "POST";
    }),
    button(page, submit).click(),
  ]);
  expect(await posted.request().headerValue("origin")).toBe(
    new URL(page.url()).origin,
  );
  expect(posted.status(), `native form: ${submit}`).toBe(303);
}

export async function workspace(
  page: Page,
  account: typeof admin,
  kind = "account",
) {
  await expect(button(page, "New Chat")).toBeVisible();
  const session = await whoami(page);
  expect(session).toMatchObject({
    mode: "on",
    caller: {
      kind,
      account: {
        username: account.username,
        role: account.username === admin.username ? "admin" : "user",
      },
    },
  });
  const cookies = await page.context().cookies(page.url());
  expect(
    cookies
      .filter((cookie) => cookie.name === "refact_session")
      .map(({ httpOnly, sameSite }) => ({ httpOnly, sameSite })),
  ).toEqual([{ httpOnly: true, sameSite: "Strict" }]);
}

export const test = live.extend<{
  owner: Page;
  remote: () => Promise<Page>;
}>({
  multiuser: true,
  owner: async ({ page, engine }, use) => {
    await page.goto(engine.origin + engine.mount, {
      waitUntil: "domcontentloaded",
    });
    await expect(button(page, "New Chat")).toBeVisible();
    await chooseMenu(page, "Users");
    await button(page, "Turn on multi-user mode…").click();
    await expect(
      page.getByRole("dialog", { name: "Create your admin account" }),
    ).toBeVisible();
    await credentials(page, admin, "Turn on and sign in");
    await workspace(page, admin, "owner");
    await use(page);
  },
  remote: async ({ browser, origin, viewport }, use) => {
    const contexts: BrowserContext[] = [];
    try {
      await use(async () => {
        // A forwarding hop removes the loopback owner privilege, not the session checks.
        const context = await browser.newContext({
          viewport,
          serviceWorkers: "block",
          extraHTTPHeaders: { "X-Forwarded-For": "192.0.2.10" },
        });
        contexts.push(context);
        await restrictToEngine(context, origin);
        return context.newPage();
      });
    } finally {
      await Promise.all(contexts.map((context) => context.close()));
    }
  },
});

export async function dialogLink(page: Page, name: string, kind: string) {
  const link = page
    .getByRole("dialog")
    .getByRole("textbox", { name, exact: true });
  await expect(link).toBeVisible();
  const url = new URL(await link.inputValue());
  expect(url.origin).toBe(new URL(page.url()).origin);
  expect(url.pathname).toBe(new URL(page.url()).pathname);
  expect(url.hash.startsWith(`#/${kind}/`)).toBe(true);
  return url.href;
}

export async function share(
  owner: Page,
  guest: Page,
  kind: "chat" | "task",
  id: string,
  granted: boolean,
) {
  const account = (await whoami(guest)).caller.account;
  if (!account) throw new Error("Expected an authenticated guest");
  const key = encodeURIComponent(`${kind}:${id}`);
  const path = new URL(
    `v1/access/items/${key}/users/${account.id}`,
    owner.url(),
  ).pathname;
  await button(owner, `Share ${kind}`).click();
  const toggle = owner.getByRole("switch", {
    name: member.username,
    exact: true,
  });
  await expect(toggle).toBeChecked({ checked: !granted });
  const [changed] = await Promise.all([
    owner.waitForResponse(
      (res) =>
        res.request().method() === "PUT" &&
        new URL(res.url()).pathname === path,
    ),
    toggle.click(),
  ]);
  expect(changed.request().postDataJSON()).toEqual({ granted });
  expect(changed.status()).toBe(204);
  await expect(toggle).toBeChecked({ checked: granted });
  await owner.keyboard.press("Escape");
  await expect(toggle).toBeHidden();
}

export async function join(owner: Page, guest: Page) {
  await chooseMenu(owner, "Users");
  await button(owner, "Invite people").click();
  await button(owner, "Create link").click();
  const invite = await dialogLink(owner, "Invite link", "invite");
  await guest.goto(invite);
  await credentials(guest, member, "Create account and sign in");
  await workspace(guest, member);
  await button(owner, "Done").click();
  await expect(
    button(owner, `More actions for ${member.username}`),
  ).toBeVisible();
  await button(owner, "Back").click();
  await expect(button(owner, "Invite people")).toHaveCount(0);
  return invite;
}

export async function send(page: Page, author: typeof admin, text: string) {
  await expect(
    page.getByRole("img", {
      name: `Sending as ${author.username}`,
      exact: true,
    }),
  ).toBeVisible();
  await page
    .getByTestId("chat-form-textarea")
    .filter({ visible: true })
    .fill(text);
  const [response] = await Promise.all([
    page.waitForResponse((res) => {
      const req = res.request();
      return (
        req.method() === "POST" &&
        /\/v1\/chats\/[^/]+\/commands$/.test(res.url()) &&
        (req.postDataJSON() as { type: string }).type === "user_message"
      );
    }),
    button(page, "Send message").click(),
  ]);
  expect(response.ok(), `user_message HTTP ${response.status()}`).toBeTruthy();
  return response.url();
}

export async function startChat(
  page: Page,
  author: typeof admin,
  text: string,
) {
  await button(page, "New Chat").click();
  const [created, commandUrl] = await Promise.all([
    page.waitForResponse(
      (res) =>
        res.request().method() === "POST" &&
        res.url() === new URL("v1/chats", page.url()).href,
    ),
    send(page, author, text),
  ]);
  expect(created.ok(), `create chat HTTP ${created.status()}`).toBeTruthy();
  const { chat_id: id } = (await created.json()) as { chat_id: string };
  expect(commandUrl).toBe(`${created.url()}/${id}/commands`);
  await expect(
    page.getByRole("tabpanel").getByText(reply, { exact: true }),
  ).toBeVisible();
  return id;
}
