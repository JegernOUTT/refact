import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

const WINDOW =
  "12345678123442348223123456789abc.12345678123442348223123456789abc";

import { STUB_CAPS_RESPONSE } from "../../__fixtures__/caps";
import { catalogEventBus } from "../../__fixtures__/catalogEventBus";
import { SYSTEM_PROMPTS } from "../../__fixtures__/prompts";
import type { AppStore } from "../../app/store";
import { setUpStore } from "../../app/store";
import {
  applyChatEvent,
  newChatAction,
  observeChatSettingsHeader,
  submitChatMessage,
} from "../../features/Chat/Thread/actions";
import { PendingSubmissionList } from "../../features/Chat/PendingSubmission/PendingSubmissionList";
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
  postMessage,
  render,
  screen,
  waitFor,
} from "../../utils/test-utils";
import { setInputValue } from "./actions";
import { ChatForm } from "./ChatForm";
import { saveModeParams } from "../../utils/threadStorage";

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
    "retains selected model, draft and attachments until discovery resolves (multimodal: %s)",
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
      const status = await screen.findByText(/Model discovery is incomplete/);
      expect(status).toHaveTextContent(MISSING);
      expect(send).toBeDisabled();
      await user.click(send);
      await user.click(textarea);
      await user.keyboard("{Enter}");
      if (!textarea.form) throw new Error("Expected a composer form");
      fireEvent.submit(textarea.form);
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
      expect(status).not.toBeInTheDocument();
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

  test("blocks the missing engine default including text auto-send, without setting another model", async () => {
    const { onSubmit, textarea, chatId, getRuntime } = setup(
      "",
      caps({ defaultModel: MISSING }),
    );
    expect(
      await screen.findByText(/Model discovery is incomplete/),
    ).toHaveTextContent(MISSING);
    act(() => {
      postMessage(
        setInputValue({ chatId, value: draft, send_immediately: true }),
      );
    });
    expect(textarea).toHaveValue(draft);
    expect(onSubmit).not.toHaveBeenCalled();
    expect(getRuntime().thread.model).toBe("");
  });

  test("blocks queue and priority buttons but keeps Stop usable", async () => {
    const { commands, onSubmit, textarea, user } = setup(MISSING, caps(), {
      streaming: true,
    });
    await screen.findByText(/Model discovery is incomplete/);
    await user.type(textarea, draft);
    const queue = screen.getByRole("button", { name: "Queue message" });
    const priority = screen.getByRole("button", { name: "Send immediately" });
    const stop = screen.getByRole("button", { name: "Stop generation" });
    expect(queue).toBeDisabled();
    expect(priority).toBeDisabled();
    await user.click(queue);
    await user.click(priority);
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
            admission_window: WINDOW,
          });
        if (body.type === "user_message_versioned") {
          const settings = body.settings as {
            pending_patch: { mutation_id: string };
          };
          return HttpResponse.json(
            {
              status: "queued",
              client_request_id: body.client_request_id,
              settings_revision: sendRevision,
              settings: {
                status: "applied",
                mutation_id: settings.pending_patch.mutation_id,
                result_revision: sendRevision,
                current_revision: sendRevision,
              },
            },
            { status: 202 },
          );
        }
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
    store.dispatch(newChatAction({ mode: "agent" }));
    const chatId = store.getState().chat.current_thread_id;
    const view = render(
      <>
        <PendingSubmissionList chatId={chatId} />
        <ChatForm
          onSubmit={(content) => {
            void submitChatMessage(store, { chatId, content });
          }}
        />
      </>,
      { store },
    );
    act(() => {
      store.dispatch(startEventBus());
    });
    return { ...view, posts, revision, sendRevision, flipRevision, chatId };
  }

  test("shows the lone enabled model and puts it in the first versioned Send", async () => {
    const { user, posts, revision } = setup("", "", false);
    expect(await screen.findByTitle(READY)).toBeVisible();
    await user.type(screen.getByTestId("chat-form-textarea"), draft);
    await user.click(screen.getByRole("button", { name: "Send message" }));
    await waitFor(() =>
      expect(posts.map((post) => post.type)).toEqual([
        "open_chat",
        "user_message_versioned",
      ]),
    );
    expect(posts[1]).toMatchObject({
      settings: {
        pending_patch: { expected_revision: revision, patch: { model: READY } },
      },
    });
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
        expect(runtime().settings_intent?.receipt?.revision).toBe(sendRevision),
      );
      const firstPosts = ["open_chat", "user_message_versioned"];
      expect(posts.map((post) => post.type)).toEqual(firstPosts);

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
        client_message_id: posts[1].client_message_id as string,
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
        expect(posts.map((post) => post.type)).toEqual(firstPosts);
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
        const flip = posts[2];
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

  test("prompts without posting or creating a pending bubble until the user chooses", async () => {
    const { user, posts, store, chatId } = setup("", "", true);
    const prompt = await screen.findByText("Choose a model to send.");
    expect(prompt.closest('[role="status"]')).toBeVisible();
    const textarea =
      screen.getByTestId<HTMLTextAreaElement>("chat-form-textarea");
    await user.type(textarea, draft);
    const send = screen.getByRole("button", { name: "Send message" });
    expect(send).toBeDisabled();
    await user.keyboard("{Enter}");
    if (!textarea.form) throw new Error("Expected a composer form");
    fireEvent.submit(textarea.form);
    await expect(
      submitChatMessage(store, { chatId, content: draft }),
    ).rejects.toThrow("Choose a model");
    expect(posts).toEqual([]);
    expect(
      screen.queryByText(draft, { selector: ":not(textarea)" }),
    ).not.toBeInTheDocument();
    expect(textarea).toHaveValue(draft);
    await user.click(screen.getByTitle("Select model"));
    await user.click(
      await screen.findByRole("option", { name: new RegExp(READY) }),
    );
    expect(prompt).not.toBeInTheDocument();
    await user.click(send);
    await waitFor(() =>
      expect(posts[1]).toMatchObject({
        type: "user_message_versioned",
        settings: { pending_patch: { patch: { model: READY } } },
      }),
    );
  });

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
