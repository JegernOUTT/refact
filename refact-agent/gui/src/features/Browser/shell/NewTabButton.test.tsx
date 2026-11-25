import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";
import {
  browserEventBus,
  browserTestProjectId,
} from "../../../__fixtures__/browserEventBus";
import { setUpStore } from "../../../app/store";
import { subscribeToBus } from "../../../services/refact/eventBus/store";
import { server } from "../../../utils/mockServer";
import {
  createDefaultChatState,
  fireEvent,
  screen,
  waitFor,
  within,
} from "../../../utils/test-utils";
import {
  PaneHeaderActions,
  PaneHeaderProvider,
  PaneSurfaceActivityProvider,
} from "../../Workspace/PaneHeaderContext";
import {
  openTab,
  selectBrowserWindows,
  showBrowserTabForChat,
} from "../../Workspace/workspaceSlice";
import {
  browserStatusInterest,
  selectProjectBrowserStatus,
} from "../browserViews";
import { NewTabButton } from "./NewTabButton";
import { renderWithShell } from "./testUtils";

async function setup() {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const store = setUpStore({ chat });
  store.dispatch(openTab(`chat:${chatId}`));
  for (const tabId of ["t1", "t2"])
    store.dispatch(showBrowserTabForChat({ chatId, tabId }));
  const requests: unknown[] = [];
  let live = ["t1", "t2"];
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
  const bus = browserEventBus(status());
  server.use(
    http.post("*/v1/browser/project/tab", async ({ request }) => {
      const body = (await request.json()) as { op: string };
      requests.push(body);
      if (body.op === "new") {
        live = [...live, "t9"];
        bus.status(status());
        return HttpResponse.json(status("t9"));
      }
      return HttpResponse.json(status());
    }),
  );
  store.dispatch(subscribeToBus(browserStatusInterest, () => undefined));
  bus.start(store);
  await waitFor(() =>
    expect(selectProjectBrowserStatus(store.getState())?.tabs).toHaveLength(2),
  );
  const view = renderWithShell(
    <PaneHeaderProvider>
      <header aria-label="Pane header">
        <PaneHeaderActions />
      </header>
      <PaneSurfaceActivityProvider active>
        <NewTabButton runtimeId="runtime-a" tabId="t1" />
      </PaneSurfaceActivityProvider>
      <PaneSurfaceActivityProvider active={false}>
        <NewTabButton runtimeId="runtime-a" tabId="t2" />
      </PaneSurfaceActivityProvider>
    </PaneHeaderProvider>,
    { store },
  );
  return { ...view, store, chatId, requests };
}

describe("New tab button", () => {
  it("adds a user tab at the end of this window from the pane header", async () => {
    const { store, chatId, requests } = await setup();
    const header = screen.getByRole("banner", { name: "Pane header" });
    fireEvent.click(within(header).getByRole("button", { name: "New tab" }));
    await waitFor(() =>
      expect(selectBrowserWindows(store.getState())[0]).toMatchObject({
        tabIds: ["t1", "t2", "t9"],
        activeTabId: "t9",
      }),
    );
    expect(requests).toEqual([
      { op: "new", initiator: "user", chat_id: chatId },
    ]);
  });

  it("handles the new, close and reopen tab shortcuts of its surface", async () => {
    const { commands, requests, chatId } = await setup();
    expect(commands.dispatch("newTab")).toBe(true);
    await waitFor(() =>
      expect(requests).toEqual([
        { op: "new", initiator: "user", chat_id: chatId },
      ]),
    );
    expect(commands.dispatch("closeTab")).toBe(true);
    expect(commands.dispatch("reopenClosedTab")).toBe(true);
    await waitFor(() =>
      expect(requests).toEqual([
        { op: "new", initiator: "user", chat_id: chatId },
        { op: "close", tab_id: "t1", run_unload_handlers: true },
        { op: "reopen_closed" },
      ]),
    );
  });

  it("opens a new window with a new user tab next to this window", async () => {
    const { commands, requests, chatId, store } = await setup();
    expect(commands.dispatch("newWindow")).toBe(true);
    await waitFor(() =>
      expect(
        selectBrowserWindows(store.getState()).map((window) => window.tabIds),
      ).toEqual([["t1", "t2"], ["t9"]]),
    );
    expect(requests).toEqual([
      { op: "new", initiator: "user", chat_id: chatId },
    ]);
    expect(
      selectBrowserWindows(store.getState()).find((window) =>
        window.tabIds.includes("t9"),
      )?.focused,
    ).toBe(true);
  });

  it("shows one button, for the active surface of the pane", async () => {
    await setup();
    expect(screen.getAllByRole("button", { name: "New tab" })).toHaveLength(1);
  });
});
