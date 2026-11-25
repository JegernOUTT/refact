import { expect, test } from "@playwright/test";
import type { ControlRequest } from "../../src/services/refact/eventBus/protocol";

const parentId = "showcase-chat";
const deniedId = "dock-layout-denied";
const openedId = "dock-layout-opened";
const cors = { "Access-Control-Allow-Origin": "*" };

const agent = (childId: string, title: string) => ({
  agent_id: `agent-${childId}`,
  parent_chat_id: parentId,
  child_chat_id: childId,
  kind: "subagent",
  status: "running",
  title,
  progress: null,
  step_count: 0,
  last_activity: null,
  target_files: [],
  edited_files: [],
  diff_summary: null,
  conflict_summary: null,
  result_summary: null,
  error: null,
  started_at: null,
  finished_at: null,
  change_seq: 1,
});

const viewports = [
  { name: "desktop", width: 1280, height: 800 },
  { name: "sheet", width: 360, height: 740 },
];

for (const viewport of viewports) {
  test(`dock linked navigation preserves the source during preflight, denies and recovers (${viewport.name})`, async ({
    page,
  }) => {
    await page.setViewportSize({
      width: viewport.width,
      height: viewport.height,
    });
    let deniedRequested = false;
    let releaseDenied: () => void = () => undefined;
    const deniedHeld = new Promise<void>((resolve) => {
      releaseDenied = resolve;
    });
    await page.addInitScript(
      ({ parentId, agents }) => {
        const nativeFetch = window.fetch.bind(window);
        const encoder = new TextEncoder();
        const connection = "dock-roster-bus";
        const project = "dock-roster-project";
        let revision = 0;
        let stream: ReadableStreamDefaultController<Uint8Array> | undefined;
        const send = (data: unknown) => {
          stream?.enqueue(encoder.encode(`data: ${JSON.stringify(data)}\n\n`));
        };
        window.fetch = async (input, init) => {
          const path = new URL(
            input instanceof Request ? input.url : input.toString(),
            window.location.href,
          ).pathname;
          if (path === "/v1/event-bus") {
            return new Response(
              new ReadableStream<Uint8Array>({
                start(controller) {
                  stream = controller;
                  init?.signal?.addEventListener(
                    "abort",
                    () => {
                      stream = undefined;
                      controller.close();
                    },
                    { once: true },
                  );
                  send({
                    v: 1,
                    topic: "_bus",
                    type: "hello",
                    payload: {
                      connection_id: connection,
                      identity: {
                        kind: "worker",
                        instance_id: "dock-worker",
                        project_id: project,
                      },
                      heartbeat_interval_ms: 15000,
                      heartbeat_deadline_ms: 45000,
                    },
                  });
                },
                cancel() {
                  stream = undefined;
                },
              }),
              { headers: { "Content-Type": "text/event-stream" } },
            );
          }
          if (path === "/v1/event-bus/control") {
            const control = JSON.parse(String(init?.body)) as ControlRequest;
            if (control.connection_id !== connection)
              return new Response(null, { status: 404 });
            const ack = {
              request_id: control.request_id,
              subscription_revision: ++revision,
            };
            send({
              v: 1,
              topic: "_bus",
              type: "subscription_ack",
              payload: ack,
            });
            for (const key of [
              ...(control.replace ?? []),
              ...(control.reset ?? []),
            ]) {
              if (
                key.scope.kind === "project" &&
                key.scope.project_id === project &&
                ((key.topic === "workspace.roots" &&
                  key.scope.chat_id === undefined) ||
                  (key.topic === "agents.status" &&
                    key.scope.chat_id === parentId))
              ) {
                send({
                  topic: key.topic,
                  scope: key.scope,
                  v: 1,
                  type: "snapshot",
                  epoch: "dock-epoch",
                  seq: String(revision),
                  subscription_revision: revision,
                  payload:
                    key.topic === "workspace.roots"
                      ? { project_root: null, workspace_roots: [] }
                      : agents,
                });
              }
            }
            return Response.json(ack);
          }
          return nativeFetch(input, init);
        };
      },
      {
        parentId,
        agents: [
          agent(deniedId, "Denied child"),
          agent(openedId, "Opened child"),
        ],
      },
    );
    await page.route(
      `**/v1/trajectories/${deniedId}?metadata_only=true`,
      async (route) => {
        deniedRequested = true;
        await deniedHeld;
        await route.fulfill({
          status: 403,
          headers: cors,
          json: { detail: "Access denied" },
        });
      },
    );
    await page.route(
      `**/v1/trajectories/${openedId}?metadata_only=true`,
      (route) =>
        route.fulfill({
          headers: cors,
          json: {
            id: openedId,
            title: "Opened child",
            model: "",
            mode: "AGENT",
          },
        }),
    );

    await page.goto(
      "/tests/e2e/route-showcase.html?route=chat&dock_roster_bus=1",
    );
    const closeSheet = page.getByRole("button", {
      name: "Close workspace panel",
    });
    if (await closeSheet.isVisible()) {
      await closeSheet.click();
      await expect(closeSheet).toHaveCount(0);
    }
    await page.getByRole("button", { name: "Agents", exact: true }).click();
    const scope = page.getByRole("group", { name: "Agent work scope" });
    await expect(scope).toBeVisible();
    await page
      .getByRole("button", { name: "Denied child", exact: true })
      .click();
    const status = page
      .getByTestId("workspace-dock-section")
      .getByRole("status")
      .filter({ hasText: /Opening linked target/ });
    await expect.poll(() => deniedRequested).toBe(true);
    // Known roster children use local preflight without a global loading notice.
    await expect(status).toHaveCount(0);
    await expect(scope).toBeVisible();

    releaseDenied();
    const alert = page.getByTestId("workspace-dock-section").getByRole("alert");
    await expect(alert).toContainText("Access denied");
    await expect(status).toHaveCount(0);
    await expect(scope).toBeVisible();
    await expect(
      page.getByRole("button", { name: "Denied child", exact: true }),
    ).toBeVisible();
    await expect(
      page.locator(`[data-surface-key='chat:${deniedId}']`),
    ).toHaveCount(0);

    await page
      .getByRole("button", { name: "Opened child", exact: true })
      .click();
    await expect(status).toHaveCount(0);
    await expect(alert).toHaveCount(0);
    await expect(
      page.locator(`[data-surface-key='chat:${openedId}']`).first(),
    ).toBeAttached();
  });
}
