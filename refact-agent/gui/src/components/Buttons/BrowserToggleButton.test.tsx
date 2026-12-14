import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { describe, expect, it, onTestFinished, vi } from "vitest";
import {
  browserEventBus,
  browserStatusKey,
} from "../../__fixtures__/browserEventBus";
import { BrowserDockPanel } from "../../features/Browser/BrowserDockPanel";
import {
  browserStatusInterest,
  openBrowserTabForChat,
  selectBrowserStatusProjection,
  selectProjectBrowserStatus,
} from "../../features/Browser/browserViews";
import { setEventBusAccount } from "../../services/refact/eventBus/account";
import { requestBusTopicReset } from "../../services/refact/eventBus/store";
import { server } from "../../utils/mockServer";
import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  waitFor,
} from "../../utils/test-utils";
import {
  openTab,
  selectBrowserViewOwners,
  selectVisibleSurfaceKeys,
  showBrowserTabForChat,
} from "../../features/Workspace/workspaceSlice";
import { BrowserToggleButton } from "./BrowserToggleButton";

const tab = (tabId: string, fields: Record<string, unknown>) => ({
  tab_id: tabId,
  url: "about:blank",
  title: "",
  active: false,
  name: null,
  opened_by_chat: null,
  last_chat: null,
  last_used_ms: null,
  ...fields,
});

function setup(tabs: (chatId: string) => ReturnType<typeof tab>[]) {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const requests: unknown[] = [];
  const status = () => ({
    project_id: "test-project",
    running: true,
    connected: true,
    runtime_id: "runtime-a",
    active_tab: null,
    tabs: tabs(chatId),
  });
  const bus = browserEventBus(status());
  server.use(
    http.post("*/v1/browser/project/tab", async ({ request }) => {
      requests.push(await request.json());
      const next = {
        ...status(),
        tabs: [...status().tabs, tab("tab-new", {})],
      };
      bus.status(next);
      return HttpResponse.json({
        ...next,
        new_tab_id: "tab-new",
      });
    }),
  );
  const view = render(<BrowserToggleButton chatId={chatId} />, {
    preloadedState: { chat },
  });
  view.store.dispatch(openTab(`chat:${chatId}`));
  bus.start(view.store);
  return { ...view, chatId, requests };
}

describe("Composer browser toggle", () => {
  it("hides the chat's browser views when they are shown", async () => {
    const { store, chatId } = setup(() => [tab("tab-a", {})]);
    act(() => {
      store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-a" }));
    });
    fireEvent.click(
      await screen.findByRole("button", { name: "Hide browser" }),
    );
    expect(selectBrowserViewOwners(store.getState())).toEqual({});
    expect(
      await screen.findByRole("button", { name: "Show browser" }),
    ).toBeInTheDocument();
  });

  it("reopens the tab the chat used last, like the engine's own-tab rule", async () => {
    const { store, chatId, requests } = setup((chatId) => [
      tab("tab-used", { last_chat: chatId, last_used_ms: 10 }),
      tab("tab-opened", { opened_by_chat: chatId, last_used_ms: 20 }),
      tab("tab-other", { last_chat: "someone-else", last_used_ms: 30 }),
    ]);
    fireEvent.click(screen.getByRole("button", { name: "Show browser" }));
    await waitFor(() =>
      expect(selectBrowserViewOwners(store.getState())).toEqual({
        "tab-used": chatId,
      }),
    );
    expect(requests).toEqual([]);
  });

  it("creates a new tab when the only tab it opened was last used by another chat", async () => {
    const { store, chatId, requests } = setup((chatId) => [
      tab("tab-taken", {
        opened_by_chat: chatId,
        last_chat: "someone-else",
        last_used_ms: 30,
      }),
    ]);
    fireEvent.click(screen.getByRole("button", { name: "Show browser" }));
    await waitFor(() =>
      expect(selectBrowserViewOwners(store.getState())).toEqual({
        "tab-new": chatId,
      }),
    );
    expect(requests).toEqual([{ op: "new", chat_id: chatId }]);
  });

  it("reopens the last own tab while the browser reports busy", async () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const requests: unknown[] = [];
    const live = {
      running: true,
      connected: true,
      runtime_id: "runtime-a",
      tabs: [tab("tab-own", { last_chat: chatId, last_used_ms: 5 })],
    };
    const bus = browserEventBus(live);
    server.use(
      http.post("*/v1/browser/project/tab", async ({ request }) => {
        requests.push(await request.json());
        return HttpResponse.json(
          { detail: "the project browser is busy" },
          { status: 409 },
        );
      }),
    );
    const { store } = render(<BrowserToggleButton chatId={chatId} />, {
      preloadedState: { chat },
    });
    store.dispatch(openTab(`chat:${chatId}`));
    bus.start(store);
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.tabs).toHaveLength(
        1,
      ),
    );
    bus.status({ ...live, busy: true, tabs: [] });
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.busy).toBe(true),
    );
    fireEvent.click(screen.getByRole("button", { name: "Show browser" }));
    await waitFor(() =>
      expect(selectBrowserViewOwners(store.getState())).toEqual({
        "tab-own": chatId,
      }),
    );
    expect(requests).toEqual([]);
  });

  it("announces a failed action to assistive technology", async () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const bus = browserEventBus({
      running: true,
      connected: true,
      runtime_id: "runtime-a",
      tabs: [],
    });
    server.use(
      http.post("*/v1/browser/project/tab", () =>
        HttpResponse.json({ detail: "Tab limit reached" }, { status: 409 }),
      ),
    );
    bus.start(
      render(<BrowserToggleButton chatId={chatId} />, {
        preloadedState: { chat },
      }).store,
    );
    fireEvent.click(screen.getByRole("button", { name: "Show browser" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Tab limit reached",
    );
    expect(
      screen.getByRole("button", { name: "Show browser" }),
    ).toHaveAccessibleDescription("Tab limit reached");
  });

  it.each(["host", "admin"])(
    "creates and shows a new tab beside the current chat for the %s",
    async (role) => {
      if (role === "admin") {
        setEventBusAccount({ id: "signed-in", role });
        onTestFinished(() => setEventBusAccount(null));
      }
      const { store, chatId, requests } = setup(() => [
        tab("tab-other", { last_chat: "someone-else", last_used_ms: 30 }),
      ]);
      fireEvent.click(screen.getByRole("button", { name: "Show browser" }));
      await waitFor(() =>
        expect(selectBrowserViewOwners(store.getState())).toEqual({
          "tab-new": chatId,
        }),
      );
      expect(requests).toEqual([{ op: "new", chat_id: chatId }]);
      expect(selectVisibleSurfaceKeys(store.getState())).toEqual([
        `chat:${chatId}`,
        "browser:tab-new",
      ]);
    },
  );

  it("offers to show the browser when the chat only has dead views and replaces them in one click", async () => {
    const { store, chatId, requests } = setup((chatId) => [
      tab("tab-own", { last_chat: chatId, last_used_ms: 5 }),
    ]);
    act(() => {
      store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-dead" }));
    });
    const button = await screen.findByRole("button", { name: "Show browser" });
    fireEvent.click(button);
    await waitFor(() =>
      expect(selectBrowserViewOwners(store.getState())).toEqual({
        "tab-own": chatId,
      }),
    );
    expect(requests).toEqual([]);
    expect(
      await screen.findByRole("button", { name: "Hide browser" }),
    ).toBeInTheDocument();
  });

  it("starts the browser and creates a tab when the chat's views died with the browser", async () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    let starts = 0;
    const requests: unknown[] = [];
    const live = (tabs: ReturnType<typeof tab>[]) => ({
      project_id: "test-project",
      running: true,
      connected: true,
      runtime_id: "runtime-b",
      active_tab: null,
      tabs,
    });
    const bus = browserEventBus({ running: false, connected: false, tabs: [] });
    server.use(
      http.post("*/v1/browser/project/start", () => {
        starts += 1;
        return HttpResponse.json(live([]));
      }),
      http.post("*/v1/browser/project/tab", async ({ request }) => {
        requests.push(await request.json());
        const next = live([tab("tab-new", { last_chat: chatId })]);
        bus.status(next);
        return HttpResponse.json({
          ...next,
          new_tab_id: "tab-new",
        });
      }),
    );
    const { store } = render(<BrowserToggleButton chatId={chatId} />, {
      preloadedState: { chat },
    });
    act(() => {
      store.dispatch(openTab(`chat:${chatId}`));
      store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-dead" }));
    });
    bus.start(store);
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.running).toBe(false),
    );
    fireEvent.click(
      await screen.findByRole("button", { name: "Show browser" }),
    );
    await waitFor(() =>
      expect(selectBrowserViewOwners(store.getState())).toEqual({
        "tab-new": chatId,
      }),
    );
    expect(starts).toBe(1);
    expect(requests).toEqual([{ op: "new", chat_id: chatId }]);
  });

  it("treats a just-hinted view as shown before its status confirms it", async () => {
    const { store, chatId } = setup(() => []);
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.tabs).toEqual([]),
    );
    act(() => {
      store.dispatch(
        openBrowserTabForChat({ chatId, tabId: "tab-hinted", automatic: true }),
      );
    });
    expect(
      screen.getByRole("button", { name: "Hide browser" }),
    ).toBeInTheDocument();
  });

  it("waits for the first status snapshot on click without creating a tab early", async () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const bus = browserEventBus();
    const { store } = render(<BrowserToggleButton chatId={chatId} />, {
      preloadedState: { chat },
    });
    store.dispatch(openTab(`chat:${chatId}`));
    bus.start(store);
    await waitFor(() => expect(bus.has(browserStatusKey)).toBe(true));
    fireEvent.click(screen.getByRole("button", { name: "Show browser" }));
    expect(screen.getByRole("button", { name: "Show browser" })).toBeDisabled();
    expect(selectBrowserViewOwners(store.getState())).toEqual({});
    const controls = bus.controls.length;
    bus.status({
      running: true,
      connected: true,
      runtime_id: "runtime-a",
      tabs: [tab("tab-own", { last_chat: chatId })],
    });
    await screen.findByRole("button", { name: "Hide browser" });
    expect(selectBrowserViewOwners(store.getState())).toEqual({
      "tab-own": chatId,
    });
    expect(bus.controls).toHaveLength(controls);
  });

  it("surfaces an unavailable browser status and keeps the toggle usable", async () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const bus = browserEventBus();
    const { store } = render(<BrowserToggleButton chatId={chatId} />, {
      preloadedState: { chat },
    });
    bus.start(store);
    await waitFor(() => expect(bus.has(browserStatusKey)).toBe(true));
    fireEvent.click(screen.getByRole("button", { name: "Show browser" }));
    bus.unavailable(browserStatusKey);
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Event bus topic unavailable",
    );
    expect(store.getState().browserViews.showingChats).toEqual([]);
    expect(screen.getByRole("button", { name: "Show browser" })).toBeEnabled();
  });

  it("classifies dead views only from the status a pending refresh delivers after the click", async () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const requests: unknown[] = [];
    const status = (tabs: ReturnType<typeof tab>[]) => ({
      project_id: "test-project",
      running: true,
      connected: true,
      runtime_id: "runtime-a",
      active_tab: null,
      tabs,
    });
    const bus = browserEventBus(status([]));
    let release: () => void = () => undefined;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    server.use(
      http.post("*/v1/browser/project/tab", async ({ request }) => {
        requests.push(await request.json());
        return HttpResponse.json({ ...status([]), new_tab_id: "tab-second" });
      }),
    );
    const { store } = render(<BrowserToggleButton chatId={chatId} />, {
      preloadedState: { chat },
    });
    act(() => {
      store.dispatch(openTab(`chat:${chatId}`));
      store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-x" }));
    });
    bus.start(store);
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())?.tabs).toEqual([]),
    );
    server.use(
      http.post("*/v1/event-bus/control", async ({ request }) => {
        const control = (await request.clone().json()) as {
          reset?: unknown[];
        };
        if (control.reset?.length) await gate;
        return undefined;
      }),
    );
    act(() => {
      store.dispatch(requestBusTopicReset(browserStatusInterest));
    });
    await waitFor(() =>
      expect(selectBrowserStatusProjection(store.getState())?.refreshing).toBe(
        true,
      ),
    );
    fireEvent.click(
      await screen.findByRole("button", { name: "Show browser" }),
    );
    await new Promise((resolve) => setTimeout(resolve, 50));
    bus.status(status([tab("tab-x", { last_chat: chatId, last_used_ms: 1 })]));
    release();
    await screen.findByRole("button", { name: "Hide browser" });
    expect(selectBrowserViewOwners(store.getState())).toEqual({
      "tab-x": chatId,
    });
    expect(requests).toEqual([]);
  });

  it("waits for the status the dock is also waiting for instead of failing the click", async () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const bus = browserEventBus();
    const { store } = render(
      <>
        <BrowserDockPanel />
        <BrowserToggleButton chatId={chatId} />
      </>,
      { preloadedState: { chat } },
    );
    act(() => {
      store.dispatch(openTab(`chat:${chatId}`));
    });
    bus.start(store);
    await waitFor(() => expect(bus.has(browserStatusKey)).toBe(true));
    fireEvent.click(screen.getByRole("button", { name: "Show browser" }));
    await new Promise((resolve) => setTimeout(resolve, 50));
    bus.status({
      project_id: "test-project",
      running: true,
      connected: true,
      runtime_id: "runtime-a",
      active_tab: null,
      tabs: [tab("tab-own", { last_chat: chatId, last_used_ms: 1 })],
    });
    await waitFor(() =>
      expect(selectBrowserViewOwners(store.getState())).toEqual({
        "tab-own": chatId,
      }),
    );
    expect(
      screen.queryByText("Could not check the browser status. Try again."),
    ).not.toBeInTheDocument();
  });

  it("gives up on a status the bus never delivers and stays usable", async () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const bus = browserEventBus();
    const { store } = render(<BrowserToggleButton chatId={chatId} />, {
      preloadedState: { chat },
    });
    act(() => {
      store.dispatch(openTab(`chat:${chatId}`));
    });
    bus.start(store);
    await waitFor(() => expect(bus.has(browserStatusKey)).toBe(true));
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      fireEvent.click(screen.getByRole("button", { name: "Show browser" }));
      await act(async () => {
        await vi.advanceTimersByTimeAsync(1000);
      });
      expect(store.getState().browserViews.showingChats).toEqual([chatId]);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(10_000);
      });
      expect(screen.getByRole("alert")).toHaveTextContent(
        "Could not check the browser status. Try again.",
      );
      expect(store.getState().browserViews.showingChats).toEqual([]);
      expect(
        screen.getByRole("button", { name: "Show browser" }),
      ).toBeEnabled();
    } finally {
      vi.useRealTimers();
    }
  });
});
