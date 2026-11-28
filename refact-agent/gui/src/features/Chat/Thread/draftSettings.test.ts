import { http, HttpResponse } from "msw";
import { expect, test } from "vitest";
import { waitFor } from "@testing-library/react";
import { setUpStore } from "../../../app/store";
import { server } from "../../../utils/mockServer";
import { saveModeParams } from "../../../utils/threadStorage";
import { setBackendStatus } from "../../Connection";
import {
  addThreadTextFile,
  newOrdinaryChat,
  observeChatSettingsHeader,
  setChatModel,
  setMaxTokens,
  setTemperature,
  submitChatMessage,
} from "./actions";

const chatId = "4de488c9-6ecc-420b-811f-48c7bd16e099";
const revision = "12345678901234567890123456789012.0000000000000001";
const baseUrl = "http://127.0.0.1:8187";
const textFile = { name: "draft.txt", content: "attached text" };

function setup() {
  return setUpStore({
    config: { host: "web", themeProps: {}, lspPort: 8187, lspUrl: baseUrl },
  });
}

function gate() {
  let release!: () => void;
  const ready = new Promise<void>((resolve) => {
    release = resolve;
  });
  return { ready, release };
}

function creationReceipt(body: Record<string, unknown>) {
  return HttpResponse.json({
    status: "created",
    client_request_id: body.client_request_id,
    chat_id: chatId,
    settings_revision: revision,
  });
}

test("New Chat and edits are local; Send creates with the exact seed and rekeys before one canonical POST", async () => {
  saveModeParams("ask", { model: "local/last-used", max_tokens: 2048 });
  const store = setup();
  const posts: { path: string; body: Record<string, unknown> }[] = [];
  const create = gate();
  server.use(
    http.post("*/v1/chats", async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      posts.push({ path: new URL(request.url).pathname, body });
      await create.ready;
      return creationReceipt(body);
    }),
    http.post("*/v1/chats/:id/commands", async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      posts.push({ path: new URL(request.url).pathname, body });
      return HttpResponse.json(
        { status: "queued", client_request_id: body.client_request_id },
        { status: 202 },
      );
    }),
  );
  store.dispatch(newOrdinaryChat({ mode: "ask", title: "Seeded chat" }));
  const draftId = store.getState().chat.current_thread_id;
  expect(draftId).not.toBe(chatId);
  expect(store.getState().chat.threads[draftId]?.draft_settings?.seed).toEqual({
    mode: "ask",
  });
  store.dispatch(addThreadTextFile({ id: draftId, file: textFile }));
  store.dispatch(setChatModel({ chatId: draftId, model: "chosen/model" }));
  store.dispatch(setMaxTokens({ chatId: draftId, value: 1024 }));
  store.dispatch(setTemperature({ chatId: draftId, value: 0.25 }));
  expect(store.getState().chat.threads[draftId]?.thread).toMatchObject({
    mode: "ask",
    model: "chosen/model",
    max_tokens: 1024,
    temperature: 0.25,
  });
  expect(posts).toEqual([]);
  const input = {
    chatId: draftId,
    content: "original",
    attachments: [textFile],
  };
  const sent = submitChatMessage(store, input);
  await waitFor(() => expect(posts).toHaveLength(1));
  expect(posts[0]).toEqual({
    path: "/v1/chats",
    body: {
      client_request_id: posts[0]?.body.client_request_id,
      seed: {
        mode: "ask",
        model: "chosen/model",
        max_tokens: 1024,
        temperature: 0.25,
      },
      title: "Seeded chat",
    },
  });
  expect(typeof posts[0]?.body.client_request_id).toBe("string");
  expect(posts[0]?.body.client_request_id).not.toBe(draftId);
  await expect(
    submitChatMessage(store, { chatId: draftId, content: "duplicate" }),
  ).resolves.toBe(false);
  store.dispatch(setChatModel({ chatId: draftId, model: "unexpected/model" }));
  create.release();
  await expect(sent).resolves.toBe(true);
  expect(posts).toHaveLength(2);
  expect(posts[1]).toMatchObject({
    path: `/v1/chats/${chatId}/commands`,
    body: {
      type: "user_message",
      content: "original",
      attachments: [textFile],
    },
  });
  expect(posts[1]?.body).not.toHaveProperty("draft_settings_token");
  const adopted = store.getState();
  expect(adopted.chat.threads[draftId]).toBeUndefined();
  expect(adopted.chat.threads[chatId]?.attached_text_files).toEqual([textFile]);
  expect(adopted.chat.current_thread_id).toBe(chatId);
  expect(adopted.chat.open_thread_ids).toContain(chatId);
  expect(adopted.workspace.tabs).toContain(`chat:${chatId}`);
  expect(adopted.workspace.tabs).not.toContain(`chat:${draftId}`);
  expect(adopted.chat.threads[chatId]?.settings_baseline).toBeUndefined();
  expect(adopted.chat.threads[chatId]?.fresh_settings_revision).toBe(revision);
  store.dispatch(
    observeChatSettingsHeader({
      chatId,
      revision,
      thread: {
        id: chatId,
        title: "Seeded chat",
        is_title_generated: false,
        context_tokens_cap: null,
        model: "canonical/model",
        mode: "agent",
        tool_use: "agent",
        include_project_info: true,
        auto_approve_editing_tools: false,
        auto_approve_dangerous_commands: false,
        temperature: 0.5,
        max_tokens: 4096,
      },
    }),
  );
  expect(
    store.getState().chat.threads[chatId]?.fresh_settings_revision,
  ).toBeUndefined();
  expect(store.getState().chat.threads[chatId]).toMatchObject({
    settings_baseline: "complete",
    settings_revision: revision,
    thread: {
      model: "canonical/model",
      mode: "agent",
      temperature: 0.5,
      max_tokens: 4096,
    },
  });
});

test("a connection transition ignores a pending create receipt and never sends or retries the local draft", async () => {
  const store = setup();
  const create = gate();
  const paths: string[] = [];
  server.use(
    http.post("*/v1/chats", async ({ request }) => {
      paths.push(new URL(request.url).pathname);
      const body = (await request.json()) as Record<string, unknown>;
      await create.ready;
      return creationReceipt(body);
    }),
    http.post("*/v1/chats/:id/commands", ({ request }) => {
      paths.push(new URL(request.url).pathname);
      return new HttpResponse(null, { status: 400 });
    }),
  );
  store.dispatch(newOrdinaryChat({ model: "chosen/model" }));
  const draftId = store.getState().chat.current_thread_id;
  store.dispatch(addThreadTextFile({ id: draftId, file: textFile }));
  const input = { chatId: draftId, content: "keep my message" };
  const sent = submitChatMessage(store, input);
  await waitFor(() => expect(paths).toEqual(["/v1/chats"]));
  store.dispatch(setBackendStatus({ status: "offline" }));
  store.dispatch(setBackendStatus({ status: "online" }));
  create.release();
  await expect(sent).resolves.toBe(false);
  await expect(submitChatMessage(store, input)).resolves.toBe(false);
  expect(paths).toEqual(["/v1/chats"]);
  expect(store.getState().chat.threads[chatId]).toBeUndefined();
  expect(store.getState().chat.threads[draftId]).toMatchObject({
    attached_text_files: [textFile],
    draft_settings: { unknown: true, seed: { model: "chosen/model" } },
  });
});

test("an explicit pre-publication 503 keeps local intent and permits only a user-initiated retry", async () => {
  const store = setup();
  const requests: unknown[] = [];
  server.use(
    http.post("*/v1/chats", async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      requests.push(body);
      if (requests.length === 1)
        return HttpResponse.json(
          {
            code: "chat_settings_not_ready",
            error: "Chat settings are not ready.",
          },
          { status: 503 },
        );
      return creationReceipt(body);
    }),
    http.post(`*/v1/chats/${chatId}/commands`, async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      requests.push(body);
      return HttpResponse.json(
        { status: "queued", client_request_id: body.client_request_id },
        { status: 202 },
      );
    }),
  );
  store.dispatch(newOrdinaryChat({ model: "chosen/model" }));
  const draftId = store.getState().chat.current_thread_id;
  const input = { chatId: draftId, content: "try again" };
  await expect(submitChatMessage(store, input)).resolves.toBe(false);
  expect(requests).toHaveLength(1);
  expect(store.getState().chat.threads[draftId]?.draft_settings).toMatchObject({
    unknown: false,
    error: { code: "chat_settings_not_ready" },
  });
  await expect(submitChatMessage(store, input)).resolves.toBe(true);
  expect(requests).toHaveLength(3);
  expect(requests[1]).toMatchObject({ seed: { model: "chosen/model" } });
  expect(requests[2]).toMatchObject({
    type: "user_message",
    content: input.content,
  });
});
