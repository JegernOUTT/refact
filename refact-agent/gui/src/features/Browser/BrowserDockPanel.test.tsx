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
  selectWorkspaceDock,
  showBrowserTabForChat,
} from "../Workspace/workspaceSlice";
import {
  BROWSER_DOCK_TASK_CHAT_NOTE,
  BrowserDockPanel,
} from "./BrowserDockPanel";
import { BrowserRail } from "./BrowserRail";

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

describe("Browser dock panel", () => {
  it("lists tabs with their owning chat and marks the one shown here", async () => {
    const { store, chatId } = setup(({ chatId, otherId }) => [
      tab("tab-a", {
        url: "https://docs.test/guide",
        name: "Docs",
        last_chat: chatId,
      }),
      tab("tab-b", {
        url: "https://example.test/page",
        title: "Example",
        opened_by_chat: otherId,
      }),
    ]);
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-a" }));
    const list = await screen.findByRole("list", { name: "Browser tabs" });
    const rows = within(list).getAllByRole("listitem");
    expect(rows).toHaveLength(2);
    expect(within(rows[0]).getByText("Docs")).toBeInTheDocument();
    expect(within(rows[0]).getByText("Open here")).toBeInTheDocument();
    expect(within(rows[0]).getByText("Focused chat")).toBeInTheDocument();
    expect(within(rows[0]).getByText("docs.test/guide")).toBeInTheDocument();
    expect(within(rows[1]).getByText("Example")).toBeInTheDocument();
    expect(within(rows[1]).getByText("Other chat")).toBeInTheDocument();
    expect(within(rows[1]).queryByText("Open here")).not.toBeInTheDocument();
  });

  it("opens a row next to the focused chat, moving it from another chat", async () => {
    const { store, chatId, otherId } = setup(() => [
      tab("tab-b", { title: "Example" }),
    ]);
    store.dispatch(showBrowserTabForChat({ chatId: otherId, tabId: "tab-b" }));
    fireEvent.click(await screen.findByRole("button", { name: /^Example/ }));
    expect(selectBrowserViewOwners(store.getState())).toEqual({
      "tab-b": chatId,
    });
  });

  it("closes the Chromium tab and its view from the row action", async () => {
    const { store, chatId, requests } = setup(() => [
      tab("tab-a", { title: "Example" }),
    ]);
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-a" }));
    fireEvent.click(
      await screen.findByRole("button", { name: "Close tab: Example" }),
    );
    await waitFor(() =>
      expect(requests).toEqual([{ op: "close", tab_id: "tab-a" }]),
    );
    await waitFor(() =>
      expect(selectBrowserViewOwners(store.getState())).toEqual({}),
    );
  });

  it("treats an already-gone tab as closed when the browser answers 410", async () => {
    const { store, chatId, bus, status } = setup(() => [
      tab("tab-a", { title: "Example" }),
    ]);
    server.use(
      http.post("*/v1/browser/project/tab", () => {
        bus.status({ ...status(), tabs: [] });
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
    await screen.findByText(/No browser tabs yet/);
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("keeps showing a refused close as an error", async () => {
    const { store, chatId } = setup(() => [tab("tab-a", { title: "Example" })]);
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

  it("creates a tab for the focused chat and opens it next to that chat", async () => {
    const { store, chatId, requests } = setup(() => []);
    await screen.findByText(/No browser tabs yet/);
    fireEvent.click(screen.getByRole("button", { name: "New tab" }));
    await waitFor(() =>
      expect(requests).toEqual([{ op: "new", chat_id: chatId }]),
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
    const list = await screen.findByRole("list", { name: "Browser tabs" });
    expect(
      within(list).getByRole("button", { name: /^example\.test/ }),
    ).toBeDisabled();
    const newTab = screen.getByRole("button", { name: "New tab" });
    expect(newTab).toBeEnabled();
    fireEvent.click(newTab);
    await waitFor(() =>
      expect(requests).toEqual([{ op: "new", chat_id: "task-chat" }]),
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
  const requests: string[] = [];
  const record = ({ request }: { request: Request }) =>
    requests.push(`${request.method} ${new URL(request.url).pathname}`);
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
    expect(requests).toEqual([
      "GET /v1/event-bus",
      "POST /v1/event-bus/control",
      "POST /v1/browser/project/resize",
      "POST /v1/event-bus/control",
    ]);
    const initialControls = bus.controls.length;
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    for (let i = 0; i < 20; ++i) {
      await act(async () => {
        bus.heartbeat();
        bus.status(status);
        if (i === 0) bus.unavailable(frameKey);
        if (i >= 4) bus.frame(browserFrame({ spatial_revision: String(i) }));
        await vi.advanceTimersByTimeAsync(15_000);
      });
    }
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(initialControls);
    expect(requests).toHaveLength(4);
    vi.useRealTimers();
    rerender(contents(false));
    await waitFor(() => expect(bus.has(frameKey)).toBe(false));
    expect(bus.controls).toHaveLength(initialControls + 1);
    expect(requests.slice(4)).toEqual(["POST /v1/event-bus/control"]);
  } finally {
    vi.useRealTimers();
    server.events.removeListener("request:start", record);
    width.mockRestore();
    height.mockRestore();
    vi.restoreAllMocks();
  }
});
