import { createServer, type ServerResponse } from "node:http";
import { expect, test } from "@playwright/test";
import type {} from "./chat-stream-multiplex";

test("visible chat streams leave HTTP/1.1 capacity for sends and question replies", async ({
  page,
}) => {
  const streams = new Set<ServerResponse>();
  const chatStreams = new Set<ServerResponse>();
  const revision = "fixture-settings-revision";
  const data = (response: ServerResponse, value: unknown) =>
    response.write(`data: ${JSON.stringify(value)}\n\n`);
  const commands: { chatId: string; type: string; requestId: string }[] = [];
  const server = createServer((request, response) => {
    response.setHeader("Access-Control-Allow-Origin", "*");
    response.setHeader("Access-Control-Allow-Headers", "content-type");
    response.setHeader("Access-Control-Allow-Methods", "GET, POST, OPTIONS");
    if (request.method === "OPTIONS") {
      response.writeHead(204).end();
      return;
    }
    const url = new URL(request.url ?? "/", "http://localhost");
    if (url.pathname.startsWith("/panel/")) {
      response.writeHead(200, { "Content-Type": "text/event-stream" });
      response.write(": panel ready\n\n");
      streams.add(response);
      response.on("close", () => streams.delete(response));
      return;
    }
    if (url.pathname === "/v1/event-bus") {
      response.writeHead(200, { "Content-Type": "text/event-stream" });
      streams.add(response);
      chatStreams.add(response);
      response.on("close", () => {
        streams.delete(response);
        chatStreams.delete(response);
      });
      data(response, {
        v: 1,
        topic: "_bus",
        type: "hello",
        payload: {
          connection_id: "fixture",
          identity: {
            kind: "worker",
            instance_id: "fixture",
            project_id: "fixture",
          },
          heartbeat_interval_ms: 15_000,
          heartbeat_deadline_ms: 45_000,
        },
      });
      return;
    }
    if (url.pathname === "/v1/event-bus/control") {
      const chunks: Buffer[] = [];
      request.on("data", (chunk: Buffer) => chunks.push(chunk));
      request.on("end", () => {
        const { request_id, replace } = JSON.parse(
          Buffer.concat(chunks).toString(),
        ) as {
          request_id: number;
          replace: { topic: string; scope: { chat_id: string } }[];
        };
        const [stream] = chatStreams;
        const ack = { request_id, subscription_revision: request_id };
        response
          .writeHead(200, { "Content-Type": "application/json" })
          .end(JSON.stringify(ack));
        if (!stream) return;
        data(stream, {
          v: 1,
          topic: "_bus",
          type: "subscription_ack",
          payload: ack,
        });
        for (const interest of replace)
          data(stream, {
            v: 1,
            ...interest,
            type: "snapshot",
            epoch: "fixture",
            seq: "1",
            subscription_revision: request_id,
            payload: {
              type: "snapshot",
              chat_id: interest.scope.chat_id,
              settings_revision: revision,
            },
          });
      });
      return;
    }
    const commandPath = /^\/v1\/chats\/([^/]+)\/commands$/.exec(url.pathname);
    if (request.method === "POST" && commandPath) {
      const chunks: Buffer[] = [];
      request.on("data", (chunk: Buffer) => chunks.push(chunk));
      request.on("end", () => {
        const body = JSON.parse(Buffer.concat(chunks).toString()) as {
          type: string;
          client_request_id: string;
        };
        commands.push({
          chatId: commandPath[1],
          type: body.type,
          requestId: body.client_request_id,
        });
        response.writeHead(202, { "Content-Type": "application/json" });
        response.end(
          JSON.stringify(
            body.type === "user_message_versioned"
              ? {
                  status: "queued",
                  client_request_id: body.client_request_id,
                  settings_revision: revision,
                }
              : { status: "accepted" },
          ),
        );
      });
      return;
    }
    response.writeHead(404).end();
  });
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  const address = server.address();
  if (address === null || typeof address === "string") {
    throw new Error("Expected isolated TCP listener");
  }
  const engineUrl = `http://127.0.0.1:${address.port}`;
  try {
    await page.goto("/tests/e2e/chat-stream-multiplex.html");
    await page.waitForFunction(() => Boolean(window.chatStreamHarness));
    await page.evaluate(
      (url) => window.chatStreamHarness.start(url),
      engineUrl,
    );
    await expect
      .poll(() =>
        page.evaluate(() => window.chatStreamHarness.state().ready.length),
      )
      .toBeGreaterThanOrEqual(3);
    await page.evaluate((url) => window.chatStreamHarness.send(url), engineUrl);
    await expect
      .poll(() =>
        [...commands].sort((a, b) => a.chatId.localeCompare(b.chatId)),
      )
      .toEqual([
        {
          chatId: "visible-chat-0",
          type: "user_message_versioned",
          requestId: "message-request",
        },
        {
          chatId: "visible-chat-1",
          type: "submit_question_response",
          requestId: "question-request",
        },
      ]);
    await expect
      .poll(() => page.evaluate(() => window.chatStreamHarness.state()))
      .toEqual({
        ready: Array.from({ length: 8 }, (_, index) => `visible-chat-${index}`),
        commandState: "completed",
        errors: [],
      });
    expect(chatStreams.size).toBe(1);
    expect(streams.size).toBe(4);
    await page.evaluate(() => window.chatStreamHarness.stop());
    await expect.poll(() => streams.size).toBe(0);
  } finally {
    await page.evaluate(() => window.chatStreamHarness?.stop()).catch(() => {});
    for (const response of streams) response.destroy();
    server.closeAllConnections();
    await new Promise<void>((resolve) => server.close(() => resolve()));
  }
});
