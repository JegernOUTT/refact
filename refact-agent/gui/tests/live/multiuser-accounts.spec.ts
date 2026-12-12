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
  const [session] = await Promise.all([
    page.waitForResponse(`${origin}/v1/auth/whoami`),
    page.goto(origin),
  ]);
  expect(await session.headerValue("set-cookie")).toBeNull();
  expect(await session.json()).toMatchObject({
    mode: "off",
    caller: { kind: "owner", account: null },
    setupAllowed: false,
  });
  await expect(button(page, "New Chat")).toBeVisible();
  const ordinary = await page.request.get(`${origin}/v1/trajectories/all`, {
    maxRedirects: 0,
  });
  expect(ordinary.status()).toBe(200);
  expect(ordinary.headers()["set-cookie"]).toBeUndefined();
  expect(
    (await page.context().cookies(origin)).map((cookie) => cookie.name),
  ).not.toContain("refact_session");
});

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
  const replacement = { ...member, password: "Fixture-replacement-only-3" };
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
