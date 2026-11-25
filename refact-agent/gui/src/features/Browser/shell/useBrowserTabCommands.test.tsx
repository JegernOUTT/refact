import type { MutableRefObject, ReactNode } from "react";
import { act } from "react-dom/test-utils";
import { http, HttpResponse } from "msw";
import { Provider, shallowEqual } from "react-redux";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  browserEventBus,
  browserTestProjectId,
  mockFrameDecoder,
} from "../../../__fixtures__/browserEventBus";
import { setUpStore, type AppStore } from "../../../app/store";
import { useAppSelector } from "../../../hooks";
import type { ShellDialog } from "../../../services/refact/browserShellEvents";
import { subscribeToBus } from "../../../services/refact/eventBus/store";
import { server } from "../../../utils/mockServer";
import {
  createDefaultChatState,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
  within,
} from "../../../utils/test-utils";
import { updateConfig } from "../../Config/configSlice";
import { getInformationMessage } from "../../Errors/informationSlice";
import { PaneSurfaceActivityProvider } from "../../Workspace/PaneHeaderContext";
import {
  insertBrowserTab,
  MAX_GROUP_LEAVES,
  openTab,
  selectBrowserWindows,
  showBrowserTabForChat,
  splitPaneWithSurface,
} from "../../Workspace/workspaceSlice";
import {
  browserStatusInterest,
  selectProjectBrowserStatus,
} from "../browserViews";
import { ProjectBrowserTabSurface } from "../ProjectBrowserTabSurface";
import { selectShellRuntimeId, selectShellTabs } from "./browserShellSlice";
import { PageDialogs } from "./PageDialogs";
import { fakeShellEventStream, shellHistory, shellTab } from "./testUtils";
import { useBrowserShellEvents } from "./useBrowserShellEvents";
import {
  moveBrowserTabToNewWindow,
  NEW_WINDOW_CAP_NOTICE,
  showBrowserTabInNewWindow,
  useBrowserTabCommands,
  useOpenBrowserTab,
} from "./useBrowserTabCommands";

type TabBody = { op: string; tab_id?: string };

async function startStatusBus(store: AppStore, status: unknown) {
  const bus = browserEventBus(status);
  store.dispatch(subscribeToBus(browserStatusInterest, () => undefined));
  bus.start(store);
  await waitFor(() =>
    expect(selectProjectBrowserStatus(store.getState())).toBeDefined(),
  );
  return bus;
}

async function setup(
  tabIds: string[],
  reply: (body: TabBody, status: () => unknown) => Response | undefined = () =>
    undefined,
) {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const store = setUpStore({ chat });
  store.dispatch(openTab(`chat:${chatId}`));
  for (const tabId of tabIds)
    store.dispatch(showBrowserTabForChat({ chatId, tabId }));
  store.dispatch(showBrowserTabForChat({ chatId, tabId: tabIds[0] }));
  const requests: unknown[] = [];
  let live = [...tabIds];
  const status = (newTabId: string | null = null) => ({
    project_id: browserTestProjectId,
    running: true,
    connected: true,
    runtime_id: "runtime-a",
    active_tab: null,
    new_tab_id: newTabId,
    tabs: live.map((tabId) => ({
      tab_id: tabId,
      url: `https://example.test/${tabId}`,
      title: tabId,
      active: false,
      name: null,
      opened_by_chat: chatId,
      last_chat: chatId,
      last_used_ms: null,
    })),
  });
  const bus = await startStatusBus(store, status());
  server.use(
    http.post("*/v1/browser/project/tab", async ({ request }) => {
      const body = (await request.json()) as TabBody;
      requests.push(body);
      const custom = reply(body, status);
      if (custom) return custom;
      if (body.op === "new") {
        live = [...live, "t9"];
        bus.status(status());
        return HttpResponse.json(status("t9"));
      }
      if (body.op === "close") {
        live = live.filter((tabId) => tabId !== body.tab_id);
        bus.status(status());
      }
      return HttpResponse.json(status());
    }),
  );
  const wrapper = ({ children }: { children: ReactNode }) => (
    <Provider store={store}>{children}</Provider>
  );
  const { result } = renderHook(
    () => ({ open: useOpenBrowserTab(), commands: useBrowserTabCommands() }),
    { wrapper },
  );
  const windows = () =>
    selectBrowserWindows(store.getState()).map(({ tabIds, activeTabId }) => ({
      tabIds,
      activeTabId,
    }));
  return { store, chatId, requests, result, windows };
}

describe("opening browser tabs next to a tab", () => {
  it("opens a background link tab right after its opener", async () => {
    const { result, requests, windows, chatId } = await setup(["t1", "t2"]);
    let tabId: string | undefined;
    await act(async () => {
      tabId = await result.current.open({
        beside: "t1",
        url: "https://example.test/next",
        opener: true,
        background: true,
      });
    });
    expect(tabId).toBe("t9");
    expect(requests).toEqual([
      {
        op: "new",
        initiator: "user",
        url: "https://example.test/next",
        chat_id: chatId,
        opener_tab_id: "t1",
        background: true,
      },
    ]);
    expect(windows()).toEqual([
      { tabIds: ["t1", "t9", "t2"], activeTabId: "t1" },
    ]);
  });

  it("opens a link in a new window next to the opener's window", async () => {
    const { result, windows } = await setup(["t1", "t2"]);
    await act(async () => {
      await result.current.open({
        beside: "t2",
        url: "https://x.test",
        window: "new",
      });
    });
    expect(windows()).toEqual([
      { tabIds: ["t1", "t2"], activeTabId: "t1" },
      { tabIds: ["t9"], activeTabId: "t9" },
    ]);
  });

  it("rejects when the browser reports no new tab", async () => {
    const { result, windows } = await setup(["t1"], (body, status) =>
      body.op === "new" ? Response.json(status()) : undefined,
    );
    await expect(result.current.open({ beside: "t1" })).rejects.toThrow(
      "did not report the new tab",
    );
    expect(windows()).toEqual([{ tabIds: ["t1"], activeTabId: "t1" }]);
  });

  it("shows a new tab in this window and says so when no window fits", async () => {
    const { store, chatId, windows } = await setup(["t1"]);
    for (let index = 1; index < MAX_GROUP_LEAVES; index += 1) {
      const group = store.getState().workspace.groups[`chat:${chatId}`];
      if (!group) throw new Error("missing chat group");
      store.dispatch(
        splitPaneWithSurface({
          tabId: `chat:${chatId}`,
          leafId: group.focusedLeafId,
          surfaceKey: `app:extra-${index}`,
          dir: "col",
        }),
      );
    }
    expect(
      store.dispatch(
        showBrowserTabInNewWindow({ chatId, tabId: "t5", besideTabId: "t1" }),
      ),
    ).toBe(false);
    expect(windows()).toEqual([{ tabIds: ["t1", "t5"], activeTabId: "t5" }]);
    expect(getInformationMessage(store.getState())).toBe(NEW_WINDOW_CAP_NOTICE);
  });

  it("does not split a window that only holds the tab", async () => {
    const { store, windows } = await setup(["t1"]);
    expect(store.dispatch(moveBrowserTabToNewWindow("t1"))).toBe(false);
    expect(windows()).toEqual([{ tabIds: ["t1"], activeTabId: "t1" }]);
  });
});

describe("closing browser tabs", () => {
  it("keeps the view of a tab that is still closing, without switching to it", async () => {
    const { result, windows, requests } = await setup(
      ["t1", "t2"],
      (body, status) =>
        body.op === "close" ? Response.json(status()) : undefined,
    );
    act(() => result.current.commands.close("t2"));
    await waitFor(() =>
      expect(requests).toEqual([
        { op: "close", tab_id: "t2", run_unload_handlers: true },
      ]),
    );
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(windows()).toEqual([{ tabIds: ["t1", "t2"], activeTabId: "t1" }]);
  });

  it("hides the view of a tab that is already gone", async () => {
    const { result, windows } = await setup(["t1", "t2"], (body) =>
      body.op === "close"
        ? Response.json({ detail: "gone", code: "tab_gone" }, { status: 410 })
        : undefined,
    );
    act(() => result.current.commands.close("t2"));
    await waitFor(() =>
      expect(windows()).toEqual([{ tabIds: ["t1"], activeTabId: "t1" }]),
    );
  });

  it("reports a refused close and keeps the view", async () => {
    const { result, store, windows } = await setup(["t1", "t2"], (body) =>
      body.op === "close"
        ? Response.json(
            { detail: "busy", code: "tab_busy", holder: "agent" },
            { status: 409 },
          )
        : undefined,
    );
    act(() => result.current.commands.close("t2"));
    await waitFor(() =>
      expect(getInformationMessage(store.getState())).toBe(
        "The agent is using this tab — retry",
      ),
    );
    expect(windows()).toEqual([{ tabIds: ["t1", "t2"], activeTabId: "t1" }]);
  });
});

const leaveDialog = (tabId: string): ShellDialog => ({
  dialog_id: `leave-${tabId}`,
  kind: "beforeunload",
  message: "",
  default_prompt: "",
  frame_origin: "https://example.test",
  during_agent: false,
  opened_ms: 1,
});

type Commands = ReturnType<typeof useBrowserTabCommands>;

function VisibleSurfaces({ order }: { order: string[] }) {
  const visible = useAppSelector(
    (state) =>
      order.map(
        (tabId) =>
          selectBrowserWindows(state).find((item) =>
            item.tabIds.includes(tabId),
          )?.activeTabId ?? null,
      ),
    shallowEqual,
  );
  return (
    <>
      {visible.map((tabId) =>
        tabId ? (
          <PaneSurfaceActivityProvider key={tabId} active>
            <ProjectBrowserTabSurface tabId={tabId} />
          </PaneSurfaceActivityProvider>
        ) : null,
      )}
    </>
  );
}

function PromptHarness({
  commands,
  dialogs,
}: {
  commands: MutableRefObject<Commands | null>;
  dialogs: boolean;
}) {
  useBrowserShellEvents();
  commands.current = useBrowserTabCommands();
  const prompting = useAppSelector((state) =>
    selectShellTabs(state, "runtime-a").find((tab) => tab.dialog),
  );
  return dialogs && prompting?.dialog ? (
    <PageDialogs
      runtimeId="runtime-a"
      tabId={prompting.tab_id}
      dialog={prompting.dialog}
    />
  ) : null;
}

async function promptSetup({
  tabIds,
  shown,
  guarded,
  windows: separateWindows = false,
}: {
  tabIds: string[];
  shown: string[];
  guarded: string[];
  windows?: boolean;
}) {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const store = setUpStore({ chat });
  let live = [...tabIds];
  const status = () => ({
    project_id: browserTestProjectId,
    running: true,
    connected: true,
    runtime_id: "runtime-a",
    active_tab: null,
    tabs: live.map((tabId) => ({
      tab_id: tabId,
      url: `https://example.test/${tabId}`,
      title: tabId,
      active: false,
      name: null,
      opened_by_chat: chatId,
      last_chat: chatId,
      last_used_ms: null,
    })),
  });
  const bus = await startStatusBus(store, status());
  store.dispatch(
    updateConfig({ lspUrl: "http://engine.test", apiKey: "secret" }),
  );
  store.dispatch(openTab(`chat:${chatId}`));
  for (const tabId of shown)
    store.dispatch(showBrowserTabForChat({ chatId, tabId }));
  if (separateWindows)
    for (const tabId of shown.slice(1)) {
      const owner = selectBrowserWindows(store.getState()).find((item) =>
        item.tabIds.includes(tabId),
      );
      if (owner && owner.tabIds.length > 1)
        store.dispatch(
          splitPaneWithSurface({
            tabId: `chat:${chatId}`,
            leafId: owner.leafId,
            surfaceKey: `browser:${tabId}`,
            dir: "row",
          }),
        );
    }
  if (shown.length > 0)
    store.dispatch(showBrowserTabForChat({ chatId, tabId: shown[0] }));
  const events = fakeShellEventStream();
  const history = shellHistory("runtime-a");
  const requests: { path: string; body: unknown }[] = [];
  const later = (send: () => void) => window.setTimeout(send, 20);
  server.use(
    http.post("*/v1/browser/project/tab", async ({ request }) => {
      const body = (await request.json()) as { op: string; tab_id: string };
      requests.push({ path: "tab", body });
      if (body.op === "close" && guarded.includes(body.tab_id))
        later(() =>
          events.send(
            history.next({
              type: "dialog_opened",
              tab_id: body.tab_id,
              dialog: leaveDialog(body.tab_id),
            }),
          ),
        );
      else if (body.op === "close") {
        live = live.filter((tabId) => tabId !== body.tab_id);
        bus.status(status());
        later(() =>
          events.send(
            history.next({
              type: "tab_closed",
              tab_id: body.tab_id,
              reason: "user",
            }),
          ),
        );
      }
      return HttpResponse.json(status());
    }),
    http.post("*/v1/browser/project/dialog/respond", async ({ request }) => {
      const body = (await request.json()) as {
        tab_id: string;
        dialog_id: string;
        accept: boolean;
      };
      requests.push({ path: "dialog/respond", body });
      later(() =>
        events.send(
          history.next({
            type: "dialog_closed",
            tab_id: body.tab_id,
            dialog_id: body.dialog_id,
            by: "user",
          }),
        ),
      );
      return HttpResponse.json({ ok: true });
    }),
  );
  const commands: MutableRefObject<Commands | null> = { current: null };
  return { store, chatId, requests, events, history, commands };
}

async function startEvents(
  setup: Awaited<ReturnType<typeof promptSetup>>,
  tabIds: string[],
) {
  await waitFor(() => expect(setup.events.requests).toHaveLength(1));
  setup.events.send(
    setup.history.snapshot(tabIds.map((tabId) => shellTab(tabId))),
  );
  await waitFor(() =>
    expect(selectShellRuntimeId(setup.store.getState())).toBe("runtime-a"),
  );
}

const windowsOf = (store: AppStore) =>
  selectBrowserWindows(store.getState()).map(({ tabIds, activeTabId }) => ({
    tabIds,
    activeTabId,
  }));

const tabClose = (tabId: string) => ({
  path: "tab",
  body: { op: "close", tab_id: tabId, run_unload_handlers: true },
});

describe("leave-page prompts of closing tabs", () => {
  it("shows a background tab's prompt and closes the next tab only after Stay", async () => {
    const setup = await promptSetup({
      tabIds: ["t1", "t2", "t3"],
      shown: ["t1", "t2", "t3"],
      guarded: ["t2"],
    });
    const { store, requests, commands } = setup;
    render(<PromptHarness commands={commands} dialogs />, { store });
    await startEvents(setup, ["t1", "t2", "t3"]);
    expect(windowsOf(store)).toEqual([
      { tabIds: ["t1", "t2", "t3"], activeTabId: "t1" },
    ]);
    act(() => commands.current?.closeOthers("t1"));
    expect(await screen.findByText("Leave site?")).toBeInTheDocument();
    expect(windowsOf(store)).toEqual([
      { tabIds: ["t1", "t2", "t3"], activeTabId: "t2" },
    ]);
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(requests).toEqual([tabClose("t2")]);
    fireEvent.click(screen.getByRole("button", { name: "Stay" }));
    await waitFor(() =>
      expect(requests).toEqual([
        tabClose("t2"),
        {
          path: "dialog/respond",
          body: {
            runtime_id: "runtime-a",
            tab_id: "t2",
            dialog_id: "leave-t2",
            accept: false,
          },
        },
        tabClose("t3"),
      ]),
    );
    await waitFor(() =>
      expect(windowsOf(store)).toEqual([
        { tabIds: ["t1", "t2"], activeTabId: "t2" },
      ]),
    );
    expect(screen.queryByText("Leave site?")).toBeNull();
  });

  it("opens a tab that is not shown so its prompt can be answered", async () => {
    const setup = await promptSetup({
      tabIds: ["t1", "t4"],
      shown: ["t1"],
      guarded: ["t4"],
    });
    const { store, requests, commands } = setup;
    render(<PromptHarness commands={commands} dialogs />, { store });
    await startEvents(setup, ["t1", "t4"]);
    act(() => commands.current?.close("t4"));
    expect(await screen.findByText("Leave site?")).toBeInTheDocument();
    expect(windowsOf(store)).toEqual([
      { tabIds: ["t1", "t4"], activeTabId: "t4" },
    ]);
    fireEvent.click(screen.getByRole("button", { name: "Stay" }));
    await waitFor(() => expect(requests).toHaveLength(2));
    await waitFor(() => expect(screen.queryByText("Leave site?")).toBeNull());
    expect(windowsOf(store)).toEqual([
      { tabIds: ["t1", "t4"], activeTabId: "t4" },
    ]);
  });

  it("does not open views for prompts this window did not ask for", async () => {
    const setup = await promptSetup({
      tabIds: ["t1", "t4"],
      shown: ["t1"],
      guarded: [],
    });
    const { store, events, history, commands } = setup;
    render(<PromptHarness commands={commands} dialogs={false} />, { store });
    await startEvents(setup, ["t1", "t4"]);
    events.send(
      history.next({
        type: "dialog_opened",
        tab_id: "t4",
        dialog: leaveDialog("t4"),
      }),
    );
    await waitFor(() =>
      expect(
        selectShellTabs(store.getState(), "runtime-a").find(
          (tab) => tab.tab_id === "t4",
        )?.dialog,
      ).not.toBeNull(),
    );
    expect(windowsOf(store)).toEqual([{ tabIds: ["t1"], activeTabId: "t1" }]);
  });
});

describe("leave-page prompts in a paused window", () => {
  beforeEach(() => {
    mockFrameDecoder();
    server.use(
      http.post("*/v1/browser/project/resize", () =>
        HttpResponse.json({ applied: true }),
      ),
    );
    Object.defineProperty(HTMLElement.prototype, "clientWidth", {
      configurable: true,
      get: () => 800,
    });
    Object.defineProperty(HTMLElement.prototype, "clientHeight", {
      configurable: true,
      get: () => 400,
    });
  });

  afterEach(() => {
    Reflect.deleteProperty(HTMLElement.prototype, "clientWidth");
    Reflect.deleteProperty(HTMLElement.prototype, "clientHeight");
    vi.restoreAllMocks();
  });

  it("asks in a paused window and closes the next tab only after Stay", async () => {
    const setup = await promptSetup({
      tabIds: ["t1", "t2", "t4", "t3", "t5"],
      shown: ["t1", "t2", "t4"],
      guarded: ["t3"],
      windows: true,
    });
    const { store, chatId, requests, commands } = setup;
    const third = selectBrowserWindows(store.getState()).find((item) =>
      item.tabIds.includes("t4"),
    );
    if (!third) throw new Error("missing third window");
    for (const tabId of ["t3", "t5"])
      store.dispatch(
        insertBrowserTab({
          chatId,
          tabId,
          leafId: third.leafId,
          activate: false,
        }),
      );
    const tabsOf = (tabId: string) =>
      selectBrowserWindows(store.getState()).find((item) =>
        item.tabIds.includes(tabId),
      );
    expect(selectBrowserWindows(store.getState())).toHaveLength(3);
    expect(tabsOf("t4")).toMatchObject({
      tabIds: ["t4", "t3", "t5"],
      activeTabId: "t4",
    });
    render(
      <>
        <PromptHarness commands={commands} dialogs={false} />
        <VisibleSurfaces order={["t1", "t2", "t4"]} />
      </>,
      { store },
    );
    await startEvents(setup, ["t1", "t2", "t4", "t3", "t5"]);
    const pane = (tabId: string) => {
      const found = document.querySelector<HTMLElement>(
        `[data-browser-tab-id="${tabId}"]`,
      );
      if (!found) throw new Error(`missing pane of ${tabId}`);
      return found;
    };
    expect(
      await within(pane("t4")).findByRole("button", {
        name: "Paused - click to resume",
      }),
    ).toBeInTheDocument();
    act(() => commands.current?.closeOthers("t4"));
    await waitFor(() => expect(pane("t3")).toBeInTheDocument());
    expect(
      await within(pane("t3")).findByText("Leave site?"),
    ).toBeInTheDocument();
    expect(
      within(pane("t3")).getByRole("button", {
        name: "Paused - click to resume",
      }),
    ).toBeInTheDocument();
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(requests).toEqual([tabClose("t3")]);
    fireEvent.click(within(pane("t3")).getByRole("button", { name: "Stay" }));
    await waitFor(() =>
      expect(requests).toEqual([
        tabClose("t3"),
        {
          path: "dialog/respond",
          body: {
            runtime_id: "runtime-a",
            tab_id: "t3",
            dialog_id: "leave-t3",
            accept: false,
          },
        },
        tabClose("t5"),
      ]),
    );
    await waitFor(() =>
      expect(tabsOf("t4")).toMatchObject({
        tabIds: ["t4", "t3"],
        activeTabId: "t3",
      }),
    );
    expect(within(pane("t3")).queryByText("Leave site?")).toBeNull();
  });
});
