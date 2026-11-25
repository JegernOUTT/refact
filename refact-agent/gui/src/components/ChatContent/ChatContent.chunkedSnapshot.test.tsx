import { afterEach, describe, expect, it, vi } from "vitest";
import type { UnknownAction } from "@reduxjs/toolkit";
import { setUpStore } from "../../app/store";
import { registerVisibleChatMount } from "../../features/Connection";
import { useAllChatsSubscription } from "../../hooks/useAllChatsSubscription";
import { createDefaultChatState, render, screen } from "../../utils/test-utils";
import { ChatContent } from "./ChatContent";
import { act as rawAct } from "@testing-library/react";
import {
  chatSnapshot,
  chunkSnapshot,
  mockChatBus,
} from "../../__tests__/chatBusFixture";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import type { act as ReactAct } from "react-dom/test-utils";

const act = rawAct as typeof ReactAct;

const MESSAGE_COUNT = 60;
const SubscribedChat = () => {
  useAllChatsSubscription();
  return (
    <ChatContent onRetry={() => undefined} onStopStreaming={() => undefined} />
  );
};

describe("ChatContent with a chunked snapshot", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("renders the message list right after the snapshot is applied, without further store actions", async () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    chat.threads[chatId].snapshot_received = false;
    const bus = mockChatBus();
    const store = setUpStore({
      chat,
      config: {
        host: "web",
        lspPort: 0,
        lspUrl: "http://fixture.test",
        themeProps: {},
      },
    });
    const actionsAfterSnapshot: string[] = [];
    let snapshotApplied = false;
    let listRendered = false;
    const dispatch = store.dispatch;
    store.dispatch = ((action: UnknownAction) => {
      const result = dispatch(action);
      if (snapshotApplied && !listRendered && typeof action === "object") {
        actionsAfterSnapshot.push(action.type);
      }
      if (
        typeof action === "object" &&
        action.type === "chatThread/applyChatEvent" &&
        (action.payload as { type?: string }).type === "snapshot"
      ) {
        snapshotApplied = true;
      }
      return result;
    }) as typeof store.dispatch;
    store.dispatch(registerVisibleChatMount({ chatId }));

    store.dispatch(startEventBus());
    const view = render(<SubscribedChat />, { store });
    await vi.waitFor(() =>
      expect(store.getState().eventBus.status).toBe("connected"),
    );
    const frames = chunkSnapshot(
      {
        ...chatSnapshot(chatId),
        messages: Array.from({ length: MESSAGE_COUNT }, (_, i) =>
          i % 2 === 0
            ? { role: "user", content: `question ${i}`, message_id: `m-${i}` }
            : {
                role: "assistant",
                content: `answer ${i}`,
                message_id: `m-${i}`,
              },
        ),
      },
      bus.meta(chatId, "0"),
      256,
    );
    await act(async () => {
      for (const frame of frames.slice(0, -1)) bus.emit(frame);
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(snapshotApplied).toBe(false);
    expect(screen.queryAllByTestId("chat-virtuoso-item")).toHaveLength(0);
    bus.emit(frames[frames.length - 1]);

    const firstItems = await screen.findAllByTestId("chat-virtuoso-item");
    listRendered = true;
    expect(snapshotApplied).toBe(true);
    expect(firstItems.length).toBeGreaterThan(0);
    expect(screen.getByText("question 0")).toBeInTheDocument();
    expect(screen.getByText(`answer ${MESSAGE_COUNT - 1}`)).toBeInTheDocument();
    expect(screen.queryByTestId("chat-loading")).not.toBeInTheDocument();
    expect(
      actionsAfterSnapshot.filter(
        (type) =>
          !type.startsWith("connection/") &&
          !type.includes("/subscriptions/") &&
          !type.includes("/executeQuery/"),
      ),
    ).toEqual([]);
    view.unmount();
    store.dispatch(stopEventBus());
  });
});
