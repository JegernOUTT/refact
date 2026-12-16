import { expect, test, type Page } from "@playwright/test";
import type { ProjectBrowserInputRequest } from "../../src/services/refact/browser";
import type { fixture } from "./project-browser/shell-fixture";

type ShellWindow = Window & { shellFixture: typeof fixture };
const tabId = "shell-first";
const fixturePath = "/tests/e2e/project-browser/index.html";
const wire = (page: Page, route: string) =>
  page.evaluate(
    (name) =>
      (window as unknown as ShellWindow).shellFixture.requests.filter(
        (request) => request.route === name,
      ),
    route,
  );
const emit = (page: Page, message: Record<string, unknown>) =>
  page.evaluate(
    (value) => (window as unknown as ShellWindow).shellFixture.emit(value),
    message,
  );

async function open(page: Page, width = 1000, query = "") {
  await page.setViewportSize({ width, height: 660 });
  await page.goto(fixturePath + query);
  await expect(page.getByRole("combobox", { name: "Address" })).toHaveValue(
    "http://shell.example/home",
  );
  await expect(
    page.getByRole("button", { name: "Not secure", exact: true }),
  ).toBeVisible();
}

for (const dpr of [1, 1.8]) {
  test.describe(`browser pane at DPR ${dpr}`, () => {
    test.use({ deviceScaleFactor: dpr });
    for (const width of [240, 360, 768, 1280]) {
      test(`keeps visible controls within the ${width}px pane without horizontal scrolling`, async ({
        page,
      }) => {
        await open(page, width);
        const pane = page.getByTestId("fixture-pane");
        await expect(
          pane.getByRole("toolbar", { name: "Browser toolbar" }),
        ).toBeVisible();
        await expect(pane.getByRole("tablist")).toBeVisible();
        await expect
          .poll(() =>
            pane.evaluate((node) => {
              const box = node.getBoundingClientRect();
              const controls = [
                ...node.querySelectorAll(
                  '[role="toolbar"] button, [role="combobox"], [role="tablist"] [role="tab"]',
                ),
              ];
              const visible = controls.filter(
                (element) =>
                  element.getClientRects().length &&
                  getComputedStyle(element).visibility === "visible" &&
                  !element.closest('[aria-hidden="true"]'),
              );
              return {
                dpr: devicePixelRatio,
                paneWidth: box.width,
                paneOverflow: node.scrollWidth - node.clientWidth,
                rootOverflow:
                  document.documentElement.scrollWidth -
                  document.documentElement.clientWidth,
                clipped: visible
                  .filter((element) => {
                    const bounds = element.getBoundingClientRect();
                    return (
                      bounds.left < box.left - 0.5 ||
                      bounds.right > box.right + 0.5
                    );
                  })
                  .map(
                    (element) =>
                      element.getAttribute("aria-label") ?? element.textContent,
                  ),
              };
            }),
          )
          .toEqual({
            dpr: expect.closeTo(dpr, 5),
            paneWidth: width,
            paneOverflow: 0,
            rootOverflow: 0,
            clipped: [],
          });
      });
    }
  });
}

test("navigates a history suggestion, shows progress, stops, and requests a hard reload", async ({
  page,
}) => {
  await open(page);
  const address = page.getByRole("combobox", { name: "Address" });
  await address.fill("shell");
  await expect(
    page.getByRole("option", { name: /Visited fixture/ }),
  ).toBeVisible();
  await page.getByRole("option", { name: /Visited fixture/ }).click();
  await expect
    .poll(() => wire(page, "navigate"))
    .toContainEqual(
      expect.objectContaining({
        body: expect.objectContaining({
          tab_id: tabId,
          url: "http://shell.example/visited",
          transition: "suggestion",
        }),
      }),
    );
  const progress = page.getByRole("progressbar", { name: "Page loading" });
  await expect(progress).toBeVisible();
  await expect(progress).toHaveAttribute("value", "0.3");
  await page.getByRole("button", { name: "Stop", exact: true }).click();
  await expect(progress).toBeHidden();
  await page
    .getByRole("button", { name: "Reload", exact: true })
    .click({ modifiers: ["Shift"] });
  await expect
    .poll(() => wire(page, "navigate"))
    .toContainEqual(
      expect.objectContaining({
        body: expect.objectContaining({
          op: "reload",
          ignore_cache: true,
          tab_id: tabId,
        }),
      }),
    );
  await address.fill("http://shell.example/typed");
  await address.press("Enter");
  await expect
    .poll(() => wire(page, "navigate"))
    .toContainEqual(
      expect.objectContaining({
        body: expect.objectContaining({
          url: "http://shell.example/typed",
          transition: "typed",
        }),
      }),
    );
});

test("creates and closes tabs, places a page popup beside its opener, and reorders tabs", async ({
  page,
}) => {
  await open(page);
  const strip = page.getByRole("tablist", { name: "Pane tabs" });
  const home = strip.getByRole("tab", { name: "Shell home" });
  await expect(home.locator('img[src^="blob:"]')).toBeVisible();
  await page.getByRole("button", { name: "New tab", exact: true }).click();
  const created = strip.getByRole("tab", { name: "New fixture tab 1" });
  await expect(created).toHaveAttribute("aria-selected", "true");
  await expect
    .poll(() => wire(page, "tab"))
    .toContainEqual(
      expect.objectContaining({
        body: expect.objectContaining({ op: "new", initiator: "user" }),
      }),
    );
  await page
    .getByRole("button", { name: "Close New fixture tab 1", exact: true })
    .click();
  await expect(created).toHaveCount(0);
  await page.evaluate(() =>
    (window as unknown as ShellWindow).shellFixture.popup(),
  );
  const popup = strip.getByRole("tab", { name: "Page popup" });
  await expect(strip.getByRole("tab")).toHaveText(["Shell home", "Page popup"]);
  await expect(home).toHaveAttribute("aria-selected", "true");
  await popup.dragTo(home);
  await expect(strip.getByRole("tab")).toHaveText(["Page popup", "Shell home"]);
});

test("answers the page modal and Basic auth, uploads local bytes in offsets, and saves an engine download", async ({
  page,
}) => {
  await page.addInitScript(() => {
    Reflect.deleteProperty(window, "showSaveFilePicker");
  });
  await open(page, 1000, "?blob-download");
  const initial = {
    tab_id: tabId,
    frame_origin: "http://shell.example",
    opened_ms: 1,
  };
  await emit(page, {
    type: "dialog_opened",
    tab_id: tabId,
    dialog: {
      ...initial,
      dialog_id: "dialog-it",
      kind: "prompt",
      message: "Fixture answer",
      default_prompt: "seed",
      during_agent: false,
    },
  });
  const modal = page.getByRole("dialog", { name: "Page dialog" });
  const answer = modal.getByRole("textbox", { name: "Fixture answer" });
  await expect(answer).toHaveValue("seed");
  await answer.fill("local answer");
  await modal.getByRole("button", { name: "OK", exact: true }).click();
  await expect(modal).toBeHidden();
  await expect
    .poll(() => wire(page, "dialog/respond"))
    .toContainEqual(
      expect.objectContaining({
        body: expect.objectContaining({
          tab_id: tabId,
          dialog_id: "dialog-it",
          accept: true,
          prompt_text: "local answer",
        }),
      }),
    );

  await emit(page, {
    type: "auth_required",
    tab_id: tabId,
    auth: {
      auth_id: "auth-it",
      origin: "http://shell.example",
      realm: "Fixture realm",
      scheme: "basic",
      is_proxy: false,
      insecure: true,
      retry: false,
      opened_ms: 2,
    },
  });
  const signIn = page.getByRole("dialog", { name: "Sign in" });
  await signIn.getByLabel("Username").fill("fixture-user");
  await signIn.getByLabel("Password").fill("fixture-password");
  await signIn.getByRole("button", { name: "Sign in" }).click();
  await expect(signIn).toBeHidden();
  await expect
    .poll(() => wire(page, "auth/respond"))
    .toContainEqual(
      expect.objectContaining({
        body: expect.objectContaining({
          tab_id: tabId,
          auth_id: "auth-it",
          action: "provide",
          username: "fixture-user",
          password: "fixture-password",
        }),
      }),
    );

  await emit(page, {
    type: "file_chooser_opened",
    tab_id: tabId,
    chooser: {
      ...initial,
      chooser_id: "chooser-it",
      mode: "single",
      accept: ["text/plain"],
      directory: false,
    },
  });
  const chooser = page.waitForEvent("filechooser");
  await page.getByRole("button", { name: "Choose files…" }).click();
  await (
    await chooser
  ).setFiles({
    name: "from-local.txt",
    mimeType: "text/plain",
    buffer: Buffer.from("ninebytes"),
  });
  await expect
    .poll(() => wire(page, "uploads/commit"))
    .toContainEqual(
      expect.objectContaining({ body: { upload_id: "fixture-upload" } }),
    );
  await expect
    .poll(() => wire(page, "uploads/begin"))
    .toContainEqual(
      expect.objectContaining({
        body: expect.objectContaining({
          chooser_id: "chooser-it",
          files: [{ name: "from-local.txt", size: 9, type: "text/plain" }],
        }),
      }),
    );
  const chunks = await wire(page, "uploads/chunk");
  expect(
    chunks.map((entry) => [
      new URLSearchParams(entry.query).get("offset"),
      entry.body,
    ]),
  ).toEqual([
    ["0", "nine"],
    ["4", "byte"],
    ["8", "s"],
  ]);

  await page.getByRole("button", { name: "Downloads", exact: true }).click();
  await expect(page.getByText("report.txt", { exact: true })).toBeVisible();
  const saving = page.waitForEvent("download");
  await page.getByRole("button", { name: "Save to this computer" }).click();
  const saved = await saving;
  expect(saved.suggestedFilename()).toBe("report.txt");
  const stream = await saved.createReadStream();
  const parts: Buffer[] = [];
  for await (const part of stream) parts.push(Buffer.from(part));
  expect(Buffer.concat(parts).toString()).toBe("fixture-data");
});

test("routes keyboard find, zoom, pointer and Copy image through the real frame shell", async ({
  page,
  context,
  browserName,
}) => {
  await context.grantPermissions(["clipboard-read", "clipboard-write"]);
  await open(page);
  const image = page.getByAltText("Browser page", { exact: true });
  const point = async (x: number, y: number) => {
    const box = await image.boundingBox();
    if (!box) throw new Error("Missing visible browser frame");
    return { x: box.x + x, y: box.y + y };
  };
  await expect(image).toBeVisible();
  const initial = await point(30, 30);
  await page.mouse.click(initial.x, initial.y);
  await page.keyboard.press("Control+f");
  const query = page.getByRole("searchbox", { name: "Find in page" });
  await expect(query).toBeFocused();
  await query.fill("fixture");
  const count = page
    .getByRole("group", { name: "Find controls" })
    .getByRole("status");
  await expect(count).toHaveText("1/3");
  await query.press("Enter");
  await expect(count).toHaveText("2/3");
  await query.press("Escape");
  await expect(query).toBeHidden();
  await page.mouse.click(initial.x, initial.y);
  await page.keyboard.press("Control+=");
  await expect
    .poll(() => wire(page, "resize"))
    .toContainEqual(
      expect.objectContaining({
        body: expect.objectContaining({ tab_id: tabId, zoom: 1.1 }),
      }),
    );

  await expect(
    page.getByRole("region", { name: "Browser tab" }),
  ).toHaveAttribute("data-spatial-input", "true");
  const double = await point(42, 54);
  await page.mouse.dblclick(double.x, double.y);
  await expect
    .poll(async () =>
      (await wire(page, "input")).flatMap(({ body }) => {
        const data = body as {
          kind?: string;
          spatial_revision?: string;
          events?: unknown[];
        };
        return data.kind === "pointer" &&
          /^fixture-visible-revision-\d+$/.test(data.spatial_revision ?? "")
          ? data.events ?? []
          : [];
      }),
    )
    .toContainEqual(
      expect.objectContaining({
        phase: "down",
        click_count: 2,
        button: "left",
      }),
    );
  const menu = await point(32, 35);
  await page.mouse.click(menu.x, menu.y, { button: "right" });
  await page.getByRole("menuitem", { name: "Copy image", exact: true }).click();
  await expect
    .poll(() => wire(page, "clipboard/copy_image"))
    .toContainEqual(
      expect.objectContaining({
        body: expect.objectContaining({
          tab_id: tabId,
          menu_token: "fixture-image-token",
          spatial_revision: expect.stringMatching(
            /^fixture-visible-revision-\d+$/,
          ),
        }),
      }),
    );
  expect(browserName).toBe("chromium");
  await expect
    .poll(() =>
      page.evaluate(async () => (await navigator.clipboard.read())[0]?.types),
    )
    .toEqual(["image/png"]);
});

test("keeps the focused page interactive when frame updates go unavailable", async ({
  page,
}) => {
  await open(page);
  const surface = page.getByRole("region", { name: "Browser tab" });
  const sink = surface.getByRole("textbox", { name: "Browser page input" });
  const image = surface.getByRole("img", { name: "Browser page" });
  const reconnecting = surface.getByText("Reconnecting to browser…");
  const waiting = surface.getByText("Waiting for a fresh browser frame…");
  const clickAgain = surface.getByText("The page changed; click again");
  await expect(surface).toHaveAttribute("data-spatial-input", "true");
  await sink.focus();
  await page.keyboard.insertText("before");
  await expect.poll(() => wire(page, "input")).toHaveLength(1);

  const inputs = async () =>
    (await wire(page, "input")).map(
      ({ body }) => body as ProjectBrowserInputRequest,
    );
  const texts = ["before"];
  for (const refresh of ["first", "second"]) {
    const previous = await image.getAttribute("src");
    await page.evaluate(
      (id) =>
        (window as unknown as ShellWindow).shellFixture.unavailableFrame(id),
      tabId,
    );
    await expect(surface).toHaveAttribute("data-spatial-input", "true");
    await expect(sink).toBeFocused();
    await expect(sink).toBeEditable();
    await expect(image).toBeVisible();
    await expect(reconnecting).toBeHidden();
    const box = await image.boundingBox();
    if (!box) throw new Error("Missing visible browser frame");
    await page.mouse.click(box.x + 40, box.y + 40);
    await page.mouse.wheel(0, 80);
    const count = refresh === "first" ? 1 : 2;
    const wheels = async () =>
      (await inputs()).filter((request) => request.kind === "wheel");
    await expect.poll(wheels).toHaveLength(count);
    expect((await wheels()).at(-1)).not.toHaveProperty("spatial_revision");
    const during = `during ${refresh} refresh`;
    await page.keyboard.insertText(during);
    texts.push(during);
    await expect
      .poll(async () => (await inputs()).at(-1))
      .toMatchObject({ kind: "text", text: during });
    const clicks = (await inputs())
      .flatMap((request) => (request.kind === "pointer" ? request.events : []))
      .filter((event) => event.phase !== "move");
    expect(clicks.map((event) => event.phase)).toEqual(
      Array.from({ length: count }, () => ["down", "up"]).flat(),
    );
    await expect(waiting).toBeHidden();
    await expect(clickAgain).toBeHidden();
    await page.evaluate(
      (id) => (window as unknown as ShellWindow).shellFixture.publishFrame(id),
      tabId,
    );
    await expect(image).not.toHaveAttribute("src", previous ?? "");
    await expect(surface).toHaveAttribute("data-spatial-input", "true");
    await expect(waiting).toBeHidden();
    await expect(clickAgain).toBeHidden();
    await expect(sink).toBeFocused();
    const after = `after ${refresh} refresh`;
    await page.keyboard.insertText(after);
    texts.push(after);
  }

  await expect
    .poll(async () => (await inputs()).filter((body) => body.kind === "text"))
    .toEqual(
      texts.map((text) =>
        expect.objectContaining({ tab_id: tabId, kind: "text", text }),
      ),
    );
});

test("follows a scripted agent tab only while follow is enabled", async ({
  page,
}) => {
  await open(page);
  await page.evaluate(() =>
    (window as unknown as ShellWindow).shellFixture.popup(),
  );
  const home = page.getByRole("tab", { name: "Shell home" });
  const popup = page.getByRole("tab", { name: "Page popup" });
  await expect(popup).toBeVisible();
  await expect(home).toHaveAttribute("aria-selected", "true");
  const follow = page.getByRole("button", {
    name: "Follow agent",
    exact: true,
  });
  if ((await follow.getAttribute("aria-pressed")) !== "true")
    await follow.click();
  const activity = {
    type: "agent_activity",
    tab_id: "shell-popup",
    chat_id: "shell-fixture-chat",
    root_chat_id: null,
    batch_id: "follow-first",
  };
  await emit(page, { ...activity, phase: "start" });
  await expect(popup).toHaveAttribute("aria-selected", "true");
  await emit(page, {
    ...activity,
    phase: "step",
    step: { index: 0, action: "eval", summary: "Reading the fixture" },
  });
  await expect(
    page.getByRole("group", { name: "Agent activity" }),
  ).toContainText("Reading the fixture");
  await emit(page, { ...activity, phase: "end", ok: true });
  await expect(
    page.getByRole("group", { name: "Agent activity" }),
  ).toBeHidden();
  await follow.click();
  await expect(follow).toHaveAttribute("aria-pressed", "false");
  await emit(page, {
    ...activity,
    tab_id: tabId,
    batch_id: "follow-second",
    phase: "start",
  });
  await emit(page, {
    ...activity,
    tab_id: tabId,
    batch_id: "follow-second",
    phase: "end",
    ok: true,
  });
  await page.evaluate(() =>
    (window as unknown as ShellWindow).shellFixture.update("shell-popup", {
      title: "Popup after agent activity",
    }),
  );
  await expect(
    page.getByRole("tab", { name: "Popup after agent activity" }),
  ).toHaveAttribute("aria-selected", "true");
});
