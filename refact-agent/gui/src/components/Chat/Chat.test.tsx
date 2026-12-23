import { useRef } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  act as rawAct,
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  waitFor,
} from "../../utils/test-utils";
import type { act as ReactAct } from "react-dom/test-utils";
import { setUpStore } from "../../app/store";
import { chatSnapshot, mockChatBus } from "../../__tests__/chatBusFixture";
import { useAllChatsSubscription } from "../../hooks/useAllChatsSubscription";
import { setEventBusAccount } from "../../services/refact/eventBus/account";
import {
  eventBusSlice,
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import { hydrateHistoryFromMeta } from "../../features/History/historySlice";
import {
  applyChatEvent,
  newOrdinaryChat,
  selectRuntimeById,
  switchToThread,
} from "../../features/Chat/Thread";
import { setApiKey, setThemeMode } from "../../features/Config/configSlice";
import { selectVisibleChatMountIds } from "../../features/Connection";
import { PaneSurfaceActivityProvider } from "../../features/Workspace/PaneHeaderContext";
import { Chat } from "./Chat";
import { useBottomDockClearance } from "./useBottomDockClearance";

const act = rawAct as typeof ReactAct;

function ChatView() {
  return (
    <Chat
      host="web"
      tabbed={false}
      unCalledTools={false}
      backFromChat={() => undefined}
      maybeSendToSidebar={undefined}
    />
  );
}

function SubscribedChat() {
  useAllChatsSubscription();
  return <ChatView />;
}

function userSnapshot(id: string, content: string) {
  return {
    ...chatSnapshot(id),
    messages: [{ role: "user" as const, content, message_id: "m1" }],
  };
}

async function startEdit(
  user: ReturnType<typeof render>["user"],
  text: string,
) {
  await user.click(screen.getByRole("button", { name: "Message actions" }));
  await user.click(screen.getByRole("button", { name: "Edit message" }));
  expect(screen.getByText("Editing a previous message")).toBeInTheDocument();
  fireEvent.change(screen.getByTestId("chat-form-textarea"), {
    target: { value: text },
  });
  expect(screen.getByTestId("chat-form-textarea")).toHaveValue(text);
}

it("registers only active chat surfaces and standalone mounts as visible", () => {
  const chat = createDefaultChatState();
  const store = setUpStore({ chat });
  const surface = (active: boolean) => (
    <PaneSurfaceActivityProvider active={active}>
      <ChatView />
    </PaneSurfaceActivityProvider>
  );
  const view = render(surface(false), { store });
  const visible = () => selectVisibleChatMountIds(store.getState());
  expect(visible()).toEqual([]);
  view.rerender(surface(true));
  expect(visible()).toEqual([chat.current_thread_id]);
  view.rerender(surface(false));
  expect(visible()).toEqual([]);
  view.rerender(<ChatView />);
  expect(visible()).toEqual([chat.current_thread_id]);
  view.unmount();
  expect(visible()).toEqual([]);
});

it("stays mounted when the theme changes, but not for another API key", () => {
  const store = setUpStore({ chat: createDefaultChatState() });
  render(<ChatView />, { store });
  const composer = screen.getByTestId("chat-form-textarea");
  act(() => {
    store.dispatch(setThemeMode("light"));
  });
  expect(screen.getByTestId("chat-form-textarea")).toBe(composer);
  act(() => {
    store.dispatch(setApiKey("another-key"));
  });
  expect(screen.getByTestId("chat-form-textarea")).not.toBe(composer);
});

describe("member transcript admission", () => {
  afterEach(() => {
    Reflect.deleteProperty(document, "visibilityState");
    vi.unstubAllGlobals();
    setEventBusAccount(null);
  });

  it("keeps drafts editable without a bus baseline", () => {
    setEventBusAccount({ id: "member", role: "user" });
    const store = setUpStore();
    store.dispatch(newOrdinaryChat());
    render(<SubscribedChat />, { store });
    expect(screen.getByTestId("chat-form-textarea")).toBeInTheDocument();
  });

  it("masks the chat during readmission, restoring its edit unless access was denied", async () => {
    setEventBusAccount({ id: "member", role: "user" });
    const chat = createDefaultChatState();
    const id = chat.current_thread_id;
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
    const listEntry = hydrateHistoryFromMeta([
      {
        id,
        title: "Existing chat",
        model: "fixture-model",
        mode: "agent",
        session_state: "idle",
        created_at: "2026-01-01",
        updated_at: "2026-01-01",
        message_count: 1,
        total_lines_added: 0,
        total_lines_removed: 0,
        tasks_total: 0,
        tasks_done: 0,
        tasks_failed: 0,
      },
    ]);
    store.dispatch(listEntry);
    const visibility = (value: DocumentVisibilityState) => {
      Object.defineProperty(document, "visibilityState", {
        configurable: true,
        value,
      });
      act(() => {
        document.dispatchEvent(new Event("visibilitychange"));
      });
    };
    const subscribed = () =>
      bus.controls.at(-1)?.replace?.some((key) => key.topic === "chat.thread");
    const show = async (content: string) => {
      bus.chat(userSnapshot(id, content), "0");
      expect(await screen.findByText(content)).toBeInTheDocument();
      expect(screen.getByTestId("chat-form-textarea")).toBeInTheDocument();
    };
    store.dispatch(startEventBus());
    const view = render(<SubscribedChat />, { store });
    try {
      await waitFor(() => expect(subscribed()).toBe(true));
      await show("Original private transcript");
      bus.end();
      await waitFor(() => expect(bus.streams).toHaveLength(2));
      await waitFor(() =>
        expect(store.getState().eventBus.status).toBe("connected"),
      );
      expect(screen.queryByText("Original private transcript")).toBeNull();
      await show("Reconnected private transcript");
      const draft = "Unsaved replacement, not present in the transcript";
      await startEdit(view.user, draft);
      visibility("hidden");
      await waitFor(() => expect(subscribed()).toBe(false));
      visibility("visible");
      await waitFor(() => expect(subscribed()).toBe(true));
      expect(screen.queryByText("Reconnected private transcript")).toBeNull();
      expect(screen.queryByTestId("chat-form-textarea")).toBeNull();
      await show("Updated private transcript");
      expect(
        screen.getByText("Editing a previous message"),
      ).toBeInTheDocument();
      expect(screen.getByTestId("chat-form-textarea")).toHaveValue(draft);
      visibility("hidden");
      await waitFor(() => expect(subscribed()).toBe(false));
      bus.rejectAdmission(id, "unauthorized");
      visibility("visible");
      expect(screen.queryByText("Updated private transcript")).toBeNull();
      expect(
        await screen.findByText("This chat is not shared with you"),
      ).toBeVisible();
      expect(screen.queryByTestId("chat-form-textarea")).toBeNull();
      expect(selectRuntimeById(store.getState(), id)?.thread.messages).toEqual(
        [],
      );
      visibility("hidden");
      const controlsBeforeRegrant = bus.controls.length;
      act(() => {
        store.dispatch(listEntry);
      });
      visibility("visible");
      await waitFor(() =>
        expect(
          bus.controls
            .slice(controlsBeforeRegrant)
            .some(
              (control) =>
                control.replace?.some((key) => key.topic === "chat.thread"),
            ),
        ).toBe(true),
      );
      await show("Readmitted private transcript");
      expect(screen.queryByText("Editing a previous message")).toBeNull();
      expect(screen.getByTestId("chat-form-textarea")).toHaveValue("");
    } finally {
      view.unmount();
      store.dispatch(stopEventBus());
    }
  });

  it.each(["account", "role", "chat"] as const)(
    "discards edits when the %s changes",
    async (boundary) => {
      setEventBusAccount({ id: "member", role: "user" });
      const chat = createDefaultChatState();
      const id = chat.current_thread_id;
      const store = setUpStore({ chat });
      store.dispatch(
        eventBusSlice.actions.statusChanged({ status: "connected" }),
      );
      store.dispatch(applyChatEvent(userSnapshot(id, "Original message")));
      const { user } = render(<ChatView />, { store });
      await startEdit(user, "Discard this unsaved edit");

      act(() => {
        const next = boundary === "chat" ? "another-chat" : id;
        if (boundary === "account")
          setEventBusAccount({ id: "another-member", role: "user" });
        if (boundary === "role")
          setEventBusAccount({ id: "member", role: "admin" });
        store.dispatch(applyChatEvent(userSnapshot(next, "Next message")));
        if (boundary === "chat") store.dispatch(switchToThread({ id: next }));
      });

      expect(screen.getByText("Next message")).toBeInTheDocument();
      expect(screen.queryByText("Editing a previous message")).toBeNull();
      expect(screen.getByTestId("chat-form-textarea")).toHaveValue("");
    },
  );
});

type ResizeObserverMock = {
  callback: ResizeObserverCallback;
  disconnect: ReturnType<typeof vi.fn>;
  observe: ReturnType<typeof vi.fn>;
  unobserve: ReturnType<typeof vi.fn>;
};

function BottomDockHarness() {
  const dockRef = useRef<HTMLDivElement>(null);
  useBottomDockClearance(dockRef);
  return (
    <div data-testid="chat-root">
      <div ref={dockRef} data-testid="bottom-dock" />
    </div>
  );
}

describe("Chat bottom dock clearance", () => {
  let dockHeight = 0;
  let offsetHeightSpy: ReturnType<typeof vi.spyOn>;
  let resizeObservers: ResizeObserverMock[];

  beforeEach(() => {
    resizeObservers = [];
    offsetHeightSpy = vi
      .spyOn(HTMLElement.prototype, "offsetHeight", "get")
      .mockImplementation(function measuredOffsetHeight(this: HTMLElement) {
        return this.dataset.testid === "bottom-dock" ? dockHeight : 0;
      });
    vi.stubGlobal(
      "ResizeObserver",
      vi.fn((callback: ResizeObserverCallback) => {
        const observer: ResizeObserverMock = {
          callback,
          disconnect: vi.fn(),
          observe: vi.fn(),
          unobserve: vi.fn(),
        };
        resizeObservers.push(observer);
        return observer;
      }),
    );
  });

  afterEach(() => {
    offsetHeightSpy.mockRestore();
    vi.unstubAllGlobals();
  });

  it("measures composer-only clearance before paint", () => {
    dockHeight = 84;
    render(<BottomDockHarness />);

    expect(
      screen
        .getByTestId("chat-root")
        .style.getPropertyValue("--rf-composer-clearance"),
    ).toBe("84px");
    expect(resizeObservers).toHaveLength(1);
    expect(resizeObservers[0]?.observe).toHaveBeenCalledWith(
      screen.getByTestId("bottom-dock"),
    );
  });

  it("tracks collapsed and expanded terminal plus composer heights", () => {
    dockHeight = 108;
    const view = render(<BottomDockHarness />);
    const root = screen.getByTestId("chat-root");

    expect(root.style.getPropertyValue("--rf-composer-clearance")).toBe(
      "108px",
    );

    dockHeight = 336;
    resizeObservers[0]?.callback([], {} as ResizeObserver);
    expect(root.style.getPropertyValue("--rf-composer-clearance")).toBe(
      "336px",
    );

    dockHeight = 108;
    resizeObservers[0]?.callback([], {} as ResizeObserver);
    expect(root.style.getPropertyValue("--rf-composer-clearance")).toBe(
      "108px",
    );

    view.unmount();
    expect(resizeObservers[0]?.disconnect).toHaveBeenCalledOnce();
  });
});
