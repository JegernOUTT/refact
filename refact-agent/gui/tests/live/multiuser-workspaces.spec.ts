import { expect } from "@playwright/test";
import { admin, button, join, share, startChat, test } from "./multiuser";

test.use({ daemon: true });

test("a workspace link follows project access and shares edits, not private drafts", async ({
  owner,
  remote,
  engine,
}) => {
  const guest = await remote();
  await join(owner, guest);
  const question = "Review the release plan.";
  const id = await startChat(owner, admin, question);
  const name = "Release review";
  await button(owner, "Workspaces").click();
  await expect(button(owner, "Copy workspace link for Default")).toHaveCount(0);
  await button(owner, "Save layout as…").click();
  await owner.getByLabel("Workspace name").fill(name);
  await button(owner, "Save").click();
  await expect(owner).toHaveURL(/#\/workspace\/(?!default$)[\w-]+$/);
  const link = owner.url();
  const key = new URL(link).hash.split("/").at(-1);
  const base = engine.origin + engine.mount;
  expect(link).toBe(`${base}#/workspace/${key}`);
  const draft = "A note for the author only";
  await owner.getByTestId("chat-form-textarea").fill(draft);
  await guest.goto(link);
  await expect(
    guest.getByText(/not saved or you do not have access/),
  ).toBeVisible();
  await expect(guest.getByText(question, { exact: true })).toHaveCount(0);
  await share(owner, guest, "chat", id, true);
  await guest.goto(link);
  await expect(
    guest.getByRole("tabpanel").getByText(question, { exact: true }),
  ).toBeVisible();
  await expect(guest.getByTestId("chat-form-textarea")).toHaveValue("");
  await button(guest, "Workspaces").click();
  await expect(button(guest, "Copy workspace link for Default")).toHaveCount(0);
  await expect(button(guest, `Copy workspace link for ${name}`)).toBeVisible();
  const personalTabs = async () => {
    const response = await fetch("v1/workspaces", { cache: "no-store" });
    if (!response.ok) throw new Error(`Workspace list: ${response.status}`);
    const { workspaces } = (await response.json()) as {
      workspaces: { id: string; layout: { tabs: string[] } }[];
    };
    return workspaces.find((item) => item.id === "default")?.layout.tabs;
  };
  expect(await owner.evaluate(personalTabs)).toContain(`chat:${id}`);
  expect(await guest.evaluate(personalTabs)).toEqual([]);
  await button(guest, `Rename ${name}`).click();
  await guest.getByLabel("Workspace name").fill("Ready to ship");
  const [save] = await Promise.all([
    guest.waitForResponse(
      (response) =>
        response.request().method() === "PUT" &&
        response.url() === `${base}v1/workspaces/${key}`,
    ),
    button(guest, "Save").click(),
  ]);
  expect(save.status()).toBe(200);
  expect(save.request().postData()).not.toContain(draft);
  await button(owner, "Workspaces").click();
  await expect(button(owner, "Ready to ship, 1 chat")).toHaveAttribute(
    "aria-current",
    "true",
  );
  await owner.keyboard.press("Escape");
  await expect(owner.getByTestId("chat-form-textarea")).toHaveValue(draft);
  await expect(owner).toHaveURL(link);
  await guest.reload();
  await expect(
    guest.getByRole("tabpanel").getByText(question, { exact: true }),
  ).toBeVisible();
  await expect(guest).toHaveURL(link);
  await share(owner, guest, "chat", id, false);
  await button(guest, "Workspaces").click();
  await expect(button(guest, "Ready to ship, 1 chat")).toHaveCount(0);
  await expect(guest.getByText(question, { exact: true })).toHaveCount(0);
});
