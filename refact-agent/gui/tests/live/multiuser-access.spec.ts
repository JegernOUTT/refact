import { expect, type Page } from "@playwright/test";
import {
  admin,
  button,
  chooseMenu,
  credentials,
  dialogLink,
  join,
  member,
  reply,
  send,
  share,
  startChat,
  test,
  whoami,
  workspace,
} from "./multiuser";

const first = "Review the meeting notes.";
const second = "Add the Tuesday discussion.";

async function savedUserMessage(owner: Page, chatId: string) {
  const { origin } = new URL(owner.url());
  const url = `${origin}/v1/trajectories/${chatId}`;
  let messageId: string | undefined;
  await expect
    .poll(async () => {
      const response = await owner.request.get(url, { maxRedirects: 0 });
      if (response.status() === 404) return false;
      if (!response.ok()) throw new Error(`trajectory: ${response.status()}`);
      const body = (await response.json()) as {
        messages: { role: string; message_id: string }[];
      };
      messageId = body.messages.find((message) => message.role === "user")
        ?.message_id;
      return !!messageId;
    })
    .toBe(true);
  if (!messageId) throw new Error("Expected a saved message id");
  return `/v1/chats/${chatId}/messages/${encodeURIComponent(messageId)}`;
}

async function readStatus(guest: Page, path: string) {
  return guest.evaluate(
    async (url) =>
      (await fetch(url, { redirect: "error", cache: "no-store" })).status,
    path,
  );
}

function watchReloads(page: Page) {
  const navigations: string[] = [];
  page.on("request", (req) => {
    if (req.isNavigationRequest() && req.frame() === page.mainFrame())
      navigations.push(req.method());
  });
  return () =>
    expect(navigations, "access changes should not reload the client").toEqual(
      [],
    );
}

test("Everything includes project chats from before setup, new chats and live changes to access", async ({
  page: owner,
  remote,
  origin,
}) => {
  await owner.goto(origin);
  await button(owner, "New Chat").click();
  await owner.getByTestId("chat-form-textarea").fill(first);
  const [created] = await Promise.all([
    owner.waitForResponse(
      (res) =>
        res.request().method() === "POST" && res.url() === `${origin}/v1/chats`,
    ),
    button(owner, "Send message").click(),
  ]);
  expect(created.ok()).toBe(true);
  const { chat_id: oldId } = (await created.json()) as { chat_id: string };
  await expect(
    owner.getByRole("tabpanel").getByText(reply, { exact: true }),
  ).toBeVisible();
  const message = await savedUserMessage(owner, oldId);
  await chooseMenu(owner, "Users");
  await button(owner, "Turn on multi-user mode…").click();
  await credentials(owner, admin, "Turn on and sign in");
  await workspace(owner, admin, "owner");
  const newId = await startChat(owner, admin, second);
  await chooseMenu(owner, "Users");
  await button(owner, "Invite people").click();
  await owner
    .getByRole("dialog")
    .getByText("Everything", { exact: true })
    .click();
  await expect(owner.getByRole("radio", { name: "Everything" })).toBeChecked();
  await button(owner, "Create link").click();
  const guest = await remote();
  await guest.goto(await dialogLink(owner, "Invite link", "invite"));
  await credentials(guest, member, "Create account and sign in");
  await workspace(guest, member);
  await button(owner, "Done").click();
  await guest.goto(`${origin}/#/dashboard`);
  const oldRow = guest.getByTestId(`stream-row-${oldId}`);
  const newRow = guest.getByTestId(`stream-row-${newId}`);
  await expect(newRow).toBeVisible();
  await expect(oldRow).toBeVisible();
  expect(await readStatus(guest, message)).toBe(200);
  await guest.reload();
  await expect(oldRow).toBeVisible();
  await oldRow.getByRole("link").click();
  await expect(
    guest.getByRole("tabpanel").getByText(first, { exact: true }),
  ).toBeVisible();
  await guest.goto(`${origin}/#/dashboard`);
  await expect(newRow).toBeVisible();
  const noReloads = watchReloads(guest);
  const manage = owner.getByRole("button", { name: /^Manage access for bob:/ });
  const change = async (name: string) => {
    await manage.click();
    await owner.getByRole("dialog").getByText(name, { exact: true }).click();
    await expect(owner.getByRole("radio", { name, exact: true })).toBeChecked();
    await button(owner, "Save access").click();
    await expect(button(owner, "Save access")).toHaveCount(0);
  };
  await change("Selected chats and tasks");
  await expect(oldRow).toHaveCount(0);
  await expect(newRow).toHaveCount(0);
  expect(await readStatus(guest, message)).toBe(403);
  await change("Everything");
  await expect(oldRow).toBeVisible();
  await expect(newRow).toBeVisible();
  await button(owner, "Back").click();
  const later = await startChat(owner, admin, "Plan the next meeting.");
  await expect(guest.getByTestId(`stream-row-${later}`)).toBeVisible();
  noReloads();
});

test("a new member creates and reopens their first chat without access to an admin's private chat", async ({
  owner,
  remote,
  origin,
}) => {
  const guest = await remote();
  const management: string[] = [];
  guest.on("request", (req) => {
    const { pathname } = new URL(req.url());
    if (/^\/v1\/(users|shares|access)(?:\/|$)/.test(pathname))
      management.push(pathname);
  });
  await join(owner, guest);
  const privateId = await startChat(owner, admin, first);
  const ownId = await startChat(guest, member, second);
  const panel = guest.getByRole("tabpanel");
  const message = panel
    .getByTestId("chat-virtuoso-item")
    .getByText(second, { exact: true });
  const composer = panel.getByTestId("chat-form-textarea");
  await expect(message).toBeVisible();
  await expect(composer).toHaveValue("");
  await expect(
    guest.getByText(/Review unavailable|Stack unavailable/),
  ).toHaveCount(0);
  await expect(button(guest, "Browser")).toHaveCount(0);
  await expect(
    guest.getByRole("button", { name: /^Buddy|^Worktree scope:/ }),
  ).toHaveCount(0);
  await button(guest, "More new actions").click();
  await expect(guest.getByRole("menuitem", { name: "New Task" })).toBeVisible();
  await expect(guest.getByRole("menuitem", { name: "New Review" })).toHaveCount(
    0,
  );
  await guest.keyboard.press("Escape");
  await expect(button(guest, "Share chat")).toHaveCount(0);
  await expect(button(guest, "Public link to this chat")).toHaveCount(0);
  await guest.goto(`${origin}/#/dashboard`);
  const row = guest.getByTestId(`stream-row-${ownId}`);
  await expect(row).toBeVisible();
  await expect(guest.getByTestId(`stream-row-${privateId}`)).toHaveCount(0);
  await row.getByRole("link").click();
  await expect(message).toBeVisible();
  await expect(composer).toHaveValue("");
  await expect(guest).toHaveURL(`${origin}/#/chat/${ownId}`);
  const noReloads = watchReloads(guest);
  const [checked, restarted] = await Promise.all([
    guest.waitForResponse(`${origin}/v1/auth/whoami`),
    guest.waitForResponse(`${origin}/v1/event-bus`),
    guest.evaluate(() => {
      window.dispatchEvent(
        new StorageEvent("storage", {
          key: "refact:browser-session-changed",
          newValue: "fixture-change",
        }),
      );
    }),
  ]);
  expect(checked.status()).toBe(200);
  expect(restarted.status()).toBe(200);
  await expect(message).toBeVisible();
  await expect(composer).toHaveValue("");
  await expect(guest).toHaveURL(`${origin}/#/chat/${ownId}`);
  noReloads();
  await guest.reload();
  await expect(message).toBeVisible();
  await expect(composer).toHaveValue("");
  expect(management).toEqual([]);
});

for (const daemon of [false, true]) {
  test.describe(daemon ? "daemon Apps" : "standalone Apps", () => {
    test.use({ daemon });

    test("Selected members run published Apps without drafts, host state or management commands", async ({
      owner,
      remote,
      engine,
    }) => {
      const base = engine.origin + engine.mount;
      const command = async (data: Record<string, string>) => {
        const response = await owner.request.post(`${base}v1/apps/commands`, {
          data,
          maxRedirects: 0,
        });
        expect(response.status(), data.action).toBe(200);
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
      await command({ action: "create", slug: "draft", name: "Unpublished" });
      const guest = await remote();
      await join(owner, guest);
      await button(guest, "Apps").click();
      const panel = guest.getByRole("region", { name: "Apps" });
      await expect(panel).toBeVisible();
      await expect(
        panel.getByText(/No apps yet|No published apps/),
      ).toBeVisible();
      const change = (expected_revision: string, content: string) =>
        command({
          action: "write_file",
          app_id,
          expected_revision,
          path: "ui/index.html",
          content,
        });
      const edited = await change(
        app.revision,
        `<main>Agenda</main><button>Update</button>
        <script>const sdk = window.refactApp;
        sdk.ready().then(async () => {
          const state = await sdk.getState();
          const denied = await sdk.requestAction('update').then(() => false, e => e.code === 'unsupported');
          if (state === null && denied) document.querySelector('main').textContent = 'Published meeting';
        });
        document.querySelector('button').onclick = async () => {
          await sdk.setState({day:'Tuesday'});
          document.querySelector('main').textContent = (await sdk.getState()).day;
        };</script>`,
      );
      await command({
        action: "publish",
        app_id,
        expected_revision: edited.revision,
      });
      await change(edited.revision, "<main>Unpublished changes</main>");
      const open = button(guest, "Open Agenda");
      await expect(open).toBeVisible();
      await expect(panel.getByText("Unpublished")).toHaveCount(0);
      await expect(
        panel.getByRole("button", { name: /Remove|Details|Public link/ }),
      ).toHaveCount(0);
      const privileged: string[] = [];
      guest.on("request", (request) => {
        const path = new URL(request.url()).pathname;
        if (/\/v1\/apps\/(commands|[^/]+\/document)$/.test(path))
          privileged.push(path);
      });
      const [document] = await Promise.all([
        guest.waitForResponse(
          `${base}v1/apps/${app_id}/published?revision=${edited.revision}`,
        ),
        open.click(),
      ]);
      expect(document.status()).toBe(200);
      const data = (await document.json()) as { html: string };
      expect(Object.keys(data).sort()).toEqual(["app_id", "html", "revision"]);
      expect(data.html).not.toContain("Unpublished changes");
      const frame = guest.locator(`[data-app-surface="${app_id}"] iframe`);
      await expect(frame).toHaveAttribute("sandbox", "allow-scripts");
      const appPage = frame.contentFrame();
      await expect(appPage.locator("main")).toHaveText("Published meeting");
      await appPage.getByRole("button", { name: "Update" }).click();
      await expect(appPage.locator("main")).toHaveText("Tuesday");
      await button(guest, "Close Agenda").click();
      await expect(frame).toHaveCount(0);
      await open.click();
      await expect(appPage.locator("main")).toHaveText("Published meeting");
      expect(privileged).toEqual([]);
      const anonymous = await remote();
      await anonymous.goto(base);
      expect(await readStatus(anonymous, document.url())).toBe(401);
      const refused = await guest.evaluate(async (id) => {
        const host = await fetch(`v1/apps/${id}/document`);
        const remove = await fetch("v1/apps/commands", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            action: "remove",
            app_id: id,
            expected_revision: "not-a-revision",
          }),
        });
        return [host.status, remove.status];
      }, app_id);
      expect(refused).toEqual([403, 403]);
      await chooseMenu(guest, "Sign out");
      await expect(
        guest.getByRole("heading", { name: "Sign in to Refact" }),
      ).toBeVisible();
      await expect(frame).toHaveCount(0);
    });
  });
}

async function openSavedResource(
  guest: Page,
  key: string,
  open: () => Promise<void>,
) {
  const url = new URL("v1/workspaces/default", guest.url()).href;
  const [saved] = await Promise.all([
    guest.waitForResponse(
      (response) =>
        response.url() === url &&
        response.request().method() === "PUT" &&
        response.request().postData()?.includes(JSON.stringify(key)) === true,
    ),
    open(),
  ]);
  expect(saved.status()).toBe(200);
  await expect(guest.locator(`[data-surface-key="${key}"]`)).toBeVisible();
}

async function revokeSavedResource(
  owner: Page,
  guest: Page,
  kind: "chat" | "task",
  id: string,
) {
  const url = new URL("v1/workspaces", guest.url()).href;
  const [hidden] = await Promise.all([
    guest.waitForResponse(async (response) => {
      if (
        response.url() !== url ||
        response.request().method() !== "GET" ||
        response.status() !== 200
      )
        return false;
      const catalog = (await response.json()) as {
        defaultUnavailable?: boolean;
      };
      return catalog.defaultUnavailable === true;
    }),
    share(owner, guest, kind, id, false).then(() =>
      guest.evaluate(() => window.dispatchEvent(new Event("focus"))),
    ),
  ]);
  const { workspaces } = (await hidden.json()) as {
    workspaces: { id: string }[];
  };
  expect(workspaces.map((row) => row.id)).not.toContain("default");
  await expect(guest.locator(`[data-surface-key="${kind}:${id}"]`)).toHaveCount(
    0,
  );
}

test("granting a private chat enables a named live conversation; revocation closes it and denies REST reads", async ({
  owner,
  remote,
  engine,
  request,
}) => {
  const { origin, callsUrl } = engine;
  if (!callsUrl || !/^http:\/\/127\.0\.0\.1:\d+\/test\/calls$/.test(callsUrl))
    throw new Error("Missing loopback provider");
  const guest = await remote();
  await join(owner, guest);
  const id = await startChat(owner, admin, first);
  const message = await savedUserMessage(owner, id);
  expect(await readStatus(guest, message)).toBe(403);
  const locked = "This chat is not shared with you";
  const denied = await guest.context().newPage();
  await denied.goto(`${origin}/#/chat/${id}`);
  await expect(denied.getByText(locked)).toBeVisible();
  await expect(denied.getByText(first, { exact: true })).toHaveCount(0);
  await denied.close();

  await guest.goto(`${origin}/#/dashboard`);
  const noReloads = watchReloads(guest);
  const row = guest.getByTestId(`stream-row-${id}`);
  await expect(row).toHaveCount(0);
  await share(owner, guest, "chat", id, true);
  await expect(row).toBeVisible();
  expect(await readStatus(guest, message)).toBe(200);
  await openSavedResource(guest, `chat:${id}`, () =>
    row.getByRole("link").click(),
  );
  const panel = guest.getByRole("tabpanel");
  await expect(panel.getByText(first, { exact: true })).toBeVisible();
  await expect(
    panel.locator('bdi[title="alice"] + time[datetime]'),
  ).toBeVisible();
  await send(guest, member, second);
  const hostPanel = owner.getByRole("tabpanel");
  await expect(hostPanel.getByText(second, { exact: true })).toBeVisible();
  await expect(
    hostPanel.locator('bdi[title="bob"] + time[datetime]'),
  ).toBeVisible();
  await expect(hostPanel.getByText(reply, { exact: true })).toHaveCount(2);
  const calls = await request.get(callsUrl, { maxRedirects: 0 });
  expect(calls.status()).toBe(200);
  const completions = (await calls.json()) as {
    messages: { role: string; content: unknown }[];
  }[];
  const together = completions.some(({ messages }) => {
    const prompts = JSON.stringify(
      messages.filter((message) => message.role === "user"),
    );
    return (
      prompts.includes(`[alice] ${first}`) &&
      prompts.includes(`[bob] ${second}`)
    );
  });
  expect(
    together,
    "the local provider should see both server-stamped names",
  ).toBe(true);
  await send(owner, admin, "Confirmed for Tuesday.");
  await expect(
    panel.getByText("Confirmed for Tuesday.", { exact: true }),
  ).toBeVisible();
  await expect(panel.getByText(reply, { exact: true })).toHaveCount(3);
  await revokeSavedResource(owner, guest, "chat", id);
  await expect(guest.getByText(locked)).toBeVisible();
  await expect(guest.getByTestId("chat-form-textarea")).toHaveCount(0);
  await expect(guest.getByText(second, { exact: true })).toHaveCount(0);
  expect(await readStatus(guest, message)).toBe(403);
  noReloads();
  await owner.goto(`${origin}/#/dashboard`);
  await expect(
    owner
      .getByTestId(`stream-row-${id}`)
      .getByRole("img", { name: "Authors: alice, bob" }),
  ).toBeVisible();
});

test("a named task grant adds the board to the member's list and revocation locks the open board", async ({
  owner,
  remote,
  origin,
}) => {
  const guest = await remote();
  await join(owner, guest);
  await guest.goto(`${origin}/#/dashboard`);
  await button(owner, "More new actions").click();
  const [created] = await Promise.all([
    owner.waitForResponse(
      (res) =>
        res.request().method() === "POST" && res.url() === `${origin}/v1/tasks`,
    ),
    owner.getByRole("menuitem", { name: "New Task", exact: true }).click(),
  ]);
  expect(created.ok()).toBeTruthy();
  const { id } = (await created.json()) as { id: string };
  await expect(button(owner, "Create card")).toBeVisible();
  await owner.keyboard.press("Escape");
  const row = guest.getByTestId(`stream-row-${id}`);
  await expect(row).toHaveCount(0);
  const noReloads = watchReloads(guest);
  await share(owner, guest, "task", id, true);
  await openSavedResource(guest, `task:${id}`, () =>
    row.getByRole("link").click(),
  );
  await expect(button(guest, "Create card")).toBeVisible();
  await expect(button(guest, "Share task")).toHaveCount(0);
  await revokeSavedResource(owner, guest, "task", id);
  await expect(
    guest.getByText("This task is not shared with you"),
  ).toBeVisible();
  await expect(button(guest, "Create card")).toHaveCount(0);
  noReloads();
});

test("replacing the account in a second tab closes the old view and isolates an unsent draft", async ({
  owner,
  remote,
  origin,
}) => {
  const firstTab = await remote();
  await firstTab.goto(origin);
  await credentials(firstTab, admin, "Sign in");
  await workspace(firstTab, admin);
  const id = await startChat(owner, admin, first);
  const chat = `${origin}/#/chat/${id}`;
  await firstTab.goto(chat);
  const input = firstTab.getByTestId("chat-form-textarea");
  await expect(
    firstTab.getByRole("tabpanel").getByText(first, { exact: true }),
  ).toBeVisible();
  const draft = "Alice's unsubmitted meeting notes.";
  await input.fill(draft);
  await expect
    .poll(() =>
      firstTab.evaluate(
        (text) =>
          Object.values(localStorage).some(
            (item: unknown) => typeof item === "string" && item.includes(text),
          ),
        draft,
      ),
    )
    .toBe(true);
  const secondTab = await firstTab.context().newPage();
  await join(owner, secondTab);
  await firstTab.bringToFront();
  await expect(
    firstTab.getByText("This chat is not shared with you"),
  ).toBeVisible();
  await expect(firstTab.getByText(first, { exact: true })).toHaveCount(0);
  await expect(input).toHaveCount(0);
  await owner.goto(chat);
  await share(owner, secondTab, "chat", id, true);
  await secondTab.goto(chat);
  await expect(
    secondTab.getByRole("tabpanel").getByText(first, { exact: true }),
  ).toBeVisible();
  await expect(secondTab.getByTestId("chat-form-textarea")).toHaveValue("");
  await chooseMenu(secondTab, "Sign out");
  await credentials(secondTab, admin, "Sign in");
  await workspace(secondTab, admin);
  await secondTab.goto(chat);
  await expect(secondTab.getByTestId("chat-form-textarea")).toHaveValue(draft);
});

test("sign out everywhere closes the member's open workspace", async ({
  owner,
  remote,
}) => {
  const guest = await remote();
  await join(owner, guest);
  await startChat(guest, member, first);
  await chooseMenu(owner, "Users");
  await button(owner, `More actions for ${member.username}`).click();
  await owner.getByRole("menuitem", { name: "Sign out everywhere" }).click();
  await expect(
    guest.getByRole("heading", { name: "Sign in to Refact" }),
  ).toBeVisible();
  await expect(guest.getByText(first, { exact: true })).toHaveCount(0);
  expect((await whoami(guest)).caller).toEqual({ kind: "unauthenticated" });
});
