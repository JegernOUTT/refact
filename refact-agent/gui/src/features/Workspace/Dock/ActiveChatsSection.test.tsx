import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { ChatActivity } from "../../../services/refact/trajectories";
import { server } from "../../../utils/mockServer";
import {
  createDefaultChatState,
  render,
  screen,
  waitFor,
} from "../../../utils/test-utils";
import { setBackendStatus } from "../../Connection";
import { setBrowserOnline } from "../../Connection/connectionSlice";
import { setApiKey, updateConfig } from "../../Config/configSlice";
import { activityBusFixture, activityTestConfig } from "../activitySse.fixture";
import {
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";
import type { AppStore } from "../../../app/store";
import { openTab, setDockOpen, setDockSection } from "../workspaceSlice";
import { ActiveChatsSectionView } from "./ActiveChatsSection";
import { activeChatReasons, buildActiveChatEntries } from "./activeChatsModel";
import { Dock } from "./Dock";

const originalMatchMedia = window.matchMedia;
const dockRenderOptions = { preloadedState: { config: activityTestConfig } };

function activity(overrides: Partial<ChatActivity>): ChatActivity {
  return {
    id: "chat",
    title: "Chat",
    updated_at_ms: 1_000,
    session_state: null,
    recovery_state: null,
    schedule_count: 0,
    paused_schedule_count: 0,
    ...overrides,
  };
}

function mockNarrow(narrow: boolean) {
  Object.defineProperty(window, "matchMedia", {
    configurable: true,
    value: vi.fn(
      (query: string): MediaQueryList => ({
        matches: narrow && query === "(max-width: 767px)",
        media: query,
        onchange: null,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
        addListener: vi.fn(),
        removeListener: vi.fn(),
        dispatchEvent: vi.fn(),
      }),
    ),
  });
}

let busStore: AppStore | undefined;
function start(store: AppStore) {
  busStore = store;
  act(() => {
    store.dispatch(startEventBus());
  });
}

afterEach(() => {
  if (busStore)
    act(() => {
      busStore?.dispatch(stopEventBus());
    });
  busStore = undefined;
  Object.defineProperty(window, "matchMedia", {
    configurable: true,
    value: originalMatchMedia,
  });
  vi.restoreAllMocks();
});

describe("activeChatsModel", () => {
  it("maps engine states to semantic reasons", () => {
    expect(
      activeChatReasons(activity({ session_state: "generating" })),
    ).toEqual(["streaming"]);
    expect(
      activeChatReasons(activity({ session_state: "executing_tools" })),
    ).toEqual(["working"]);
    expect(
      activeChatReasons(activity({ recovery_state: "attempting" })),
    ).toEqual(["recovering"]);
    expect(activeChatReasons(activity({ recovery_state: "waiting" }))).toEqual([
      "recovering",
    ]);
    expect(
      activeChatReasons(activity({ recovery_state: "needs_action" })),
    ).toEqual(["needs_attention"]);
    expect(
      activeChatReasons(activity({ recovery_state: "exhausted" })),
    ).toEqual(["needs_attention"]);
    expect(
      activeChatReasons(
        activity({ schedule_count: 2, paused_schedule_count: 1 }),
      ),
    ).toEqual(["scheduled", "schedule_paused"]);
    expect(
      activeChatReasons(
        activity({ schedule_count: 1, paused_schedule_count: 1 }),
      ),
    ).toEqual(["schedule_paused"]);
    expect(
      activeChatReasons(
        activity({ session_state: "idle", recovery_state: "succeeded" }),
      ),
    ).toEqual([]);
  });

  it("keeps one row per chat, attention first, then most recent", () => {
    const entries = buildActiveChatEntries(
      [
        activity({ id: "a", session_state: "generating", updated_at_ms: 5 }),
        activity({ id: "b", schedule_count: 1, updated_at_ms: 9 }),
        activity({ id: "c", recovery_state: "needs_action", updated_at_ms: 1 }),
        activity({
          id: "a",
          session_state: "generating",
          schedule_count: 1,
          updated_at_ms: 7,
        }),
        activity({ id: "idle", session_state: "idle", updated_at_ms: 99 }),
      ],
      100,
    );
    expect(entries.map((entry) => entry.id)).toEqual(["c", "a", "b"]);
    expect(entries[1].reasons).toEqual(["streaming", "scheduled"]);
  });
});

describe("ActiveChatsSectionView", () => {
  const noop = () => undefined;

  it("shows loading, empty, and error states with retry", async () => {
    const onRetry = vi.fn();
    const view = render(
      <ActiveChatsSectionView
        entries={[]}
        isError={false}
        isFetching={false}
        isLoading
        isStale={false}
        onOpenChat={noop}
        onRetry={onRetry}
      />,
    );
    expect(screen.getByLabelText("Loading active chats")).toBeInTheDocument();

    view.rerender(
      <ActiveChatsSectionView
        entries={[]}
        isError={false}
        isFetching={false}
        isLoading={false}
        isStale={false}
        onOpenChat={noop}
        onRetry={onRetry}
      />,
    );
    expect(screen.getByText("No active chats")).toBeInTheDocument();

    view.rerender(
      <ActiveChatsSectionView
        entries={[]}
        isError
        isFetching={false}
        isLoading={false}
        isStale={false}
        onOpenChat={noop}
        onRetry={onRetry}
      />,
    );
    expect(screen.getByRole("alert")).toHaveTextContent(
      "Active chats unavailable",
    );
    await view.user.click(screen.getByRole("button", { name: "Retry" }));
    expect(onRetry).toHaveBeenCalledTimes(1);
  });

  it("keeps last known rows visible with a truthful stale notice", () => {
    render(
      <ActiveChatsSectionView
        entries={buildActiveChatEntries([
          activity({ id: "a", title: "Alpha", session_state: "generating" }),
        ])}
        isError
        isFetching={false}
        isLoading={false}
        isStale
        onOpenChat={noop}
        onRetry={noop}
      />,
    );
    expect(screen.getByRole("status")).toHaveTextContent(
      "Showing last known activity",
    );
    expect(
      screen.getByRole("button", { name: "Alpha — Streaming" }),
    ).toBeInTheDocument();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("labels offline staleness truthfully without a retry", () => {
    render(
      <ActiveChatsSectionView
        entries={buildActiveChatEntries([
          activity({ id: "a", title: "Alpha", session_state: "generating" }),
        ])}
        isError={false}
        isFetching={false}
        isLoading={false}
        isStale
        staleReason="offline"
        onOpenChat={noop}
        onRetry={noop}
      />,
    );
    expect(screen.getByRole("status")).toHaveTextContent(
      "Showing last known activity; engine is offline.",
    );
    expect(screen.getByRole("status")).not.toHaveTextContent("refresh failed");
    expect(screen.queryByRole("button", { name: "Retry" })).toBeNull();
  });

  it("renders every reason label on a single chat row", async () => {
    const onOpenChat = vi.fn();
    const view = render(
      <ActiveChatsSectionView
        entries={buildActiveChatEntries([
          activity({
            id: "multi",
            title: "Multi",
            recovery_state: "attempting",
            schedule_count: 2,
            paused_schedule_count: 1,
          }),
        ])}
        isError={false}
        isFetching={false}
        isLoading={false}
        isStale={false}
        onOpenChat={onOpenChat}
        onRetry={noop}
      />,
    );
    const rows = screen.getAllByTestId("active-chat-row");
    expect(rows).toHaveLength(1);
    expect(rows[0]).toHaveTextContent("Recovering");
    expect(rows[0]).toHaveTextContent("Scheduled");
    expect(rows[0]).toHaveTextContent("Schedule paused");
    await view.user.click(rows[0]);
    expect(onOpenChat).toHaveBeenCalledWith("multi");
  });
});

describe("Active chats dock section", () => {
  it("never shows stale activity after switching endpoint or auth", async () => {
    mockNarrow(false);
    const bus = activityBusFixture();
    server.use(...bus.handlers);
    const view = render(<Dock />, {
      preloadedState: { config: { ...activityTestConfig, apiKey: "key-a" } },
    });
    view.store.dispatch(setDockSection("activity"));
    view.store.dispatch(setDockOpen(true));
    start(view.store);
    const waitForActivityInterest = (count: number) =>
      waitFor(() =>
        expect(
          bus.controls.filter(
            (control) =>
              control.replace?.some((key) => key.topic === "chat.activity"),
          ),
        ).toHaveLength(count),
      );
    await waitForActivityInterest(1);
    bus.activity([
      activity({ id: "old", title: "Old chat", schedule_count: 1 }),
    ]);
    await screen.findByRole("button", { name: "Old chat — Scheduled" });
    expect(bus.requests[0].headers.get("authorization")).toBe("Bearer key-a");

    act(() => {
      view.store.dispatch(setApiKey("key-b"));
    });
    expect(
      screen.queryByRole("button", { name: "Old chat — Scheduled" }),
    ).toBeNull();
    await waitForActivityInterest(2);
    expect(bus.requests[1].headers.get("authorization")).toBe("Bearer key-b");
    bus.activity([
      activity({ id: "new", title: "New chat", schedule_count: 1 }),
    ]);
    await screen.findByRole("button", { name: "New chat — Scheduled" });

    act(() => {
      view.store.dispatch(
        updateConfig({ dev: false, lspUrl: "http://127.0.0.1:8123" }),
      );
    });
    expect(
      screen.queryByRole("button", { name: "New chat — Scheduled" }),
    ).toBeNull();
    await waitForActivityInterest(3);
    expect(bus.requests[2].url).toContain("127.0.0.1:8123");
    expect(
      bus.requests.slice(0, 2).every((request) => request.signal.aborted),
    ).toBe(true);
  });

  it("never claims no active chats while offline without data", async () => {
    mockNarrow(false);
    const activityRequest = vi.fn(() => HttpResponse.error());
    server.use(http.get("*/v1/chats/activity", activityRequest));
    const view = render(<Dock />, dockRenderOptions);
    view.store.dispatch(setBrowserOnline(false));
    view.store.dispatch(setDockSection("activity"));
    view.store.dispatch(setDockOpen(true));

    expect(await screen.findByText("Engine offline")).toBeInTheDocument();
    expect(screen.queryByText("No active chats")).toBeNull();
    expect(screen.queryByText("Active chats unavailable")).toBeNull();
    expect(activityRequest).not.toHaveBeenCalled();
  });

  it("does not label offline cached activity as a failed refresh", async () => {
    mockNarrow(false);
    const bus = activityBusFixture([
      activity({ id: "s", title: "Streamer", session_state: "generating" }),
    ]);
    server.use(...bus.handlers);
    const view = render(<Dock />, dockRenderOptions);
    view.store.dispatch(setDockSection("activity"));
    view.store.dispatch(setDockOpen(true));
    start(view.store);
    await screen.findByRole("button", { name: "Streamer — Streaming" });
    expect(screen.queryByText(/Showing last known activity/)).toBeNull();

    view.store.dispatch(setBrowserOnline(false));
    expect(await screen.findByRole("status")).toHaveTextContent(
      "engine is offline",
    );
    expect(screen.getByRole("status")).not.toHaveTextContent("refresh failed");
    expect(
      screen.getByRole("button", { name: "Streamer — Streaming" }),
    ).toBeInTheDocument();
  });

  it("opens an unopened chat cold from the engine feed and closes the narrow Sheet", async () => {
    mockNarrow(true);
    const coldId = "cold-active-chat";
    let metadataReads = 0;
    const bus = activityBusFixture([
      activity({
        id: coldId,
        title: "Cold streaming chat",
        session_state: "generating",
      }),
    ]);
    server.use(
      ...bus.handlers,
      http.get(`*/v1/trajectories/${coldId}`, () => {
        metadataReads += 1;
        return HttpResponse.json({
          id: coldId,
          title: "Cold streaming chat",
          model: "",
          mode: "AGENT",
          tool_use: "agent",
        });
      }),
    );
    const chat = createDefaultChatState();
    const parentId = chat.current_thread_id;
    const view = render(<Dock />, {
      preloadedState: {
        chat,
        config: { ...activityTestConfig, apiKey: "scoped-key" },
      },
    });
    view.store.dispatch(setBackendStatus({ status: "online" }));
    view.store.dispatch(openTab(`chat:${parentId}`));
    view.store.dispatch(setDockSection("activity"));
    view.store.dispatch(setDockOpen(true));

    start(view.store);
    const row = await screen.findByRole("button", {
      name: "Cold streaming chat — Streaming",
    });
    expect(bus.requests[0].headers.get("authorization")).toBe(
      "Bearer scoped-key",
    );
    expect(view.store.getState().chat.threads[coldId]).toBeUndefined();
    await view.user.click(row);

    await waitFor(() =>
      expect(view.store.getState().chat.current_thread_id).toBe(coldId),
    );
    expect(metadataReads).toBe(1);
    expect(view.store.getState().workspace.dock?.open).toBe(false);
  });

  it("shows an unavailable projection and retries on the same bus", async () => {
    mockNarrow(false);
    const bus = activityBusFixture();
    server.use(...bus.handlers);
    const view = render(<Dock />, dockRenderOptions);
    view.store.dispatch(setDockSection("activity"));
    view.store.dispatch(setDockOpen(true));
    start(view.store);
    await waitFor(() =>
      expect(
        bus.controls.some(
          (control) =>
            control.replace?.some((key) => key.topic === "chat.activity"),
        ),
      ).toBe(true),
    );
    bus.push({
      topic: "chat.activity",
      type: "unavailable",
      payload: { code: "unavailable" },
    });
    expect(
      await screen.findByText("Active chats unavailable"),
    ).toBeInTheDocument();
    await view.user.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() =>
      expect(
        bus.controls.some(
          (control) =>
            control.reset?.some((key) => key.topic === "chat.activity"),
        ),
      ).toBe(true),
    );
    bus.activity([
      activity({ id: "sched", title: "Nightly", schedule_count: 1 }),
    ]);
    expect(
      await screen.findByRole("button", { name: "Nightly — Scheduled" }),
    ).toBeInTheDocument();
    expect(bus.requests).toHaveLength(1);
    expect(screen.queryByText("Active chats unavailable")).toBeNull();
    expect(screen.queryByText(/Showing last known activity/)).toBeNull();
  });
});
