import { createHash, randomUUID } from "node:crypto";
import { createServer, type ServerResponse } from "node:http";
import { expect, test, type Page } from "@playwright/test";
import { STUB_CAPS_RESPONSE } from "../../src/__fixtures__/caps";
import type {
  ChatCommand,
  SettingsMutationResult,
  UserMessageReceipt,
} from "../../src/services/refact/chatCommands";
import type { ChatEventEnvelope } from "../../src/services/refact/chatSubscription";
import type { ChatMessage } from "../../src/services/refact/types";
import type {} from "./instant-chat-pending";

const REVISION = "2c26744e0d724da6bd9da5c62592f246.0000000000000000";
const DELIVERY_WARNINGS = "Message delivery warnings";
const PREPARING = "Preparing message…";
const SENDING = "Sending message…";

const PROJECT = "pending-fixture";
const INCARNATION = REVISION.split(".")[0];
const busStreams = new WeakMap<
  ServerResponse,
  { revision: number; sequence: Map<string, number> }
>();
function busWrite(response: ServerResponse, event: unknown) {
  response.write(`data: ${JSON.stringify(event)}\n\n`);
}
function project(
  response: ServerResponse,
  interest: { topic: string; scope: unknown },
  type: "snapshot" | "delta" | "unavailable",
  payload: unknown,
) {
  const bus = busStreams.get(response)!;
  const key = JSON.stringify(interest);
  const seq = (bus.sequence.get(key) ?? 0) + 1;
  bus.sequence.set(key, seq);
  busWrite(response, {
    v: 1,
    ...interest,
    type,
    payload,
    epoch: "fixture",
    seq: `${seq}`,
    subscription_revision: bus.revision,
  });
}
function frame(response: ServerResponse, event: ChatEventEnvelope) {
  project(
    response,
    {
      topic: "chat.thread",
      scope: { kind: "project", project_id: PROJECT, chat_id: event.chat_id },
    },
    event.type === "snapshot" ? "snapshot" : "delta",
    event,
  );
}
function saved(
  response: ServerResponse,
  chatId: string,
  requestId: string,
  messageId: string,
) {
  project(
    response,
    {
      topic: "chat.submission",
      scope: { kind: "project", project_id: PROJECT, chat_id: chatId },
    },
    "delta",
    {
      type: "send_event",
      topic: "chat.submission",
      chat_id: chatId,
      incarnation: INCARNATION,
      send_seq: 1,
      event: {
        kind: "submission_saved",
        request_id: requestId,
        message_id: messageId,
      },
    },
  );
}

function json(response: ServerResponse, value: unknown, status = 200) {
  response
    .writeHead(status, { "Content-Type": "application/json" })
    .end(JSON.stringify(value));
}

test.use({ serviceWorkers: "block" });

async function startInstantChatMock(
  baseURL: string | undefined,
  chunks: ChatMessage[][] = [],
  fresh = false,
  older: ChatMessage[] = [],
  historyReady: Promise<void> = Promise.resolve(),
) {
  const assets = new URL(baseURL ?? "").origin;
  const chatId = randomUUID();
  const commandPath = `/v1/chats/${chatId}/commands`;
  const historyRevision = "fixture-history";
  let opened = !fresh;
  const subscriptions: { url: URL; response: ServerResponse }[] = [];
  const uploads: {
    url: URL;
    contentType: string | undefined;
    bytes: Buffer;
    response: ServerResponse;
  }[] = [];
  const commands: {
    command: ChatCommand | { type: "open_chat"; client_request_id: string };
    response: ServerResponse;
  }[] = [];
  const server = createServer((request, response) => {
    response.setHeader("Access-Control-Allow-Origin", assets);
    response.setHeader("Access-Control-Allow-Headers", "content-type");
    response.setHeader("Access-Control-Allow-Methods", "GET, POST, OPTIONS");
    if (request.method === "OPTIONS") {
      response.writeHead(204).end();
      return;
    }
    const url = new URL(request.url ?? "/", assets);
    switch (url.pathname) {
      case "/v1/event-bus":
        subscriptions.push({ url, response });
        busStreams.set(response, { revision: 0, sequence: new Map() });
        response.writeHead(200, { "Content-Type": "text/event-stream" });
        busWrite(response, {
          v: 1,
          topic: "_bus",
          type: "hello",
          payload: {
            connection_id: chatId,
            identity: {
              kind: "worker",
              instance_id: "pending-fixture",
              project_id: PROJECT,
            },
            heartbeat_interval_ms: 15_000,
            heartbeat_deadline_ms: 45_000,
          },
        });
        return;
      case "/v1/event-bus/control": {
        const body: Buffer[] = [];
        request.on("data", (chunk: Buffer) => body.push(chunk));
        request.on("end", () => {
          const control = JSON.parse(Buffer.concat(body).toString()) as {
            request_id: number;
            replace?: { topic: string; scope: unknown }[];
            reset?: { topic: string; scope: unknown }[];
          };
          const stream = subscriptions.at(-1)?.response;
          if (!stream) return json(response, {}, 404);
          const bus = busStreams.get(stream)!;
          const ack = {
            request_id: control.request_id,
            subscription_revision: ++bus.revision,
          };
          json(response, ack);
          busWrite(stream, {
            v: 1,
            topic: "_bus",
            type: "subscription_ack",
            payload: ack,
          });
          for (const { topic, scope } of control.reset ??
            control.replace ??
            []) {
            const interest = { topic, scope };
            const key = JSON.stringify(interest);
            if (bus.sequence.has(key) && !control.reset) continue;
            if (topic === "chat.thread" && !opened)
              project(stream, interest, "unavailable", { code: "not_found" });
            else if (topic === "chat.thread")
              frame(stream, {
                chat_id: chatId,
                seq: "1",
                type: "snapshot",
                settings_revision: REVISION,
                thread: {
                  id: chatId,
                  title: "Instant Chat fixture",
                  model: "gpt-4o",
                  mode: "agent",
                  tool_use: "agent",
                  boost_reasoning: false,
                  context_tokens_cap: null,
                  include_project_info: true,
                  is_title_generated: false,
                  auto_approve_editing_tools: false,
                  auto_approve_dangerous_commands: false,
                },
                runtime: {
                  state: "idle",
                  paused: false,
                  error: null,
                  queue_size: 0,
                  pause_reasons: [],
                  queued_items: [],
                },
                messages: chunks.flat(),
                ...(older.length > 0
                  ? {
                      history: {
                        start: older.length,
                        revision: historyRevision,
                      },
                    }
                  : {}),
                background_agents: [],
              });
            else if (topic === "catalog.caps")
              project(stream, interest, "snapshot", {
                schema_version: 1,
                sections: {
                  caps: {
                    ...STUB_CAPS_RESPONSE,
                    chat_default_model: "gpt-4o",
                    endpoint_chat_passthrough: "/v1/chat/completions",
                    endpoint_template: "/v1/completions",
                  },
                },
              });
            else if (topic === "catalog.modes")
              project(stream, interest, "snapshot", {
                schema_version: 1,
                sections: { modes: { modes: [], errors: [] } },
              });
            else if (topic === "worker.health")
              project(stream, interest, "snapshot", { state: "ready" });
            else if (topic === "chat.submission")
              project(stream, interest, "snapshot", { submissions: [] });
          }
        });
        return;
      }
      case "/v1/ping":
        response.writeHead(200, { "Content-Type": "text/plain" }).end("pong");
        return;
      case "/v1/at-command-preview":
        return json(response, {
          messages: [],
          current_context: 0,
          number_context: 0,
        });
      case "/v1/at-command-completion":
        return json(response, {
          completions: [],
          replace: [0, 0],
          is_cmd_executable: false,
        });
      case `/v1/chats/${chatId}/history`:
        if (
          url.searchParams.get("before") !== String(older.length) ||
          url.searchParams.get("revision") !== historyRevision
        )
          return json(response, {}, 409);
        void historyReady.then(() => {
          json(response, {
            start: 0,
            revision: historyRevision,
            messages: older,
          });
        });
        return;
      case `/v1/chats/${chatId}/attachments`: {
        if (request.method !== "POST") break;
        const body: Buffer[] = [];
        request.on("data", (chunk: Buffer) => body.push(chunk));
        request.on("end", () => {
          uploads.push({
            url,
            contentType: request.headers["content-type"],
            bytes: Buffer.concat(body),
            response,
          });
        });
        return;
      }
      case commandPath: {
        if (request.method !== "POST") break;
        const body: Buffer[] = [];
        request.on("data", (chunk: Buffer) => body.push(chunk));
        request.on("end", () => {
          const command = JSON.parse(
            Buffer.concat(body).toString(),
          ) as (typeof commands)[number]["command"];
          commands.push({ command, response });
        });
        return;
      }
    }
    response.writeHead(404).end();
  });
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });

  const close = () =>
    new Promise<void>((resolve) => {
      server.close(() => resolve());
      server.closeAllConnections();
    });
  const open = async (page: Page) => {
    const address = server.address();
    if (!address || typeof address === "string" || address.port === 8001) {
      throw new Error("Expected a disposable loopback listener");
    }
    const engine = `http://127.0.0.1:${address.port}`;
    await page.route("**/*", async (route) => {
      const url = new URL(route.request().url());
      if (
        url.origin === engine ||
        (url.origin === assets && !/^\/v1(?:\/|$)/.test(url.pathname))
      ) {
        return route.continue();
      }
      return route.abort();
    });
    const query = new URLSearchParams({ engine, chatId, fresh: String(fresh) });
    await test.step("Boot the fixture with the normal online browser signal", async () => {
      await page.addInitScript(() => {
        if (!navigator.onLine) {
          Object.defineProperty(navigator, "onLine", { get: () => true });
        }
      });
      await page.goto(`/tests/e2e/instant-chat-pending.html?${query}`);
    });
    await page.bringToFront();
    return engine;
  };
  return {
    chatId,
    commandPath,
    subscriptions,
    commands,
    uploads,
    open,
    close,
    finishSend() {
      const command = commands.find(
        (item) => item.command.type === "user_message",
      );
      if (!command) throw new Error("Expected Send");
      opened = true;
      json(
        command.response,
        {
          status: "queued",
          client_request_id: command.command.client_request_id,
        },
        202,
      );
    },
  };
}

const readInstantChat = (page: Page, requestId: string | null = null) =>
  page.evaluate((id) => window.readInstantChatFixture(id), requestId);

test("opens paged history and preserves a live send while loading older messages", async ({
  page,
  baseURL,
}) => {
  const older: ChatMessage = {
    role: "user",
    message_id: "older",
    content: "Older history",
  };
  const recent: ChatMessage = {
    role: "assistant",
    message_id: "recent",
    content: "Latest available message",
  };
  const { promise: historyReady, resolve: releaseHistory } =
    Promise.withResolvers<void>();
  const { chatId, subscriptions, commands, open, close, finishSend } =
    await startInstantChatMock(
      baseURL,
      [[recent]],
      false,
      [older],
      historyReady,
    );
  try {
    const historyRequest = page.waitForRequest(
      (request) =>
        new URL(request.url()).pathname === `/v1/chats/${chatId}/history`,
    );
    await open(page);
    await expect(
      page.getByText("Latest available message", { exact: true }),
    ).toBeVisible();
    await historyRequest;
    await expect(page.getByText("Older history", { exact: true })).toHaveCount(
      0,
    );
    await page
      .getByTestId("chat-form-textarea")
      .fill("A new message from the browser");
    await page
      .getByRole("button", { name: "Send message", exact: true })
      .click();
    await expect.poll(() => commands.length).toBe(1);
    const command = commands[0].command;
    if (command.type !== "user_message") throw new Error("Expected Send");
    finishSend();
    frame(subscriptions[0].response, {
      chat_id: chatId,
      type: "message_added",
      seq: "2",
      index: 2,
      message: {
        role: "user",
        content: "A new message from the browser",
        message_id: "live",
        client_message_id: command.client_message_id,
      },
    });
    await expect(
      page.getByText("A new message from the browser", { exact: true }),
    ).toBeVisible();
    releaseHistory();
    const archived = page.getByText("Older history", { exact: true });
    const latest = page.getByText("Latest available message", { exact: true });
    await expect(archived).toBeVisible();
    const latestNode = await latest.elementHandle();
    await expect(latest).toBeVisible();
    expect(
      await archived.evaluate(
        (node, next) =>
          next !== null &&
          Boolean(
            node.compareDocumentPosition(next) &
              Node.DOCUMENT_POSITION_FOLLOWING,
          ),
        latestNode,
      ),
    ).toBe(true);
    await expect
      .poll(async () =>
        (await readInstantChat(page)).messages.map((m) => m.message_id),
      )
      .toEqual(["recent", "live"]);
  } finally {
    releaseHistory();
    await close();
  }
});

test("standalone Send reports progress before HTTP or chat SSE delivery", async ({
  page,
  baseURL,
}, testInfo) => {
  test.setTimeout(60_000);
  const prompt = `Review the attached fixture screenshot for run ${randomUUID()}.`;
  const history: ChatMessage[] = Array.from({ length: 24 }, (_, i) => ({
    role: i % 2 === 0 ? "user" : "assistant",
    message_id: `history-${i}`,
    content: `Prior fixture turn ${i}\n\n${
      i % 2 === 0
        ? "Check the layout with the previous configuration."
        : "The previous configuration rendered all rows.\n\n```ts\nconst layout = { rows: 24, gap: 8 };\n```"
    }`,
  }));
  const chunks = [history.slice(0, 12), history.slice(12)];
  const { chatId, commandPath, subscriptions, commands, uploads, open, close } =
    await startInstantChatMock(baseURL, chunks);

  try {
    const engine = await open(page);
    const draft = page.getByTestId("chat-form-textarea");
    const send = page.getByRole("button", {
      name: "Send message",
      exact: true,
    });
    const pending = page.getByRole("list", { name: DELIVERY_WARNINGS });

    const canonical = page.getByTestId("chat-virtuoso-item");
    const attachedImage = page.getByRole("button", {
      name: "Preview fixture.png",
      exact: true,
    });
    const readChat = (id: string | null = null) => readInstantChat(page, id);

    await expect(draft).toBeVisible();
    await expect.poll(async () => (await readChat()).revision).toBe(REVISION);
    expect(subscriptions).toHaveLength(1);
    const [{ response: stream }] = subscriptions;
    await draft.fill(prompt);
    await expect(send).toBeEnabled();
    const png = await draft.evaluate((input) => {
      const canvas = document.createElement("canvas");
      canvas.width = 40;
      canvas.height = 30;
      canvas.getContext("2d")?.fillRect(0, 0, 40, 30);
      const bytes = Uint8Array.from(
        atob(canvas.toDataURL("image/png").split(",")[1]),
        (char) => char.charCodeAt(0),
      );
      const clipboardData = new DataTransfer();
      clipboardData.items.add(
        new File([bytes], "fixture.png", { type: "image/png" }),
      );
      input.dispatchEvent(
        new ClipboardEvent("paste", {
          bubbles: true,
          cancelable: true,
          clipboardData,
        }),
      );
      return Array.from(bytes);
    });
    const editor = page.getByRole("dialog", { name: "Edit image" });
    await expect(
      editor.getByRole("group", { name: "Annotation tools" }),
    ).toBeVisible();
    await expect(editor.getByText(/Original bytes unchanged/)).toBeVisible();
    const apply = editor.getByRole("button", { name: "Apply", exact: true });
    await expect(apply).toBeEnabled();
    await expect(editor).toBeFocused();
    await page.keyboard.press("Enter");
    await expect(editor).toHaveCount(0);
    await expect(attachedImage).toBeVisible();
    expect(await page.evaluate(() => document.visibilityState)).toBe("visible");

    const paintProxy = await send.evaluateHandle(
      (button, { label }) => {
        return {
          sample: new Promise<{
            clickToFirstRenderOpportunityMs: number;
            trustedClick: boolean;
          }>((resolve) => {
            button.addEventListener(
              "click",
              (event) => {
                const sampleFrame = () => {
                  const status = Array.from(
                    document.querySelectorAll('[role="status"]'),
                  ).find((node) => node.textContent === label);
                  if (
                    !status?.checkVisibility({ checkVisibilityCSS: true }) ||
                    getComputedStyle(status).clipPath !== "none"
                  ) {
                    requestAnimationFrame(sampleFrame);
                    return;
                  }
                  resolve({
                    clickToFirstRenderOpportunityMs:
                      performance.now() - event.timeStamp,
                    trustedClick: event.isTrusted,
                  });
                };
                requestAnimationFrame(sampleFrame);
              },
              { capture: true, once: true },
            );
          }),
        };
      },
      { label: PREPARING },
    );

    expect(uploads).toHaveLength(0);
    await send.click();
    await expect.poll(() => uploads.length).toBe(1);
    const [upload] = uploads;
    expect(upload.contentType?.toLowerCase()).toBe("application/octet-stream");
    expect(upload.url.searchParams.size).toBe(5);
    expect(upload.bytes).toEqual(Buffer.from(png));
    const file = {
      name: "fixture.png",
      mime: "image/png",
      bytes: png.length,
      path: `attachment-${createHash("sha256")
        .update(upload.bytes)
        .digest("hex")}.png`,
    };
    expect(Object.fromEntries(upload.url.searchParams)).toEqual({
      upload_id: expect.stringMatching(
        /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/u,
      ),
      name: file.name,
      mime: file.mime,
      offset: "0",
      total: String(file.bytes),
    });
    const status = page
      .getByRole("status")
      .filter({ hasText: /^(Preparing|Sending) message…$/ });
    await expect(draft).toHaveAttribute("placeholder", PREPARING);
    await expect(status).toHaveText(PREPARING);
    await expect(status).toHaveCSS("clip-path", "none");
    await expect(status).toBeInViewport();
    const sample = await paintProxy.evaluate(({ sample }) => sample);
    await paintProxy.dispose();
    expect(upload.response.headersSent).toBe(false);
    expect(commands).toHaveLength(0);
    json(upload.response, file);
    await expect(draft).toHaveAttribute("placeholder", SENDING);
    await expect(status).toHaveText(SENDING);
    await expect(status).toHaveCSS("clip-path", "none");
    await expect(status).toBeInViewport();
    await expect(pending).toHaveCount(0);
    await expect(draft).toHaveValue(prompt);
    await expect(page.getByText(prompt, { exact: true })).toHaveAttribute(
      "data-testid",
      "chat-form-textarea",
    );
    await expect(canonical.getByText(prompt, { exact: true })).toHaveCount(0);
    expect(await readChat()).toMatchObject({
      snapshotReceived: true,
      messages: history,
    });
    expect(sample.trustedClick).toBe(true);
    expect(sample.clickToFirstRenderOpportunityMs).toBeGreaterThanOrEqual(0);
    await testInfo.attach("pending-send-paint-proxy", {
      contentType: "application/json",
      body: JSON.stringify(
        {
          ...sample,
          method:
            "trusted click event.timeStamp to first requestAnimationFrame with Preparing visible before upload acknowledgement; paint proxy, not actual paint",
          uploadHttpHeld: true,
          sendHttpHeld: true,
          chatSseHeldAfterSettingsHeader: true,
          snapshotMessagesHeld: history.length,
        },
        null,
        2,
      ),
    });

    await expect
      .poll(() => commands.map(({ command }) => command.type))
      .toEqual(["user_message"]);
    const [{ command, response: receipt }] = commands;
    if (command.type !== "user_message") throw new Error("Expected Send");
    const requestId = command.client_request_id;
    const clientMessageId = command.client_message_id;
    expect(requestId).toMatch(/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i);
    expect(receipt.headersSent).toBe(false);
    const attachment = { type: "attachment", ...file };
    expect(clientMessageId).toMatch(
      /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/u,
    );
    expect(command.content).toBe(prompt);
    expect(command.attachments).toEqual([attachment]);

    await expect
      .poll(async () => (await readChat()).messages.length)
      .toBe(history.length);
    await expect(draft).toHaveAttribute("placeholder", SENDING);
    const accepted = {
      status: "queued",
      client_request_id: requestId,
    };
    frame(stream, {
      chat_id: chatId,
      seq: "2",
      type: "ack",
      client_request_id: requestId,
      accepted: true,
      result: accepted,
    });
    await expect(pending).toHaveCount(0);
    await expect(draft).not.toHaveAttribute("placeholder", SENDING);
    await expect(status).toHaveCount(0);
    expect((await readChat(requestId)).ack).toMatchObject({
      accepted: true,
      result: accepted,
    });
    expect(receipt.headersSent).toBe(false);

    const receiptResponse = page.waitForResponse(`${engine}${commandPath}`);
    json(receipt, accepted, 202);
    expect((await receiptResponse).status()).toBe(202);
    await expect(attachedImage).toHaveCount(0);
    await expect(draft).toHaveValue("");
    await expect(pending).toHaveCount(0);
    await expect(canonical.getByText(prompt, { exact: true })).toHaveCount(0);

    const message = {
      role: "user" as const,
      message_id: "canonical-prompt",
      client_message_id: clientMessageId,
      content: [
        { m_type: "text", m_content: prompt },
        { m_type: "attachment", m_content: JSON.stringify(attachment) },
      ],
    };
    frame(stream, {
      chat_id: chatId,
      seq: "3",
      type: "message_added",
      index: history.length,
      message,
    });
    await expect(pending).toHaveCount(0);
    saved(stream, chatId, requestId, message.message_id);
    await expect(pending).toHaveCount(0);
    await expect(canonical.getByText(prompt, { exact: true })).toBeVisible();
    await expect(page.getByText(prompt, { exact: true })).toHaveCount(1);
    await expect(
      canonical.getByRole("button", { name: "Preview fixture.png" }),
    ).toBeVisible();
    expect(uploads).toHaveLength(1);
    const final = await readChat(requestId);
    expect(final.messages).toHaveLength(history.length + 1);
    expect(
      final.messages.filter(
        (entry) =>
          "client_message_id" in entry &&
          entry.client_message_id === clientMessageId,
      ),
    ).toEqual([message]);
    expect(commands.map(({ command }) => command.client_request_id)).toEqual([
      requestId,
    ]);
  } finally {
    await close();
  }
});

test("Stop cancels the accepted running turn without submitting the next draft", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(60_000);
  const prompt = "Keep this accepted fixture prompt.";
  const partial = "This is unfinished fixture output.";
  const nextDraft = "This draft must not be sent by Stop.";
  const { chatId, commandPath, subscriptions, commands, open, close } =
    await startInstantChatMock(baseURL);

  const commandPosts: string[] = [];
  page.on("request", (request) => {
    if (
      request.method() === "POST" &&
      /^\/v1\/chats\/[^/]+\/commands$/u.test(new URL(request.url()).pathname)
    ) {
      commandPosts.push(request.url());
    }
  });
  try {
    const engine = await open(page);
    const commandURL = `${engine}${commandPath}`;
    const waitForCommandResponse = () =>
      page.waitForResponse(
        (response) =>
          response.url() === commandURL &&
          response.request().method() === "POST",
      );
    const draft = page.getByTestId("chat-form-textarea");
    const send = page.getByRole("button", {
      name: "Send message",
      exact: true,
    });
    const stop = page.getByRole("button", {
      name: "Stop generation",
      exact: true,
    });
    const pending = page.getByRole("list", { name: DELIVERY_WARNINGS });
    const queue = page.getByTestId("queue-list");
    const transcript = page.getByTestId("chat-virtuoso-item");
    const cancellation = page
      .getByRole("status")
      .filter({ hasText: /^The request was cancelled\.$/ });

    await expect
      .poll(() => readInstantChat(page))
      .toMatchObject({ revision: REVISION, snapshotReceived: true });
    expect(subscriptions).toHaveLength(1);
    const [{ response: stream }] = subscriptions;
    await expect(stop).toHaveCount(0);
    await draft.fill(prompt);
    await send.click();
    await expect(draft).toHaveAttribute("placeholder", SENDING);
    await expect(transcript.getByText(prompt, { exact: true })).toHaveCount(0);

    const commandTypes = () => commands.map(({ command }) => command.type);
    await expect.poll(commandTypes).toEqual(["user_message"]);
    const [{ command, response: sendHttp }] = commands;
    if (command.type !== "user_message") throw new Error("Expected Send");
    const requestId = command.client_request_id;
    const clientMessageId = command.client_message_id;
    expect(command).toMatchObject({
      client_message_id: expect.any(String),
      content: `${prompt}\n`,
    });
    const publish = (event: ChatEventEnvelope) => frame(stream, event);
    const target = { chat_id: chatId };
    const accepted = {
      status: "queued",
      client_request_id: requestId,
    } satisfies UserMessageReceipt;
    publish({
      ...target,
      seq: "2",
      type: "queue_updated",
      queue_size: 1,
      queued_items: [
        {
          client_request_id: requestId,
          command_type: "user_message",
          priority: false,
          preview: prompt,
          content: `${prompt}\n`,
        },
      ],
    });
    publish({
      ...target,
      seq: "3",
      type: "ack",
      client_request_id: requestId,
      accepted: true,
      result: accepted,
    });
    const sendReceipt = waitForCommandResponse();
    json(sendHttp, accepted, 202);
    expect((await sendReceipt).status()).toBe(202);
    await expect
      .poll(() => readInstantChat(page, requestId))
      .toMatchObject({
        ack: { accepted: true, result: accepted },
      });
    const queueToggle = page.getByRole("button", { name: /^Queued/ });
    await expect(queueToggle).toHaveAttribute("aria-expanded", "false");
    await expect(queueToggle).toContainText("1 message");
    await queueToggle.click();
    await expect(queue.getByText(prompt, { exact: true })).toBeVisible();

    const turn = { version: 1, turn_id: 1 } as const;
    const message = {
      role: "user",
      message_id: randomUUID(),
      content: `${prompt}\n`,
      extra: { client_message_id: clientMessageId },
    } satisfies ChatMessage;
    const assistantId = randomUUID();
    publish({
      ...target,
      seq: "4",
      type: "queue_updated",
      queue_size: 0,
      queued_items: [],
    });
    publish({
      ...target,
      seq: "5",
      type: "turn_progress_updated",
      turn_progress: { ...turn, stage: "queued" },
    });
    await expect(queue).toHaveCount(0);
    saved(stream, chatId, requestId, message.message_id);
    publish({ ...target, seq: "6", type: "message_added", index: 0, message });
    publish({
      ...target,
      seq: "7",
      type: "runtime_updated",
      state: "generating",
    });
    publish({
      ...target,
      seq: "8",
      type: "stream_started",
      message_id: assistantId,
    });
    publish({
      ...target,
      seq: "9",
      type: "stream_delta",
      message_id: assistantId,
      ops: [{ op: "append_content", text: partial }],
    });
    publish({
      ...target,
      seq: "10",
      type: "turn_progress_updated",
      turn_progress: { ...turn, stage: "first_output" },
    });
    await expect(transcript.getByText(prompt, { exact: true })).toBeVisible();
    const partialOutput = transcript.getByText(partial, { exact: true });
    await expect(partialOutput).toBeVisible();
    await expect(queue).toHaveCount(0);
    await expect(pending).toHaveCount(0);
    await expect(draft).toHaveValue("");
    await draft.fill(nextDraft);
    await expect(stop).toBeEnabled();
    expect(commandPosts).toEqual([commandURL]);
    expect(commandTypes()).toEqual(["user_message"]);
    const [abortPost] = await Promise.all([
      page.waitForRequest((request) => {
        if (request.url() !== commandURL || request.method() !== "POST") {
          return false;
        }
        const body: unknown = request.postDataJSON();
        return (
          typeof body === "object" &&
          body !== null &&
          "type" in body &&
          body.type === "abort"
        );
      }),
      stop.click(),
    ]);

    await expect.poll(commandTypes).toEqual(["user_message", "abort"]);
    const { command: abort, response: abortHttp } = commands[1];
    const abortId = abort.client_request_id;
    expect(abort).toEqual({ type: "abort", client_request_id: abortId });
    expect(abortPost.postDataJSON()).toEqual(abort);
    expect(abortId).toMatch(/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i);
    expect(abortId).not.toBe(requestId);
    expect(abortHttp.headersSent).toBe(false);
    expect((await readInstantChat(page, abortId)).ack).toBeUndefined();
    await expect(stop).toBeVisible();
    await expect(partialOutput).toBeVisible();
    await expect(cancellation).toHaveCount(0);

    publish({
      ...target,
      seq: "11",
      type: "turn_progress_updated",
      turn_progress: { ...turn, stage: "cancelled" },
    });
    await expect(cancellation).toHaveCount(0);
    publish({
      ...target,
      seq: "12",
      type: "stream_finished",
      message_id: assistantId,
      finish_reason: "abort",
    });
    await expect
      .poll(async () => (await readInstantChat(page)).messages)
      .toEqual([
        message,
        {
          role: "assistant",
          message_id: assistantId,
          content: partial,
          finish_reason: "abort",
        },
      ]);
    publish({
      ...target,
      seq: "13",
      type: "message_removed",
      message_id: assistantId,
    });
    publish({ ...target, seq: "14", type: "runtime_updated", state: "idle" });
    publish({
      ...target,
      seq: "15",
      type: "ack",
      client_request_id: abortId,
      accepted: true,
      result: { aborted: true },
    });
    const abortReceipt = waitForCommandResponse();
    json(abortHttp, { status: "aborted" });
    expect((await abortReceipt).status()).toBe(200);

    await expect
      .poll(() => readInstantChat(page, abortId))
      .toMatchObject({
        messages: [message],
        ack: { accepted: true, result: { aborted: true } },
      });
    await expect(cancellation).toBeVisible();
    await expect(partialOutput).toHaveCount(0);
    await expect(transcript.getByText(prompt, { exact: true })).toHaveCount(1);
    await expect(queue).toHaveCount(0);
    await expect(pending).toHaveCount(0);
    await expect(stop).toHaveCount(0);
    await expect(draft).toHaveValue(nextDraft);
    await expect(send).toBeEnabled();
    expect(commandTypes()).toEqual(["user_message", "abort"]);
    expect(commandPosts).toEqual([commandURL, commandURL]);
  } finally {
    await close();
  }
});

test("fresh local draft shows send progress without opening first", async ({
  page,
  baseURL,
}) => {
  const mock = await startInstantChatMock(baseURL, [], true);
  const text = "A fresh chat submits its first message directly.";
  try {
    await mock.open(page);
    const draft = page.getByTestId("chat-form-textarea");
    await expect(draft).toBeEditable();
    await expect(draft).toHaveAttribute(
      "placeholder",
      "Type @ or / for commands",
    );
    await expect(page.getByTestId("composer-loading")).toHaveCount(0);
    await expect(
      page.locator("[data-composer-surface][data-activity]"),
    ).toHaveCount(0);
    expect(mock.commands).toHaveLength(0);
    await draft.fill(text);
    await page
      .getByRole("button", { name: "Send message", exact: true })
      .click();
    await expect(draft).toHaveAttribute("placeholder", SENDING);
    await expect(page.getByText(text, { exact: true })).toHaveCount(0);
    await expect
      .poll(() => mock.commands.map(({ command }) => command.type))
      .toEqual(["user_message"]);
    expect(mock.commands[0].command).toMatchObject({ content: `${text}\n` });
    expect(mock.commands[0].response.headersSent).toBe(false);
    expect(mock.commands[0].command).not.toHaveProperty("settings");
    mock.finishSend();
  } finally {
    await mock.close();
  }
});
