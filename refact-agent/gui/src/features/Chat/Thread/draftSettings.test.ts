import { http, HttpResponse } from "msw";
import { expect, test } from "vitest";
import { waitFor } from "@testing-library/react";
import { setUpStore } from "../../../app/store";
import { server } from "../../../utils/mockServer";
import { saveModeParams } from "../../../utils/threadStorage";
import { setBackendStatus } from "../../Connection";
import {
  newChatAction,
  newOrdinaryChat,
  setMaxTokens,
  submitChatMessage,
} from "./actions";
import { requestDraftSettings } from "./draftSettings";

function setup() {
  return setUpStore({
    config: {
      host: "web",
      themeProps: {},
      lspPort: 8187,
      lspUrl: "http://127.0.0.1:8187",
    },
  });
}
const projection = {
  model: "configured/model",
  mode: "ask",
  boost_reasoning: true,
  reasoning_effort: "high",
  thinking_budget: null,
  max_tokens: 8192,
  temperature: null,
  top_p: 0.85,
  frequency_penalty: 0.2,
  include_project_info: false,
  context_tokens_cap: null,
  auto_compression_cap: null,
  tool_use: "agent",
  auto_enrichment_enabled: true,
};

function resolved(
  body: Record<string, unknown>,
  token: string,
  settings = projection,
) {
  return HttpResponse.json({
    status: "resolved",
    client_request_id: body.client_request_id,
    draft_settings_token: token,
    settings,
  });
}

function gate() {
  let release!: () => void;
  const ready = new Promise<void>((resolve) => {
    release = resolve;
  });
  return { ready, release };
}

test("ordinary draft ignores last-used/current settings, blocks Send during edits, and sends only the latest confirmed token", async () => {
  saveModeParams("ask", {
    model: "local/model",
    max_tokens: 2048,
    boost_reasoning: false,
  });
  const store = setup();
  const posts: Record<string, unknown>[] = [];
  const change = gate();
  server.use(
    http.post("*/v1/chats/:id/commands", async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      posts.push(body);
      if (body.type === "user_message")
        return HttpResponse.json(
          { status: "queued", client_request_id: body.client_request_id },
          { status: 202 },
        );
      if (body.type !== "resolve_draft_settings")
        return new HttpResponse(null, { status: 400 });
      if (body.draft_settings_token === "baseline") {
        await change.ready;
        return resolved(body, "edited", { ...projection, max_tokens: 4096 });
      }
      if (body.draft_settings_token === "edited")
        return resolved(body, "reset");
      return resolved(body, "baseline");
    }),
  );
  store.dispatch(newChatAction());
  store.dispatch(newOrdinaryChat({ mode: "ask" }));
  const chatId = store.getState().chat.current_thread_id;
  const runtime = () => store.getState().chat.threads[chatId];
  expect(runtime()?.thread.model).toBe("");
  expect(runtime()?.thread.max_tokens).toBeUndefined();
  await waitFor(() =>
    expect(runtime()?.draft_settings?.receipt?.draft_settings_token).toBe(
      "baseline",
    ),
  );
  const initial = posts.find((post) => post.type === "resolve_draft_settings");
  expect(initial).toEqual({
    type: "resolve_draft_settings",
    mode: "ask",
    client_request_id: initial?.client_request_id,
  });
  expect(typeof initial?.client_request_id).toBe("string");
  store.dispatch(setMaxTokens({ chatId, value: 4096 }));
  await expect(
    submitChatMessage(store, { chatId, content: "test" }),
  ).resolves.toBe(false);
  expect(runtime()?.thread.max_tokens).toBe(8192);
  change.release();
  await waitFor(() => expect(runtime()?.thread.max_tokens).toBe(4096));
  expect(
    posts.find((post) => post.draft_settings_token === "baseline"),
  ).toMatchObject({ patch: { max_tokens: 4096 } });
  store.dispatch(setMaxTokens({ chatId, value: null }));
  await waitFor(() =>
    expect(runtime()?.draft_settings?.receipt?.draft_settings_token).toBe(
      "reset",
    ),
  );
  expect(runtime()?.thread.max_tokens).toBe(8192);
  expect(
    posts.find((post) => post.draft_settings_token === "edited"),
  ).toMatchObject({ patch: { max_tokens: null } });
  await expect(
    submitChatMessage(store, { chatId, content: "first" }),
  ).resolves.toBe(true);
  const sent = posts.filter((post) => post.type === "user_message");
  expect(sent).toEqual([
    expect.objectContaining({
      content: "first",
      draft_settings_token: "reset",
    }),
  ]);
  expect(sent[0]).not.toHaveProperty("settings");
});

test("ignores a pre-disconnect edit receipt, revalidates the confirmed baseline and blocks an explicitly stale first Send", async () => {
  const store = setup();
  const late = gate();
  const posts: Record<string, unknown>[] = [];
  server.use(
    http.post("*/v1/chats/:id/commands", async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      posts.push(body);
      if (body.type === "user_message")
        return HttpResponse.json(
          { code: "draft_settings_stale", error: "Settings no longer valid" },
          { status: 409 },
        );
      if (body.patch) {
        await late.ready;
        return resolved(body, "too-late", { ...projection, max_tokens: 4096 });
      }
      return resolved(
        body,
        body.draft_settings_token ? "reconfirmed" : "baseline",
      );
    }),
  );
  store.dispatch(newOrdinaryChat());
  const chatId = store.getState().chat.current_thread_id;
  const settings = () => store.getState().chat.threads[chatId]?.draft_settings;
  await waitFor(() =>
    expect(settings()?.receipt?.draft_settings_token).toBe("baseline"),
  );
  store.dispatch(setMaxTokens({ chatId, value: 4096 }));
  await waitFor(() => expect(posts.some((post) => post.patch)).toBe(true));
  store.dispatch(setBackendStatus({ status: "offline" }));
  store.dispatch(setBackendStatus({ status: "online" }));
  await expect(
    submitChatMessage(store, { chatId, content: "blocked" }),
  ).resolves.toBe(false);
  requestDraftSettings(store, chatId, undefined, true);
  await waitFor(() =>
    expect(settings()?.receipt?.draft_settings_token).toBe("reconfirmed"),
  );
  expect(
    posts.filter((post) => post.type === "resolve_draft_settings").at(-1),
  ).toMatchObject({ draft_settings_token: "baseline" });
  late.release();
  await expect(
    submitChatMessage(store, { chatId, content: "stale" }),
  ).rejects.toThrow("Settings no longer valid");
  expect(settings()?.receipt).toBeUndefined();
  expect(settings()?.error?.code).toBe("draft_settings_stale");
  await expect(
    submitChatMessage(store, { chatId, content: "do not replay" }),
  ).resolves.toBe(false);
  expect(posts.filter((post) => post.type === "user_message")).toHaveLength(1);
});
