import { expect, test, type Page } from "@playwright/test";
import {
  configureBuddyFixtureBus,
  nativeBuddyBodies,
} from "./buddy-event-bus-fixture";

const ROUTE = "/tests/e2e/route-showcase.html?route=buddy&operator=enabled";
const project = { project_id: "showcase", canonical_root: "/workspace/refact" };
const workKey = {
  topic: "buddy.work",
  scope: { kind: "project", project_id: project.project_id },
};
const workBody = nativeBuddyBodies(project.canonical_root, "showcase-engine")[
  "buddy.work"
];
const rows = Array.from({ length: 8 }, (_, index) => ({
  value: {
    schema_version: 1,
    id: `idle-work-${index}`,
    project,
    subject: {
      resource_kind: "saved_report",
      resource_id: `idle-work-${index}`,
      version: "1",
    },
    kind: "assessment",
    title: `Idle report ${index}`,
    state: "needs_attention",
    native_sources: [],
    current_artifact_id: `idle-artifact-${index}`,
    current_artifact_revision: 1,
    last_material_change_at: new Date().toISOString(),
  },
  revision: 1,
  change_seq: 1,
}));

const retiredBuddyGet =
  /^\/v1\/buddy(?:\/(?:settings|activities|conversations|diagnostics|briefing|speech-decisions|pulse|opportunities|receipts|native-work|attention|approvals\/current|approvals\/[^/]+\/outcomes\/[^/]+|decisions\/current|decisions\/questions\/[^/]+\/[^/]+))?$/;

type RequestRecord = { method: string; path: string; search: string };

function envelope(data: unknown) {
  return { schema_version: 1, project, data, next_cursor: null };
}

async function openDesk(page: Page, requests: RequestRecord[]) {
  await configureBuddyFixtureBus(page);
  await page.route("**/*", async (route) => {
    const request = route.request();
    const { pathname, search } = new URL(request.url());
    if (!pathname.startsWith("/v1/")) return route.continue();
    const method = request.method();
    if (pathname.startsWith("/v1/buddy"))
      requests.push({ method, path: pathname, search });
    if (method === "GET" && retiredBuddyGet.test(pathname)) {
      return route.fulfill({
        status: 410,
        json: { detail: "Retired Buddy GET" },
      });
    }
    if (pathname === "/v1/buddy/work")
      return route.fulfill({ json: envelope(rows) });
    if (pathname === "/v1/buddy/work/actions") {
      const ids = new URLSearchParams(search).get("ids")?.split(",") ?? [];
      return route.fulfill({
        json: envelope(
          ids.map((work_id) => ({ work_id, actions: [], error: null })),
        ),
      });
    }
    if (/^\/v1\/buddy\/work\/[^/]+\/actions$/.test(pathname))
      return route.fulfill({ json: envelope([]) });
    return route.fulfill({ status: 503, json: { detail: "fixture only" } });
  });
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto(ROUTE);
  await page.bringToFront();
  await page.getByRole("tab", { name: "Reports", exact: true }).click();
  await expect(
    page.locator('[data-testid="buddy-desk"] ul li button'),
  ).toHaveCount(rows.length);
}

async function setVisibility(page: Page, hidden: boolean) {
  await page.evaluate((hidden) => {
    Object.defineProperties(document, {
      visibilityState: {
        configurable: true,
        get: () => (hidden ? "hidden" : "visible"),
      },
      hidden: { configurable: true, get: () => hidden },
    });
    document.dispatchEvent(new Event("visibilitychange"));
    window.dispatchEvent(new Event("visibilitychange"));
  }, hidden);
}

test.describe("Buddy idle request behavior", () => {
  test("loads row actions once and resets only background work on explicit refresh", async ({
    page,
  }) => {
    await page.clock.install();
    const requests: RequestRecord[] = [];
    await openDesk(page, requests);
    const batchActionRequests = () =>
      requests.filter(({ path }) => path === "/v1/buddy/work/actions");
    const perRowActionRequests = () =>
      requests.filter(({ path }) =>
        /^\/v1\/buddy\/work\/[^/]+\/actions$/.test(path),
      );
    await expect.poll(() => batchActionRequests().length).toBe(1);
    const batchUrl = new URLSearchParams(batchActionRequests()[0].search);
    expect([...batchUrl.keys()].sort()).toEqual(["ids", "project_id"]);
    expect(batchUrl.get("project_id")).toBe("showcase");
    expect(batchUrl.get("ids")).toBe(
      rows.map(({ value }) => value.id).join(","),
    );
    expect(perRowActionRequests()).toHaveLength(0);

    await setVisibility(page, false);
    await page.getByRole("tab", { name: "Home", exact: true }).click();
    const summary = page.getByRole("button", { name: /Background work/ });
    await summary.click();
    await expect(summary).toHaveAttribute("aria-expanded", "true");
    await expect(
      page.getByText("No background work in open chats."),
    ).toBeVisible();
    await page.waitForFunction(
      () =>
        window.buddyFixtureBus?.controls.some(
          ({ replace }) => replace?.some(({ topic }) => topic === "buddy.work"),
        ),
    );
    const baseline = async () => ({
      routes: requests.length,
      fixture: await page.evaluate(() => ({
        bus: window.buddyFixtureBus!.controls.length,
        streamOpens: (
          window as unknown as { __routeShowcaseRequests: RequestRecord[] }
        ).__routeShowcaseRequests.filter(
          ({ path, method }) => path === "/v1/event-bus" && method === "GET",
        ).length,
        buddy: (
          window as unknown as { __routeShowcaseRequests: RequestRecord[] }
        ).__routeShowcaseRequests.filter(({ path }) =>
          path.startsWith("/v1/buddy"),
        ),
      })),
    });
    const settled = await baseline();
    expect(settled.fixture.streamOpens).toBe(1);
    for (const hidden of [false, true, false]) {
      await setVisibility(page, hidden);
      // Fire any overdue timer without simulating every animation frame.
      await page.clock.fastForward(15_000);
      expect(await baseline()).toEqual(settled);
    }

    await page.evaluate(
      (body) => {
        window.buddyFixtureBus!.bodies["buddy.work"] = body;
      },
      {
        ...workBody,
        sessions: [
          {
            chat_id: "refresh-worker",
            title: "Refreshed background task",
            model: "fixture-model",
            state: "generating",
            persistence_pending: false,
            goal: null,
            agents: [],
            agents_truncated: false,
            pending_questions: 0,
            approval_count: 0,
            browser_decision_pending: false,
            error: null,
          },
        ],
      },
    );
    const refreshed = page.getByText("Refreshed background task", {
      exact: true,
    });
    await expect(refreshed).toHaveCount(0);
    await page.getByRole("button", { name: "Refresh background work" }).click();
    await expect(refreshed).toBeVisible();
    await expect(
      page.getByText("No background work in open chats."),
    ).toHaveCount(0);
    await page.clock.fastForward(5000);

    const controls = await page.evaluate(
      () => window.buddyFixtureBus!.controls,
    );
    expect(controls.slice(settled.fixture.bus)).toEqual([
      expect.objectContaining({ reset: [workKey] }),
    ]);
    expect(controls.at(-1)?.replace).toBeUndefined();
    const final = await baseline();
    expect(final.routes).toBe(settled.routes);
    expect(final.fixture.streamOpens).toBe(1);
    expect(final.fixture.buddy).toEqual(settled.fixture.buddy);
    expect(batchActionRequests()).toHaveLength(1);
    expect(perRowActionRequests()).toHaveLength(0);
    expect(
      [...requests, ...final.fixture.buddy].filter(
        ({ method, path }) => method === "GET" && retiredBuddyGet.test(path),
      ),
    ).toEqual([]);
  });
});
