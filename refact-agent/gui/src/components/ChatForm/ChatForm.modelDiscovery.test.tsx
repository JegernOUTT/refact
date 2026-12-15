import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import {
  afterEach,
  beforeEach,
  describe,
  expect,
  onTestFinished,
  test,
  vi,
} from "vitest";

import { STUB_CAPS_RESPONSE } from "../../__fixtures__/caps";
import { catalogEventBus } from "../../__fixtures__/catalogEventBus";
import { SYSTEM_PROMPTS } from "../../__fixtures__/prompts";
import type { AppStore } from "../../app/store";
import { setUpStore } from "../../app/store";
import {
  addThreadImage,
  addThreadTextFile,
  removeThreadImageByIndex,
  applyChatEvent,
  newOrdinaryChat,
  setChatModel,
  newChatAction,
  observeChatSettingsHeader,
  submitChatMessage,
} from "../../features/Chat/Thread/actions";
import { setSelectedSnippet } from "../../features/Chat/selectedSnippet";
import { readCapsSnapshot } from "../../services/refact/caps";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import {
  emptyWorktrees,
  goodUser,
  noCommandPreview,
  noCompletions,
  noTools,
  server,
  trajectorySave,
} from "../../utils/mockServer";
import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "../../utils/test-utils";
import { ChatForm } from "./ChatForm";
import { Chat } from "../Chat/Chat";
import {
  getProjectStorageNamespace,
  setProjectStorageNamespace,
} from "../../utils/chatUiPersistence";
import {
  clearDraftMessage,
  getDraftMessage,
  saveDraftMessage,
  saveModeParams,
} from "../../utils/threadStorage";

const PROVIDER = "gateway_work";
const MISSING = `${PROVIDER}/vendor/model`;
const READY = `${PROVIDER}/ready`;
const image = {
  name: "diagram.png",
  type: "image/png",
  content: "data:image/png;base64,dGVzdA==",
};
const textFile = { name: "notes.txt", content: "attached notes" };
const draft = "Keep my draft";

const modeDefaults = {
  include_project_info: true,
  auto_approve_editing_tools: false,
  auto_approve_dangerous_commands: false,
};
const modes = {
  modes: [
    {
      id: "agent",
      title: "Agent",
      description: "Autonomous coding mode",
      tools_count: 12,
      thread_defaults: modeDefaults,
      ui: { order: 1, tags: ["editing", "tools"] },
    },
    {
      id: "ask",
      title: "Ask",
      description: "Quick answers without edits",
      tools_count: 0,
      thread_defaults: { ...modeDefaults, include_project_info: false },
      ui: { order: 2, tags: ["chat"] },
    },
  ],
};

const capsSectionSnapshot = (value: unknown) => ({
  schema_version: 1,
  sections: { caps: value },
});
const capsSectionChange = (value: unknown) => ({
  schema_version: 1,
  section: "caps",
  value,
});

function model(id: string, supportsMultimodality = true) {
  return {
    id,
    name: id,
    type: "chat",
    n_ctx: 128_000,
    enabled: true,
    supports_tools: true,
    supports_multimodality: supportsMultimodality,
    supports_clicks: false,
    supports_agent: true,
  };
}

function caps({
  defaultModel = READY,
  pending = [PROVIDER],
  discovered,
}: {
  defaultModel?: string;
  pending?: unknown;
  discovered?: { supportsMultimodality: boolean };
} = {}) {
  return {
    ...STUB_CAPS_RESPONSE,
    chat_default_model: defaultModel,
    chat_models: {
      [READY]: model(READY),
      ...(discovered
        ? { [MISSING]: model(MISSING, discovered.supportsMultimodality) }
        : {}),
    },
    metadata: { features: [], pending_model_discovery: pending },
  };
}

const stores: AppStore[] = [];
afterEach(() => {
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
});

describe("ChatForm partial model discovery", () => {
  beforeEach(() => {
    server.use(
      goodUser,
      noTools,
      noCommandPreview,
      noCompletions,
      trajectorySave,
      emptyWorktrees,
    );
  });

  function setup(
    selected: string,
    initialCaps = caps(),
    { streaming = false, attachments = false } = {},
  ) {
    const bus = catalogEventBus({
      "catalog.caps": capsSectionSnapshot(initialCaps),
      "catalog.modes": { schema_version: 1, sections: { modes } },
      "catalog.customization": { system_prompts: SYSTEM_PROMPTS },
      "chat.skills": {
        skills_available: 0,
        skills_included: [],
        skills_enabled: false,
        active_skill: null,
      },
    });
    const commands = vi.fn();
    server.use(
      http.post("*/v1/chats/:id/commands", async ({ request }) => {
        commands(await request.json());
        return HttpResponse.json({ status: "queued" });
      }),
    );
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const runtime = chat.threads[chatId];
    runtime.thread.model = selected;
    runtime.streaming = streaming;
    if (attachments) {
      runtime.attached_images = [image];
      runtime.attached_text_files = [textFile];
    }
    const onSubmit = vi.fn();
    const view = render(<ChatForm onSubmit={onSubmit} />, {
      preloadedState: {
        chat,
        config: {
          host: "web",
          themeProps: {},
          lspPort: 8187,
          lspUrl: "http://127.0.0.1:8187",
        },
      },
    });
    stores.push(view.store);
    act(() => {
      view.store.dispatch(startEventBus());
    });
    return {
      ...view,
      commands,
      bus,
      onSubmit,
      chatId,
      getRuntime: () => {
        const current = view.store.getState().chat.threads[chatId];
        if (!current) throw new Error(`Expected thread ${chatId} to exist`);
        return current;
      },
      textarea: screen.getByTestId<HTMLTextAreaElement>("chat-form-textarea"),
    };
  }

  test.each([true, false])(
    "retains selected model, draft and text attachments as discovery updates (multimodal: %s)",
    async (supportsMultimodality) => {
      const { user, textarea, onSubmit, bus, commands, getRuntime } = setup(
        MISSING,
        caps({ pending: null, discovered: { supportsMultimodality: true } }),
        { attachments: true },
      );
      const send = screen.getByRole("button", { name: "Send message" });
      await waitFor(() => expect(send).toBeEnabled());
      await user.type(textarea, draft);

      act(() => bus.update("catalog.caps", capsSectionChange(caps())));
      expect(send).toBeEnabled();
      expect(onSubmit).not.toHaveBeenCalled();
      expect(commands).not.toHaveBeenCalled();
      expect(getRuntime().thread.model).toBe(MISSING);
      expect(getRuntime().attached_images).toEqual([image]);
      expect(getRuntime().attached_text_files).toEqual([textFile]);
      expect(textarea).toHaveValue(draft);

      act(() =>
        bus.update(
          "catalog.caps",
          capsSectionChange(
            caps({ pending: [], discovered: { supportsMultimodality } }),
          ),
        ),
      );
      await waitFor(() => expect(send).toBeEnabled());
      expect(getRuntime().thread.model).toBe(MISSING);
      expect(getRuntime().attached_images).toEqual(
        supportsMultimodality ? [image] : [],
      );
      expect(getRuntime().attached_text_files).toEqual([textFile]);
      expect(textarea).toHaveValue(draft);
      expect(onSubmit).not.toHaveBeenCalled();
      expect(bus.opens).toHaveLength(1);
      await user.click(send);
      expect(onSubmit).toHaveBeenCalledExactlyOnceWith(
        `\`\`\`txt ${textFile.name}\n${textFile.content}\n\`\`\`\n\n${draft}\n`,
        "after_flow",
      );
    },
  );

  test("keeps queue, priority and Stop usable during discovery", async () => {
    const { commands, onSubmit, textarea, user } = setup(MISSING, caps(), {
      streaming: true,
    });
    await user.type(textarea, draft);
    const queue = screen.getByRole("button", { name: "Queue message" });
    const priority = screen.getByRole("button", { name: "Send immediately" });
    const stop = screen.getByRole("button", { name: "Stop generation" });
    expect(queue).toBeEnabled();
    expect(priority).toBeEnabled();
    expect(onSubmit).not.toHaveBeenCalled();
    expect(stop).toBeEnabled();
    await user.click(stop);
    await waitFor(() =>
      expect(commands).toHaveBeenCalledExactlyOnceWith(
        expect.objectContaining({ type: "abort" }),
      ),
    );
    expect(textarea).toHaveValue(draft);
  });

  test.each([
    {
      label: "ready under the same pending provider",
      selected: READY,
      pending: [PROVIDER],
    },
    {
      label: "absent under a different provider",
      selected: `${PROVIDER}_other/model`,
      pending: [PROVIDER],
    },
    {
      label: "without a discovery marker",
      selected: MISSING,
      pending: undefined,
    },
  ])(
    "preserves existing Send behavior for $label",
    async ({ selected, pending }) => {
      const { user, textarea, getRuntime, onSubmit } = setup(selected, {
        ...caps(),
        metadata: { features: [], pending_model_discovery: pending },
      });
      const send = screen.getByRole("button", { name: "Send message" });
      await waitFor(() => expect(send).toBeEnabled());
      expect(
        screen.queryByText(/Model discovery is incomplete/),
      ).not.toBeInTheDocument();
      expect(getRuntime().thread.model).toBe(selected);
      await user.type(textarea, draft);
      await user.keyboard("{Enter}");
      expect(onSubmit).toHaveBeenCalledExactlyOnceWith(
        `${draft}\n`,
        "after_flow",
      );
    },
  );
});

test("an unavailable ordinary seed is rejected before Send, preserving input until a replacement is selected", async () => {
  const posts: { path: string; body: Record<string, unknown> }[] = [];
  const canonicalId = "1c9935e7-53d2-4ad2-99a1-568ad0180df2";
  catalogEventBus({
    "catalog.caps": capsSectionSnapshot(
      caps({ defaultModel: MISSING, pending: [] }),
    ),
    "catalog.modes": { schema_version: 1, sections: { modes } },
    "catalog.customization": { system_prompts: SYSTEM_PROMPTS },
  });
  server.use(
    goodUser,
    noTools,
    noCommandPreview,
    noCompletions,
    trajectorySave,
    emptyWorktrees,
    http.post("*/v1/chats", async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      posts.push({ path: new URL(request.url).pathname, body });
      if ((body.seed as { model?: string }).model !== READY)
        return HttpResponse.json(
          {
            code: "draft_model_unavailable",
            error: `The chat model '${MISSING}' is unavailable.`,
          },
          { status: 409 },
        );
      return HttpResponse.json({
        status: "created",
        chat_id: canonicalId,
        settings_revision: "revision.1",
        client_request_id: body.client_request_id,
      });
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
  const draft = "Keep this drafted message";
  const textFile = { name: "draft.txt", content: "Trace attachment" };
  const store = setUpStore({
    config: {
      host: "web",
      themeProps: {},
      lspPort: 8187,
      lspUrl: "http://127.0.0.1:8187",
    },
  });
  stores.push(store);
  store.dispatch(startEventBus());
  store.dispatch(newOrdinaryChat({ model: MISSING }));
  const draftId = store.getState().chat.current_thread_id;
  store.dispatch(addThreadTextFile({ id: draftId, file: textFile }));
  saveDraftMessage(draftId, "previous draft");
  const surface = (
    <ChatForm
      onSubmit={(content) =>
        submitChatMessage(store, { chatId: draftId, content })
      }
    />
  );
  const { user, rerender } = render(surface, { store });
  const textarea = screen.getByTestId("chat-form-textarea");
  expect(textarea).toHaveValue("previous draft");
  const send = screen.getByRole("button", { name: "Send message" });
  await waitFor(() => expect(send).toBeEnabled());
  expect(posts).toEqual([]);
  // A different tab clears the old draft before this edit. Submit without
  // giving the typing debounce a chance to persist the replacement first.
  clearDraftMessage(draftId);
  fireEvent.change(textarea, { target: { value: draft } });
  expect(getDraftMessage(draftId)).toBe("");
  fireEvent.click(send);
  await screen.findByText(`The chat model '${MISSING}' is unavailable.`);
  expect(textarea).toHaveValue(draft);
  rerender(<></>);
  rerender(surface);
  expect(screen.getByTestId("chat-form-textarea")).toHaveValue(draft);
  expect(getDraftMessage(draftId)).toBe(draft);
  expect(store.getState().chat.threads[draftId]?.attached_text_files).toEqual([
    textFile,
  ]);
  expect(posts.map((post) => post.path)).toEqual(["/v1/chats"]);
  act(() => {
    store.dispatch(setChatModel({ chatId: draftId, model: READY }));
  });
  expect(posts).toHaveLength(1);
  await user.click(screen.getByRole("button", { name: "Send message" }));
  await waitFor(() => expect(posts).toHaveLength(3));
  expect(posts[1]).toMatchObject({
    path: "/v1/chats",
    body: { seed: { model: READY } },
  });
  expect(posts[2]).toMatchObject({
    path: `/v1/chats/${canonicalId}/commands`,
    body: { type: "user_message" },
  });
  expect(posts[2]?.body.content).toContain(textFile.content);
  expect(posts[2]?.body.content).toContain(draft);
});

test.each([
  "none",
  "text",
  "checkbox",
  "snippet",
  "image",
  "pause",
  "readmitted",
  "retyped after readmission",
  "awaiting readmission",
  "other tab while mounted",
  "other tab then readmission then receipt",
  "other tab then receipt then readmission",
  "different project",
] as const)(
  "accepts the first Send after its transcript event (edited while pending: %s)",
  async (edit) => {
    const snippet = {
      language: "ts",
      code: "let sample = 1;",
      path: "sample.ts",
      basename: "sample.ts",
    };
    const unchanged =
      edit === "none" ||
      edit === "pause" ||
      edit === "readmitted" ||
      edit === "awaiting readmission";
    const remountAfterReceipt =
      edit === "awaiting readmission" ||
      edit === "different project" ||
      edit === "other tab then receipt then readmission";
    const otherTab = edit.startsWith("other tab");
    if (edit === "different project") {
      const previous = getProjectStorageNamespace();
      onTestFinished(() => setProjectStorageNamespace(previous ?? undefined));
      setProjectStorageNamespace("project-a");
    }
    const addsSnippet = edit === "checkbox" || edit === "snippet";
    const host = addsSnippet ? "vscode" : "web";
    const canonicalId = "1c9935e7-53d2-4ad2-99a1-568ad0180df3";
    let acceptSend!: () => void;
    const responseReady = new Promise<void>((resolve) => {
      acceptSend = resolve;
    });
    catalogEventBus({
      "catalog.caps": capsSectionSnapshot(caps({ pending: [] })),
      "catalog.modes": { schema_version: 1, sections: { modes } },
      "catalog.customization": { system_prompts: SYSTEM_PROMPTS },
    });
    let submitted: Record<string, unknown> | undefined;
    server.use(
      goodUser,
      noTools,
      noCommandPreview,
      noCompletions,
      trajectorySave,
      emptyWorktrees,
      http.post("*/v1/chats", async ({ request }) => {
        const body = (await request.json()) as Record<string, unknown>;
        return HttpResponse.json({
          status: "created",
          chat_id: canonicalId,
          settings_revision: "revision.1",
          client_request_id: body.client_request_id,
        });
      }),
      http.post(`*/v1/chats/${canonicalId}/commands`, async ({ request }) => {
        const body = (await request.json()) as Record<string, unknown>;
        if (body.type !== "user_message")
          return new HttpResponse(null, { status: 400 });
        submitted = body;
        await responseReady;
        return HttpResponse.json(
          { status: "queued", client_request_id: body.client_request_id },
          { status: 202 },
        );
      }),
    );
    const store = setUpStore({
      config: {
        host,
        themeProps: {},
        lspPort: 8187,
        lspUrl: "http://127.0.0.1:8187",
      },
    });
    stores.push(store);
    store.dispatch(startEventBus());
    store.dispatch(newOrdinaryChat());
    const draftId = store.getState().chat.current_thread_id;
    store.dispatch(addThreadTextFile({ id: draftId, file: textFile }));
    if (addsSnippet) store.dispatch(setSelectedSnippet(snippet));
    if (edit === "image" || unchanged) {
      store.dispatch(addThreadImage({ id: draftId, image }));
    }
    const surface = (
      <Chat
        host={host}
        tabbed={false}
        backFromChat={vi.fn()}
        unCalledTools={false}
        maybeSendToSidebar={undefined}
      />
    );
    const { user, rerender } = render(surface, { store });
    const textarea = screen.getByTestId("chat-form-textarea");
    const send = screen.getByRole("button", { name: "Send message" });
    await user.type(textarea, draft);
    await waitFor(() => expect(send).toBeEnabled());
    try {
      await user.click(send);
      await waitFor(() =>
        expect(submitted).toMatchObject({ type: "user_message" }),
      );
      expect(store.getState().chat.current_thread_id).toBe(canonicalId);
      const content = submitted?.content;
      const text =
        typeof content === "string"
          ? content
          : (content as { type: string; text?: string }[] | undefined)?.find(
              (part) => part.type === "text",
            )?.text;
      if (text === undefined)
        throw new Error("Expected text in the sent message");
      expect(text).toContain(draft);
      expect(text).toContain(textFile.content);
      if (addsSnippet) expect(text).toContain(snippet.code);
      if (edit === "image" || unchanged)
        expect(content).toEqual(
          expect.arrayContaining([
            expect.objectContaining({ type: "image_url" }),
          ]),
        );
      act(() => {
        store.dispatch(
          applyChatEvent({
            chat_id: canonicalId,
            seq: "1",
            type: "message_added",
            index: 0,
            message: { role: "user", content: text },
          }),
        );
      });
      const message = await screen.findByTestId("chat-virtuoso-item");
      expect(within(message).getByText(draft)).toBeVisible();
      expect(textarea).toHaveValue(draft);
      if (
        edit === "readmitted" ||
        edit === "retyped after readmission" ||
        edit === "other tab then readmission then receipt" ||
        remountAfterReceipt
      ) {
        rerender(<></>);
        expect(getDraftMessage(draftId)).toBe(draft);
        // A second tab persists identical text without editing this composer.
        if (otherTab) saveDraftMessage(draftId, draft);
        if (edit === "different project")
          setProjectStorageNamespace("project-b");
        if (!remountAfterReceipt) {
          rerender(surface);
          const restored = screen.getByTestId("chat-form-textarea");
          expect(restored).not.toBe(textarea);
          expect(restored).toHaveValue(draft);
          if (edit === "retyped after readmission") {
            await user.clear(restored);
            await user.type(restored, draft);
          }
        }
      } else if (otherTab) {
        saveDraftMessage(draftId, draft);
      }
      if (edit === "pause") {
        act(() => {
          store.dispatch(
            applyChatEvent({
              chat_id: canonicalId,
              seq: "2",
              type: "pause_required",
              reasons: [
                {
                  type: "confirmation",
                  tool_name: "update_textdoc",
                  tool_call_id: "edit-1",
                  command: "update_textdoc",
                  rule: "default",
                  integr_config_path: null,
                },
              ],
            }),
          );
        });
        expect(screen.queryByTestId("chat-form-textarea")).toBeNull();
      }
      if (edit === "text") await user.type(textarea, " with new edits");
      if (edit === "checkbox") {
        await user.click(
          screen.getByRole("checkbox", { name: "Selected 1 lines" }),
        );
      }
      if (edit === "snippet") {
        act(() => {
          store.dispatch(
            setSelectedSnippet({ ...snippet, code: "let sample = 2;" }),
          );
        });
      }
      if (edit === "image") {
        act(() => {
          store.dispatch(
            removeThreadImageByIndex({ id: canonicalId, index: 0 }),
          );
        });
      }
    } finally {
      acceptSend();
    }
    await waitFor(() =>
      expect(
        store.getState().chat.threads[canonicalId]?.fresh_send_pending,
      ).toBeUndefined(),
    );
    if (edit === "different project") {
      expect(getDraftMessage(draftId)).toBe(draft);
      setProjectStorageNamespace("project-a");
    }
    if (remountAfterReceipt) rerender(surface);
    if (unchanged) expect(getDraftMessage(draftId)).toBe("");
    if (otherTab) expect(getDraftMessage(draftId)).toBe(draft);
    if (edit === "pause") {
      await waitFor(() =>
        expect(
          store.getState().chat.threads[canonicalId]?.attached_text_files,
        ).toEqual([]),
      );
      expect(screen.queryByTestId("chat-form-textarea")).toBeNull();
      act(() => {
        store.dispatch(
          applyChatEvent({
            chat_id: canonicalId,
            seq: "3",
            type: "pause_cleared",
          }),
        );
      });
    }
    expect(screen.getByTestId("chat-form-textarea")).toHaveValue(
      unchanged ? "" : edit === "text" ? `${draft} with new edits` : draft,
    );
    expect(
      store.getState().chat.threads[canonicalId]?.attached_text_files,
    ).toEqual(unchanged ? [] : [textFile]);
    expect(store.getState().chat.threads[canonicalId]?.attached_images).toEqual(
      [],
    );
    expect(
      within(await screen.findByTestId("chat-virtuoso-item")).getByText(draft),
    ).toBeVisible();
  },
);

test.each(["worker", "daemon"] as const)(
  "explicitly retries the exact dropped first Send without replacing an edited composer (%s)",
  async (kind) => {
    const attempted: string[] = [];
    const creates: string[] = [];
    const canonicalId = "494a715f-a147-4d35-8802-56dbdadf235b";
    catalogEventBus(
      {
        "catalog.caps": capsSectionSnapshot(caps({ pending: [] })),
        "catalog.modes": { schema_version: 1, sections: { modes } },
        "catalog.customization": { system_prompts: SYSTEM_PROMPTS },
      },
      {
        identity: {
          kind,
          instance_id: `${kind}-fixture`,
          project_id: "project-fixture",
        },
      },
    );
    server.use(
      goodUser,
      noTools,
      noCommandPreview,
      noCompletions,
      trajectorySave,
      emptyWorktrees,
      http.post("*/v1/chats", async ({ request }) => {
        creates.push(new URL(request.url).pathname);
        const body = (await request.json()) as Record<string, unknown>;
        return HttpResponse.json({
          status: "created",
          chat_id: canonicalId,
          settings_revision: "revision.1",
          client_request_id: body.client_request_id,
        });
      }),
      http.post(`*/v1/chats/${canonicalId}/commands`, async ({ request }) => {
        const wire = await request.text();
        const body = JSON.parse(wire) as Record<string, unknown>;
        if (body.type !== "user_message")
          return new HttpResponse(null, { status: 400 });
        attempted.push(wire);
        if (attempted.length === 1) return HttpResponse.error();
        return HttpResponse.json(
          { status: "queued", client_request_id: body.client_request_id },
          { status: 202 },
        );
      }),
    );
    const store = setUpStore({
      config: {
        host: "web",
        themeProps: {},
        lspPort: 8187,
        lspUrl: "http://127.0.0.1:8187",
      },
    });
    stores.push(store);
    store.dispatch(startEventBus());
    store.dispatch(newOrdinaryChat());
    const chatId = store.getState().chat.current_thread_id;
    store.dispatch(addThreadTextFile({ id: chatId, file: textFile }));
    const { user } = render(
      <Chat
        host="web"
        tabbed={false}
        backFromChat={vi.fn()}
        unCalledTools={false}
        maybeSendToSidebar={undefined}
      />,
      { store },
    );
    const textarea = screen.getByTestId("chat-form-textarea");
    const send = screen.getByRole("button", { name: "Send message" });
    await user.type(textarea, draft);
    await waitFor(() => {
      expect(store.getState().eventBus.status).toBe("connected");
      expect(store.getState().eventBus.identity?.kind).toBe(kind);
      expect(send).toBeEnabled();
    });
    expect(creates).toEqual([]);
    await user.click(send);
    await screen.findByText(/first Send outcome is unknown/i);
    expect(creates).toEqual(["/v1/chats"]);
    expect(attempted).toHaveLength(1);
    expect(textarea).toHaveValue(draft);
    await user.type(textarea, " with new edits");
    await user.keyboard("{Enter}");
    expect(send).toBeDisabled();
    expect(attempted).toHaveLength(1);
    expect(attempted[0]).toContain(textFile.content);
    expect(attempted[0]).toContain(draft);
    expect(attempted[0]).not.toContain("with new edits");
    await user.click(
      screen.getByRole("button", { name: "Retry original Send" }),
    );
    await waitFor(() => expect(send).toBeEnabled());
    expect(attempted).toEqual([attempted[0], attempted[0]]);
    expect(textarea).toHaveValue(`${draft} with new edits`);
    expect(
      store.getState().chat.threads[canonicalId]?.attached_text_files,
    ).toEqual([textFile]);
    expect(creates).toEqual(["/v1/chats"]);
  },
);

describe("first Send in a new chat", () => {
  afterEach(() => localStorage.clear());

  function setup(selection: string, defaultModel: string, multiple: boolean) {
    catalogEventBus({
      "catalog.caps": capsSectionSnapshot(
        caps({
          defaultModel,
          pending: [],
          discovered: multiple ? { supportsMultimodality: true } : undefined,
        }),
      ),
      "catalog.modes": { schema_version: 1, sections: { modes } },
      "catalog.customization": { system_prompts: SYSTEM_PROMPTS },
    });
    const posts: Record<string, unknown>[] = [];
    const incarnation = "12345678123442348223123456789abc";
    const revision = `${incarnation}.0000000000000000`;
    const sendRevision = `${incarnation}.0000000000000001`;
    const flipRevision = `${incarnation}.0000000000000002`;
    server.use(
      goodUser,
      noTools,
      noCommandPreview,
      noCompletions,
      trajectorySave,
      emptyWorktrees,
      http.post("*/v1/chats/:id/commands", async ({ request }) => {
        const body = (await request.json()) as Record<string, unknown>;
        posts.push(body);
        if (body.type === "open_chat")
          return HttpResponse.json({
            status: "created",
            client_request_id: body.client_request_id,
            settings_revision: revision,
            incarnation,
          });
        if (body.type === "user_message")
          return HttpResponse.json(
            { status: "queued", client_request_id: body.client_request_id },
            { status: 202 },
          );
        if (body.type === "set_params_versioned")
          return HttpResponse.json({
            status: "applied",
            settings: {
              status: "applied",
              mutation_id: (body.mutation as { mutation_id: string })
                .mutation_id,
              result_revision: flipRevision,
              current_revision: flipRevision,
            },
          });
        return HttpResponse.json(
          { status: "unexpected command" },
          { status: 400 },
        );
      }),
    );
    const chat = createDefaultChatState();
    chat.threads[chat.current_thread_id].thread.model = selection;
    const store = setUpStore({
      chat,
      config: {
        host: "web",
        themeProps: {},
        lspPort: 8187,
        lspUrl: "http://127.0.0.1:8187",
      },
    });
    stores.push(store);
    store.dispatch(newChatAction());
    const chatId = store.getState().chat.current_thread_id;
    const view = render(
      <ChatForm
        onSubmit={(content) => {
          void submitChatMessage(store, { chatId, content });
        }}
      />,
      { store },
    );
    act(() => {
      store.dispatch(startEventBus());
    });
    return { ...view, posts, revision, sendRevision, flipRevision, chatId };
  }

  test("shows the lone enabled model without putting it in Send", async () => {
    const { user, posts } = setup("", "", false);
    expect(await screen.findByTitle(READY)).toBeVisible();
    await user.type(screen.getByTestId("chat-form-textarea"), draft);
    await user.click(screen.getByRole("button", { name: "Send message" }));
    await waitFor(() =>
      expect(posts.map((post) => post.type)).toEqual(["user_message"]),
    );
    expect(posts[0]).not.toHaveProperty("settings");
  });

  test.each([false, true])(
    "flips auto-enrichment only when the user has not overridden it (override: %s)",
    async (override) => {
      const { user, store, posts, sendRevision, flipRevision, chatId } = setup(
        "",
        "",
        false,
      );
      const runtime = () => {
        const current = store.getState().chat.threads[chatId];
        if (!current) throw new Error(`Expected thread ${chatId} to exist`);
        return current;
      };
      expect(await screen.findByTitle(READY)).toBeVisible();
      const firstPosts = override
        ? ["open_chat", "set_params_versioned", "user_message"]
        : ["user_message"];
      if (override) {
        await user.click(
          screen.getByRole("button", { name: /Auto-enrichment ON/ }),
        );
        await user.click(
          screen.getByRole("button", { name: /Auto-enrichment OFF/ }),
        );
        expect(runtime().memory_enrichment_user_touched).toBe(true);
      }
      expect(runtime().thread.auto_enrichment_enabled).toBe(true);
      await user.type(screen.getByTestId("chat-form-textarea"), draft);
      await user.click(screen.getByRole("button", { name: "Send message" }));
      await waitFor(() =>
        expect(posts.some((post) => post.type === "user_message")).toBe(true),
      );
      expect(posts.filter((post) => post.type === "user_message")).toHaveLength(
        1,
      );

      act(() => {
        store.dispatch(
          observeChatSettingsHeader({
            chatId,
            revision: sendRevision,
            thread: {
              id: chatId,
              title: "",
              is_title_generated: false,
              context_tokens_cap: null,
              model: READY,
              mode: "agent",
              tool_use: "agent",
              auto_enrichment_enabled: true,
              ...modeDefaults,
            },
          }),
        );
      });
      expect(runtime().settings_revision).toBe(sendRevision);
      const message = {
        role: "user" as const,
        message_id: "canonical-first-user-message",
        client_message_id: posts.find((post) => post.type === "user_message")
          ?.client_message_id as string,
        content: `${draft}\n`,
      };
      act(() => {
        store.dispatch(
          applyChatEvent({
            chat_id: chatId,
            type: "message_added",
            seq: "1",
            index: 0,
            message,
          }),
        );
      });
      expect(runtime().thread.messages).toContainEqual(
        expect.objectContaining(message),
      );
      if (override) {
        expect(runtime().thread.auto_enrichment_enabled).toBe(true);
        expect(
          posts
            .filter((post) => post.type === "set_params_versioned")
            .every(
              (post) =>
                (
                  post.mutation as {
                    patch: { auto_enrichment_enabled: boolean };
                  }
                ).patch.auto_enrichment_enabled,
            ),
        ).toBe(true);
      } else {
        await waitFor(() =>
          expect(runtime().settings_intent?.receipt?.revision).toBe(
            flipRevision,
          ),
        );
        expect(runtime().thread.auto_enrichment_enabled).toBe(false);
        expect(posts.map((post) => post.type)).toEqual([
          ...firstPosts,
          "set_params_versioned",
        ]);
        const flip = posts[1];
        const mutation = flip.mutation as Record<string, unknown>;
        const uuidV4 =
          /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
        expect(flip.client_request_id).toMatch(uuidV4);
        expect(mutation.mutation_id).toMatch(uuidV4);
        expect(flip).toEqual({
          type: "set_params_versioned",
          client_request_id: flip.client_request_id,
          mutation: {
            expected_revision: sendRevision,
            mutation_id: mutation.mutation_id,
            patch: { auto_enrichment_enabled: false },
          },
        });
      }
    },
  );

  test.each([
    { name: "valid default", selected: "", saved: "", expected: MISSING },
    { name: "last-used model", selected: READY, saved: "", expected: READY },
    {
      name: "per-mode model",
      selected: MISSING,
      saved: READY,
      expected: READY,
    },
  ])("preserves the $name", async ({ selected, saved, expected }) => {
    if (saved) saveModeParams("agent", { model: saved });
    setup(selected, MISSING, true);
    expect(await screen.findByTitle(expected)).toBeVisible();
    expect(
      screen.queryByText("Choose a model to send."),
    ).not.toBeInTheDocument();
  });
});

describe("readCapsSnapshot partial discovery allowlist", () => {
  test("retains only bounded, valid instance IDs and no sensitive metadata", () => {
    const snapshot = readCapsSnapshot({
      ...caps(),
      metadata: {
        features: ["knowledge"],
        pending_model_discovery: [
          PROVIDER,
          PROVIDER,
          "local-2",
          { api_key: "private-key" },
          42,
          "",
          "defaults",
          "refact",
          "Uppercase",
          "_unscoped",
          "https://example.invalid/private",
          "provider/password",
          "private account label",
          "/private/path",
          "provider\n",
          "a".repeat(65),
        ],
        endpoint: "https://example.invalid/metadata",
        api_key: "sensitive-metadata",
      },
    });
    expect(snapshot?.metadata).toEqual({
      features: ["knowledge"],
      pending_model_discovery: [PROVIDER, "local-2"],
    });
    expect(snapshot).not.toHaveProperty("endpoint_chat_passthrough");
  });

  test.each([
    { label: "string", pending: PROVIDER },
    { label: "object", pending: { [PROVIDER]: true } },
    { label: "oversized", pending: Array(65).fill(PROVIDER) },
    { label: "null", pending: null },
  ])(
    "ignores a $label discovery marker without losing ready models",
    ({ pending }) => {
      const snapshot = readCapsSnapshot(caps({ pending }));
      expect(snapshot?.metadata).toEqual({ features: [] });
      expect(snapshot?.chat_models[READY]?.id).toBe(READY);
    },
  );
});
