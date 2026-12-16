import { expect, test, type Page } from "@playwright/test";
import type { setUpStore } from "../../src/app/store";
import {
  topicKeyId,
  type ControlRequest,
} from "../../src/services/refact/eventBus/protocol";

const appProjection = (page: Page, chatId?: string) =>
  page.evaluate(
    (key) => {
      const { __layoutStore: store } = window as unknown as {
        __layoutStore: ReturnType<typeof setUpStore>;
      };
      const entry = store.getState().eventBus.byKey[key];
      if (!entry) return undefined;
      const { frame } = entry;
      return { type: frame?.type, epoch: frame?.epoch, seq: frame?.seq };
    },
    topicKeyId({
      topic: "apps.views",
      scope: {
        kind: "project",
        project_id: "showcase-project",
        chat_id: chatId,
      },
    }),
  );

const appInterests = (page: Page) =>
  page.evaluate(() => {
    const { __routeShowcaseRequests: requests } = window as unknown as {
      __routeShowcaseRequests: { path: string; body: ControlRequest | null }[];
    };
    const last = requests
      .filter(
        ({ path, body }) => path === "/v1/event-bus/control" && body?.replace,
      )
      .at(-1)?.body?.replace;
    return last
      ?.flatMap(({ topic, scope }) =>
        topic === "apps.views" && scope.kind === "project"
          ? [scope.chat_id ?? "project"]
          : [],
      )
      .sort();
  });

const route = "/tests/e2e/route-showcase.html?route=named-workspaces";
const button = (page: Page, name: string) =>
  page.getByRole("button", { name, exact: true });
async function pin(page: Page, name: string) {
  await button(page, "Pin a view").click();
  await page.getByRole("menuitem", { name, exact: true }).click();
  await expect(button(page, `Unpin ${name}`)).toBeVisible();
}

test.beforeEach(({ page }) => {
  page.on("pageerror", (error) => {
    throw error;
  });
});

test("the workspace menu, model picker and action menu share compact gutters", async ({
  page,
}) => {
  await page.goto(route);
  await button(page, "Default, 3 chats").click();
  await page.getByRole("button", { name: /gpt-4o/i }).click();
  const search = page.getByPlaceholder("Search models");
  await expect(search).toBeVisible();
  const inset = await search.evaluate((input) => {
    const style = getComputedStyle(input);
    return style.getPropertyValue("--rf-space-1").trim();
  });
  const popup = page.getByRole("dialog");
  const content = popup.locator(":scope > div").first();
  await expect(content).toHaveCSS("padding", inset);
  await page.keyboard.press("Escape");
  await button(page, "More new actions").click();
  await expect(page.getByRole("menu")).toHaveCSS("padding", inset);
  await page.keyboard.press("Escape");

  for (const width of [1280, 390]) {
    await page.setViewportSize({ width, height: 844 });
    await button(page, "Workspaces").click();
    const panel = popup.getByRole("region", { name: "Workspaces" });
    await expect(panel).toBeVisible();
    await expect(content).toHaveCSS("padding", inset);
    await expect(panel).toHaveCSS("padding", "0px");
    await expect(panel).toHaveCSS("row-gap", inset);
    const heading = panel.getByRole("heading");
    const icon = panel
      .getByRole("button", { name: "Default, 3 chats" })
      .locator('[aria-hidden="true"]')
      .first();
    await expect(heading).toBeVisible();
    await expect(icon).toBeVisible();
    // Compare the same animation frame while the sheet scales into place.
    const positions = await heading
      .or(icon)
      .evaluateAll((nodes) =>
        nodes.map((node) => node.getBoundingClientRect().x),
      );
    expect(positions).toHaveLength(2);
    expect(Math.abs(positions[0] - positions[1])).toBeLessThanOrEqual(1);
    await page.keyboard.press("Escape");
    await expect(panel).toBeHidden();
  }
});

test("Home, pinning, workspace copy, zoom and reload keep the owner's layout independent", async ({
  page,
}) => {
  test.slow();
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto(route);
  await expect(page.getByRole("region", { name: "Workspaces" })).toBeVisible();
  await expect(page.getByRole("tablist")).toHaveCount(0);
  await button(page, "Default, 3 chats").click();
  const tabs = page.getByRole("tab");
  await expect(tabs).toHaveCount(3);
  await pin(page, "Release checks");
  await pin(page, "Checkout preview");
  await button(page, "Position Release checks").click();
  await button(page, "Below Checkout preview").click();
  const nested = page.locator('[data-pane-split-dir="col"]');
  await expect(nested.getByRole("button", { name: /^Unpin / })).toHaveCount(2);
  await expect(tabs).toHaveCount(3);
  await expect(page.getByRole("tab", { selected: true })).toHaveText(
    "Checkout flow",
  );
  await button(page, "Chat options").click({ trial: true });
  await page.getByRole("tab", { name: /Review API/ }).click();
  await expect(page.locator("[data-workspace-leaf-id]")).toHaveCount(1);
  await page.getByRole("tab", { name: /Checkout flow/ }).click();
  await expect(nested).toBeVisible();
  await button(page, "Workspaces").click();
  await button(page, "Save layout as…").click();
  await page.getByLabel("Workspace name").fill("Checkout QA");
  await button(page, "Save").click();
  await button(page, "Unpin Release checks").click();
  await expect(nested).toHaveCount(0);
  await page.keyboard.press("Alt+1");
  await expect(nested).toBeVisible();
  await button(page, "Zoom chat").click();
  await expect(button(page, "Restore layout")).toBeVisible();
  await expect(
    page.getByRole("tablist", { name: /^Workspace tabs/ }),
  ).toHaveCount(0);
  await expect(
    page.getByRole("navigation", { name: "Workspace sections" }),
  ).toHaveCount(0);
  await expect(
    page.getByRole("tabpanel", { name: "Checkout flow" }),
  ).toBeVisible();
  await expect(page.locator("[data-workspace-leaf-id]")).toHaveCount(1);
  await page.keyboard.press("Escape");
  await expect(nested).toBeVisible();
  await page.keyboard.press("Alt+0");
  await expect(nested).toHaveCount(0);
  await pin(page, "Release checks");
  await button(page, "Home").click();
  await expect(button(page, "Checkout QA, 3 chats")).toHaveAttribute(
    "aria-current",
    "true",
  );
  await page.getByText("Checkout flow", { exact: true }).click();
  await expect(nested).toBeVisible();
  await button(page, "Home").click();
  await expect(button(page, "Default, 3 chats")).toHaveAttribute(
    "aria-current",
    "true",
  );
  await page.goto(route);
  await expect(button(page, "Checkout QA, 3 chats")).toBeVisible();
  await button(page, "Default, 3 chats").click();
  await expect(
    nested.getByRole("button", { name: "Unpin Release checks" }),
  ).toBeVisible();
  await expect(
    nested.getByRole("button", { name: "Unpin Checkout preview" }),
  ).toBeVisible();
});

test("a new workspace on compact Home starts its own local chat", async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto(route);
  const region = page.getByRole("region", { name: "Workspaces" });
  const add = button(page, "New workspace");
  const heading = region.getByRole("heading", { name: "Workspaces" });
  await expect(add).toHaveText("");
  await expect(region.getByRole("button").last()).toHaveAccessibleName(
    "New workspace",
  );
  const search = await page.getByRole("searchbox").boundingBox();
  const title = await heading.boundingBox();
  const tile = await button(page, "Default, 3 chats").boundingBox();
  const plus = await add.boundingBox();
  if (!search || !title || !tile || !plus) throw new Error("Missing Home row");
  expect(title.y).toBeGreaterThanOrEqual(search.y + search.height);
  expect(title.x + title.width).toBeLessThanOrEqual(tile.x);
  expect(tile.x + tile.width).toBeLessThanOrEqual(plus.x);
  expect(
    Math.abs(title.y + title.height / 2 - (tile.y + tile.height / 2)),
  ).toBeLessThan(2);
  expect(plus.y).toBe(tile.y);
  await add.click();
  await page.getByLabel("Workspace name").fill("Mobile");
  await button(page, "Create").click();
  await expect(page.getByRole("tab")).toHaveCount(1);
  await expect(page.getByRole("tab", { name: "New Chat" })).toBeVisible();
  await expect(button(page, "Pin a view")).toBeDisabled();
  await button(page, "Home").click();
  await expect(button(page, "Mobile, 1 chat")).toBeVisible();
  await expect(page.getByRole("tablist")).toHaveCount(0);
  expect(
    await page.evaluate(
      () => document.documentElement.scrollWidth <= innerWidth,
    ),
  ).toBe(true);
  await page.getByText("Checkout flow", { exact: true }).click();
  await expect(
    page.getByRole("tab", { name: /Checkout flow/, selected: true }),
  ).toBeVisible();
});

test("search activates a distant tab without mounting every chat", async ({
  page,
}) => {
  await page.goto(route + "&overflow");
  await button(page, "Default, 96 chats").click();
  await expect.poll(() => appInterests(page)).toEqual(["project", "sample-0"]);
  await expect
    .poll(() => appProjection(page, "sample-0"))
    .toMatchObject({ type: "snapshot" });
  const project = await appProjection(page);
  expect(project).toMatchObject({ type: "snapshot" });
  expect(await appProjection(page, "sample-95")).toBeUndefined();
  await page.locator("[data-pane-tab-overflow]").click();
  const search = page.getByRole("combobox", { name: "Search tabs" });
  await search.fill("#793");
  await expect(page.getByRole("option", { name: /#793/ })).toBeVisible();
  await search.press("Enter");
  await expect(page.getByRole("tab", { selected: true })).toContainText("#793");
  await expect(page.locator("[data-surface-key^='chat:']")).toHaveCount(1);
  expect(await page.getByRole("tab").count()).toBeLessThan(32);
  await expect.poll(() => appInterests(page)).toEqual(["project", "sample-95"]);
  await expect
    .poll(() => appProjection(page, "sample-95"))
    .toMatchObject({ type: "snapshot" });
  expect(await appProjection(page)).toEqual(project);
  await expect(page.getByText(/Event bus topic limit reached/)).toHaveCount(0);
});

async function splitChat(
  page: Page,
  source: string,
  target: string,
  edge: "right" | "bottom",
) {
  const tab = page.getByRole("tab", { name: source });
  const pane = page.locator("[data-workspace-leaf-id]").filter({
    has: page.getByRole("tabpanel", { name: target }),
  });
  await expect(pane).toBeVisible();
  await tab.hover();
  const from = await tab.boundingBox();
  const to = await pane.boundingBox();
  if (!from || !to) throw new Error(`Cannot drag ${source} to ${target}`);
  await page.mouse.move(from.x + from.width / 2, from.y + from.height / 2);
  await page.mouse.down();
  const x = to.x + (edge === "right" ? to.width - 20 : to.width / 2);
  const y = to.y + (edge === "bottom" ? to.height - 20 : to.height / 2);
  await page.mouse.move(x, y, { steps: 12 });
  await page.mouse.move(x, y);
  await expect(page.getByTestId("workspace-pane-drop-preview")).toHaveAttribute(
    "data-drop-target",
    edge,
  );
  await page.mouse.up();
  await expect(page.getByRole("tabpanel", { name: source })).toBeVisible();
}

test("restoring a nested split keeps the zoomed chat focused", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1440, height: 960 });
  await page.goto(route);
  await button(page, "Default, 3 chats").click();
  await splitChat(page, "Review API changes", "Checkout flow", "right");
  await splitChat(page, "Keyboard navigation", "Review API changes", "bottom");
  const chats = page.locator("[data-surface-key^='chat:']");
  const target = page.getByRole("tabpanel", { name: "Keyboard navigation" });
  const editor = target.getByTestId("chat-form-textarea");
  await editor.fill("Check the focus order");
  await button(page, "Zoom chat").click();
  await expect(chats).toHaveCount(1);
  await expect(editor).toHaveValue("Check the focus order");
  await page.keyboard.press("Escape");
  await expect(chats).toHaveCount(3);
  await expect(
    page
      .locator("[data-workspace-leaf-id][data-focused=true]")
      .getByRole("tabpanel", { name: "Keyboard navigation" }),
  ).toBeVisible();
  await button(page, "Zoom chat").click();
  await expect(chats).toHaveCount(1);
  await expect(editor).toHaveValue("Check the focus order");
});

test("pinning two views keeps all three chats independent through switching and reload", async ({
  page,
}) => {
  test.slow();
  await page.setViewportSize({ width: 1780, height: 1120 });
  await page.goto(route);
  await button(page, "Default, 3 chats").click();
  await button(page, "Workspaces").click();
  await button(page, "Save layout as…").click();
  await page.getByLabel("Workspace name").fill("Checkout review");
  await button(page, "Save").click();
  await splitChat(page, "Review API changes", "Checkout flow", "right");
  await splitChat(page, "Keyboard navigation", "Review API changes", "bottom");
  const leaves = page.locator("[data-workspace-leaf-id]");
  const owner = leaves.filter({
    has: page.getByRole("tabpanel", { name: "Checkout flow" }),
  });
  const peer = page.getByRole("tabpanel", { name: "Keyboard navigation" });
  const peerEditor = peer.getByTestId("chat-form-textarea");
  const checkLayout = async () => {
    await expect(leaves).toHaveCount(5);
    await expect(page.getByRole("tab")).toHaveCount(3);
    await expect(
      page.getByRole("tabpanel", { name: "Review API changes" }),
    ).toBeVisible();
    await expect(owner).toBeVisible();
    await expect(peerEditor).toBeVisible();
    const column = page
      .locator('[data-pane-split-dir="col"]')
      .filter({ has: button(page, "Unpin Checkout preview") });
    await expect(
      column.getByRole("button", { name: "Unpin Release checks" }),
    ).toBeVisible();
  };
  for (const name of ["Release checks", "Checkout preview"]) {
    await owner.getByRole("button", { name: "Pin a view" }).click();
    await page.getByRole("menuitem", { name, exact: true }).click();
    await expect(button(page, `Unpin ${name}`)).toBeVisible();
  }
  await button(page, "Position Release checks").click();
  await button(page, "Below Checkout preview").click();
  await peerEditor.click();
  await checkLayout();
  await button(page, "Zoom chat").click();
  await expect(leaves).toHaveCount(1);
  await expect(peerEditor).toBeVisible();
  await page.keyboard.press("Escape");
  await checkLayout();
  await button(page, "Workspaces").click();
  await button(page, "Default, 3 chats").click();
  await expect(leaves).toHaveCount(1);
  await button(page, "Home").click();
  await expect(button(page, "Checkout review, 3 chats")).toBeVisible();
  await page.goto(route);
  await button(page, "Checkout review, 3 chats").click();
  await checkLayout();
  await button(page, "Unpin Release checks").click();
  await expect(leaves).toHaveCount(4);
  await button(page, "Unpin Checkout preview").click();
  await expect(leaves).toHaveCount(3);
  await expect(page.getByTestId("chat-form-textarea")).toHaveCount(3);
  const lower = leaves.filter({ has: peer });
  await lower.getByRole("button", { name: "Pin a view" }).click();
  await page
    .getByRole("menuitem", { name: "Checkout preview", exact: true })
    .click();
  await expect(leaves).toHaveCount(4);
  await expect(page.getByRole("tab")).toHaveCount(3);
  const local = page
    .locator('[data-pane-split-dir="row"]')
    .filter({ has: peer })
    .filter({ hasNot: owner });
  await expect(
    local.getByRole("button", { name: "Unpin Checkout preview" }),
  ).toBeVisible();
});

test("one workspace URL opens the same editable split in two independent browsers", async ({
  browser,
  page,
  baseURL,
}) => {
  test.slow();
  const mount = "/p/showcase-project/";
  const endpoint = `${mount}v1/workspaces`;
  const key = "chat:sample-0";
  const saved = new Map<
    string,
    { id: string; name: string; revision: number; layout: unknown }
  >();
  saved.set("default", {
    id: "default",
    name: "Default",
    revision: 1,
    layout: {
      tabs: [key],
      activeTabId: key,
      groups: {
        [key]: {
          root: {
            kind: "leaf",
            id: "n0",
            tabIds: [key, "chat:sample-1", "chat:sample-2"],
            activeTabId: key,
          },
          focusedLeafId: "n0",
        },
      },
    },
  });
  const writes: string[] = [];
  const setup = async (client: Page) => {
    await client.setViewportSize({ width: 1440, height: 960 });
    await client.route(
      (url) => url.pathname === mount,
      async (route) => {
        const response = await route.fetch({
          url: new URL("/tests/e2e/route-showcase.html", baseURL).href,
        });
        await route.fulfill({ response });
      },
    );
    await client.route(
      (url) => url.pathname.startsWith(endpoint),
      async (route) => {
        const req = route.request();
        expect(req.headers()["x-refact-workspace-caller"]).toBe("off:owner");
        const url = new URL(req.url());
        if (req.method() === "GET" && url.pathname === endpoint) {
          await route.fulfill({ json: { workspaces: [...saved.values()] } });
          return;
        }
        const id = url.pathname.slice(endpoint.length + 1);
        const prev = saved.get(id);
        if (req.method() !== "PUT" || !id)
          throw new Error(
            `Unexpected workspace request: ${req.method()} ${url.pathname}`,
          );
        const value = req.postDataJSON() as {
          name: string;
          revision: number;
          layout: unknown;
        };
        if ((prev?.revision ?? 0) !== value.revision) {
          await route.fulfill({ status: 409 });
          return;
        }
        writes.push(req.postData() ?? "");
        const next = { ...value, id, revision: value.revision + 1 };
        saved.set(id, next);
        await route.fulfill({ json: next });
      },
    );
  };
  await setup(page);
  await page.goto(`${mount}?token=not-for-copying`);
  await button(page, "Default, 3 chats").click();
  await expect(page).toHaveURL(/#\/chat\/sample-0$/);
  await button(page, "Workspaces").click();
  await expect(button(page, "Copy workspace link for Default")).toHaveCount(0);
  await button(page, "Save layout as…").click();
  await page.getByLabel("Workspace name").fill("Checkout review");
  await button(page, "Save").click();
  await expect(page).toHaveURL(/#\/workspace\/(?!default$)[\w-]+$/);
  const id = new URL(page.url()).hash.split("/").at(-1)!;
  await page.goBack();
  await expect(page).toHaveURL(/#\/chat\/sample-0$/);
  await button(page, "Workspaces").click();
  await expect(button(page, "Default, 3 chats")).toHaveAttribute(
    "aria-current",
    "true",
  );
  await page.keyboard.press("Escape");
  await page.goForward();
  await expect(page).toHaveURL(
    new URL(`${mount}#/workspace/${id}`, baseURL).href,
  );
  await button(page, "Workspaces").click();
  await expect(button(page, "Checkout review, 3 chats")).toHaveAttribute(
    "aria-current",
    "true",
  );
  await page.keyboard.press("Escape");
  await splitChat(page, "Review API changes", "Checkout flow", "right");
  await expect
    .poll(() => JSON.stringify(saved.get(id)?.layout))
    .toContain('"dir":"row"');
  await page
    .getByRole("tabpanel", { name: "Review API changes" })
    .getByTestId("chat-form-textarea")
    .fill("Private unfinished message");
  await button(page, "Workspaces").click();
  await button(page, "Copy workspace link for Checkout review").click();
  const link = await page.evaluate(() =>
    (
      window as unknown as { __routeShowcaseClipboardWrites: string[] }
    ).__routeShowcaseClipboardWrites.at(-1),
  );
  expect(link).toBe(new URL(`${mount}#/workspace/${id}`, baseURL).href);
  await page.keyboard.press("Escape");
  const fresh = await browser.newContext();
  try {
    const colleague = await fresh.newPage();
    colleague.on("pageerror", (error) => {
      throw error;
    });
    await setup(colleague);
    await colleague.goto(link!);
    await expect(colleague.locator("[data-workspace-leaf-id]")).toHaveCount(2, {
      timeout: 25000,
    });
    await expect(colleague).toHaveURL(link!);
    await expect(
      colleague
        .getByRole("tabpanel", { name: "Review API changes" })
        .getByTestId("chat-form-textarea"),
    ).toHaveValue("");
    await splitChat(
      colleague,
      "Keyboard navigation",
      "Review API changes",
      "bottom",
    );
    await expect
      .poll(() => JSON.stringify(saved.get(id)?.layout))
      .toContain('"dir":"col"');
    await expect(page.locator("[data-workspace-leaf-id]")).toHaveCount(3, {
      timeout: 15000,
    });
    await expect(
      page
        .getByRole("tabpanel", { name: "Review API changes" })
        .getByTestId("chat-form-textarea"),
    ).toHaveValue("Private unfinished message");
    await expect(page).toHaveURL(link!);
    await expect(colleague).toHaveURL(link!);
    expect(writes.join("")).not.toMatch(
      /Private unfinished message|not-for-copying|draft:/,
    );
    await page.reload();
    await expect(page.locator("[data-workspace-leaf-id]")).toHaveCount(3, {
      timeout: 25000,
    });
    await expect(page).toHaveURL(link!);
  } finally {
    await fresh.close();
  }
});
