import {
  expect,
  test,
  type Locator,
  type Page,
  type Request,
} from "@playwright/test";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { createHash } from "node:crypto";
import { parseNativeDecisionsBody } from "../../src/features/Buddy/bus/native";
import { parseBuddySnapshotEnvelope } from "../../src/features/Buddy/bus/envelope";
import { EventBusClient } from "../../src/services/refact/eventBus/client";
import type { ControlRequest } from "../../src/services/refact/eventBus/protocol";
import { fetchBusTransport } from "../../src/services/refact/eventBus/transport";

const questionPath = "/v1/buddy/decisions/questions/b02-native/b02-question";
const effect = "/scratch/project/.refact/commands/b02-browser.md";
const origin = "http://127.0.0.1:4173";
const headers = { Authorization: "Bearer scratch-only-not-a-secret" };
const questionIdentity = {
  project_root: "/scratch/project",
  chat_id: "b02-native",
  tool_call_id: "b02-question",
  asked_at_ms: 7,
};

type Decisions = ReturnType<typeof parseNativeDecisionsBody>;

function readDecisionSnapshot<T>(select: (body: Decisions) => T | undefined) {
  return new Promise<T>((resolve, reject) => {
    const client = new EventBusClient(
      fetchBusTransport(
        `${origin}/v1/event-bus`,
        headers.Authorization.slice("Bearer ".length),
      ),
      {
        status(status, error) {
          if (status === "failed") finish(new Error(error?.message));
        },
        hello(identity) {
          if (!identity.project_id)
            return finish(new Error("Decision bus has no project identity"));
          client.replace([
            {
              topic: "buddy.decisions",
              scope: { kind: "project", project_id: identity.project_id },
            },
          ]);
        },
        frame(_id, frame) {
          if (frame.type !== "snapshot") return;
          try {
            const { body } = parseBuddySnapshotEnvelope(
              frame.payload,
              parseNativeDecisionsBody,
            );
            if (body.project_root !== questionIdentity.project_root)
              throw new Error("Decision bus published the wrong project root");
            const result = select(body);
            if (result === undefined) return;
            clearTimeout(deadline);
            client.stop();
            resolve(result);
          } catch (error) {
            finish(error);
          }
        },
        topicError(_id, error) {
          finish(new Error(error.message));
        },
        invalidate() {},
      },
    );
    const deadline = setTimeout(
      () => finish(new Error("Timed out waiting for the decision snapshot")),
      10_000,
    );
    function finish(error: unknown) {
      clearTimeout(deadline);
      client.stop();
      reject(error);
    }
    client.start();
  });
}

async function openDesk(page: Page) {
  await page.goto("/tests/e2e/buddy-operator-live.html");
  await page.getByRole("button", { name: /Browser scratch change/ }).click();
  await expect(
    page.getByRole("heading", { name: "Browser scratch report" }),
  ).toBeVisible();
}

async function chooseYes(decision: Locator) {
  const answer = decision.getByRole("radiogroup", {
    name: "Answer to question 1",
    exact: true,
  });
  await answer.getByText("Yes", { exact: true }).click();
  await expect(
    answer.getByRole("radio", { name: "Yes", exact: true }),
  ).toBeChecked();
}

// There is deliberately no route interception/fulfillment here. Browser → Vite
// proxy → production router all live in one default-deny kernel network namespace.
test("actual GUI effect, receipt, two native clients and restart with intelligence off", async ({
  page,
  browser,
}) => {
  test.setTimeout(120_000);
  const responses: { url: string; status: number; body: string }[] = [];
  page.on("response", async (response) => {
    if (new URL(response.url()).pathname.startsWith("/v1/buddy/")) {
      responses.push({
        url: response.url(),
        status: response.status(),
        body: await response.text().catch(() => "response body unavailable"),
      });
    }
  });
  const requests: string[] = [];
  const external: string[] = [];
  const observe = (client: Page) =>
    client.on("request", (request) => {
      const url = new URL(request.url());
      if (url.origin !== origin) external.push(url.href);
      if (url.pathname.startsWith("/v1/"))
        requests.push(`${request.method()} ${url.pathname}`);
    });
  observe(page);
  const secondContext = await browser.newContext({
    baseURL: origin,
    extraHTTPHeaders: headers,
    serviceWorkers: "block",
  });
  const second = await secondContext.newPage();
  const secondTime = new Date("2025-01-01T00:00:00Z");
  await second.clock.install({ time: secondTime });
  await second.clock.setFixedTime(secondTime);
  await second.clock.pauseAt(secondTime);
  await second.clock.setSystemTime(secondTime);
  const secondGets = new Set<Request>();
  second.on("request", (request) => {
    if (
      request.method() === "GET" &&
      new URL(request.url()).pathname.startsWith("/v1/buddy/")
    )
      secondGets.add(request);
  });
  second.on("requestfinished", (request) => secondGets.delete(request));
  second.on("requestfailed", (request) => secondGets.delete(request));
  let secondElapsed = 0;
  const settleSecond = async (control: Locator) => {
    await expect
      .poll(
        async () => {
          secondElapsed += 16;
          expect(secondElapsed).toBeLessThan(3000);
          await second.clock.runFor(16);
          return (
            secondGets.size === 0 &&
            (await control.count()) === 1 &&
            (await control.isVisible()) &&
            (await control.isEnabled())
          );
        },
        { intervals: [50] },
      )
      .toBe(true);
  };
  observe(second);
  try {
    // Chromium reports offline in the loopback-only namespace. Give the dev
    // event bus an online hint; all requests still use the real Vite proxy.
    for (const client of [page, second]) {
      await client.addInitScript((scratchOrigin) => {
        if (location.origin === scratchOrigin && !navigator.onLine)
          Object.defineProperty(navigator, "onLine", { get: () => true });
      }, origin);
    }
    await openDesk(page);
    await second.goto("/tests/e2e/buddy-operator-live.html");
    const secondReport = second.getByRole("button", {
      name: /Browser scratch change/,
    });
    await settleSecond(secondReport);
    await secondReport.click();
    await settleSecond(
      second.getByRole("heading", { name: "Browser scratch report" }),
    );
    const decision = (client: Page) =>
      client.getByRole("listitem", { name: "Question", exact: true });
    for (const client of [page, second]) {
      await expect(decision(client)).toContainText("Continue scratch work?");
      if (client === second)
        await settleSecond(
          decision(second).getByRole("radio", { name: "Yes", exact: true }),
        );
      await chooseYes(decision(client));
      await expect(
        decision(client).getByRole("button", {
          name: "Submit response",
          exact: true,
        }),
      ).toBeEnabled();
    }
    expect(existsSync(effect)).toBe(false);
    await page.getByRole("button", { name: "Preview exact change" }).click();
    const confirm = page.getByRole("checkbox", {
      name: "I confirm this exact scope, version, and change.",
    });
    await expect(confirm).toBeVisible();
    expect(existsSync(effect)).toBe(false);
    await expect(
      page.getByRole("button", { name: "Grant and execute once" }),
    ).toBeDisabled();
    await confirm.check();
    const rights = page.getByRole("checkbox", {
      name: /I authorize exactly these native/,
    });
    if (await rights.count()) await rights.check();
    const sent = page.waitForRequest(
      (request) =>
        request.method() === "POST" &&
        new URL(request.url()).pathname === "/v1/buddy/actions/execute",
    );
    const finished = page.waitForResponse(
      (response) =>
        response.request().method() === "POST" &&
        new URL(response.url()).pathname === "/v1/buddy/actions/execute",
    );
    await page.getByRole("button", { name: "Grant and execute once" }).click();
    const execute: unknown = (await sent).postDataJSON();
    const response = await finished;
    expect(response.status()).toBe(200);
    const receipt = (await response.json()).data.Finished.execution;
    // Native markdown is durably written but intentionally not activated/reloaded.
    // Partial is the exact DiskDoneReloadNeeded contract, not an arbitrary result.
    expect(receipt.status).toBe("partial");
    expect(receipt.effects).toHaveLength(1);
    expect(receipt.effects[0]).toMatchObject({
      resource: {
        resource_kind: "native_markdown",
        resource_id: "commands/b02-browser",
      },
      state: "applied",
    });
    expect(receipt.execution_id).toBe(
      (execute as { execution_id: string }).execution_id,
    );
    await expect(
      page.getByText("Observed result: Partial", { exact: true }),
    ).toBeVisible();
    const bytes = readFileSync(effect, "utf8");
    expect(bytes).toContain("Browser scratch effect");
    const digest = createHash("sha256").update(bytes).digest("hex");
    expect(receipt.effects[0].resource.version).toBe(digest);
    await expect(
      page.getByText(`Proposed version: ${digest}`, { exact: true }),
    ).toBeVisible();
    await expect(
      page.getByText(
        "Disk changes may require a separate reload. This control does not activate or reload them.",
      ),
    ).toBeVisible();
    writeFileSync(
      "/scratch/browser-evidence.json",
      JSON.stringify({ execute, receipt, digest, bytes }),
    );

    const restart = async (sequence: number) => {
      writeFileSync(
        `/scratch/restart-${sequence}`,
        "restart actual scratch worker",
      );
      await expect
        .poll(() => existsSync(`/scratch/restarted-${sequence}`))
        .toBe(true);
      expect(readFileSync(effect, "utf8")).toBe(bytes);
    };
    const decisionControl = (client: Page, operation: "replace" | "reset") =>
      client.waitForResponse((response) => {
        const request = response.request();
        if (
          request.method() !== "POST" ||
          new URL(response.url()).pathname !== "/v1/event-bus/control"
        )
          return false;
        const control = request.postDataJSON() as ControlRequest;
        return (
          control[operation]?.some(
            ({ topic }) => topic === "buddy.decisions",
          ) === true
        );
      });
    const refreshDecision = async (client: Page) => {
      const [response] = await Promise.all([
        decisionControl(client, "reset"),
        decision(client)
          .getByRole("button", { name: "Refresh decision status" })
          .click(),
      ]);
      expect(response.ok()).toBe(true);
      const control = response.request().postDataJSON() as ControlRequest;
      expect(control.reset).toEqual([
        {
          topic: "buddy.decisions",
          scope: { kind: "project", project_id: expect.any(String) },
        },
      ]);
      await response.finished();
    };
    // Refresh while connected, then leave the second tab's clock paused across
    // the restart. Reconnecting SSE would immediately invalidate its stale answer.
    await refreshDecision(second);
    await settleSecond(
      decision(second).getByRole("button", {
        name: "Submit response",
        exact: true,
      }),
    );
    await restart(1);
    // This same browser context retains production execution tracking, not a fixture receipt.
    await openDesk(page);
    await expect(
      page.getByRole("button", { name: "Preview exact change" }),
    ).toBeDisabled();
    await page.getByRole("button", { name: "Refresh saved execution" }).click();
    await expect(
      page.getByText("Observed result: Partial", { exact: true }),
    ).toBeVisible();
    await expect(decision(page)).toContainText("Continue scratch work?");
    await chooseYes(decision(page));
    await refreshDecision(page);
    const pending = await readDecisionSnapshot(({ questions }) =>
      questions.find(
        (row) =>
          row.chat_id === questionIdentity.chat_id &&
          row.question.tool_call_id === questionIdentity.tool_call_id &&
          row.question.asked_at_ms === questionIdentity.asked_at_ms,
      ),
    );
    expect(pending.question.status).toBe("pending");
    await expect(
      decision(second).getByRole("button", {
        name: "Submit response",
        exact: true,
      }),
    ).toBeEnabled();
    const accepted = page.waitForResponse(
      (response) =>
        response.request().method() === "POST" &&
        new URL(response.url()).pathname === questionPath,
    );
    await decision(page)
      .getByRole("button", { name: "Submit response", exact: true })
      .click();
    expect((await accepted).status()).toBe(202);
    await expect(
      decision(page).getByText("Answered — confirmed by the chat."),
    ).toBeVisible();
    const stale = second.waitForResponse(
      (response) =>
        response.request().method() === "POST" &&
        new URL(response.url()).pathname === questionPath,
    );
    await decision(second)
      .getByRole("button", { name: "Submit response", exact: true })
      .click();
    expect((await stale).status()).toBe(409);
    const reconnected = decisionControl(second, "replace");
    await second.clock.resume();
    await expect(decision(second).getByRole("alert")).toContainText(
      "The chat hasn't confirmed this answer",
    );
    expect((await reconnected).ok()).toBe(true);
    await refreshDecision(second);
    await expect(
      decision(second).getByText("Answered — confirmed by the chat."),
    ).toBeVisible();
    await expect(
      decision(second).getByRole("button", {
        name: "Submit response",
        exact: true,
      }),
    ).toBeDisabled();
    const durableDecision = () =>
      readDecisionSnapshot(({ recent }) => {
        const matching = recent.filter(
          (row) =>
            row.durable &&
            row.chat_id === questionIdentity.chat_id &&
            row.tool_call_id === questionIdentity.tool_call_id &&
            row.asked_at_ms === questionIdentity.asked_at_ms,
        );
        return matching.length > 0 ? matching : undefined;
      });
    const resolved = await durableDecision();
    expect(resolved).toEqual([
      { ...questionIdentity, durable: true, status: "answered" },
    ]);
    const restored = decisionControl(second, "replace");
    await restart(2);
    expect(await durableDecision()).toEqual(resolved);
    const staleAfterRestart = await secondContext.request.post(questionPath, {
      data: {
        project_root: "/scratch/project",
        asked_at_ms: 7,
        client_request_id: "browser-stale-after-restart",
        answers: [{ id: "continue", answer: true }],
      },
    });
    expect(staleAfterRestart.status()).toBe(409);
    expect((await restored).ok()).toBe(true);
    await refreshDecision(second);
    await expect(
      decision(second).getByText("Answered — confirmed by the chat."),
    ).toBeVisible();
    await openDesk(page);
    await expect(
      page.getByRole("button", { name: "Preview exact change" }),
    ).toBeDisabled();
    await page.getByRole("button", { name: "Refresh saved execution" }).click();
    await expect(
      page.getByText("Observed result: Partial", { exact: true }),
    ).toBeVisible();
    await expect(
      page.getByRole("region", { name: "Questions", exact: true }),
    ).toHaveCount(0);
    await expect(
      page.getByRole("button", { name: "Refresh reports", exact: true }),
    ).toBeEnabled();
    expect(
      requests.filter(
        (request) => request === "POST /v1/buddy/actions/execute",
      ),
    ).toHaveLength(1);
    expect(
      requests.filter((request) => request === `POST ${questionPath}`),
    ).toHaveLength(2);
    expect(requests).not.toContain(`GET ${questionPath}`);
    expect(requests).not.toContain("GET /v1/buddy/decisions/current");
    expect(external).toEqual([]);
    writeFileSync(
      "/scratch/browser-requests.json",
      JSON.stringify({ requests, external, resolved }),
    );
  } finally {
    writeFileSync(
      "/scratch/browser-diagnostics.json",
      JSON.stringify(
        {
          responses,
          requests,
          external,
          dom: await page
            .locator("body")
            .innerText()
            .catch(() => "page closed; see retained trace"),
        },
        null,
        2,
      ),
    );
    await secondContext.close();
  }
});
