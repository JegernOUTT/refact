import { http, HttpResponse } from "msw";
import { expect, test } from "vitest";
import { waitFor } from "@testing-library/react";
import { setUpStore } from "../../../app/store";
import { createDefaultChatState } from "../../../utils/test-utils";
import { server } from "../../../utils/mockServer";
import { saveModeParams } from "../../../utils/threadStorage";
import { setBackendStatus } from "../../Connection";
import { pendingSubmissionScope } from "../PendingSubmission/state";
import { selectModelById, selectThreadAttachments } from "./selectors";
import {
  addThreadTextFile,
  addThreadAttachment,
  newOrdinaryChat,
  observeChatSettingsHeader,
  setChatModel,
  setMaxTokens,
  setTemperature,
  submitChatMessage,
} from "./actions";

import {
  createDraftAttachment,
  draftAttachmentFiles,
} from "../../../utils/attachmentFiles";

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

test("stages attachments after adoption, retaining the original on a failed upload and never posting incomplete messages", async () => {
  const store = setup();
  const paths: string[] = [];
  const body: Record<string, unknown>[] = [];
  const file = new File(["original"], "first.txt", { type: "text/plain" });
  const item = createDraftAttachment(file);
  const path = `attachment-${"a".repeat(64)}.txt`;
  let reject = true;
  server.use(
    http.post("*/v1/chats", async ({ request }) => {
      paths.push(new URL(request.url).pathname);
      return creationReceipt((await request.json()) as Record<string, unknown>);
    }),
    http.post(`*/v1/chats/${chatId}/attachments`, ({ request }) => {
      paths.push(new URL(request.url).pathname);
      return reject
        ? new HttpResponse(null, { status: 413 })
        : HttpResponse.json({
            name: file.name,
            mime: file.type,
            bytes: file.size,
            path,
          });
    }),
    http.post(`*/v1/chats/${chatId}/commands`, async ({ request }) => {
      paths.push(new URL(request.url).pathname);
      const data = (await request.json()) as Record<string, unknown>;
      body.push(data);
      return HttpResponse.json(
        { status: "queued", client_request_id: data.client_request_id },
        { status: 202 },
      );
    }),
  );
  store.dispatch(newOrdinaryChat());
  const draftId = store.getState().chat.current_thread_id;
  store.dispatch(addThreadAttachment({ id: draftId, file: item }));
  expect(paths).toEqual([]);
  const input = { chatId: draftId, content: "", draftAttachments: [item] };
  await expect(submitChatMessage(store, input)).rejects.toThrow(/413/);
  expect(paths).toEqual(["/v1/chats", `/v1/chats/${chatId}/attachments`]);
  expect(pendingSubmissionScope(store, chatId).getSnapshot()).toMatchObject([
    { phase: "failed", attachmentCount: 1 },
  ]);
  const retained = store.getState().chat.threads[chatId]?.attached_files;
  expect(retained).toEqual([item]);
  expect(retained && draftAttachmentFiles(retained[0])?.original).toBe(file);
  reject = false;
  await expect(
    submitChatMessage(store, { ...input, chatId, draftAttachments: retained }),
  ).resolves.toBe(true);
  expect(body).toMatchObject([
    {
      content: "",
      attachments: [
        {
          type: "attachment",
          name: "first.txt",
          mime: "text/plain",
          bytes: 8,
          path,
        },
      ],
    },
  ]);
});

test("a model switch while staging an approved image stops Send without losing the draft", async () => {
  const chat = createDefaultChatState();
  const id = chat.current_thread_id;
  chat.threads[id].thread.model = "original/model";
  const store = setUpStore({
    chat,
    config: { host: "web", themeProps: {}, lspPort: 8187, lspUrl: baseUrl },
  });
  const file = createDraftAttachment(
    new File(["test"], "test.png", { type: "image/png" }),
  );
  store.dispatch(addThreadAttachment({ id, file }));
  const waiting = gate();
  const done = gate();
  const commands: unknown[] = [];
  server.use(
    http.post(`*/v1/chats/${id}/attachments`, async () => {
      waiting.release();
      await done.ready;
      return HttpResponse.json({
        name: file.name,
        mime: file.mime,
        bytes: file.bytes,
        path: `attachment-${"a".repeat(64)}.png`,
      });
    }),
    http.post(`*/v1/chats/${id}/commands`, async ({ request }) => {
      commands.push(await request.json());
      return new HttpResponse(null, { status: 400 });
    }),
  );
  const pending = submitChatMessage(store, {
    chatId: id,
    content: "inspect",
    draftAttachments: [file],
    uploadChoice: { upload_model: "original/model" },
  });
  await waiting.ready;
  store.dispatch(
    observeChatSettingsHeader({
      chatId: id,
      revision,
      thread: {
        id,
        title: "Changed",
        is_title_generated: false,
        context_tokens_cap: null,
        model: "new/model",
        mode: "agent",
        tool_use: "agent",
        include_project_info: true,
        auto_approve_editing_tools: false,
        auto_approve_dangerous_commands: false,
      },
    }),
  );
  done.release();
  expect(selectModelById(store.getState(), id)).toBe("new/model");
  await expect(pending).rejects.toThrow("selected model changed");
  expect(commands).toEqual([]);
  expect(selectThreadAttachments(store.getState(), id)).toEqual([file]);
});

test("Buddy keeps large text inline, rejects oversized text, and never stages attachments", async () => {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  chat.threads[chatId].thread.buddy_meta = {
    is_buddy_chat: true,
    buddy_chat_kind: "companion",
    source_chat_id: null,
    workflow_id: null,
  };
  const store = setUpStore({
    chat,
    config: { host: "web", themeProps: {}, lspPort: 8187, lspUrl: baseUrl },
  });
  const posts: Record<string, unknown>[] = [];
  server.use(
    http.post(`*/v1/chats/${chatId}/commands`, async ({ request }) => {
      const data = (await request.json()) as Record<string, unknown>;
      posts.push(data);
      return HttpResponse.json(
        {
          status: "queued",
          client_request_id: data.client_request_id,
        },
        { status: 202 },
      );
    }),
  );
  const text = "x".repeat(70000);
  await expect(
    submitChatMessage(store, { chatId, content: text }),
  ).resolves.toBe(true);
  expect(posts[0].content).toBe(text);
  expect(posts[0]).not.toHaveProperty("attachments");
  await expect(
    submitChatMessage(store, { chatId, content: "💡".repeat(525000) }),
  ).rejects.toThrow(/2 MiB/);
  await expect(
    submitChatMessage(store, {
      chatId,
      content: "",
      draftAttachments: [createDraftAttachment(new File(["x"], "x"))],
    }),
  ).rejects.toThrow(/text messages only/);
  expect(posts).toHaveLength(1);
});
