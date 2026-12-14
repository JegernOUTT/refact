import { expect, type Page, type Request } from "@playwright/test";
import {
  admin,
  button,
  dialogLink,
  reply,
  send,
  startChat,
  test,
} from "./multiuser";

const question = "Summarize the fixture schedule.";
const followup = "The later meeting is at noon.";

function messageLinkButton(owner: Page) {
  return owner
    .getByRole("group", { name: "Message actions" })
    .filter({ has: button(owner, "Edit message") })
    .getByRole("button", { name: "Public link to this message", exact: true });
}

async function issue(
  owner: Page,
  kind: "chat" | "message" | "app",
  live = false,
) {
  if (kind === "message") {
    const message = owner
      .getByRole("tabpanel")
      .locator("[data-user-message]")
      .filter({ has: owner.getByText(question, { exact: true }) });
    await message.hover();
    const actions = message.getByRole("button", { name: "Message actions" });
    if ((await actions.getAttribute("aria-expanded")) !== "true")
      await actions.click();
    await messageLinkButton(owner).click();
  } else {
    await button(owner, `Public link to this ${kind}`).click();
  }
  const dialog = owner.getByRole("dialog", { name: "Public link" });
  const create = dialog.getByRole("button", { name: "Create link" });
  if (live) {
    await dialog.getByText("Live", { exact: true }).click();
    await expect(dialog.getByRole("radio", { name: "Live" })).toBeChecked();
    await expect(create).toBeDisabled();
    await dialog.getByRole("checkbox").click();
  }
  const [created] = await Promise.all([
    owner.waitForResponse(
      (res) =>
        res.request().method() === "POST" &&
        new URL(res.url()).pathname === "/v1/shares",
    ),
    create.click(),
  ]);
  expect(created.status()).toBe(201);
  const { id, code } = (await created.json()) as { id: string; code: string };
  const link = await dialogLink(owner, "Public link", "share");
  expect(new URL(link).hash === `#/share/${code}`).toBe(true);
  return { link, id };
}

async function openPublic(page: Page, link: string) {
  const { origin, hash } = new URL(link);
  const url = `${origin}/v1/shared/${hash.slice("#/share/".length)}`;
  const requests: Request[] = [];
  // A benign cookie makes a missing credentials:omit observable on a public read.
  await page
    .context()
    .addCookies([{ url: origin, name: "fixture", value: "local" }]);
  page.on("request", (req) => {
    if (new URL(req.url()).pathname.startsWith("/v1/")) requests.push(req);
  });
  const [opened] = await Promise.all([
    page.waitForResponse(url),
    page.goto(link),
  ]);
  expect(opened.status()).toBe(200);
  return {
    url,
    async expectIsolated() {
      await expect(
        page.locator('[data-element="app-root"],form,textarea'),
      ).toHaveCount(0);
      expect(requests.length).toBeGreaterThan(0);
      for (const req of requests) {
        expect(
          req.url() === url && req.method() === "GET",
          "viewer called a workspace API",
        ).toBe(true);
        const headers = await req.allHeaders();
        expect("cookie" in headers || "authorization" in headers).toBe(false);
      }
    },
  };
}

async function revoke(
  owner: Page,
  viewer: Page,
  id: string,
  publicUrl: string,
  label = "Revoke link",
) {
  const [deleted, gone] = await Promise.all([
    owner.waitForResponse(
      (res) =>
        res.request().method() === "DELETE" &&
        new URL(res.url()).pathname === `/v1/shares/${id}`,
    ),
    viewer.waitForResponse(
      (res) => res.url() === publicUrl && res.status() === 404,
    ),
    button(owner, label).click(),
  ]);
  expect(deleted.status()).toBe(204);
  expect(gone.request().method()).toBe("GET");
  await expect(viewer.getByRole("alert")).toHaveText(
    "This link is unavailable.",
  );
  await expect(viewer.locator("article,iframe")).toHaveCount(0);
}

test("anonymous message snapshots show just the chosen message until revoked", async ({
  owner,
  remote,
}) => {
  await startChat(owner, admin, question);
  const { id, link } = await issue(owner, "message");
  const viewer = await remote();
  const view = await openPublic(viewer, link);
  await expect(
    viewer.getByRole("heading", { name: "Shared message" }),
  ).toBeVisible();
  await expect(viewer.getByText("Read-only · Snapshot")).toBeVisible();
  await expect(viewer.getByRole("article")).toHaveCount(1);
  await expect(viewer.getByText(question, { exact: true })).toBeVisible();
  await expect(viewer.getByText(reply)).toHaveCount(0);
  await revoke(owner, viewer, id, view.url);
  await view.expectIsolated();
});

test("a live message follows the guarded Edit action, not the new reply or neighboring rows", async ({
  owner,
  remote,
}) => {
  await startChat(owner, admin, question);
  const snapshot = await issue(owner, "message");
  await button(owner, "Done").click();
  await expect(messageLinkButton(owner)).toBeFocused();
  const live = await issue(owner, "message", true);
  const viewer = await remote();
  const view = await openPublic(viewer, live.link);
  await expect(viewer.getByText(question, { exact: true })).toBeVisible();
  await button(owner, "Done").click();
  await expect(messageLinkButton(owner)).toBeFocused();
  await button(owner, "Close message actions").click();
  await expect(messageLinkButton(owner)).toHaveCount(0);
  await owner
    .getByRole("tabpanel")
    .getByText(question, { exact: true })
    .click();
  const input = owner.getByTestId("chat-form-textarea");
  await expect(input).toHaveValue(`${question}\n`);
  await input.fill(followup);
  await button(owner, "Submit").click();
  await expect(
    owner.getByRole("tabpanel").getByText(followup, { exact: true }),
  ).toBeVisible();
  await expect(viewer.getByText(followup, { exact: true })).toBeVisible();
  await expect(viewer.getByRole("article")).toHaveCount(1);
  await expect(viewer.getByText(reply)).toHaveCount(0);
  await view.expectIsolated();
  const original = await remote();
  const frozen = await openPublic(original, snapshot.link);
  await expect(original.getByText(question, { exact: true })).toBeVisible();
  await expect(original.getByText(followup)).toHaveCount(0);
  await frozen.expectIsolated();
});

test("a public chat renders the original message formatting without workspace controls", async ({
  owner,
  remote,
}) => {
  const prompt = [
    "Compare **two forecasts** for `Tuesday`.",
    "",
    "| Forecast | Chance |",
    "| --- | --- |",
    "| Rain | 35% |",
    "",
    "```ts",
    "const weekday = 'Tuesday';",
    "```",
  ].join("\n");
  await startChat(owner, admin, prompt);
  const { link } = await issue(owner, "chat");
  await button(owner, "Done").click();
  const viewer = await remote();
  const view = await openPublic(viewer, link);
  const rows = viewer.getByRole("article");
  await expect(rows).toHaveCount(2);
  const sharedPrompt = rows.first();
  await expect(sharedPrompt.locator("bdi + time[datetime]")).toBeVisible();
  const original = owner.getByRole("tabpanel").locator("[data-author-tone]");
  const shared = sharedPrompt.locator("[data-author-tone]");
  await expect(original.locator("bdi")).toHaveText(admin.username);
  await expect(shared.locator("bdi")).toHaveText(admin.username);
  await expect(shared).toHaveCSS(
    "border-inline-start-color",
    await original.evaluate(
      (node) => getComputedStyle(node).borderInlineStartColor,
    ),
  );
  for (const transcript of [owner.getByRole("tabpanel"), sharedPrompt]) {
    await expect(transcript.locator("strong")).toHaveText("two forecasts");
    await expect(transcript.getByRole("cell", { name: "35%" })).toBeVisible();
    await expect(transcript.locator("pre code")).toHaveText(
      "const weekday = 'Tuesday';",
    );
  }
  await expect(rows.last().getByText(reply, { exact: true })).toBeVisible();
  await expect(
    viewer.locator("button, input, [contenteditable], [data-editable]"),
  ).toHaveCount(0);
  await view.expectIsolated();
});

for (const mode of ["Snapshot", "Live"] as const) {
  test(`anonymous ${mode} chat honors its update policy and revocation without reload`, async ({
    owner,
    remote,
  }) => {
    await startChat(owner, admin, question);
    const { id, link } = await issue(owner, "chat", mode === "Live");
    await button(owner, "Done").click();
    const viewer = await remote();
    const view = await openPublic(viewer, link);
    await expect(
      viewer.getByRole("heading", { name: "Shared chat" }),
    ).toBeVisible();
    await expect(viewer.getByText(`Read-only · ${mode}`)).toBeVisible();
    await expect(viewer.getByText(question, { exact: true })).toBeVisible();
    await expect(
      viewer.getByText(admin.username, { exact: true }),
    ).toBeVisible();
    await expect(viewer.getByText(reply, { exact: true })).toBeVisible();
    await send(owner, admin, followup);
    await expect(
      owner.getByRole("tabpanel").getByText(reply, { exact: true }),
    ).toHaveCount(2);
    const update = await viewer.waitForRequest(view.url);
    const poll = await update.response();
    if (!poll) throw new Error("Public view update did not complete");
    expect(poll.status()).toBe(200);
    const { messages } = (await poll.json()) as {
      messages: { text: string }[];
    };
    expect(messages.map((message) => message.text)).toEqual(
      mode === "Live"
        ? [`${question}\n`, reply, `${followup}\n`, reply]
        : [`${question}\n`, reply],
    );
    await expect(viewer.getByText(followup, { exact: true })).toHaveCount(
      mode === "Live" ? 1 : 0,
    );
    await button(owner, "Public link to this chat").click();
    await revoke(
      owner,
      viewer,
      id,
      view.url,
      `Revoke Chat · ${mode} · ${id.slice(0, 8)}`,
    );
    await view.expectIsolated();
  });
}

test("only published static app content reaches the sandbox, never the draft or runtime", async ({
  owner,
  origin,
  remote,
}) => {
  const command = async (data: Record<string, string>) => {
    const response = await owner.request.post(`${origin}/v1/apps/commands`, {
      data,
      maxRedirects: 0,
    });
    expect(response.status(), `app ${data.action}`).toBe(200);
    return (await response.json()) as {
      revision: string;
      manifest: { app_id: string };
    };
  };
  const app = await command({
    action: "create",
    slug: "agenda",
    name: "Agenda",
  });
  const app_id = app.manifest.app_id;
  const tryShare = async () =>
    (
      await owner.request.post(`${origin}/v1/shares`, {
        data: { kind: "app", id: app_id },
        maxRedirects: 0,
      })
    ).status();
  expect(await tryShare()).toBe(404);
  await command({ action: "publish", app_id, expected_revision: app.revision });
  expect(await tryShare()).toBe(422);
  const edit = (expected_revision: string, content: string) =>
    command({
      action: "write_file",
      app_id,
      expected_revision,
      path: "ui/index.html",
      content,
    });
  const safe = await edit(
    app.revision,
    "<main><p>Published meeting</p></main>",
  );
  await command({
    action: "publish",
    app_id,
    expected_revision: safe.revision,
  });
  await edit(safe.revision, "<p>Unpublished draft</p>");
  await button(owner, "Apps").click();
  const { id, link } = await issue(owner, "app");
  const viewer = await remote();
  const view = await openPublic(viewer, link);
  await expect(viewer.getByRole("heading", { name: "Agenda" })).toBeVisible();
  const frame = viewer.locator('iframe[title="Read-only published app"]');
  await expect(frame).toHaveAttribute("sandbox", "");
  await expect(frame.contentFrame().locator("body")).toHaveText(
    "Published meeting",
  );
  await expect(
    frame.contentFrame().locator("script,form,a,button,input,iframe"),
  ).toHaveCount(0);
  await revoke(owner, viewer, id, view.url);
  await view.expectIsolated();
});
