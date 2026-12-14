import { expect, type Page } from "@playwright/test";
import {
  admin,
  button,
  chooseMenu,
  credentials,
  dialogLink,
  join,
  member,
  test,
  whoami,
  workspace,
} from "./multiuser";

const signIn = (page: Page) =>
  page.getByRole("heading", { name: "Sign in to Refact" });

async function refused(page: Page, account: typeof admin) {
  await credentials(page, account, "Sign in");
  await expect(page.getByRole("alert")).toHaveText(
    "Wrong username or password.",
  );
  expect((await whoami(page)).caller).toEqual({ kind: "unauthenticated" });
  await expect(button(page, "New Chat")).toHaveCount(0);
}

test("mode off keeps the existing workspace usable without a session", async ({
  remote,
  origin,
}) => {
  const page = await remote();
  const catalogRequests: string[] = [];
  page.on("request", (request) => {
    const { pathname } = new URL(request.url());
    if (pathname.startsWith("/v1/workspaces")) catalogRequests.push(pathname);
  });
  const [session] = await Promise.all([
    page.waitForResponse(`${origin}/v1/auth/whoami`),
    page.goto(origin),
  ]);
  expect(await session.headerValue("set-cookie")).toBeNull();
  expect(await session.json()).toMatchObject({
    mode: "off",
    caller: { kind: "owner", account: null },
    setupAllowed: true,
    workspaceSyncAllowed: false,
  });
  await expect(button(page, "New Chat")).toBeVisible();
  const ordinary = await page.request.get(`${origin}/v1/trajectories/all`, {
    maxRedirects: 0,
  });
  expect(ordinary.status()).toBe(200);
  expect(ordinary.headers()["set-cookie"]).toBeUndefined();
  expect(catalogRequests).toEqual([]);
  expect(
    (await page.context().cookies(origin)).map((cookie) => cookie.name),
  ).not.toContain("refact_session");
});

for (const daemon of [false, true]) {
  test.describe(daemon ? "daemon project" : "standalone project", () => {
    test.use({ daemon });

    test("a remote browser can set up, manage and resume accounts without becoming the host", async ({
      remote,
      engine,
    }) => {
      const base = engine.origin + engine.mount;
      const account = { ...admin, password: "é" };
      const page = await remote();
      await page.goto(base);
      await chooseMenu(page, "Users");
      await button(page, "Turn on multi-user mode…").click();
      const username = page.getByLabel("Username", { exact: true });
      const password = page.getByLabel("Password", { exact: true });
      await username.fill("owner");
      await password.fill(account.password);
      await button(page, "Turn on and sign in").click();
      await expect(username).toHaveAccessibleDescription(/reserved/);
      await expect(password).toHaveValue(account.password);
      await credentials(page, account, "Turn on and sign in");
      await workspace(page, account);
      const first = (await whoami(page)).caller.account;
      expect(first?.id).toBeTruthy();
      const guest = await remote();
      await join(page, guest);
      await chooseMenu(page, "Users");
      await expect(
        button(page, `More actions for ${member.username}`),
      ).toBeVisible();
      const [disabled] = await Promise.all([
        page.waitForResponse(`${base}v1/auth/disable`),
        page.getByRole("switch", { name: "Multi-user mode" }).click(),
      ]);
      expect(disabled.status()).toBe(204);
      const returning = await remote();
      await returning.goto(base);
      await chooseMenu(returning, "Users");
      await button(returning, "Turn on multi-user mode…").click();
      await expect(
        returning.getByLabel("Password", { exact: true }),
      ).toHaveCount(0);
      const [resumed] = await Promise.all([
        returning.waitForResponse(`${base}v1/auth/enable`),
        button(returning, "Turn back on").click(),
      ]);
      expect(resumed.status()).toBe(303);
      expect(resumed.request().postData()).toBe("action=resume");
      expect(await resumed.headerValue("set-cookie")).toBeNull();
      await expect(signIn(returning)).toBeVisible();
      await credentials(returning, account, "Sign in");
      await workspace(returning, account);
      expect((await whoami(returning)).caller.account).toEqual(first);
      await chooseMenu(returning, "Users");
      await expect(
        button(returning, `More actions for ${member.username}`),
      ).toBeVisible();
    });
  });
}

test("first admin can sign in remotely, reload, and sign out; local owner needs no cookie", async ({
  owner,
  origin,
  remote,
}) => {
  const page = await remote();
  await page.goto(origin);
  await expect(signIn(page)).toBeVisible();
  expect(
    await page.evaluate(async () => (await fetch("/v1/users")).status),
  ).toBe(401);
  await refused(page, { ...admin, password: "Fixture-wrong-only" });
  await credentials(page, admin, "Sign in");
  await workspace(page, admin);
  await page.reload();
  await workspace(page, admin);
  await chooseMenu(page, "Sign out");
  await expect(signIn(page)).toBeVisible();
  expect((await whoami(page)).caller).toEqual({ kind: "unauthenticated" });

  await owner.context().clearCookies();
  await owner.reload();
  await expect(button(owner, "New Chat")).toBeVisible();
  expect((await whoami(owner)).caller).toMatchObject({
    kind: "owner",
    account: { username: admin.username },
  });
});

test("a single-use invite creates a member; reset signs out the previous browser and replaces the password", async ({
  owner,
  remote,
}) => {
  const guest = await remote();
  const invite = await join(owner, guest);
  expect(
    await guest.evaluate(async () => (await fetch("/v1/users")).status),
  ).toBe(403);
  await button(guest, "Menu").click();
  await expect(
    guest.getByRole("menuitem", { name: "Users", exact: true }),
  ).toHaveCount(0);
  await guest.keyboard.press("Escape");

  const next = await remote();
  await next.goto(invite);
  await expect(
    next.getByRole("heading", { name: "This invite link can't be used" }),
  ).toBeVisible();
  await expect(button(next, "Create account and sign in")).toHaveCount(0);
  expect((await whoami(next)).caller).toEqual({ kind: "unauthenticated" });

  await chooseMenu(owner, "Users");
  await button(owner, `More actions for ${member.username}`).click();
  await owner
    .getByRole("menuitem", { name: "Create password reset link…" })
    .click();
  const reset = await dialogLink(owner, "Reset link", "reset");
  await next.goto(reset);
  const replacement = { ...member, password: "x" };
  const password = next.getByLabel("New password", { exact: true });
  await expect(password).toHaveAttribute("autocomplete", "new-password");
  await password.fill(replacement.password);
  await button(next, "Save new password").click();
  await expect(signIn(next)).toBeVisible();
  await guest.reload();
  await expect(signIn(guest)).toBeVisible();
  await guest.goto(reset);
  await expect(
    guest.getByRole("heading", { name: "Reset link unavailable" }),
  ).toBeVisible();
  await refused(next, member);
  await credentials(next, replacement, "Sign in");
  await workspace(next, replacement);
});
