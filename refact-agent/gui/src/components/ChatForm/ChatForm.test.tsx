import {
  ImageAttachmentEditorContext,
  type ImageEditRequest,
} from "../ImageAttachmentEditor/context";
import React from "react";
import { beforeEach, describe, expect, onTestFinished, test, vi } from "vitest";
import { http, HttpResponse } from "msw";
import type { act as ReactDOMAct } from "react-dom/test-utils";
import {
  act as testingAct,
  createEvent,
  fireEvent,
  screen,
} from "@testing-library/react";

import { postMessage, waitFor } from "../../utils/test-utils";
import { ideAttachFileToChat } from "../../hooks/useEventBusForApp";
import * as voiceInput from "../../hooks/useVoiceInput";
import { useChatActions } from "../../hooks/useChatActions";
import * as threadActions from "../../features/Chat/Thread/actions";
import { getDraftMessage, saveDraftMessage } from "../../utils/threadStorage";
import { Chat } from "../Chat/Chat";
import { ChatForm, ChatFormProps } from "./ChatForm";
import { STUB_CAPS_RESPONSE } from "../../__fixtures__/caps";
import { composerRenderer } from "./composerBusFixture";
import { QueuePanel } from "../ChatContent/QueuePanel";
import { beginPendingSubmission } from "../../features/Chat/PendingSubmission/state";
import { provideSessionPermissions } from "../../features/Auth/AuthGate/authPermissions";
import { createDefaultChatState } from "../../utils/test-utils";
import {
  addThreadImage,
  applyChatEvent,
  clearThreadPauseReasons,
  newOrdinaryChat,
  removeThreadImageByIndex,
  selectThreadAttachments,
  selectThreadImagesById,
} from "../../features/Chat/Thread";
import type {
  ChatMessage,
  ChatMessages,
  GoalSnapshot,
} from "../../services/refact/types";
import type { QueuedItem } from "../../features/Chat";
import type { ChatEventEnvelope } from "../../services/refact/chatSubscription";
import type { CommandCompletionResponse } from "../../services/refact/commands";
import type { ExtRegistryResponse } from "../../services/refact/extensions";
import { selectCurrentPage } from "../../features/Pages/pagesSlice";
import { busProjectionReceived } from "../../services/refact/eventBus/store";

import {
  server,
  noTools,
  noCommandPreview,
  noCompletions,
  goodUser,
  trajectorySave,
} from "../../utils/mockServer";

const act = testingAct as typeof ReactDOMAct;

const modeDefaults = {
  include_project_info: true,
  auto_approve_editing_tools: false,
  auto_approve_dangerous_commands: false,
};

const render = composerRenderer({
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
});

const noWorktrees = http.get("*/v1/worktrees", () =>
  HttpResponse.json({
    project_hash: "test",
    source_workspace_root: "/tmp/refact-test",
    worktrees: [],
  }),
);

const queuedChatCommand = http.post("*/v1/chats/:id/commands", () =>
  HttpResponse.json({ status: "queued" }),
);

const handlers = [
  goodUser,
  noTools,
  noCommandPreview,
  noCompletions,
  trajectorySave,
  noWorktrees,
  queuedChatCommand,
];

const reviewSlashCompletion = http.post("*/v1/at-command-completion", () =>
  HttpResponse.json({
    completions: ["/review"],
    completion_details: {
      "/review": {
        description: "Review code for issues",
        source: "global_refact",
        kind: "skill",
      },
    },
    replace: [0, 1],
    is_cmd_executable: false,
  }),
);

const engineConfigState = {
  config: { host: "vscode" as const, themeProps: {}, lspPort: 8001 },
};

function chatStateWithThread(
  patch: Partial<
    ReturnType<typeof createDefaultChatState>["threads"][string]["thread"]
  >,
) {
  const chat = createDefaultChatState();
  const threadId = chat.current_thread_id;
  chat.threads[threadId].thread = {
    ...chat.threads[threadId].thread,
    ...patch,
  };
  return chat;
}

function pasteFile(
  textarea: HTMLTextAreaElement,
  file: File,
): ReturnType<typeof fireEvent.paste> {
  const item = {
    kind: "file",
    getAsFile: () => file,
  };
  return fireEvent.paste(textarea, {
    clipboardData: {
      items: [item],
      files: [file],
    },
  });
}

function rebuiltReport(payloadMessages: ChatMessages): ChatMessage {
  return {
    role: "compression_report",
    content: "Context rebuilt",
    message_id: "report-1",
    compression_report: {
      kind: "reconstructed_history",
      schema_version: 1,
      payload: { messages: payloadMessages },
    },
  } as unknown as ChatMessage;
}

const blockedContextMessages: ChatMessages = [
  { role: "user", content: "original", message_id: "orig-1" },
  rebuiltReport([{ role: "user", content: "missing id", message_id: "" }]),
];

const validRebuiltMessages: ChatMessages = [
  { role: "user", content: "original", message_id: "orig-1" },
  rebuiltReport([
    { role: "user", content: "one", message_id: "p-1" },
    { role: "assistant", content: "two", message_id: "p-2" },
  ]),
];

function companionMeta(sourceId: string) {
  return {
    is_buddy_chat: true,
    buddy_chat_kind: "companion",
    workflow_id: null,
    source_chat_id: sourceId,
  };
}

function rebuiltSnapshot(
  chatId: string,
  messages: ChatMessages,
): ChatEventEnvelope {
  return rebuiltSnapshotWithMeta(chatId, messages);
}

function rebuiltSnapshotWithMeta(
  chatId: string,
  messages: ChatMessages,
  buddyMeta?: ReturnType<typeof companionMeta>,
): ChatEventEnvelope {
  return {
    chat_id: chatId,
    seq: "0",
    type: "snapshot",
    thread: {
      id: chatId,
      title: "Rebuilt",
      model: "openai/gpt-4o",
      mode: "AGENT",
      tool_use: "agent",
      boost_reasoning: false,
      context_tokens_cap: null,
      include_project_info: true,
      is_title_generated: false,
      ...(buddyMeta ? { buddy_meta: buddyMeta } : {}),
    },
    runtime: {
      state: "idle",
      paused: false,
      error: null,
      queue_size: 0,
      pause_reasons: [],
      queued_items: [],
    },
    messages,
    background_agents: [],
  };
}

const pausedGoal: GoalSnapshot = {
  owner: { kind: "task", id: "task-1" },
  content: "Finish the plan",
  version: 1,
  active: false,
  status: "paused",
  budget: { cooldown_ms: 0, no_progress_token_threshold: 0 },
  progress: {
    turns_used: 0,
    tokens_used: 0,
    started_at_ms: 0,
    no_progress_turns: 0,
    last_nudge_at_ms: 0,
  },
  attempts: [],
  events: [],
};

server.use(...handlers);

const nextFrame = () =>
  act(async () => {
    await new Promise<void>((resolve) => {
      requestAnimationFrame(() => {
        resolve();
      });
    });
  });

const App: React.FC<Partial<ChatFormProps>> = ({ ...props }) => {
  const defaultProps: ChatFormProps = {
    onSubmit: (_str: string) => undefined,
    ...props,
  };

  return <ChatForm {...defaultProps} />;
};

describe("ChatForm", () => {
  beforeEach(() => {
    server.use(...handlers);
  });

  test("shows the sender only for a verified multi-user session composing a new message", () => {
    const sender = {
      mode: "on",
      caller: {
        kind: "owner",
        account: { id: "owner", username: "Alice", role: "admin" },
      },
    } as const;
    const { rerender } = render(provideSessionPermissions(sender, <App />), {
      preloadedState: {
        config: { host: "web", themeProps: {}, lspPort: 8001 },
      },
    });
    const avatar = screen.getByRole("img", { name: "Sending as Alice" });
    expect(avatar).toHaveAttribute("title", "Sending as Alice");
    expect(avatar).not.toHaveTextContent(/Alice/);
    expect(avatar.nextElementSibling).toBe(
      screen.getByTestId("chat-form-textarea"),
    );
    rerender(
      provideSessionPermissions(
        sender,
        <App
          historyEdit={{
            key: 1,
            value: "Existing message",
            onChange: vi.fn(),
            onSubmit: vi.fn(),
            onCancel: vi.fn(),
            pending: false,
            locked: false,
          }}
        />,
      ),
    );
    expect(screen.queryByTitle(/Sending as/)).not.toBeInTheDocument();
    rerender(
      provideSessionPermissions(
        { mode: "off", caller: { kind: "owner", account: null } },
        <App />,
      ),
    );
    expect(screen.queryByTitle(/Sending as/)).not.toBeInTheDocument();
    rerender(
      provideSessionPermissions(
        { mode: "on", caller: { kind: "unauthenticated" } },
        <App />,
      ),
    );
    expect(screen.queryByTitle(/Sending as/)).not.toBeInTheDocument();
  });

  test("uses named icons to load and cancel archived text without submitting", async () => {
    const edit = {
      key: 1,
      value: "",
      onChange: vi.fn(),
      onSubmit: vi.fn(),
      onCancel: vi.fn(),
      onLoadOriginal: vi.fn(),
      pending: false,
      locked: false,
    };
    const { user, rerender } = render(<App historyEdit={edit} />, {
      preloadedState: engineConfigState,
    });
    const load = screen.getByRole("button", {
      name: "Load original text for editing",
    });
    expect(load).toHaveTextContent(/^$/);
    expect(load.querySelector("svg")).toBeInTheDocument();
    await user.click(load);
    expect(edit.onLoadOriginal).toHaveBeenCalledOnce();
    const onCancelLoad = vi.fn();
    rerender(<App historyEdit={{ ...edit, locked: true, onCancelLoad }} />);
    const cancel = screen.getByRole("button", { name: "Cancel loading" });
    expect(cancel).toHaveTextContent(/^$/);
    expect(cancel.querySelector("svg")).toBeInTheDocument();
    await user.click(cancel);
    expect(onCancelLoad).toHaveBeenCalledOnce();
    expect(edit.onSubmit).not.toHaveBeenCalled();
    expect(edit.onCancel).not.toHaveBeenCalled();
  });

  test("Enter respects the history edit block without discarding the replacement", async () => {
    const edit = {
      key: 1,
      value: "Replacement",
      onChange: vi.fn(),
      onSubmit: vi.fn(),
      onCancel: vi.fn(),
      pending: false,
      locked: false,
      blockReason: "Remove the original message link from this edit.",
    };
    const { user } = render(<App historyEdit={edit} />, {
      preloadedState: engineConfigState,
    });
    const input = screen.getByTestId("chat-form-textarea");
    expect(screen.getByText(edit.blockReason)).toBeVisible();
    expect(screen.getByRole("button", { name: "Submit" })).toBeDisabled();
    await user.click(input);
    await user.keyboard("{Enter}");
    expect(edit.onSubmit).not.toHaveBeenCalled();
    expect(edit.onCancel).not.toHaveBeenCalled();
    expect(input).toHaveValue(edit.value);
  });

  test("only slow sends use the animated input placeholder", () => {
    vi.useFakeTimers();
    onTestFinished(() => {
      vi.useRealTimers();
    });
    const { store } = render(<App embedded />, {
      preloadedState: engineConfigState,
    });
    const chatId = store.getState().chat.current_thread_id;
    const textarea = screen.getByTestId("chat-form-textarea");
    const start = () =>
      beginPendingSubmission(store, chatId, {
        text: "My prompt",
        attachmentCount: 0,
      });

    let quick!: ReturnType<typeof start>;
    act(() => {
      quick = start();
      quick.sending();
    });
    expect(screen.queryByText("Sending message…")).not.toBeInTheDocument();
    act(() => {
      quick.accepted();
      quick.release();
    });
    act(() => {
      vi.advanceTimersByTime(300);
    });
    expect(textarea).toHaveAttribute("placeholder", "Type @ or / for commands");
    expect(screen.queryByText("Sending message…")).not.toBeInTheDocument();
    let pending!: ReturnType<typeof start>;
    act(() => {
      pending = start();
    });
    act(() => {
      vi.advanceTimersByTime(299);
    });
    expect(screen.queryByText("Preparing message…")).not.toBeInTheDocument();
    act(() => {
      vi.advanceTimersByTime(1);
    });
    expect(textarea).toHaveAttribute("placeholder", "Preparing message…");
    expect(
      screen.getByText("Preparing message…", {
        selector: '[aria-hidden="true"]',
      }),
    ).toHaveClass("rf-text-shimmer");
    expect(screen.getByRole("status")).toHaveTextContent("Preparing message…");
    act(() => pending.sending());
    expect(
      screen.getByText("Sending message…", {
        selector: '[aria-hidden="true"]',
      }),
    ).toHaveClass("rf-text-shimmer");
    expect(screen.getByRole("status")).toHaveTextContent("Sending message…");
    expect(screen.queryByText("My prompt")).not.toBeInTheDocument();
    fireEvent.change(textarea, { target: { value: "Next draft" } });
    act(() => {
      pending.fail("Connection interrupted", true);
      pending.release();
    });
    expect(textarea).toHaveValue("Next draft");
    expect(screen.getByText(/Delivery not confirmed/)).toBeVisible();
    expect(
      screen.getByRole("button", { name: "Copy message text" }),
    ).toBeVisible();
    expect(screen.queryByText("Sending message…")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Dismiss" }));
    expect(
      screen.queryByText(/Delivery not confirmed/),
    ).not.toBeInTheDocument();
  });

  test.each([
    ["cancelled", "The request was cancelled."],
    ["blocked", "The request was blocked."],
  ] as const)(
    "puts a %s outcome in the input and keeps it visible while drafting",
    (stage, label) => {
      const { store } = render(<App embedded />, {
        preloadedState: engineConfigState,
      });
      const chatId = store.getState().chat.current_thread_id;
      const textarea = screen.getByTestId("chat-form-textarea");
      const update = (next: "failed" | typeof stage, seq: string) =>
        act(() => {
          store.dispatch(
            applyChatEvent({
              type: "turn_progress_updated",
              chat_id: chatId,
              seq,
              turn_progress: { version: 1, turn_id: 1, stage: next },
            }),
          );
        });
      update(stage, "1");
      expect(textarea).toHaveAttribute("placeholder", label);
      const status = screen.getByText(label);
      expect(status).toHaveAttribute("role", "status");
      expect(status).not.toHaveClass("rf-text-shimmer");
      const placeholderClass = status.className;
      fireEvent.change(textarea, { target: { value: "Next draft" } });
      expect(textarea).toHaveValue("Next draft");
      expect(status.className).not.toBe(placeholderClass);
      expect(status).toBeVisible();
      update("failed", "2");
      expect(screen.queryByText(label)).not.toBeInTheDocument();
    },
  );

  test.each(["cancelled", "blocked"] as const)(
    "does not announce the previous %s outcome again after the next send is accepted",
    (stage) => {
      let submission: ReturnType<typeof beginPendingSubmission> | undefined;
      const onSubmit = vi.fn((text: string) => {
        submission = beginPendingSubmission(store, chatId, {
          text,
          attachmentCount: 0,
        });
        submission.sending();
      });
      const { store } = render(<App embedded onSubmit={onSubmit} />, {
        preloadedState: engineConfigState,
      });
      const chatId = store.getState().chat.current_thread_id;
      const outcome =
        stage === "cancelled"
          ? "The request was cancelled."
          : "The request was blocked.";
      const showTurn = (id: number, seq: string) => {
        act(() => {
          store.dispatch(
            applyChatEvent({
              type: "turn_progress_updated",
              chat_id: chatId,
              seq,
              turn_progress: { version: 1, turn_id: id, stage },
            }),
          );
        });
      };
      showTurn(1, "1");
      expect(screen.getByTestId("chat-form-textarea")).toHaveAttribute(
        "placeholder",
        outcome,
      );
      fireEvent.change(screen.getByTestId("chat-form-textarea"), {
        target: { value: "New message" },
      });
      fireEvent.click(screen.getByRole("button", { name: "Send message" }));
      expect(onSubmit).toHaveBeenCalledTimes(1);
      expect(screen.queryByText(outcome)).not.toBeInTheDocument();
      act(() => {
        submission?.accepted();
        submission?.release();
      });
      expect(screen.getByTestId("chat-form-textarea")).toHaveAttribute(
        "placeholder",
        "Type @ or / for commands",
      );
      expect(screen.queryByText(outcome)).not.toBeInTheDocument();
      showTurn(2, "2");
      expect(screen.getByRole("status")).toHaveTextContent(outcome);
      expect(screen.getByTestId("chat-form-textarea")).toHaveAttribute(
        "placeholder",
        outcome,
      );
    },
  );

  test.each(["tab", "overflow", "outside-overflow", "new-chat"])(
    "mount autofocus respects workspace navigation ownership: %s",
    async (source) => {
      const workspaceFocused = source === "tab" || source === "overflow";
      const toolbar = document.createElement("div");
      if (source !== "outside-overflow")
        toolbar.setAttribute("aria-label", "Workspace toolbar");
      const tab = document.createElement("button");
      if (source === "tab") tab.setAttribute("role", "tab");
      else tab.setAttribute("data-pane-tab-overflow", "true");
      toolbar.append(tab);
      document.body.append(toolbar);
      if (source !== "new-chat") tab.focus();
      const focus = vi.spyOn(HTMLElement.prototype, "focus");
      try {
        const app = render(<App />, { preloadedState: engineConfigState });
        const textarea = screen.getByTestId("chat-form-textarea");
        const initialComposerFocus = focus.mock.contexts.some(
          (element) => element === textarea,
        );
        expect(initialComposerFocus).toBe(!workspaceFocused);
        if (workspaceFocused) expect(tab).toHaveFocus();
        await app.user.click(textarea);
        expect(textarea).toHaveFocus();
        app.unmount();
      } finally {
        focus.mockRestore();
        toolbar.remove();
      }
    },
  );

  test("companion composers reject the voice shortcut while regular composers retain it", async () => {
    const toggleRecording = vi
      .fn<() => Promise<string | null>>()
      .mockResolvedValue(null);
    const idleVoice: ReturnType<typeof voiceInput.useVoiceInput> = {
      isRecording: false,
      isFinishing: false,
      isVoiceActive: false,
      isDownloading: false,
      downloadProgress: 0,
      error: null,
      voiceEnabled: true,
      modelLoaded: true,
      liveTranscript: "",
      toggleRecording,
      cancelRecording: vi.fn(),
    };
    const voice = vi
      .spyOn(voiceInput, "useVoiceInput")
      .mockReturnValue(idleVoice);
    const app = render(<App />, {
      preloadedState: {
        chat: chatStateWithThread({ model: "openai/gpt-4o" }),
        ...engineConfigState,
      },
    });
    const id = app.store.getState().chat.current_thread_id;
    const lock = () => {
      act(() => {
        app.store.dispatch(
          applyChatEvent(
            rebuiltSnapshotWithMeta(id, [], companionMeta("source-a")),
          ),
        );
      });
    };
    try {
      await waitFor(() =>
        expect(screen.getByLabelText("Send message")).toBeEnabled(),
      );
      const textarea = screen.getByTestId("chat-form-textarea");
      textarea.focus();
      fireEvent.keyDown(textarea, {
        code: "Space",
        ctrlKey: true,
        shiftKey: true,
      });
      expect(toggleRecording).toHaveBeenCalledTimes(1);
      lock();
      textarea.focus();
      expect(screen.getByLabelText("Voice input")).toBeDisabled();
      fireEvent.keyDown(textarea, {
        code: "Space",
        ctrlKey: true,
        shiftKey: true,
      });
      expect(toggleRecording).toHaveBeenCalledTimes(1);
      voice.mockReturnValue({
        ...idleVoice,
        isRecording: true,
        isVoiceActive: true,
      });
      app.rerender(<App />);
      await waitFor(() =>
        expect(screen.getByLabelText("Voice input")).toBeEnabled(),
      );
      expect(
        screen
          .getByLabelText("Voice input")
          .closest('[data-composer-control="mic"]'),
      ).toHaveAttribute("data-hidden", "false");
      fireEvent.keyDown(textarea, {
        code: "Space",
        ctrlKey: true,
        shiftKey: true,
      });
      expect(toggleRecording).toHaveBeenCalledTimes(2);
    } finally {
      app.unmount();
      voice.mockRestore();
    }
  });

  test("retains the Model control outside Buddy without a workflow picker", async () => {
    const width = vi
      .spyOn(HTMLElement.prototype, "clientWidth", "get")
      .mockImplementation(() => 4000);
    const rect = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(() => new DOMRect(0, 0, 40, 28));
    const hidden = (
      container: HTMLElement,
      id: "model" | "mode",
    ): string | undefined =>
      container.querySelector<HTMLElement>(`[data-composer-control="${id}"]`)
        ?.dataset.hidden;
    try {
      const regular = render(<App />, {
        preloadedState: {
          chat: chatStateWithThread({ model: "openai/gpt-4o" }),
          ...engineConfigState,
        },
      });
      await waitFor(() =>
        expect(hidden(regular.container, "model")).toBe("false"),
      );
      expect(hidden(regular.container, "mode")).toBeUndefined();
      regular.unmount();

      const buddy = render(<App />, {
        preloadedState: {
          chat: chatStateWithThread({
            model: "openai/gpt-4o",
            buddy_meta: companionMeta("source-a"),
          }),
          ...engineConfigState,
        },
      });
      await waitFor(() =>
        expect(hidden(buddy.container, "model")).toBe("true"),
      );
      expect(hidden(buddy.container, "mode")).toBeUndefined();
    } finally {
      width.mockRestore();
      rect.mockRestore();
    }
  });

  test("Buddy chats hide permission controls in the expanded composer", async () => {
    const width = vi
      .spyOn(HTMLElement.prototype, "clientWidth", "get")
      .mockImplementation(() => 4000);
    const rect = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(() => new DOMRect(0, 0, 40, 28));
    const editApproval = (container: HTMLElement) =>
      container.querySelector<HTMLElement>(
        '[data-composer-control="editApproval"]',
      )?.dataset.hidden;
    try {
      const regular = render(<App />, {
        preloadedState: {
          chat: chatStateWithThread({ model: "openai/gpt-4o" }),
          ...engineConfigState,
        },
      });
      await regular.user.click(
        await regular.findByTestId("chat-form-textarea"),
      );
      await waitFor(() =>
        expect(editApproval(regular.container)).toBe("false"),
      );
      regular.unmount();

      const buddy = render(<App />, {
        preloadedState: {
          chat: chatStateWithThread({
            model: "openai/gpt-4o",
            buddy_meta: companionMeta("source-a"),
          }),
          ...engineConfigState,
        },
      });
      await buddy.user.click(await buddy.findByTestId("chat-form-textarea"));
      await waitFor(() => expect(editApproval(buddy.container)).toBe("true"));
    } finally {
      width.mockRestore();
      rect.mockRestore();
    }
  });

  test("companion chats block file paste and hide attachment controls", async () => {
    const { user, ...app } = render(<App />, {
      preloadedState: {
        chat: chatStateWithThread({
          model: "openai/gpt-4o",
          buddy_meta: companionMeta("source-a"),
        }),
        ...engineConfigState,
      },
    });
    const textarea =
      screen.getByTestId<HTMLTextAreaElement>("chat-form-textarea");
    await user.click(textarea);
    expect(
      app.container
        .querySelector('[data-composer-control="image"]')
        ?.getAttribute("data-hidden"),
    ).not.toBe("false");
    expect(
      pasteFile(
        textarea,
        new File(["image"], "diagram.png", { type: "image/png" }),
      ),
    ).toBe(false);
    expect(
      pasteFile(textarea, new File(["notes"], "notes.md", { type: "text/md" })),
    ).toBe(false);
    const thread =
      app.store.getState().chat.threads[
        app.store.getState().chat.current_thread_id
      ];
    expect(thread?.attached_images).toHaveLength(0);
    expect(thread?.attached_text_files).toHaveLength(0);
  });

  test.each([
    "unchanged",
    "typing",
    "retyped",
    "mixed paste",
    "IDE reference",
    "switched chat",
  ])(
    "clears only the submitted draft after a pasted image is accepted (%s)",
    async (scenario) => {
      let accept!: (accepted: boolean) => void;
      const receipt = new Promise<boolean>((resolve) => {
        accept = resolve;
      });
      const send = vi
        .spyOn(threadActions, "submitChatMessage")
        .mockReturnValue(receipt);
      onTestFinished(() => {
        send.mockRestore();
      });
      function Composer() {
        const { submit } = useChatActions(undefined, {
          composerOwnsDraftImages: true,
        });
        return (
          <ChatForm
            onSubmit={(value, policy, files, choice) =>
              submit(value, policy === "immediate", files, choice)
            }
          />
        );
      }
      const chat = chatStateWithThread({ model: "openai/gpt-4o" });
      const id = chat.current_thread_id;
      saveDraftMessage(id, "first");
      const { user, store } = render(<Composer />, {
        preloadedState: {
          chat,
          config: { host: "web", themeProps: {}, lspPort: 8001 },
        },
      });
      const input =
        screen.getByTestId<HTMLTextAreaElement>("chat-form-textarea");
      pasteFile(input, new File(["test"], "image.png", { type: "image/png" }));
      await user.type(input, "{Enter}");
      expect(send).toHaveBeenCalledTimes(1);
      expect(send.mock.calls[0][1]).toMatchObject({
        content: "first",
        draftAttachments: [{ name: "image.png" }],
      });
      expect(input).toHaveValue("first");
      if (scenario === "typing") await user.type(input, " draft");
      if (scenario === "IDE reference") {
        postMessage(ideAttachFileToChat("/later.txt"));
        expect(await screen.findByText("later.txt")).toBeVisible();
      }
      if (scenario === "mixed paste") {
        input.select();
        const file = new File(["next"], "next.png", { type: "image/png" });
        fireEvent.paste(input, {
          clipboardData: {
            items: [
              { kind: "file", getAsFile: () => file },
              { kind: "string", type: "text/plain" },
            ],
            files: [file],
            getData: () => "first",
          },
        });
        expect(input).toHaveValue("first");
      }
      if (scenario === "retyped") {
        await user.clear(input);
        await user.type(input, "first");
      }
      if (scenario === "switched chat") {
        const otherId = createDefaultChatState().current_thread_id;
        saveDraftMessage(otherId, "first");
        act(() => {
          store.dispatch(threadActions.createChatWithId({ id: otherId }));
        });
        expect(store.getState().chat.current_thread_id).toBe(otherId);
      }
      await act(async () => {
        accept(true);
        await receipt;
      });
      expect(store.getState().chat.threads[id]?.attached_files).toHaveLength(
        scenario === "mixed paste" ? 1 : 0,
      );
      const textarea = screen.getByTestId("chat-form-textarea");
      if (scenario === "IDE reference")
        expect(screen.getByText("later.txt")).toBeVisible();
      if (scenario === "unchanged") {
        expect(textarea).toHaveValue("");
        expect(getDraftMessage(id)).toBe("");
      } else {
        expect(textarea).toHaveValue(
          scenario === "typing" ? "first draft" : "first",
        );
      }
    },
  );

  test.each(["unchanged", "new text", "remount", "rejected"] as const)(
    "settles a staged file and a browser screenshot after a late receipt: %s",
    async (scenario) => {
      const chat = chatStateWithThread({ model: "openai/gpt-4o" });
      const id = chat.current_thread_id;
      const image = {
        name: "a.png",
        type: "image/png",
        content: "data:image/png;base64,YQ==",
      };
      const next = {
        ...image,
        name: "b.png",
        content: "data:image/png;base64,Yg==",
      };
      chat.threads[id].attached_images = [image];
      const file = {
        name: "notes.txt",
        mime: "text/plain",
        bytes: 5,
        path: `attachment-${"a".repeat(64)}.txt`,
      };
      let release!: () => void;
      const receipt = new Promise<void>((resolve) => {
        release = resolve;
      });
      const commands: Record<string, unknown>[] = [];
      server.use(
        http.post(`*/v1/chats/${id}/attachments`, () =>
          HttpResponse.json(file),
        ),
        http.post(`*/v1/chats/${id}/commands`, async ({ request }) => {
          const command = (await request.json()) as Record<string, unknown>;
          commands.push(command);
          await receipt;
          if (scenario === "rejected")
            return new HttpResponse(null, { status: 400 });
          return HttpResponse.json(
            { status: "queued", client_request_id: command.client_request_id },
            { status: 202 },
          );
        }),
      );
      const surface = (key: string) => (
        <Chat
          key={key}
          host="vscode"
          tabbed={false}
          backFromChat={vi.fn()}
          unCalledTools={false}
          maybeSendToSidebar={undefined}
        />
      );
      const { user, store, rerender } = render(surface("original"), {
        preloadedState: { chat, ...engineConfigState },
      });
      const input = () =>
        screen.getByTestId<HTMLTextAreaElement>("chat-form-textarea");
      const images = () => selectThreadImagesById(store.getState(), id);
      const files = () => selectThreadAttachments(store.getState(), id);
      try {
        pasteFile(input(), new File(["notes"], file.name, { type: file.mime }));
        await screen.findByRole("region", { name: "Attachment: notes.txt" });
        await user.type(input(), "first{Enter}");
        await waitFor(() => expect(commands).toHaveLength(1));
        expect(commands[0]).toMatchObject({
          type: "user_message",
          content: [
            { type: "text", text: "first" },
            { type: "image_url", image_url: { url: image.content } },
          ],
          attachments: [{ type: "attachment", ...file }],
        });
        expect(input()).toHaveValue("first");
        expect(images()).toEqual([image]);
        expect(files()).toHaveLength(1);
        if (scenario === "remount") {
          const original = input();
          rerender(surface("replacement"));
          expect(input()).not.toBe(original);
          act(() => {
            store.dispatch(removeThreadImageByIndex({ id, index: 0 }));
            store.dispatch(addThreadImage({ id, image: next }));
          });
          expect(images()).toEqual([next]);
        }
        if (scenario === "new text" || scenario === "remount")
          fireEvent.change(input(), { target: { value: "new draft" } });
      } finally {
        release();
      }
      if (scenario === "rejected") {
        await screen.findByText("Message not sent");
        expect(files()).toMatchObject([{ name: file.name }]);
        expect(images()).toEqual([image]);
        expect(input()).toHaveValue("first");
      } else {
        await waitFor(() => expect(files()).toHaveLength(0));
        expect(images()).toEqual(scenario === "remount" ? [next] : []);
        expect(input()).toHaveValue(
          scenario === "unchanged" ? "" : "new draft",
        );
      }
      expect(commands).toHaveLength(1);
    },
  );

  test("a failed submission keeps the file and typed draft", async () => {
    const onSubmit = vi.fn().mockResolvedValue(false);
    const { user, store } = render(<App onSubmit={onSubmit} />, {
      preloadedState: {
        chat: chatStateWithThread({ model: "openai/gpt-4o" }),
        ...engineConfigState,
      },
    });
    const id = store.getState().chat.current_thread_id;
    const textarea =
      screen.getByTestId<HTMLTextAreaElement>("chat-form-textarea");
    pasteFile(
      textarea,
      new File(["attachment"], "notes.md", { type: "text/markdown" }),
    );
    await waitFor(() =>
      expect(store.getState().chat.threads[id]?.attached_files).toHaveLength(1),
    );
    await user.type(textarea, "first{Enter}");
    expect(onSubmit).toHaveBeenCalledTimes(1);
    await waitFor(() =>
      expect(store.getState().chat.threads[id]?.attached_files).toHaveLength(1),
    );
    expect(screen.getByTestId("chat-form-textarea")).toHaveValue("first");
  });

  test("when I push enter it should call onSubmit", async () => {
    const fakeOnSubmit = vi.fn();

    const { user, ...app } = render(<App onSubmit={fakeOnSubmit} />, {
      preloadedState: engineConfigState,
    });

    const textarea: HTMLTextAreaElement | null =
      app.container.querySelector("textarea");
    expect(textarea).not.toBeNull();
    if (textarea) {
      await user.type(textarea, "hello");
      await user.type(textarea, "{Enter}");
    }

    expect(fakeOnSubmit).toHaveBeenCalled();
  });

  test("Send clears undo history without recreating the combobox", async () => {
    const onSubmit = vi.fn();
    const { user } = render(<App onSubmit={onSubmit} />, {
      preloadedState: engineConfigState,
    });

    const input = screen.getByTestId("chat-form-textarea");
    expect(input.id).not.toBe("");
    await user.type(input, "first{Enter}");
    expect(onSubmit).toHaveBeenLastCalledWith("first\n", "after_flow");
    const nextDraft = screen.getByTestId("chat-form-textarea");
    expect(nextDraft.id).toBe(input.id);
    await user.click(nextDraft);
    await user.keyboard("{Control>}z{/Control}");
    expect(nextDraft).toHaveValue("");
    await user.type(nextDraft, "second{Enter}");
    expect(onSubmit.mock.calls).toEqual([
      ["first\n", "after_flow"],
      ["second\n", "after_flow"],
    ]);
  });

  test("when I hold shift and push enter it should not call onSubmit", async () => {
    const fakeOnSubmit = vi.fn();

    const { user, ...app } = render(<App onSubmit={fakeOnSubmit} />, {
      preloadedState: engineConfigState,
    });
    const textarea = app.container.querySelector("textarea");
    expect(textarea).not.toBeNull();
    if (textarea) {
      await user.type(textarea, "hello");
      await user.type(textarea, "{Shift>}{enter}{/Shift}");
    }
    expect(fakeOnSubmit).not.toHaveBeenCalled();
  });

  test("long typed text stays separate from the selected snippet and file reference", async () => {
    const onSubmit = vi.fn();
    const { user } = render(<App onSubmit={onSubmit} />, {
      preloadedState: {
        selected_snippet: {
          language: "python",
          code: "print(1)",
          path: "foo.py",
          basename: "foo.py",
        },
        active_file: {
          name: "foo.py",
          cursor: 2,
          path: "foo.py",
          line1: 1,
          line2: 3,
          can_paste: true,
        },
        config: { host: "vscode", themeProps: {}, lspPort: 8001 },
      },
    });
    const textarea = screen.getByTestId("chat-form-textarea");
    const text = `  ${"x".repeat(65000)}  `;
    await user.click(textarea);
    fireEvent.change(textarea, { target: { value: text } });
    await user.keyboard("{Enter}");
    expect(onSubmit).toHaveBeenCalledWith(
      text,
      "after_flow",
      [
        expect.objectContaining({
          name: "composer-context.md",
          mime: "text/markdown",
          as_context: true,
        }),
      ],
      undefined,
    );
  });

  test("checkbox snippet", async () => {
    const fakeOnSubmit = vi.fn();
    const snippet = {
      language: "python",
      code: "print(1)",
      path: "/Users/refact/projects/print1.py",
      basename: "print1.py",
    };
    const { user, ...app } = render(<App onSubmit={fakeOnSubmit} />, {
      preloadedState: {
        selected_snippet: snippet,
        active_file: {
          name: "foo.txt",
          cursor: 2,
          path: "foo.txt",
          line1: 1,
          line2: 3,
          can_paste: true,
        },
        config: { host: "vscode", themeProps: {}, lspPort: 8001 },
      },
    });

    await user.click(screen.getByTestId("chat-form-textarea"));
    const label = screen.queryByText(/Selected \d* lines/);
    expect(label).not.toBeNull();
    // eslint-disable-next-line @typescript-eslint/no-non-null-assertion
    const textarea = app.container.querySelector("textarea")!;
    await user.type(textarea, "foo");
    await user.keyboard("{Enter}");
    const markdown = "```python\nprint(1)\n```\n";
    const expected = `${markdown}\n@file foo.txt:3\nfoo\n`;
    expect(fakeOnSubmit).toHaveBeenCalledWith(expected, "after_flow");
  });

  test("expands a legacy chat without a Code Mode toggle and retains Skills and Send", async () => {
    const onSubmit = vi.fn();
    const { store, user } = render(<App onSubmit={onSubmit} />, {
      preloadedState: {
        chat: chatStateWithThread({ code_mode_enabled: false }),
        ...engineConfigState,
      },
    });
    const { byKey } = store.getState().eventBus;
    const skillProjection = Object.entries(byKey).find(
      ([, projection]) => projection?.frame?.topic === "chat.skills",
    );
    if (!skillProjection?.[1]?.frame) throw new Error("Missing Skills fixture");
    const [id, { frame }] = skillProjection;
    act(() => {
      store.dispatch(
        busProjectionReceived({
          id,
          projection: {
            ready: true,
            frame: {
              ...frame,
              type: "snapshot",
              payload: {
                skills_available: 0,
                skills_enabled: false,
                skills_included: ["temporary:old-review"],
                active_skill: "temporary:old-review",
                active_skills: [
                  {
                    id: "temporary:old-review",
                    revision: "r1",
                    origin: "slash",
                  },
                ],
                automatic_context_off: true,
              },
            },
          },
        }),
      );
    });

    const textarea = screen.getByTestId("chat-form-textarea");
    const skills = await screen.findByTestId("composer-skills-control");
    expect(skills.closest('[data-composer-control="skills"]')).toHaveAttribute(
      "data-hidden",
      "true",
    );
    expect(skills).toHaveAccessibleName("Skills");
    await user.type(textarea, "Hello");
    expect(skills).toBeVisible();
    expect(
      screen.queryByRole("button", { name: /code mode/i }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText(
        /add skills to this chat|automatic (skill )?context:? off|old-review/i,
      ),
    ).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Send message" }));
    expect(onSubmit).toHaveBeenCalledOnce();
    expect(onSubmit).toHaveBeenCalledWith("Hello\n", "after_flow");
  });

  test("discovers project Skills in a new draft without activation or sending", async () => {
    const registry: ExtRegistryResponse = {
      skills: [
        {
          name: "review",
          description: "Review code for issues",
          source: "project_agents",
          source_label: "Project .agents",
          scope: "local",
          kind: "compatibility",
          user_invocable: true,
          model_invocable: false,
          read_only: true,
          file_path: "/worktree/.agents/skills/review/SKILL.md",
        },
      ],
      slash_commands: [],
      hooks: [],
      has_project_root: true,
    };
    const completion: CommandCompletionResponse = {
      completions: ["/optimize", "/review"],
      completion_details: {
        "/review": {
          description: registry.skills[0].description,
          argument_hint: "[path]",
          source: "project_agents",
          kind: "skill",
        },
      },
      replace: [0, 1],
      is_cmd_executable: false,
    };
    server.use(
      http.get("*/v1/ext/registry", () => HttpResponse.json(registry)),
      http.post("*/v1/at-command-completion", () =>
        HttpResponse.json(completion),
      ),
    );
    const onSubmit = vi.fn();
    const { store, user } = render(<App onSubmit={onSubmit} />, {
      preloadedState: engineConfigState,
    });
    act(() => {
      store.dispatch(newOrdinaryChat());
    });

    const textarea = screen.getByTestId("chat-form-textarea");
    await user.type(textarea, "/");
    expect(await screen.findByText("/review")).toBeVisible();
    await user.keyboard("{ArrowDown}");
    expect(textarea).toHaveValue("/");
    expect(onSubmit).not.toHaveBeenCalled();
    await user.keyboard("{Enter}");
    expect(textarea).toHaveValue("/review [path]");
    expect(onSubmit).not.toHaveBeenCalled();

    const skills = await screen.findByRole("button", { name: "Skills" });
    await user.click(skills);
    expect(await screen.findByText("1 skill in registry")).toBeVisible();
    expect(skills).toHaveAccessibleName("Skills");
    expect(textarea).toHaveValue("/review [path]");
    expect(onSubmit).not.toHaveBeenCalled();
    expect(
      screen.queryByText(/add skills to this chat|no active skill/i),
    ).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Manage Skills" }));
    expect(selectCurrentPage(store.getState())).toEqual({
      name: "extensions",
      tab: "skills",
    });
  });

  test("submits a directly typed Skill without opening a discovery control", async () => {
    const onSubmit = vi.fn();
    const { user } = render(<App onSubmit={onSubmit} />, {
      preloadedState: engineConfigState,
    });
    await user.type(screen.getByTestId("chat-form-textarea"), "/review src");
    await user.click(screen.getByRole("button", { name: "Send message" }));
    expect(onSubmit).toHaveBeenCalledOnce();
    expect(onSubmit).toHaveBeenCalledWith("/review src\n", "after_flow");
  });

  test("accepting a slash command pastes it without submitting, then Enter sends it", async () => {
    const fakeOnSubmit = vi.fn();
    server.use(reviewSlashCompletion);

    const { user, ...app } = render(<App onSubmit={fakeOnSubmit} />, {
      preloadedState: engineConfigState,
    });
    const textarea = app.container.querySelector("textarea");
    expect(textarea).not.toBeNull();
    if (!textarea) return;

    await user.type(textarea, "/");
    await waitFor(() => expect(app.queryByText("/review")).not.toBeNull());
    await user.keyboard("{Enter}");

    await waitFor(() => {
      expect(textarea.value).toEqual("/review ");
    });
    expect(fakeOnSubmit).not.toHaveBeenCalled();

    await user.keyboard("{Enter}");
    await waitFor(() => {
      expect(fakeOnSubmit).toHaveBeenCalledWith("/review\n", "after_flow");
    });
  });

  test("a dismissed slash completion reappears in the next draft after Send", async () => {
    const onSubmit = vi.fn();
    server.use(reviewSlashCompletion);
    const { user } = render(<App onSubmit={onSubmit} />, {
      preloadedState: engineConfigState,
    });

    await user.type(screen.getByRole("combobox"), "/");
    expect(await screen.findByText("/review")).toBeVisible();
    await user.keyboard("{Escape}");
    expect(screen.queryByText("/review")).not.toBeInTheDocument();
    await user.keyboard("{Enter}");
    expect(onSubmit).toHaveBeenCalledExactlyOnceWith("/\n", "after_flow");

    await user.type(screen.getByRole("combobox"), "/");
    expect(await screen.findByText("/review")).toBeVisible();
  });

  test("a paste after Send is not treated as a duplicate from the previous draft", async () => {
    const onSubmit = vi.fn();
    const { user } = render(<App onSubmit={onSubmit} />, {
      preloadedState: engineConfigState,
    });
    const pasteText = (value: string, timeStamp: number) => {
      const input = screen.getByRole("combobox");
      const event = createEvent.input(input, {
        inputType: "insertFromPaste",
        target: { value },
      });
      Object.defineProperty(event, "timeStamp", { value: timeStamp });
      fireEvent(input, event);
      return input;
    };

    const input = pasteText("first", 1000);
    await user.click(input);
    await user.keyboard("{Enter}");
    expect(onSubmit).toHaveBeenCalledExactlyOnceWith("first\n", "after_flow");

    await user.click(screen.getByRole("combobox"));
    const nextDraft = pasteText("second", 1050);
    expect(nextDraft).toHaveValue("second");
    await user.keyboard("{Enter}");
    expect(onSubmit.mock.calls).toEqual([
      ["first\n", "after_flow"],
      ["second\n", "after_flow"],
    ]);
  });

  test("strips unfilled argument placeholders before sending", async () => {
    const fakeOnSubmit = vi.fn();
    server.use(
      http.post("*/v1/at-command-completion", () => {
        return HttpResponse.json({
          completions: ["/optimize"],
          completion_details: {
            "/optimize": {
              description: "Optimize code for performance",
              argument_hint: "[file-path]",
              source: "project_refact",
              kind: "cmd",
            },
          },
          replace: [0, 1],
          is_cmd_executable: false,
        });
      }),
    );

    const { user, ...app } = render(<App onSubmit={fakeOnSubmit} />, {
      preloadedState: engineConfigState,
    });
    const textarea = app.container.querySelector("textarea");
    expect(textarea).not.toBeNull();
    if (!textarea) return;

    await user.type(textarea, "/");
    await waitFor(() => expect(app.queryByText("/optimize")).not.toBeNull());
    await user.keyboard("{Enter}");

    await waitFor(() => {
      expect(textarea.value).toEqual("/optimize [file-path]");
    });

    await user.keyboard("{Enter}");
    await waitFor(() => {
      expect(fakeOnSubmit).toHaveBeenCalledWith("/optimize\n", "after_flow");
    });
  });

  test("a sent slash command's argument hint is not stripped from the next draft", async () => {
    const onSubmit = vi.fn();
    server.use(
      http.post("*/v1/at-command-completion", async ({ request }) => {
        const { query } = (await request.json()) as { query: string };
        return HttpResponse.json({
          completions: query === "/" ? ["/optimize"] : [],
          completion_details: {
            "/optimize": {
              description: "Optimize code for performance",
              argument_hint: "[file-path]",
              source: "project_refact",
              kind: "cmd",
            },
          },
          replace: [0, 1],
          is_cmd_executable: false,
        });
      }),
    );
    const { user } = render(<App onSubmit={onSubmit} />, {
      preloadedState: engineConfigState,
    });

    await user.type(screen.getByTestId("chat-form-textarea"), "/");
    expect(await screen.findByText("/optimize")).toBeVisible();
    await user.keyboard("{Enter}");
    const input = screen.getByTestId("chat-form-textarea");
    expect(input).toHaveValue("/optimize [file-path]");
    await user.keyboard("{Enter}");
    expect(onSubmit).toHaveBeenCalledExactlyOnceWith(
      "/optimize\n",
      "after_flow",
    );

    await user.type(
      screen.getByTestId("chat-form-textarea"),
      "keep [[file-path] literal{Enter}",
    );
    expect(onSubmit).toHaveBeenLastCalledWith(
      "keep [file-path] literal\n",
      "after_flow",
    );
  });

  test("dedupes preview tile when attached file is returned with a shortened path", async () => {
    const previewSpy = vi.fn();
    server.use(
      http.post("*/v1/at-command-preview", () => {
        previewSpy();
        return HttpResponse.json({
          messages: [
            {
              role: "context_file",
              content: [
                {
                  file_name: "refact-agent/gui/codegen.ts",
                  file_content: "export {};",
                  line1: 1,
                  line2: 38,
                },
              ],
            },
          ],
          current_context: 10,
          number_context: 10,
        });
      }),
    );

    render(<App />, {
      preloadedState: {
        selected_snippet: {
          language: "typescript",
          code: "export const x = 1;",
          path: "/home/test/refact-agent/gui/codegen.ts",
          basename: "codegen.ts",
        },
        active_file: {
          name: "codegen.ts",
          cursor: 1,
          path: "/home/test/refact-agent/gui/codegen.ts",
          line1: 1,
          line2: 1,
          can_paste: true,
        },
        config: { host: "jetbrains", themeProps: {}, lspPort: 8001 },
      },
    });

    await waitFor(() => expect(previewSpy).toHaveBeenCalled());
    await waitFor(() => {
      expect(
        document.querySelectorAll('[aria-label^="File: codegen.ts"]').length,
      ).toBe(1);
    });
  });

  test("does not request command preview for an empty composer", async () => {
    const previewSpy = vi.fn();
    server.use(
      http.post("*/v1/at-command-preview", () => {
        previewSpy();
        return HttpResponse.json({
          messages: [],
          current_context: 0,
          number_context: 10,
        });
      }),
    );

    const chat = chatStateWithThread({
      messages: [{ role: "user", content: "Existing transcript" }],
    });
    const { store } = render(<App />, {
      preloadedState: {
        chat,
        ...engineConfigState,
      },
    });

    await new Promise((resolve) => window.setTimeout(resolve, 600));
    expect(previewSpy).not.toHaveBeenCalled();

    const threadId = chat.current_thread_id;
    store.dispatch(
      applyChatEvent({
        chat_id: threadId,
        seq: "2",
        type: "message_added",
        message: { role: "assistant", content: "Streaming update" },
        index: 1,
      }),
    );

    await new Promise((resolve) => window.setTimeout(resolve, 600));
    expect(previewSpy).not.toHaveBeenCalled();
  });

  test("updates the context preview for a whitespace draft without a loading notice", async () => {
    const preview = vi.fn();
    let resolvePreview!: () => void;
    let holdPreview = false;
    const hold = new Promise<void>((resolve) => {
      resolvePreview = resolve;
    });
    server.use(
      http.post("*/v1/at-command-preview", async () => {
        preview();
        const isDraftPreview = holdPreview;
        if (isDraftPreview) await hold;
        return HttpResponse.json({
          messages: [
            {
              role: "context_file",
              content: [
                {
                  file_name: isDraftPreview ? "draft-preview.py" : "preview.py",
                  file_content: "print(2)",
                  line1: 1,
                  line2: 1,
                },
              ],
            },
          ],
          current_context: 1,
          number_context: 10,
        });
      }),
    );
    const { user } = render(<App />, {
      preloadedState: {
        ...engineConfigState,
        selected_snippet: {
          language: "python",
          code: "print(1)",
          path: "/Users/refact/projects/print1.py",
          basename: "print1.py",
        },
        active_file: {
          name: "foo.txt",
          cursor: 2,
          path: "foo.txt",
          line1: 1,
          line2: 3,
          can_paste: true,
        },
      },
    });
    const pending = "Preparing context preview…";
    expect(await screen.findByText("preview.py")).toBeInTheDocument();
    preview.mockClear();

    holdPreview = true;
    const input = screen.getByTestId("chat-form-textarea");
    await user.type(input, " ");
    expect(input).toHaveValue(" ");
    try {
      await waitFor(() => expect(preview).toHaveBeenCalled());
      expect(screen.queryByText(pending)).not.toBeInTheDocument();
    } finally {
      resolvePreview();
    }
    expect(await screen.findByText("draft-preview.py")).toBeInTheDocument();
  });

  test("previews a draft without resending the existing transcript", async () => {
    const previewBodies: { messages: { role: string; content: unknown }[] }[] =
      [];
    server.use(
      http.post("*/v1/at-command-preview", async ({ request }) => {
        previewBodies.push(
          (await request.json()) as {
            messages: { role: string; content: unknown }[];
          },
        );
        return HttpResponse.json({
          messages: [],
          current_context: 1,
          number_context: 10,
        });
      }),
    );

    const chat = chatStateWithThread({
      messages: [
        {
          role: "user",
          content: "large history".repeat(100_000),
        },
      ],
    });
    const { user, container } = render(<App />, {
      preloadedState: {
        chat,
        ...engineConfigState,
      },
    });
    const textarea = container.querySelector("textarea");
    expect(textarea).not.toBeNull();
    if (!textarea) return;

    await user.type(textarea, "draft");
    await waitFor(() => expect(previewBodies).toHaveLength(1));

    expect(previewBodies[0]?.messages).toHaveLength(1);
    expect(previewBodies[0]?.messages[0]?.role).toBe("user");
    expect(String(previewBodies[0]?.messages[0]?.content).trim()).toBe("draft");
  });

  test("@help displays quick help without submitting", async () => {
    const fakeOnSubmit = vi.fn();

    const { user, ...app } = render(<App onSubmit={fakeOnSubmit} />, {
      preloadedState: engineConfigState,
    });
    const textarea = app.container.querySelector("textarea");
    expect(textarea).not.toBeNull();
    if (!textarea) return;

    await user.type(textarea, "@help");

    expect(app.getByText("Quick help for @-commands:")).toBeInTheDocument();
    expect(fakeOnSubmit).not.toHaveBeenCalled();
  });

  test("pasting a file with plain text also replaces the selected text in a new message", async () => {
    const { user } = render(<App onSubmit={vi.fn()} />, {
      preloadedState: engineConfigState,
    });
    const input = screen.getByTestId<HTMLTextAreaElement>("chat-form-textarea");
    await user.type(input, "before OLD after");
    input.setSelectionRange(7, 10);
    const file = new File(["notes"], "notes.md");
    fireEvent.paste(input, {
      clipboardData: {
        items: [
          { kind: "file", getAsFile: () => file },
          { kind: "string", type: "text/plain" },
        ],
        files: [file],
        getData: () => "new text",
      },
    });
    expect(input).toHaveValue("before new text after");
    expect(input.selectionStart).toBe(15);
    expect(screen.getByText("notes.md")).toBeVisible();
  });

  test("pasting a text file sends a descriptor rather than embedding its contents", async () => {
    const fakeOnSubmit = vi.fn();

    const { user, ...app } = render(<App onSubmit={fakeOnSubmit} />, {
      preloadedState: {
        chat: chatStateWithThread({ model: "openai/gpt-4o" }),
        ...engineConfigState,
      },
    });
    const textarea = app.container.querySelector("textarea");
    expect(textarea).not.toBeNull();
    if (!textarea) return;

    const prevented = pasteFile(
      textarea,
      new File(["alpha\nbeta"], "notes.md", { type: "text/markdown" }),
    );
    expect(prevented).toBe(false);

    await waitFor(() => {
      expect(
        app.store.getState().chat.threads[
          app.store.getState().chat.current_thread_id
        ]?.attached_files,
      ).toHaveLength(1);
    });

    await user.type(textarea, "summarize this");
    await user.keyboard("{Enter}");

    expect(fakeOnSubmit).toHaveBeenCalledWith(
      "summarize this",
      "after_flow",
      [
        expect.objectContaining({
          name: "notes.md",
          mime: "text/markdown",
          bytes: 10,
        }),
      ],
      undefined,
    );
  });

  test.each([
    ["Upload images and send", { upload_model: "openai/gpt-4o" }],
    ["Send links only", { link_only: true }],
  ] as const)(
    "requires explicit provider upload choice: %s",
    async (button, choice) => {
      const model = "openai/gpt-4o";
      const renderWithUpload = composerRenderer({ modes: [] }, () => ({
        ...STUB_CAPS_RESPONSE,
        chat_models: {
          ...STUB_CAPS_RESPONSE.chat_models,
          [model]: {
            ...STUB_CAPS_RESPONSE.chat_models[model],
            supports_file_upload: true,
          },
        },
      }));
      const onSubmit = vi.fn();
      const { user } = renderWithUpload(<App onSubmit={onSubmit} />, {
        preloadedState: {
          chat: chatStateWithThread({ model }),
          ...engineConfigState,
        },
      });
      const input =
        screen.getByTestId<HTMLTextAreaElement>("chat-form-textarea");
      await user.click(input);
      pasteFile(
        input,
        new File(["source"], "photo.png", { type: "image/png" }),
      );
      await user.keyboard("{Enter}");
      const prompt = await screen.findByRole("dialog", {
        name: "Upload images to the model provider?",
      });
      expect(prompt).toHaveTextContent("photo.png");
      expect(onSubmit).not.toHaveBeenCalled();
      await user.click(screen.getByRole("button", { name: button }));
      expect(onSubmit).toHaveBeenCalledWith(
        "",
        "after_flow",
        [expect.objectContaining({ name: "photo.png" })],
        choice,
      );
    },
  );

  test("pasting an image attaches it on a text-only model", () => {
    const imageFile = new File(["image"], "diagram.png", { type: "image/png" });

    const { ...app } = render(<App />, {
      preloadedState: {
        chat: chatStateWithThread({ model: "openai/o1-mini" }),
        ...engineConfigState,
      },
    });
    expect(screen.getByRole("button", { name: "Attach files" })).toBeEnabled();
    const textarea = app.container.querySelector("textarea");
    expect(textarea).not.toBeNull();
    if (!textarea) return;

    const prevented = pasteFile(textarea, imageFile);

    expect(prevented).toBe(false);
    expect(
      app.store.getState().chat.threads[
        app.store.getState().chat.current_thread_id
      ]?.attached_files,
    ).toHaveLength(1);
  });

  test("pasting WebP and GIF images uses the image attachment path", async () => {
    const pending: ImageEditRequest[] = [];
    const { user, ...app } = render(
      <ImageAttachmentEditorContext.Provider
        value={(requests) => pending.push(...requests)}
      >
        <App />
      </ImageAttachmentEditorContext.Provider>,
      {
        preloadedState: {
          chat: chatStateWithThread({ model: "openai/gpt-4o" }),
          ...engineConfigState,
        },
      },
    );
    const textarea = app.container.querySelector("textarea");
    expect(textarea).not.toBeNull();
    if (!textarea) return;
    await user.click(textarea);
    await screen.findByRole("button", { name: "Attach files" });

    expect(
      pasteFile(
        textarea,
        new File(["webp"], "diagram.webp", { type: "image/webp" }),
      ),
    ).toBe(false);
    expect(
      pasteFile(
        textarea,
        new File(["gif"], "animation.gif", { type: "image/gif" }),
      ),
    ).toBe(false);

    expect(pending.map((request) => request.file.type)).toEqual([
      "image/webp",
      "image/gif",
    ]);
    expect(
      app.store.getState().chat.threads[
        app.store.getState().chat.current_thread_id
      ]?.attached_images,
    ).toHaveLength(0);
    pending[1].accept(
      new File(["edited"], "edited.png", { type: "image/png" }),
    );
    await waitFor(() => {
      expect(
        app.store
          .getState()
          .chat.threads[
            app.store.getState().chat.current_thread_id
          ]?.attached_files?.map((file) => [file.mime, file.edited?.mime]),
      ).toEqual([["image/gif", "image/png"]]);
    });
  });

  test("pasting an arbitrary binary keeps its bytes out of Redux and supports file-only send", async () => {
    const onSubmit = vi.fn();
    const { user, ...app } = render(<App onSubmit={onSubmit} />, {
      preloadedState: {
        chat: chatStateWithThread({ model: "openai/gpt-4o" }),
        ...engineConfigState,
      },
    });
    const textarea = app.container.querySelector("textarea");
    expect(textarea).not.toBeNull();
    if (!textarea) return;

    expect(
      pasteFile(
        textarea,
        new File([new Uint8Array([0, 1])], "payload.bin", {
          type: "application/octet-stream",
        }),
      ),
    ).toBe(false);

    expect(
      await screen.findByRole("region", { name: "Attachment: payload.bin" }),
    ).toHaveTextContent("payload.bin");
    expect(
      screen.getByRole("button", { name: "Remove payload.bin" }),
    ).toBeEnabled();
    await user.click(textarea);
    await user.keyboard("{Enter}");
    expect(onSubmit).toHaveBeenCalledWith(
      "",
      "after_flow",
      [
        {
          id: expect.any(String) as unknown,
          name: "payload.bin",
          bytes: 2,
          mime: "application/octet-stream",
        },
      ],
      undefined,
    );
  });

  test("focusing the input expands and an open settings popover keeps it expanded", async () => {
    const { user, ...app } = render(<App />, {
      preloadedState: {
        chat: chatStateWithThread({ model: "openai/gpt-4o" }),
        ...engineConfigState,
      },
    });
    const textarea = screen.getByTestId("chat-form-textarea");
    const form = textarea.closest("form");
    expect(form).not.toBeNull();
    if (!form) return;

    expect(form.className).toContain("chatFormCollapsed");
    expect(
      screen.queryByRole("button", { name: "Expand composer" }),
    ).not.toBeInTheDocument();
    await user.click(textarea);
    await waitFor(() => {
      expect(form.className).toContain("chatFormExpanded");
    });
    expect(screen.queryByLabelText("Thread info")).not.toBeInTheDocument();

    const settingsButton = await screen.findByRole("button", {
      name: /openai\/gpt-4o/,
    });
    expect(settingsButton).not.toBeNull();

    await user.click(settingsButton);
    await waitFor(() =>
      expect(app.getByPlaceholderText("Search models")).toBeInTheDocument(),
    );
    fireEvent.blur(textarea, { relatedTarget: null });

    await waitFor(() => {
      expect(form.className).toContain("chatFormExpanded");
    });
  });

  test("reports expansion state through onExpandedChange", async () => {
    const onExpandedChange = vi.fn();
    const { user } = render(<App onExpandedChange={onExpandedChange} />, {
      preloadedState: {
        chat: chatStateWithThread({ model: "openai/gpt-4o" }),
        ...engineConfigState,
      },
    });

    expect(onExpandedChange).toHaveBeenLastCalledWith(false);
    await user.click(screen.getByTestId("chat-form-textarea"));
    await waitFor(() => {
      expect(onExpandedChange).toHaveBeenLastCalledWith(true);
    });
  });

  test("an empty composer collapses once pointer and focus leave it", async () => {
    const { user } = render(<App />, {
      preloadedState: {
        chat: chatStateWithThread({ model: "openai/gpt-4o" }),
        ...engineConfigState,
      },
    });
    const textarea = screen.getByTestId("chat-form-textarea");
    const form = textarea.closest("form");
    if (!form) throw new Error("Missing form");

    await user.click(textarea);
    await waitFor(() => {
      expect(form.className).toContain("chatFormExpanded");
    });
    fireEvent.pointerDown(document.body);
    textarea.blur();
    fireEvent.pointerUp(document.body);
    await waitFor(() => {
      expect(form.className).toContain("chatFormCollapsed");
    });
  });

  test("auto-approved dangerous commands show only the pinned toggle", async () => {
    const { user } = render(<App />, {
      preloadedState: {
        chat: chatStateWithThread({
          model: "openai/gpt-4o",
          auto_approve_dangerous_commands: true,
        }),
        ...engineConfigState,
      },
    });
    const textarea = screen.getByTestId("chat-form-textarea");
    const form = textarea.closest("form");
    if (!form) throw new Error("Missing form");

    const expectOnlyToggle = () => {
      expect(screen.queryByText(/Dangerous commands auto-approved/)).toBeNull();
      expect(
        screen.queryByRole("button", { name: "Change permission" }),
      ).toBeNull();
      expect(
        screen.getByRole("button", { name: "Auto-approve dangerous commands" }),
      ).toHaveAttribute("aria-pressed", "true");
    };

    expect(form.className).toContain("chatFormCollapsed");
    expectOnlyToggle();

    await user.click(textarea);
    await waitFor(() => {
      expect(form.className).toContain("chatFormExpanded");
    });
    expectOnlyToggle();
  });

  test("clicks in a sibling block of the composer surface keep it expanded", async () => {
    const onSibling = vi.fn();
    const { user } = render(
      <div data-composer-surface="">
        <button type="button" onClick={onSibling}>
          Sibling control
        </button>
        <App />
      </div>,
      {
        preloadedState: {
          chat: chatStateWithThread({ model: "openai/gpt-4o" }),
          ...engineConfigState,
        },
      },
    );
    const textarea = screen.getByTestId("chat-form-textarea");
    const form = textarea.closest("form");
    if (!form) throw new Error("Missing form");
    await user.click(textarea);
    await waitFor(() => {
      expect(form.className).toContain("chatFormExpanded");
    });
    await user.click(screen.getByRole("button", { name: "Sibling control" }));
    expect(onSibling).toHaveBeenCalledTimes(1);
    await nextFrame();
    await nextFrame();
    expect(form.className).toContain("chatFormExpanded");
  });

  test("a pointerdown outside the surface collapses only after pointerup", async () => {
    const { user } = render(<App />, {
      preloadedState: {
        chat: chatStateWithThread({ model: "openai/gpt-4o" }),
        ...engineConfigState,
      },
    });
    const textarea = screen.getByTestId("chat-form-textarea");
    const form = textarea.closest("form");
    if (!form) throw new Error("Missing form");
    await user.click(textarea);
    await waitFor(() => {
      expect(form.className).toContain("chatFormExpanded");
    });
    fireEvent.pointerDown(document.body);
    textarea.blur();
    await nextFrame();
    await nextFrame();
    expect(form.className).toContain("chatFormExpanded");
    fireEvent.pointerUp(document.body);
    await waitFor(() => {
      expect(form.className).toContain("chatFormCollapsed");
    });
  });

  test("focus in an unrelated overlay outside the surface collapses the composer", async () => {
    const { user } = render(
      <>
        <div role="dialog" aria-label="Unrelated panel">
          <button type="button">Panel action</button>
        </div>
        <div role="listbox" aria-label="Commits">
          <div role="option" aria-selected="false" tabIndex={0}>
            Commit
          </div>
        </div>
        <App />
      </>,
      {
        preloadedState: {
          chat: chatStateWithThread({ model: "openai/gpt-4o" }),
          ...engineConfigState,
        },
      },
    );
    const textarea = screen.getByTestId("chat-form-textarea");
    const form = textarea.closest("form");
    if (!form) throw new Error("Missing form");

    await user.click(textarea);
    await waitFor(() => {
      expect(form.className).toContain("chatFormExpanded");
    });
    act(() => screen.getByRole("button", { name: "Panel action" }).focus());
    await waitFor(() => {
      expect(form.className).toContain("chatFormCollapsed");
    });

    await user.click(textarea);
    await waitFor(() => {
      expect(form.className).toContain("chatFormExpanded");
    });
    await user.click(screen.getByRole("option", { name: "Commit" }));
    await waitFor(() => {
      expect(form.className).toContain("chatFormCollapsed");
    });
  });

  test("a composer-owned overlay keeps the composer expanded", async () => {
    const { user } = render(
      <>
        <div role="dialog" aria-label="Goal" data-composer-overlay="">
          <button type="button">Goal action</button>
        </div>
        <App />
      </>,
      {
        preloadedState: {
          chat: chatStateWithThread({ model: "openai/gpt-4o" }),
          ...engineConfigState,
        },
      },
    );
    const textarea = screen.getByTestId("chat-form-textarea");
    const form = textarea.closest("form");
    if (!form) throw new Error("Missing form");
    await user.click(textarea);
    await waitFor(() => {
      expect(form.className).toContain("chatFormExpanded");
    });
    await user.click(screen.getByRole("button", { name: "Goal action" }));
    await nextFrame();
    await nextFrame();
    expect(form.className).toContain("chatFormExpanded");
  });

  test("choosing a queue row delivery mode keeps an empty composer expanded", async () => {
    let patched: unknown = null;
    server.use(
      http.patch("*/v1/chats/:id/queue/:itemId", async ({ request }) => {
        patched = await request.json();
        return HttpResponse.json({ ok: true });
      }),
    );
    const queued: QueuedItem = {
      client_request_id: "queued-1",
      command_type: "user_message",
      priority: false,
      preview: "Follow-up",
      enqueued_at_ms: 1,
    };
    const { user } = render(
      <div data-composer-surface="">
        <QueuePanel queuedItems={[queued]} isBusy />
        <App />
      </div>,
      {
        preloadedState: {
          chat: chatStateWithThread({ model: "openai/gpt-4o" }),
          ...engineConfigState,
        },
      },
    );
    const textarea = screen.getByTestId("chat-form-textarea");
    const form = textarea.closest("form");
    if (!form) throw new Error("Missing form");
    await user.click(textarea);
    await waitFor(() => {
      expect(form.className).toContain("chatFormExpanded");
    });

    await user.click(screen.getByRole("button", { name: /^Queued/ }));
    const chip = screen.getByRole("combobox", { name: /In order/ });
    act(() => chip.focus());
    await user.keyboard(" ");
    const option = await screen.findByRole("option", { name: /^Send next/ });
    await waitFor(() => {
      expect(
        document.activeElement?.closest('[role="listbox"]'),
      ).not.toBeNull();
    });
    await nextFrame();
    await nextFrame();
    expect(form.className).toContain("chatFormExpanded");
    fireEvent.keyDown(option, { key: "Enter" });
    await waitFor(() => {
      expect(patched).toEqual({ priority: true });
    });
    await nextFrame();
    await nextFrame();
    expect(form.className).toContain("chatFormExpanded");
  });

  test("a right-click outside without pointerup does not block collapse", async () => {
    const { user } = render(
      <>
        <button type="button">Elsewhere</button>
        <App />
      </>,
      {
        preloadedState: {
          chat: chatStateWithThread({ model: "openai/gpt-4o" }),
          ...engineConfigState,
        },
      },
    );
    const textarea = screen.getByTestId("chat-form-textarea");
    const form = textarea.closest("form");
    if (!form) throw new Error("Missing form");
    await user.click(textarea);
    await waitFor(() => {
      expect(form.className).toContain("chatFormExpanded");
    });
    fireEvent.pointerDown(document.body, { button: 2 });
    act(() => screen.getByRole("button", { name: "Elsewhere" }).focus());
    await waitFor(() => {
      expect(form.className).toContain("chatFormCollapsed");
    });
  });

  test("collapse tracking attaches once the composer mounts after a pause", async () => {
    const pauseReason = {
      type: "confirmation" as const,
      tool_name: "shell",
      command: "rm -rf build",
      rule: "rm*",
      tool_call_id: "call-1",
      integr_config_path: null,
    };
    const chat = chatStateWithThread({ model: "openai/gpt-4o" });
    const id = chat.current_thread_id;
    chat.threads[id].confirmation = {
      pause: true,
      pause_reasons: [pauseReason],
      status: { wasInteracted: false, confirmationStatus: false },
    };
    const app = render(
      <>
        <button type="button">Elsewhere</button>
        <App />
      </>,
      { preloadedState: { chat, ...engineConfigState } },
    );
    expect(screen.queryByTestId("chat-form-textarea")).toBeNull();
    act(() => {
      app.store.dispatch(clearThreadPauseReasons({ id }));
    });
    const textarea = await screen.findByTestId("chat-form-textarea");
    const form = textarea.closest("form");
    if (!form) throw new Error("Missing form");
    await app.user.click(textarea);
    await waitFor(() => {
      expect(form.className).toContain("chatFormExpanded");
    });
    await app.user.click(screen.getByRole("button", { name: "Elsewhere" }));
    await waitFor(() => {
      expect(form.className).toContain("chatFormCollapsed");
    });
  });

  test("hovering the context ring opens its popover without changing expansion", async () => {
    const onExpandedChange = vi.fn();
    render(<App onExpandedChange={onExpandedChange} />, {
      preloadedState: {
        chat: chatStateWithThread({ model: "openai/gpt-4o" }),
        ...engineConfigState,
      },
    });
    const form = screen.getByTestId("chat-form-textarea").closest("form");
    if (!form) throw new Error("Missing form");
    expect(form.className).toContain("chatFormCollapsed");
    const calls = onExpandedChange.mock.calls.length;
    const trigger = screen.getByRole("button", {
      name: "Context usage details",
    });
    fireEvent.pointerEnter(trigger, { pointerType: "mouse" });
    expect(await screen.findByText("Context usage")).toBeInTheDocument();
    expect(form.className).toContain("chatFormCollapsed");
    fireEvent.pointerLeave(trigger, { pointerType: "mouse" });
    await waitFor(() => {
      expect(screen.queryByText("Context usage")).toBeNull();
    });
    expect(form.className).toContain("chatFormCollapsed");
    expect(onExpandedChange.mock.calls.slice(calls)).not.toContainEqual([true]);
  });

  test("keyboard focus inside a hover-opened ring popover holds it open", async () => {
    const { user } = render(<App />, {
      preloadedState: {
        chat: chatStateWithThread({ model: "openai/gpt-4o" }),
        ...engineConfigState,
      },
    });
    const trigger = screen.getByRole("button", {
      name: "Context usage details",
    });
    fireEvent.pointerEnter(trigger, { pointerType: "mouse" });
    await screen.findByText("Context usage");
    const tab = screen.getByRole("tab", { name: "Breakdown" });
    act(() => tab.focus());
    fireEvent.pointerLeave(trigger, { pointerType: "mouse" });
    await new Promise((r) => setTimeout(r, 300));
    expect(screen.getByText("Context usage")).toBeInTheDocument();
    expect(tab).toHaveFocus();

    await user.keyboard("{Escape}");
    await waitFor(() => {
      expect(screen.queryByText("Context usage")).toBeNull();
    });
    expect(trigger).toHaveFocus();
  });

  test("focus leaving a hover-opened ring popover lets it close", async () => {
    render(<App />, {
      preloadedState: {
        chat: chatStateWithThread({ model: "openai/gpt-4o" }),
        ...engineConfigState,
      },
    });
    const trigger = screen.getByRole("button", {
      name: "Context usage details",
    });
    const textarea = screen.getByTestId("chat-form-textarea");
    fireEvent.pointerEnter(trigger, { pointerType: "mouse" });
    await screen.findByText("Context usage");
    act(() => screen.getByRole("tab", { name: "Summary" }).focus());
    fireEvent.pointerLeave(trigger, { pointerType: "mouse" });
    act(() => textarea.focus());
    await waitFor(() => {
      expect(screen.queryByText("Context usage")).toBeNull();
    });
    expect(textarea).toHaveFocus();
  });

  test("clicking outside a focus-held ring popover keeps the clicked focus", async () => {
    const { user } = render(<App />, {
      preloadedState: {
        chat: chatStateWithThread({ model: "openai/gpt-4o" }),
        ...engineConfigState,
      },
    });
    const trigger = screen.getByRole("button", {
      name: "Context usage details",
    });
    const textarea = screen.getByTestId("chat-form-textarea");
    fireEvent.pointerEnter(trigger, { pointerType: "mouse" });
    await screen.findByText("Context usage");
    act(() => screen.getByRole("tab", { name: "Summary" }).focus());
    fireEvent.pointerLeave(trigger, { pointerType: "mouse" });
    await user.click(textarea);
    await waitFor(() => {
      expect(screen.queryByText("Context usage")).toBeNull();
    });
    await nextFrame();
    expect(textarea).toHaveFocus();
  });

  test("the project information dialog keeps an empty composer expanded", async () => {
    server.use(
      http.get("*/v1/project-information", () =>
        HttpResponse.json({ detail: "unavailable" }, { status: 503 }),
      ),
      http.post("*/v1/project-information/preview", () =>
        HttpResponse.json({ detail: "unavailable" }, { status: 503 }),
      ),
    );
    const rowWidth = vi
      .spyOn(HTMLElement.prototype, "clientWidth", "get")
      .mockImplementation(function (this: HTMLElement) {
        return this.dataset.row ? 100_000 : 0;
      });
    onTestFinished(() => {
      rowWidth.mockRestore();
    });
    const { user } = render(<App />, {
      preloadedState: {
        chat: chatStateWithThread({ model: "openai/gpt-4o" }),
        ...engineConfigState,
      },
    });
    const textarea = screen.getByTestId("chat-form-textarea");
    const form = textarea.closest("form");
    if (!form) throw new Error("Missing form");

    await user.click(textarea);
    await waitFor(() => {
      expect(form.className).toContain("chatFormExpanded");
    });
    const trigger = screen.getByRole("button", {
      name: "Configure project information",
    });
    await user.click(trigger);
    const dialog = await screen.findByRole("dialog");
    await waitFor(() => {
      expect(dialog.contains(document.activeElement)).toBe(true);
    });
    expect(trigger).toHaveAttribute("aria-expanded", "true");
    await nextFrame();
    await nextFrame();
    expect(form.className).toContain("chatFormExpanded");

    await user.keyboard("{Escape}");
    await waitFor(() => {
      expect(screen.queryByRole("dialog")).toBeNull();
    });
    expect(trigger).toHaveFocus();
    await nextFrame();
    await nextFrame();
    expect(form.className).toContain("chatFormExpanded");
  });

  test("status widgets remain mounted across expansion", async () => {
    const { user } = render(<App />, {
      preloadedState: {
        chat: chatStateWithThread({ model: "openai/gpt-4o" }),
        ...engineConfigState,
      },
    });

    const textarea = screen.getByTestId("chat-form-textarea");
    const form = textarea.closest("form");
    expect(form).not.toBeNull();
    if (!form) return;

    expect(form.className).toContain("chatFormCollapsed");
    const collapsedStatus = document.querySelector(
      '[data-composer-control="context"]',
    );
    if (!collapsedStatus) throw new Error("Missing context control");
    await user.click(textarea);
    await waitFor(() => {
      expect(form.className).toContain("chatFormExpanded");
    });
    expect(document.querySelector('[data-composer-control="context"]')).toBe(
      collapsedStatus,
    );
    expect(document.body.contains(collapsedStatus)).toBe(true);
    expect(
      collapsedStatus.querySelector('[class*="usageCounterContainer"]'),
    ).not.toBeNull();
  });

  test("context usage opens from its individual control", async () => {
    const { user } = render(<App />, {
      preloadedState: {
        chat: chatStateWithThread({ model: "openai/gpt-4o" }),
        ...engineConfigState,
      },
    });

    const textarea = screen.getByTestId("chat-form-textarea");
    const form = textarea.closest("form");
    expect(form).not.toBeNull();
    if (!form) return;

    expect(form.className).toContain("chatFormCollapsed");
    await user.click(textarea);
    const collapsedStatus = document.querySelector(
      '[data-composer-control="context"]',
    );
    if (!collapsedStatus) throw new Error("Missing context control");
    const usageWidget = collapsedStatus.querySelector(
      '[class*="usageCounterContainer"] [aria-haspopup]',
    );
    expect(usageWidget).not.toBeNull();
    if (!usageWidget) return;

    await user.click(usageWidget);
    await waitFor(() => {
      expect(screen.getByText("Context usage")).toBeInTheDocument();
    });
    expect(form.className).toContain("chatFormExpanded");
  });

  test("clicking stop while collapsed aborts without expanding the composer", async () => {
    const commandSpy = vi.fn();
    server.use(
      http.post("*/v1/chats/:id/commands", async ({ request }) => {
        commandSpy(await request.json());
        return HttpResponse.json({ status: "queued" });
      }),
    );

    const chat = chatStateWithThread({ model: "openai/gpt-4o" });
    chat.threads[chat.current_thread_id].streaming = true;

    const { user } = render(<App />, {
      preloadedState: { chat, ...engineConfigState },
    });

    const textarea = screen.getByTestId("chat-form-textarea");
    const form = textarea.closest("form");
    expect(form).not.toBeNull();
    if (!form) return;

    expect(form.className).toContain("chatFormCollapsed");
    await user.click(screen.getByLabelText("Stop generation"));

    await waitFor(() => {
      expect(commandSpy).toHaveBeenCalledWith(
        expect.objectContaining({ type: "abort" }),
      );
    });
    expect(form.className).toContain("chatFormCollapsed");
  });

  test("streaming queue control explains merge and delivery while routing queued and immediate sends", async () => {
    const onSubmit = vi.fn();
    const chat = chatStateWithThread({ model: "openai/gpt-4o" });
    chat.threads[chat.current_thread_id].streaming = true;
    const { user } = render(<App onSubmit={onSubmit} />, {
      preloadedState: { chat, ...engineConfigState },
    });

    await user.type(screen.getByTestId("chat-form-textarea"), "follow up");
    const queue = await screen.findByRole("button", { name: "Queue message" });
    await user.hover(queue);
    const tooltip = await screen.findByRole("tooltip");
    expect(tooltip).toHaveTextContent("after response and tools");
    expect(tooltip).toHaveTextContent(
      "Before any output it joins your last message and restarts.",
    );

    await user.click(queue);
    expect(onSubmit).toHaveBeenLastCalledWith("follow up\n", "after_flow");

    await user.type(screen.getByTestId("chat-form-textarea"), "urgent");
    await user.click(screen.getByRole("button", { name: "Send immediately" }));
    expect(onSubmit).toHaveBeenLastCalledWith("urgent\n", "immediate");
  });

  test("chat error banner hides locally without clearing runtime error and reappears on update", async () => {
    const commandSpy = vi.fn();
    const diagnosticsSpy = vi.fn();
    server.use(
      http.post("*/v1/chats/:id/commands", async ({ request }) => {
        commandSpy(await request.json());
        return HttpResponse.json({ status: "queued" });
      }),
      http.post("*/v1/buddy/diagnostics/collect", () => {
        diagnosticsSpy();
        return HttpResponse.json({});
      }),
    );

    const detail =
      "Context rebuild failed: summary model returned an empty response";
    const chat = chatStateWithThread({ model: "openai/gpt-4o" });
    const threadId = chat.current_thread_id;
    chat.threads[threadId].error = detail;

    const { user, ...app } = render(<App />, {
      preloadedState: { chat, ...engineConfigState },
    });

    expect(screen.getByText(detail, { exact: false })).toBeInTheDocument();
    expect(
      screen.getByText("Hide — reappears on the next runtime update"),
    ).toBeInTheDocument();
    expect(screen.queryByText("Click to close")).not.toBeInTheDocument();
    expect(screen.queryByText("Click to retry")).not.toBeInTheDocument();

    await user.click(screen.getByText(/Context rebuild failed/));

    await waitFor(() => {
      expect(app.store.getState().chat.threads[threadId]?.error).toBe(detail);
      expect(
        screen.queryByText(detail, { exact: false }),
      ).not.toBeInTheDocument();
    });
    app.store.dispatch(
      applyChatEvent({
        chat_id: threadId,
        seq: "1",
        type: "runtime_updated",
        state: "idle",
        error: detail,
      }),
    );
    await waitFor(() =>
      expect(screen.getByText(detail, { exact: false })).toBeInTheDocument(),
    );
    expect(commandSpy).not.toHaveBeenCalled();
    const thread = app.store.getState().chat.threads[threadId];
    expect(thread?.streaming).toBe(false);
    expect(thread?.waiting_for_response).toBe(false);
  });

  test("global error banner is dismiss-only and clears the global error", async () => {
    const commandSpy = vi.fn();
    server.use(
      http.post("*/v1/chats/:id/commands", async ({ request }) => {
        commandSpy(await request.json());
        return HttpResponse.json({ status: "queued" });
      }),
    );

    const { user, ...app } = render(<App />, {
      preloadedState: {
        chat: chatStateWithThread({ model: "openai/gpt-4o" }),
        error: {
          message: "Engine unreachable",
          capsProviders: { message: null },
        },
        ...engineConfigState,
      },
    });

    expect(screen.getByText(/Engine unreachable/)).toBeInTheDocument();
    expect(screen.getByText("Click to close")).toBeInTheDocument();
    expect(screen.queryByText("Click to retry")).not.toBeInTheDocument();

    await user.click(screen.getByText(/Engine unreachable/));

    await waitFor(() => {
      expect(app.store.getState().error.message).toBeNull();
    });
    expect(commandSpy).not.toHaveBeenCalled();
  });

  test("interrupted chat shows planner recovery actions instead of an answer prompt", async () => {
    const chat = chatStateWithThread({
      model: "openai/gpt-4o",
      is_task_chat: true,
      task_meta: {
        task_id: "task-1",
        role: "agents",
        card_id: "T-7",
        planner_chat_id: "planner-old",
      },
    });
    const threadId = chat.current_thread_id;
    chat.threads[threadId].session_state = "interrupted";
    chat.threads[threadId].error = "Interrupted: stale_board_attempt";
    chat.threads[threadId].interruption = {
      condition: "stale_board_attempt/planner_not_in_custody",
      expected: "planner-old",
      actual: "planner-new",
      owner_chat_id: "planner-new",
    };
    const { user } = render(<App />, {
      preloadedState: { chat, ...engineConfigState },
    });

    const banner = screen.getByTestId("interruption-banner");
    expect(banner).toHaveTextContent("Interrupted — recover in planner");
    expect(banner).toHaveTextContent(
      "expected planner-old, actual planner-new",
    );
    expect(screen.getByTestId("restart-command")).toHaveTextContent(
      'restart_agent(card_id="T-7", mode="resume")',
    );
    expect(
      screen.getByRole("button", { name: "Open owning planner" }),
    ).toBeEnabled();
    expect(
      screen.queryByText(/Waiting for your answer/),
    ).not.toBeInTheDocument();
    expect(screen.queryByText(/Hide — reappears/)).not.toBeInTheDocument();

    await user.click(
      screen.getByRole("button", { name: "Copy restart command" }),
    );
    expect(
      screen.getByRole("button", { name: "Copied restart command" }),
    ).toBeInTheDocument();
    await expect(window.navigator.clipboard.readText()).resolves.toBe(
      'restart_agent(card_id="T-7", mode="resume")',
    );
  });

  test("auth error banner keeps provider guidance without dismiss or retry labels", () => {
    render(<App />, {
      preloadedState: {
        chat: chatStateWithThread({ model: "openai/gpt-4o" }),
        error: {
          message: "Unauthorized",
          isAuthError: true,
          capsProviders: { message: null },
        },
        ...engineConfigState,
      },
    });

    expect(screen.getByText(/Unauthorized/)).toBeInTheDocument();
    expect(
      screen.getByText(
        "Check your provider configuration, API key, and network access.",
      ),
    ).toBeInTheDocument();
    expect(screen.queryByText("Click to close")).not.toBeInTheDocument();
    expect(screen.queryByText("Click to retry")).not.toBeInTheDocument();
  });

  test("a multiline draft remains expanded after focus leaves", async () => {
    const { user } = render(<App />, { preloadedState: engineConfigState });
    const textarea = screen.getByTestId("chat-form-textarea");
    const draft = "first line\nsecond line\nthird line";
    fireEvent.change(textarea, { target: { value: draft } });
    await waitFor(() =>
      expect(textarea.closest("form")?.className).toContain("chatFormExpanded"),
    );
    await user.click(textarea);
    fireEvent.blur(textarea, { relatedTarget: null });
    fireEvent.pointerDown(document.body);
    await waitFor(() =>
      expect(textarea.closest("form")?.className).toContain("chatFormExpanded"),
    );
    expect(textarea).toHaveValue(draft);
  });

  test("repeated snapshots do not block sending or require a rebuild", async () => {
    const onSubmit = vi.fn();
    const chat = chatStateWithThread({
      model: "openai/gpt-4o",
      messages: [
        rebuiltReport([{ role: "user", content: "one", message_id: "dup" }]),
        { role: "user", content: "updated", message_id: "dup" },
      ],
    });
    const { user } = render(<App onSubmit={onSubmit} />, {
      preloadedState: { chat, ...engineConfigState },
    });
    expect(
      screen.queryByRole("button", { name: "Rebuild context" }),
    ).not.toBeInTheDocument();
    await user.type(screen.getByTestId("chat-form-textarea"), "continue");
    await user.click(screen.getByLabelText("Send message"));
    expect(onSubmit).toHaveBeenCalledWith("continue\n", "after_flow");
  });

  test("context rebuild warning explains the issue and wires the rebuild action without disabling Send", async () => {
    const fakeOnSubmit = vi.fn();
    const previewRequests: { path: string; body: unknown }[] = [];
    server.use(
      http.post(
        "*/v1/chats/:id/trajectory/llm-compress/preview",
        async ({ request }) => {
          previewRequests.push({
            path: new URL(request.url).pathname,
            body: await request.json(),
          });
          return HttpResponse.json({
            eligible: true,
            trajectory_version: 3,
            source_messages: 2,
            approximate_source_tokens: 120,
          });
        },
      ),
    );

    const chat = chatStateWithThread({
      model: "openai/gpt-4o",
      messages: blockedContextMessages,
    });
    const threadId = chat.current_thread_id;
    const { user, store } = render(<App onSubmit={fakeOnSubmit} />, {
      preloadedState: { chat, ...engineConfigState },
    });

    const textarea = screen.getByTestId("chat-form-textarea");
    const form = textarea.closest("form");
    expect(form?.className).toContain("chatFormCollapsed");
    expect(
      screen.getByText(
        "This chat's rebuilt context could not be read. Rebuild the context to continue.",
      ),
    ).toBeInTheDocument();
    const rebuildButton = screen.getByRole("button", {
      name: "Rebuild context",
    });
    expect(rebuildButton).toBeEnabled();

    await user.type(textarea, "keep this draft");
    expect(screen.getByLabelText("Send message")).toBeEnabled();
    expect(textarea).toHaveValue("keep this draft");

    await user.click(rebuildButton);
    expect(
      await screen.findByRole("combobox", { name: "Compression action" }),
    ).toHaveValue("llm-compress");
    const previewButton = screen.getByRole("button", { name: "Preview" });
    await waitFor(() => expect(previewButton).toBeEnabled());
    await user.click(previewButton);
    await waitFor(() => expect(previewRequests).toHaveLength(1));
    expect(previewRequests[0]).toEqual({
      path: `/v1/chats/${threadId}/trajectory/llm-compress/preview`,
      body: { options: {} },
    });
    expect(textarea).toHaveValue("keep this draft");

    store.dispatch(
      applyChatEvent(rebuiltSnapshot(threadId, validRebuiltMessages)),
    );

    await waitFor(() =>
      expect(screen.getByLabelText("Send message")).toBeEnabled(),
    );
    expect(
      screen.queryByRole("button", { name: "Rebuild context" }),
    ).not.toBeInTheDocument();
    expect(textarea).toHaveValue("keep this draft");
    await user.click(screen.getByLabelText("Send message"));
    expect(fakeOnSubmit).toHaveBeenCalledWith(
      "keep this draft\n",
      "after_flow",
    );
  });

  test("a paused goal does not disable manual sends", async () => {
    const fakeOnSubmit = vi.fn();
    const chat = chatStateWithThread({
      model: "openai/gpt-4o",
      messages: [{ role: "user", content: "earlier" }],
      goal: pausedGoal,
    });
    const { user } = render(<App onSubmit={fakeOnSubmit} />, {
      preloadedState: { chat, ...engineConfigState },
    });

    const textarea = screen.getByTestId("chat-form-textarea");
    await user.type(textarea, "manual nudge");
    expect(screen.getByLabelText("Send message")).toBeEnabled();
    expect(
      screen.queryByRole("button", { name: "Rebuild context" }),
    ).not.toBeInTheDocument();
    await user.click(screen.getByLabelText("Send message"));
    expect(fakeOnSubmit).toHaveBeenCalledWith("manual nudge\n", "after_flow");
  });

  test("auto-compact toggle stays enabled while waiting and disables once generating", async () => {
    const chat = chatStateWithThread({
      model: "openai/gpt-4o",
      messages: [{ role: "user", content: "earlier" }],
    });
    const threadId = chat.current_thread_id;
    const { user, store } = render(<App />, {
      preloadedState: { chat, ...engineConfigState },
    });

    await user.click(screen.getByTestId("chat-form-textarea"));
    store.dispatch(
      applyChatEvent({
        chat_id: threadId,
        seq: "1",
        type: "runtime_updated",
        state: "executing_tools",
      }),
    );
    const runtime = store.getState().chat.threads[threadId];
    expect(runtime?.waiting_for_response).toBe(true);
    expect(runtime?.streaming).toBe(false);
    await waitFor(() =>
      expect(screen.getByTestId("auto-compact-toggle")).toBeEnabled(),
    );

    store.dispatch(
      applyChatEvent({
        chat_id: threadId,
        seq: "2",
        type: "runtime_updated",
        state: "generating",
      }),
    );
    await waitFor(() =>
      expect(screen.getByTestId("auto-compact-toggle")).toBeDisabled(),
    );
    const pressedBefore = screen
      .getByTestId("auto-compact-toggle")
      .getAttribute("aria-pressed");
    await user.click(screen.getByTestId("auto-compact-toggle"));
    expect(
      screen.getByTestId("auto-compact-toggle").getAttribute("aria-pressed"),
    ).toBe(pressedBefore);
  });

  test.each([
    "{Shift>}{enter>}{/enter}{/Shift}", // hold shift, hold enter, release enter, release shift,
    "{Shift>}{enter>}{/Shift}{/enter}", // hold shift, hold enter, release enter, release shift,
  ])("when pressing %s, it should not submit", async (a) => {
    const fakeOnSubmit = vi.fn();

    const { user, ...app } = render(<App onSubmit={fakeOnSubmit} />, {
      preloadedState: engineConfigState,
    });
    const textarea = app.container.querySelector("textarea");
    expect(textarea).not.toBeNull();
    if (textarea) {
      await user.type(textarea, "hello");
      await user.type(textarea, a);
    }
    expect(fakeOnSubmit).not.toHaveBeenCalled();
  });
});
