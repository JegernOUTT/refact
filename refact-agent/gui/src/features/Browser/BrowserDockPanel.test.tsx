import { http, HttpResponse } from "msw";
import { act as testingAct } from "@testing-library/react";
import type { act as reactDomAct } from "react-dom/test-utils";
import { describe, expect, it, vi } from "vitest";
import {
  browserEventBus,
  browserFrame,
  browserResourceKey,
  mockFrameDecoder,
} from "../../__fixtures__/browserEventBus";
import { ProjectBrowserTabSurface } from "./ProjectBrowserTabSurface";
import { server } from "../../utils/mockServer";
import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "../../utils/test-utils";
import {
  openTab,
  selectBrowserViewOwners,
  selectBrowserWindows,
  selectWorkspaceDock,
  showBrowserTabForChat,
} from "../Workspace/workspaceSlice";
import {
  BROWSER_DOCK_TASK_CHAT_NOTE,
  BrowserDockPanel,
} from "./BrowserDockPanel";
import { BrowserRail } from "./BrowserRail";
import {
  applyShellFixture,
  fakeShellEventStream,
  shellHistory,
  shellTab,
} from "./shell/testUtils";

const act = testingAct as typeof reactDomAct;

const tab = (
  tabId: string,
  fields: Partial<{
    url: string;
    title: string;
    name: string | null;
    opened_by_chat: string | null;
    last_chat: string | null;
  }>,
) => ({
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

type SetupTabs = (ids: { chatId: string; otherId: string }) => TestTab[];

type TestTab = ReturnType<typeof tab>;

function setup(makeTabs: SetupTabs) {
  const chat = createDefaultChatState();
  const other = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const otherId = other.current_thread_id;
  chat.threads[chatId].thread.title = "Focused chat";
  other.threads[otherId].thread.title = "Other chat";
  const requests: unknown[] = [];
  let currentTabs = makeTabs({ chatId, otherId });
  const status = () => ({
    project_id: "test-project",
    running: true,
    connected: true,
    runtime_id: "runtime-a",
    active_tab: null,
    tabs: currentTabs,
  });
  const bus = browserEventBus(status());
  server.use(
    http.post("*/v1/browser/project/tab", async ({ request }) => {
      const body = (await request.json()) as { op: string; tab_id?: string };
      requests.push(body);
      if (body.op === "close")
        currentTabs = currentTabs.filter((item) => item.tab_id !== body.tab_id);
      if (body.op === "new") {
        currentTabs = [...currentTabs, tab("tab-new", {})];
        bus.status(status());
        return HttpResponse.json({ ...status(), new_tab_id: "tab-new" });
      }
      bus.status(status());
      return HttpResponse.json(status());
    }),
  );
  const view = render(<BrowserDockPanel />, {
    preloadedState: {
      chat: {
        ...chat,
        open_thread_ids: [chatId, otherId],
        threads: { ...chat.threads, ...other.threads },
      },
    },
  });
  view.store.dispatch(openTab(`chat:${chatId}`));
  bus.start(view.store);
  return { ...view, chatId, otherId, requests, bus, status };
}

const closeBody = (tabId: string) => ({
  op: "close",
  tab_id: tabId,
  run_unload_handlers: true,
});

describe("Browser dock panel", () => {
  it("lists windows with their chat and tabs, then the tabs not shown anywhere", async () => {
    const { store, chatId, otherId } = setup(({ chatId, otherId }) => [
      tab("tab-a", {
        url: "https://docs.test/guide",
        name: "Docs",
        last_chat: chatId,
      }),
      tab("tab-b", { url: "https://example.test/page", title: "Example" }),
      tab("tab-c", {
        url: "https://news.test/today",
        title: "News",
        opened_by_chat: otherId,
      }),
    ]);
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-a" }));
    store.dispatch(showBrowserTabForChat({ chatId: otherId, tabId: "tab-b" }));
    const mine = await screen.findByRole("region", { name: /Focused chat/ });
    expect(within(mine).getByText("This chat")).toBeInTheDocument();
    const mineRows = within(mine).getAllByRole("listitem");
    expect(mineRows).toHaveLength(1);
    expect(within(mineRows[0]).getByText("Docs")).toBeInTheDocument();
    expect(
      within(mineRows[0]).getByText("docs.test/guide"),
    ).toBeInTheDocument();
    const theirs = screen.getByRole("region", { name: /Other chat/ });
    expect(within(theirs).getByText("Example")).toBeInTheDocument();
    expect(within(theirs).queryByText("This chat")).toBeNull();
    const hidden = screen.getByRole("region", { name: "Not shown" });
    const hiddenRows = within(hidden).getAllByRole("listitem");
    expect(hiddenRows).toHaveLength(1);
    expect(within(hiddenRows[0]).getByText("News")).toBeInTheDocument();
    expect(within(hiddenRows[0]).getByText("Other chat")).toBeInTheDocument();
  });

  it("shows the favicon, loading and agent markers of a tab", async () => {
    const { store, chatId } = setup(() => [
      tab("tab-a", { title: "Shop" }),
      tab("tab-b", { title: "Docs" }),
    ]);
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-a" }));
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-b" }));
    server.use(
      http.get(
        "*/v1/browser/project/favicon",
        () =>
          new HttpResponse(new Uint8Array([1]), {
            headers: { "Content-Type": "image/png" },
          }),
      ),
    );
    applyShellFixture(
      store,
      shellHistory("runtime-a").snapshot([
        shellTab("tab-a", {
          title: "Shop",
          loading: true,
          agent: {
            chat_id: chatId,
            root_chat_id: null,
            batch_id: "b1",
            since_ms: 1,
            step: null,
          },
        }),
        shellTab("tab-b", { title: "Docs", favicon_rev: 7 }),
      ]),
    );
    const shop = (await screen.findByText("Shop")).closest("li");
    if (!shop) throw new Error("missing Shop row");
    expect(within(shop).getByLabelText("Loading")).toBeInTheDocument();
    expect(
      within(shop).getByLabelText("Agent is using this tab"),
    ).toBeInTheDocument();
    const docs = screen.getByText("Docs").closest("li");
    await waitFor(() =>
      expect(docs?.querySelector("img")?.getAttribute("src")).toMatch(/^blob:/),
    );
  });

  it("activates a tab in its window, switching to that chat's workspace", async () => {
    const { store, chatId, otherId } = setup(() => [
      tab("tab-a", { title: "Mine" }),
      tab("tab-b", { title: "Theirs", url: "https://b.test/" }),
      tab("tab-c", { title: "Theirs too", url: "https://c.test/" }),
    ]);
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-a" }));
    store.dispatch(showBrowserTabForChat({ chatId: otherId, tabId: "tab-b" }));
    store.dispatch(showBrowserTabForChat({ chatId: otherId, tabId: "tab-c" }));
    expect(store.getState().workspace.activeTabId).toBe(`chat:${chatId}`);
    fireEvent.click(
      await screen.findByRole("button", { name: /^Theirs b\.test/ }),
    );
    expect(store.getState().workspace.activeTabId).toBe(`chat:${otherId}`);
    expect(
      selectBrowserWindows(store.getState()).find(
        (window) => window.chatId === otherId,
      )?.activeTabId,
    ).toBe("tab-b");
  });

  it("opens a tab that is not shown next to the focused chat", async () => {
    const { store, chatId } = setup(() => [tab("tab-b", { title: "Example" })]);
    fireEvent.click(await screen.findByRole("button", { name: /^Example/ }));
    expect(selectBrowserViewOwners(store.getState())).toEqual({
      "tab-b": chatId,
    });
  });

  it("closes the Chromium tab from a row, running its unload handlers", async () => {
    const { store, chatId, requests } = setup(() => [
      tab("tab-a", { title: "Example" }),
      tab("tab-b", { title: "Other" }),
    ]);
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-a" }));
    fireEvent.click(
      await screen.findByRole("button", { name: "Close tab: Example" }),
    );
    await waitFor(() => expect(requests).toEqual([closeBody("tab-a")]));
    await waitFor(() =>
      expect(selectBrowserViewOwners(store.getState())).toEqual({}),
    );
  });

  it("treats an already-gone tab as closed when the browser answers 410", async () => {
    const { store, chatId, bus, status } = setup(() => [
      tab("tab-a", { title: "Example" }),
      tab("tab-b", { title: "Other" }),
    ]);
    server.use(
      http.post("*/v1/browser/project/tab", () => {
        bus.status({
          ...status(),
          tabs: status().tabs.filter((item) => item.tab_id !== "tab-a"),
        });
        return HttpResponse.json({ detail: "unknown tab" }, { status: 410 });
      }),
    );
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-a" }));
    const close = await screen.findByRole("button", {
      name: "Close tab: Example",
    });
    fireEvent.click(close);
    await waitFor(() =>
      expect(selectBrowserViewOwners(store.getState())).toEqual({}),
    );
    await waitFor(() => expect(screen.queryByText("Example")).toBeNull());
    expect(screen.getByText("Other")).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("keeps showing a refused close as an error", async () => {
    const { store, chatId } = setup(() => [
      tab("tab-a", { title: "Example" }),
      tab("tab-b", { title: "Other" }),
    ]);
    server.use(
      http.post("*/v1/browser/project/tab", () =>
        HttpResponse.json(
          { detail: "the browser refused to close the tab" },
          { status: 502 },
        ),
      ),
    );
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-a" }));
    fireEvent.click(
      await screen.findByRole("button", { name: "Close tab: Example" }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "the browser refused to close the tab",
    );
    expect(selectBrowserViewOwners(store.getState())).toEqual({
      "tab-a": chatId,
    });
  });

  it("creates a user tab for the focused chat and opens it next to that chat", async () => {
    const { store, chatId, requests } = setup(() => []);
    await screen.findByText(/No browser tabs yet/);
    fireEvent.click(screen.getByRole("button", { name: "New tab" }));
    await waitFor(() =>
      expect(requests).toEqual([
        { op: "new", chat_id: chatId, initiator: "user" },
      ]),
    );
    await waitFor(() =>
      expect(selectBrowserViewOwners(store.getState())).toEqual({
        "tab-new": chatId,
      }),
    );
  });

  it("offers to start a browser that is not running, without launching it itself", async () => {
    let starts = 0;
    const bus = browserEventBus({ running: false, connected: false, tabs: [] });
    server.use(
      http.post("*/v1/browser/project/start", () => {
        starts += 1;
        return HttpResponse.json(
          { detail: "Chrome is not installed" },
          { status: 500 },
        );
      }),
    );
    bus.start(render(<BrowserDockPanel />).store);
    fireEvent.click(
      await screen.findByRole("button", { name: "Start browser" }),
    );
    expect(
      await screen.findByText("Chrome is not installed"),
    ).toBeInTheDocument();
    expect(starts).toBe(1);
    fireEvent.click(screen.getByRole("button", { name: "Start browser" }));
    await waitFor(() => expect(starts).toBe(2));
  });
});

describe("Browser dock panel in a task workspace", () => {
  it("adds tabs for the focused task chat and explains why they are not shown", async () => {
    const chat = createDefaultChatState();
    const requests: unknown[] = [];
    const status = {
      project_id: "test-project",
      running: true,
      connected: true,
      runtime_id: "runtime-a",
      active_tab: null,
      tabs: [tab("tab-a", { url: "https://example.test/a" })],
    };
    const bus = browserEventBus(status);
    server.use(
      http.post("*/v1/browser/project/tab", async ({ request }) => {
        requests.push(await request.json());
        return HttpResponse.json({ ...status, new_tab_id: "tab-new" });
      }),
    );
    const { store } = render(<BrowserDockPanel />, {
      preloadedState: {
        chat,
        pages: [
          { name: "chat" },
          {
            name: "task agent",
            taskId: "task-1",
            agentId: "agent-1",
            chatId: "task-chat",
          },
        ],
      },
    });
    bus.start(store);
    expect(
      await screen.findByText(BROWSER_DOCK_TASK_CHAT_NOTE),
    ).toBeInTheDocument();
    const hidden = await screen.findByRole("region", { name: "Not shown" });
    expect(
      within(hidden).getByRole("button", { name: /^example\.test/ }),
    ).toBeDisabled();
    const newTab = screen.getByRole("button", { name: "New tab" });
    expect(newTab).toBeEnabled();
    fireEvent.click(newTab);
    await waitFor(() =>
      expect(requests).toEqual([
        { op: "new", chat_id: "task-chat", initiator: "user" },
      ]),
    );
  });
});

describe("Browser rail", () => {
  it("toggles the browser dock section", () => {
    const { store } = render(<BrowserRail />);
    const button = screen.getByRole("button", { name: "Browser" });
    fireEvent.click(button);
    expect(selectWorkspaceDock(store.getState())).toMatchObject({
      open: true,
      section: "browser",
    });
    fireEvent.click(button);
    expect(selectWorkspaceDock(store.getState()).open).toBe(false);
  });
});

it("keeps a live dock and streaming tab on one feed for five idle minutes", async () => {
  const status = {
    running: true,
    connected: true,
    runtime_id: "runtime-a",
    tabs: [tab("tab-b", { title: "Example B" })],
  };
  const bus = browserEventBus(status);
  const frameKey = browserResourceKey("browser.frame", "tab-b");
  const shellEvents = fakeShellEventStream();
  const all: string[] = [];
  const record = ({ request }: { request: Request }) =>
    all.push(`${request.method} ${new URL(request.url).pathname}`);
  const ownChannels = new Set([
    "POST /v1/browser/project/events/subscribe",
    "POST /v1/browser/project/viewer/release",
    "POST /v1/event-bus/ack",
  ]);
  const requests = {
    get feed() {
      return all.filter((request) => !ownChannels.has(request));
    },
    count: (request: string) => all.filter((item) => item === request).length,
  };
  server.events.on("request:start", record);
  const width = vi
    .spyOn(HTMLElement.prototype, "clientWidth", "get")
    .mockReturnValue(800);
  const height = vi
    .spyOn(HTMLElement.prototype, "clientHeight", "get")
    .mockReturnValue(400);
  mockFrameDecoder();
  server.use(
    http.post("*/v1/browser/project/resize", () =>
      HttpResponse.json({ applied: true }),
    ),
  );
  const contents = (showTab: boolean) => (
    <>
      <BrowserDockPanel />
      {showTab && <ProjectBrowserTabSurface tabId="tab-b" />}
    </>
  );
  try {
    const { store, rerender } = render(contents(true));
    bus.start(store);
    bus.frame(browserFrame({ spatial_input: false, spatial_revision: "" }));
    await screen.findByRole("img", { name: "Browser page" });
    expect(bus.has(frameKey)).toBe(true);
    expect(requests.feed).toEqual([
      "GET /v1/event-bus",
      "POST /v1/event-bus/control",
      "POST /v1/browser/project/resize",
      "POST /v1/event-bus/control",
    ]);
    await waitFor(() =>
      expect(requests.count("POST /v1/browser/project/events/subscribe")).toBe(
        1,
      ),
    );
    const initialControls = bus.controls.length;
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    for (let i = 0; i < 20; ++i) {
      await act(async () => {
        bus.heartbeat();
        shellEvents.write(":\n\n");
        bus.status(status);
        if (i === 0) bus.unavailable(frameKey);
        if (i >= 4) bus.frame(browserFrame({ spatial_revision: String(i) }));
        await vi.advanceTimersByTimeAsync(15_000);
      });
    }
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(initialControls);
    expect(requests.feed).toHaveLength(4);
    expect(requests.count("POST /v1/browser/project/events/subscribe")).toBe(1);
    vi.useRealTimers();
    rerender(contents(false));
    await waitFor(() => expect(bus.has(frameKey)).toBe(false));
    expect(bus.controls).toHaveLength(initialControls + 1);
    expect(requests.feed.slice(4)).toEqual(["POST /v1/event-bus/control"]);
  } finally {
    vi.useRealTimers();
    server.events.removeListener("request:start", record);
    width.mockRestore();
    height.mockRestore();
    vi.restoreAllMocks();
  }
});
