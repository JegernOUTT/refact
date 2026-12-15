import { expect, test, type Page, type Route } from "@playwright/test";

import {
  taskId,
  plannerA,
  plannerB,
  agentChat,
  cardId,
  cardTitle,
  transcript,
  titles,
  taskMeta,
} from "./linked-navigation-fixture";

type Mock = {
  requests: string[];
  fullHistory: string[];
  metadata: string[];
  subscribed: string[];
  holdMetadata: Set<string>;
  held: Route[];
};

async function mockEngine(page: Page): Promise<Mock> {
  const mock: Mock = {
    requests: [],
    fullHistory: [],
    metadata: [],
    subscribed: [],
    holdMetadata: new Set(),
    held: [],
  };
  await page.exposeFunction("recordLinkedSubscription", (id: string) => {
    mock.subscribed.push(id);
  });
  await page.route(
    (url) =>
      url.pathname.startsWith("/v1/") &&
      !url.pathname.startsWith("/v1/event-bus"),
    async (route: Route) => {
      const request = route.request();
      const url = new URL(request.url());
      const path = url.pathname;
      const method = request.method();
      mock.requests.push(`${method} ${path}${url.search}`);
      const json = (body: unknown, status = 200) =>
        route.fulfill({ status, json: body });

      const trajectory = /^\/v1\/trajectories\/([^/]+)$/.exec(path);
      if (trajectory && method === "GET") {
        const id = decodeURIComponent(trajectory[1]);
        if (url.searchParams.get("metadata_only") !== "true") {
          mock.fullHistory.push(id);
          return json({ detail: "full-history preflight refused" }, 500);
        }
        mock.metadata.push(id);
        if (mock.holdMetadata.has(id)) {
          mock.held.push(route);
          return;
        }
        if (!transcript[id]) return json({ detail: "not found" }, 404);
        return json({
          id,
          title: titles[id],
          model: "",
          mode: id === agentChat ? "TASK_AGENT" : "TASK_PLANNER",
          task_meta: taskMeta[id],
          ...(id === agentChat
            ? { parent_id: plannerA, link_type: "task_agent" }
            : {}),
        });
      }
      if (path === "/v1/worktrees")
        return json({
          project_hash: "linked-nav",
          source_workspace_root: "/workspace",
          source_current_branch: "main",
          source_branches: ["main"],
          worktrees: [],
        });
      if (path === "/v1/chat-modes") return json({ modes: [], errors: [] });
      return json({ detail: `unmocked ${path}` }, 404);
    },
  );
  return mock;
}

async function openFromSwitcher(page: Page, name: string) {
  await page.getByRole("button", { name: "Switch chat" }).click();
  await page.getByRole("button", { name, exact: true }).click();
}

const chatTab = (page: Page) => page.getByRole("tab", { name: "Chat" });
const transcriptOf = (page: Page, chatId: string) =>
  page.getByText(transcript[chatId], { exact: true });

async function openPlanner(page: Page, mock: Mock) {
  await page.goto(`/tests/e2e/linked-navigation.html?task=${taskId}`);
  await expect(chatTab(page)).toHaveAttribute("aria-selected", "true");
  await expect.poll(() => mock.subscribed).toContain(plannerA);
  await expect(transcriptOf(page, plannerA)).toBeVisible();
}

test("task planner and subagent links open the Chat tab with the SSE snapshot transcript via metadata preflight only", async ({
  page,
}) => {
  const mock = await mockEngine(page);
  await openPlanner(page, mock);

  await openFromSwitcher(page, `Open chat ${titles[plannerB]}`);
  await expect(transcriptOf(page, plannerB)).toBeVisible();
  await expect(transcriptOf(page, plannerA)).toHaveCount(0);
  await expect(chatTab(page)).toHaveAttribute("aria-selected", "true");
  await expect(page.getByRole("alert")).toHaveCount(0);

  await page.getByRole("tab", { name: "Board" }).click();
  await expect(chatTab(page)).toHaveAttribute("aria-selected", "false");
  await page
    .getByRole("button", {
      name: `Open agent chat ${cardId} ${cardTitle}`,
      exact: true,
    })
    .first()
    .click();
  await expect(chatTab(page)).toHaveAttribute("aria-selected", "true");
  await expect(transcriptOf(page, agentChat)).toBeVisible();
  await expect(page.getByRole("button", { name: "Switch chat" })).toContainText(
    `Agent: ${cardId} ${cardTitle}`,
  );
  await expect(page.getByRole("alert")).toHaveCount(0);

  expect(mock.metadata).toEqual([plannerB, agentChat]);
  expect(mock.fullHistory).toEqual([]);
  expect(mock.subscribed).toEqual(
    expect.arrayContaining([plannerA, plannerB, agentChat]),
  );
});

test("a hung metadata preflight surfaces a timeout error and the next click still opens", async ({
  page,
}) => {
  const mock = await mockEngine(page);
  mock.holdMetadata.add(plannerB);
  await openPlanner(page, mock);

  const now = new Date();
  await page.clock.install({ time: now });
  await page.clock.pauseAt(new Date(now.getTime() + 5000));
  await openFromSwitcher(page, `Open chat ${titles[plannerB]}`);
  const pending = page
    .getByRole("status")
    .filter({ hasText: /Opening linked target(?:…|\.\.\.)/ });
  await expect.poll(() => mock.metadata).toEqual([plannerB]);
  await page.clock.runFor(300);
  await expect(pending).toHaveCount(0);
  await expect(transcriptOf(page, plannerA)).toBeVisible();

  await page.clock.runFor(100);
  await expect(pending).toBeVisible();
  await expect(transcriptOf(page, plannerA)).toBeVisible();

  await page.clock.fastForward(14_600);
  await expect(page.getByRole("alert")).toContainText("timed out");
  await expect(pending).toHaveCount(0);
  await expect(transcriptOf(page, plannerA)).toBeVisible();

  await page.clock.resume();
  mock.holdMetadata.delete(plannerB);
  await openFromSwitcher(page, `Open chat ${titles[plannerB]}`);
  await expect(transcriptOf(page, plannerB)).toBeVisible();
  await expect(page.getByRole("alert")).toHaveCount(0);
  expect(mock.metadata).toEqual([plannerB, plannerB]);
  expect(mock.fullHistory).toEqual([]);
  await Promise.all(mock.held.splice(0).map((route) => route.abort()));
});
