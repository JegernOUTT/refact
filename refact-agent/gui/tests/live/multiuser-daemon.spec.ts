import { expect } from "@playwright/test";
import {
  admin,
  button,
  credentials,
  dialogLink,
  join,
  member,
  send,
  share,
  startChat,
  test,
  workspace,
} from "./multiuser";

test.use({ daemon: true });

test("the daemon keeps sign-in, grants, live attribution and public views on the correct mount", async ({
  owner,
  remote,
  engine,
}) => {
  const { origin, mount } = engine;
  const base = origin + mount;
  const consolePage = await remote();
  await consolePage.goto(origin);
  await credentials(consolePage, admin, "Sign in");
  await expect(consolePage.getByTestId("daemon-dashboard-shell")).toBeVisible();
  await expect(consolePage.getByText("Live", { exact: true })).toBeVisible();
  await expect(button(consolePage, "Settings")).toHaveCount(0);
  await button(consolePage, "Sign out").click();
  await expect(
    consolePage.getByRole("heading", { name: "Sign in to Refact" }),
  ).toBeVisible();
  const guest = await remote();
  await join(owner, guest);
  await guest.reload();
  await workspace(guest, member);
  await guest.goto(origin);
  await expect(guest).toHaveURL(`${origin}/picker`);
  await guest.locator(`a[href="${mount}"]`).click();
  await workspace(guest, member);
  const id = await startChat(owner, admin, "Review the project agenda.");
  const row = guest.getByTestId(`stream-row-${id}`);
  await guest.goto(`${base}#/dashboard`);
  await expect(row).toHaveCount(0);
  await share(owner, guest, "chat", id, true);
  await row.getByRole("link").click();
  await expect(
    guest
      .getByRole("tabpanel")
      .getByText("Review the project agenda.", { exact: true }),
  ).toBeVisible();
  await send(guest, member, "Consider the new timeline.");
  const host = owner.getByRole("tabpanel");
  await expect(
    host.getByText("Consider the new timeline.", { exact: true }),
  ).toBeVisible();
  await expect(host.locator('bdi[title="bob"] + time[datetime]')).toBeVisible();
  await share(owner, guest, "chat", id, false);
  await expect(
    guest.getByText("This chat is not shared with you"),
  ).toBeVisible();
  await button(owner, "Public link to this chat").click();
  await owner
    .getByRole("dialog", { name: "Public link" })
    .getByRole("button", { name: "Create link" })
    .click();
  const link = await dialogLink(owner, "Public link", "share");
  const viewer = await remote();
  await viewer.goto(link);
  await expect(
    viewer.getByRole("heading", { name: "Shared chat" }),
  ).toBeVisible();
  await expect(
    viewer.getByText("Consider the new timeline.", { exact: true }),
  ).toBeVisible();
  await expect(viewer.getByTestId("chat-form-textarea")).toHaveCount(0);
});
