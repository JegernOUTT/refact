import { STUB_CAPS_RESPONSE } from "../../__fixtures__/caps";
import { catalogEventBus } from "../../__fixtures__/catalogEventBus";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import React from "react";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { screen } from "@testing-library/react";

const WINDOW =
  "12345678123442348223123456789abc.12345678123442348223123456789abc";

import {
  render,
  waitFor,
  createDefaultChatState,
} from "../../utils/test-utils";
import { ChatForm } from "./ChatForm";
import { useChatActions } from "../../hooks/useChatActions";
import {
  appContextRemoved,
  appContextStaged,
  type StagedAppContext,
} from "../../features/Apps/appsSlice";
import {
  server,
  goodCaps,
  goodPrompts,
  noTools,
  noCommandPreview,
  noCompletions,
  goodPing,
  goodUser,
  emptyTrajectories,
  trajectorySave,
} from "../../utils/mockServer";

const commandMocks = vi.hoisted(() => {
  vi.resetModules();
  return {
    sendVersionedUserMessage: vi.fn<
      (...args: unknown[]) => Promise<{ status: "queued" }>
    >(() => Promise.resolve({ status: "queued" })),
    updateChatParams: vi.fn(() => Promise.resolve()),
  };
});

vi.mock("../../services/refact/chatCommands", async (importOriginal) => {
  const original =
    await importOriginal<typeof import("../../services/refact/chatCommands")>();
  return {
    ...original,
    sendVersionedUserMessage: commandMocks.sendVersionedUserMessage,
    updateChatParams: commandMocks.updateChatParams,
  };
});

const handlers = [
  goodCaps,
  goodUser,
  goodPrompts,
  noTools,
  noCommandPreview,
  noCompletions,
  goodPing,
  emptyTrajectories,
  trajectorySave,
  http.get("*/v1/chat-modes", () =>
    HttpResponse.json({ modes: [], errors: [] }),
  ),
  http.post("*/v1/chats/:id/commands", () =>
    HttpResponse.json({ status: "queued" }),
  ),
  http.get("*/v1/providers/:provider/quota", () =>
    HttpResponse.json({ available: false }),
  ),
  http.get("*/v1/worktrees", () =>
    HttpResponse.json({
      project_hash: "test",
      source_workspace_root: "/tmp/refact-test",
      worktrees: [],
    }),
  ),
];

const engineConfigState = {
  config: {
    host: "web" as const,
    themeProps: {},
    lspPort: 8001,
    lspUrl: "http://127.0.0.1:8001",
  },
};

function chatState() {
  const chat = createDefaultChatState();
  const id = chat.current_thread_id;
  chat.threads[id].settings_revision = "r0";
  chat.threads[id].admission_window = WINDOW;
  chat.threads[id].thread = {
    ...chat.threads[id].thread,
    model: "openai/gpt-4o",
  };
  return chat;
}

const Harness: React.FC = () => {
  const { submit } = useChatActions();
  return (
    <ChatForm
      onSubmit={(value, policy) => {
        void submit(value, policy === "immediate").catch(() => undefined);
      }}
    />
  );
};

const TICKET = "0b9a3f5e-1c2d-4e6f-8a7b-9c0d1e2f3a4b";
const LATE_TICKET = "0b9a3f5e-1c2d-4e6f-8a7b-9c0d1e2f3a4c";
const FOREIGN_TICKET = "0b9a3f5e-1c2d-4e6f-8a7b-9c0d1e2f3a4d";

function context(patch: Partial<StagedAppContext> = {}): StagedAppContext {
  return {
    id: TICKET,
    app_id: "board",
    binding_id: "binding-1",
    revision: "r1",
    title: "Selected card",
    text: "Card body",
    ...patch,
  };
}

function sentContent(call: number): string {
  const content = commandMocks.sendVersionedUserMessage.mock.calls[call]?.[1];
  if (typeof content !== "string") throw new Error("expected text content");
  return content;
}

function sentIds(call: number): unknown {
  return (
    commandMocks.sendVersionedUserMessage.mock.calls[call]?.[4] as
      | { appContextIds?: unknown }
      | undefined
  )?.appContextIds;
}

const stores: import("../../app/store").AppStore[] = [];
afterEach(() => {
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
});

describe("ChatForm app context staging", () => {
  beforeEach(() => {
    server.use(...handlers);
    catalogEventBus({
      "catalog.caps": {
        schema_version: 1,
        sections: { caps: STUB_CAPS_RESPONSE },
      },
    });
    commandMocks.sendVersionedUserMessage.mockReset();
    commandMocks.sendVersionedUserMessage.mockResolvedValue({
      status: "queued",
    });
  });

  test("shows a chip with preview, preserves the draft, and sends a marked block", async () => {
    const { user, store } = render(<Harness />, {
      preloadedState: { chat: chatState(), ...engineConfigState },
    });
    act(() => {
      store.dispatch(startEventBus());
    });
    stores.push(store);
    const id = store.getState().chat.current_thread_id;
    const textarea = screen.getByTestId("chat-form-textarea");
    await user.type(textarea, "my draft");

    act(() => {
      store.dispatch(appContextStaged({ chatId: id, context: context() }));
    });
    expect(textarea).toHaveValue("my draft");

    const chip = await screen.findByRole("button", {
      name: "Preview app context: Selected card",
    });
    await user.click(chip);
    expect(await screen.findByText("Card body")).toBeInTheDocument();
    await user.keyboard("{Escape}");

    await user.click(screen.getByLabelText("Send message"));
    await waitFor(() =>
      expect(commandMocks.sendVersionedUserMessage).toHaveBeenCalledTimes(1),
    );
    const text = sentContent(0);
    expect(text.trim()).toBe("my draft");
    expect(text).not.toContain("Card body");
    expect(sentIds(0)).toEqual([TICKET]);

    await waitFor(() =>
      expect(store.getState().apps.stagedByChat[id]).toEqual([]),
    );
    await waitFor(() =>
      expect(screen.getByTestId("chat-form-textarea")).toHaveValue(""),
    );
  });

  test("a failed send retains the chip and the same snapshot revision", async () => {
    commandMocks.sendVersionedUserMessage.mockRejectedValueOnce(
      new Error("offline"),
    );
    const { user, store } = render(<Harness />, {
      preloadedState: { chat: chatState(), ...engineConfigState },
    });
    act(() => {
      store.dispatch(startEventBus());
    });
    stores.push(store);
    const id = store.getState().chat.current_thread_id;
    act(() => {
      store.dispatch(appContextStaged({ chatId: id, context: context() }));
    });

    await user.type(screen.getByTestId("chat-form-textarea"), "try{Enter}");
    await waitFor(() =>
      expect(commandMocks.sendVersionedUserMessage).toHaveBeenCalledTimes(1),
    );
    expect(store.getState().apps.stagedByChat[id]).toEqual([context()]);
    expect(
      screen.getByRole("button", {
        name: "Preview app context: Selected card",
      }),
    ).toBeInTheDocument();

    await user.type(screen.getByTestId("chat-form-textarea"), "again{Enter}");
    await waitFor(() =>
      expect(commandMocks.sendVersionedUserMessage).toHaveBeenCalledTimes(2),
    );
    expect(sentIds(1)).toEqual([TICKET]);
    expect(sentContent(1)).not.toContain("Card body");
    await waitFor(() =>
      expect(store.getState().apps.stagedByChat[id]).toEqual([]),
    );
  });

  test("restaging a newer revision during the send keeps the new chip", async () => {
    let release: () => void = () => undefined;
    commandMocks.sendVersionedUserMessage.mockImplementationOnce(
      () =>
        new Promise<{ status: "queued" }>((resolve) => {
          release = () => resolve({ status: "queued" });
        }),
    );
    const { user, store } = render(<Harness />, {
      preloadedState: { chat: chatState(), ...engineConfigState },
    });
    act(() => {
      store.dispatch(startEventBus());
    });
    stores.push(store);
    const id = store.getState().chat.current_thread_id;
    act(() => {
      store.dispatch(appContextStaged({ chatId: id, context: context() }));
    });
    await user.type(screen.getByTestId("chat-form-textarea"), "go{Enter}");
    await waitFor(() =>
      expect(commandMocks.sendVersionedUserMessage).toHaveBeenCalledTimes(1),
    );

    act(() => {
      store.dispatch(
        appContextStaged({
          chatId: id,
          context: context({ revision: "r2", text: "Newer body" }),
        }),
      );
      store.dispatch(
        appContextStaged({
          chatId: id,
          context: context({ id: LATE_TICKET, text: "Late" }),
        }),
      );
    });
    await act(async () => {
      release();
      await Promise.resolve();
    });

    await waitFor(() =>
      expect(
        store.getState().apps.stagedByChat[id]?.map((item) => item.id),
      ).toEqual([TICKET, LATE_TICKET]),
    );
    expect(store.getState().apps.stagedByChat[id]?.[0]?.revision).toBe("r2");
  });

  test("a chip in another chat is isolated and removable chips are not sent", async () => {
    const { user, store } = render(<Harness />, {
      preloadedState: { chat: chatState(), ...engineConfigState },
    });
    act(() => {
      store.dispatch(startEventBus());
    });
    stores.push(store);
    const id = store.getState().chat.current_thread_id;
    act(() => {
      store.dispatch(
        appContextStaged({
          chatId: "other-chat",
          context: context({ id: FOREIGN_TICKET }),
        }),
      );
      store.dispatch(appContextStaged({ chatId: id, context: context() }));
    });
    expect(
      screen.queryByRole("button", { name: /Preview app context/ }),
    ).toBeInTheDocument();

    await user.click(
      screen.getByRole("button", { name: "Remove app context: Selected card" }),
    );
    expect(store.getState().apps.stagedByChat[id]).toEqual([]);
    expect(store.getState().apps.stagedByChat["other-chat"]).toHaveLength(1);

    await user.type(screen.getByTestId("chat-form-textarea"), "plain{Enter}");
    await waitFor(() =>
      expect(commandMocks.sendVersionedUserMessage).toHaveBeenCalledTimes(1),
    );
    expect(sentIds(0)).toBeUndefined();
    expect(store.getState().apps.stagedByChat["other-chat"]).toHaveLength(1);
    store.dispatch(
      appContextRemoved({ chatId: "other-chat", id: FOREIGN_TICKET }),
    );
  });

  test("staged context lets an otherwise empty composer send", async () => {
    const { user, store } = render(<Harness />, {
      preloadedState: { chat: chatState(), ...engineConfigState },
    });
    act(() => {
      store.dispatch(startEventBus());
    });
    stores.push(store);
    const id = store.getState().chat.current_thread_id;
    act(() => {
      store.dispatch(appContextStaged({ chatId: id, context: context() }));
    });
    await user.click(await screen.findByLabelText("Send message"));
    await waitFor(() =>
      expect(commandMocks.sendVersionedUserMessage).toHaveBeenCalledTimes(1),
    );
    expect(sentContent(0).trim()).toBe("");
    expect(sentIds(0)).toEqual([TICKET]);
  });
});
