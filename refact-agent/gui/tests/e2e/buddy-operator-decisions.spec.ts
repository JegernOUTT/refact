import { expect, test } from "@playwright/test";
import {
  buildApiUrl,
  getEngineEndpointIdentity,
  hasReadyPluginBackend,
} from "../../src/services/refact/apiUrl";
import {
  configureBuddyFixtureBus,
  nativeBuddyBodies,
} from "./buddy-event-bus-fixture";

for (const host of ["web", "vscode", "jetbrains"] as const) {
  test(`${host} shared HTTP decision URL retains project proxy and native identity`, () => {
    const config = {
      host,
      lspUrl: "http://127.0.0.1:8123/project/scratch",
      backendReady: true,
      connectionStatus: "ready" as const,
    };
    const path = `/v1/buddy/decisions/questions/${encodeURIComponent(
      "chat/a",
    )}/${encodeURIComponent("tool:b")}`;
    expect(buildApiUrl(config, path)).toBe(
      "http://127.0.0.1:8123/project/scratch/v1/buddy/decisions/questions/chat%2Fa/tool%3Ab",
    );
    expect(getEngineEndpointIdentity(config)).not.toBe(
      getEngineEndpointIdentity({
        ...config,
        lspUrl: "http://127.0.0.1:8123/project/other",
      }),
    );
    if (host !== "web") {
      expect(hasReadyPluginBackend({ ...config, backendReady: false })).toBe(
        false,
      );
    }
  });
}

test("web decision acknowledgment is not resolution; native takeover and reconnect never replay answer", async ({
  page,
  baseURL,
}) => {
  const origin = new URL(baseURL ?? "http://127.0.0.1:4173").origin;
  let posts = 0;
  const retired: string[] = [];
  const denied: string[] = [];
  const question = {
    project_root: "/scratch/operator",
    chat_id: "chat-a",
    question: {
      tool_call_id: "tool-a",
      asked_at_ms: 123,
      status: "pending",
      questions: [
        { id: "proceed", type: "yes_no", text: "Proceed with scratch check?" },
      ],
    },
  };
  const native = nativeBuddyBodies(question.project_root, "scratch-engine");
  const decisions = native["buddy.decisions"];
  const cancelled = {
    ...decisions,
    recent: [
      {
        project_root: question.project_root,
        chat_id: question.chat_id,
        tool_call_id: question.question.tool_call_id,
        asked_at_ms: question.question.asked_at_ms,
        durable: true,
        status: "cancelled",
      },
    ],
  };
  await configureBuddyFixtureBus(
    page,
    {
      ...native,
      "buddy.decisions": { ...decisions, questions: [question] },
    },
    "scratch",
  );
  await page.route("**/*", async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    if (url.origin !== origin) {
      denied.push(url.href);
      return route.abort();
    }
    if (!url.pathname.startsWith("/v1/")) return route.continue();
    const questionPath = "/v1/buddy/decisions/questions/chat-a/tool-a";
    if (
      request.method() === "GET" &&
      ["/v1/buddy/decisions/current", questionPath].includes(url.pathname)
    ) {
      retired.push(url.pathname);
      return route.fulfill({ status: 410 });
    }
    if (url.pathname === questionPath && request.method() === "POST") {
      posts += 1;
      expect(request.postDataJSON()).toEqual({
        project_root: "/scratch/operator",
        asked_at_ms: 123,
        client_request_id: expect.any(String),
        answers: [{ id: "proceed", answer: true }],
      });
      return route.fulfill({ status: 202, json: { queued: true } });
    }
    return route.fulfill({
      status: 503,
      json: { error: "unconfigured fixture route" },
    });
  });
  await page.goto("/tests/e2e/buddy-operator-preview.html?connected=1");
  const decision = page.getByRole("listitem", {
    name: "Question",
    exact: true,
  });
  await decision.getByRole("radio", { name: "Yes", exact: true }).check();
  await decision
    .getByRole("button", { name: "Submit answer", exact: true })
    .click();
  await expect(
    decision.getByText("Answer queued.", { exact: false }),
  ).toBeVisible();
  await expect(
    decision.getByText("Answered — confirmed by the chat."),
  ).toHaveCount(0);
  expect(posts).toBe(1);
  await page.evaluate(() => {
    window.buddyFixtureBus!.bodies["buddy.decisions"] = {
      status: "unavailable",
    };
  });
  await decision
    .getByRole("button", { name: "Refresh decision status" })
    .click();
  const panel = page.getByTestId("buddy-home-questions");
  await expect(panel.getByRole("alert")).toBeVisible();
  await expect(
    panel.getByRole("button", { name: "Submit answer", exact: true }),
  ).toHaveCount(0);
  await page.evaluate((body) => {
    window.buddyFixtureBus!.bodies["buddy.decisions"] = body;
  }, cancelled);
  await panel.getByRole("button", { name: "Retry", exact: true }).click();
  await expect(
    decision.getByText("Cancelled in the chat. No answer will be applied."),
  ).toBeVisible();
  await expect(
    decision.getByRole("button", { name: "Submit answer", exact: true }),
  ).toBeDisabled();
  const firstConnection = await page.evaluate(
    () => window.buddyFixtureBus!.controls[0].connection_id,
  );
  await page.evaluate(() => window.buddyFixtureBus!.disconnect!());
  await page.waitForFunction(
    (id) =>
      window.buddyFixtureBus!.controls.some(
        (control) =>
          control.connection_id !== id &&
          control.replace?.some(({ topic }) => topic === "buddy.decisions"),
      ),
    firstConnection,
  );
  await expect(
    page.getByText("Cancelled in the chat. No answer will be applied."),
  ).toBeVisible();
  expect(posts).toBe(1);
  expect(retired).toEqual([]);
  expect(denied).toEqual([]);
});
