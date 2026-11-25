import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";
import {
  browserEventBus,
  browserTestProjectId,
} from "../../../__fixtures__/browserEventBus";
import { setUpStore, type AppStore } from "../../../app/store";
import { browserApi } from "../../../services/refact/browser";
import { tabsApi } from "../../../services/refact/browserShell/tabs";
import {
  browserShellErrorMessage,
  isShellScopeChanged,
} from "../../../services/refact/browserShellApi";
import { subscribeToBus } from "../../../services/refact/eventBus/store";
import { server } from "../../../utils/mockServer";
import { createDefaultChatState, waitFor } from "../../../utils/test-utils";
import { updateConfig } from "../../Config/configSlice";
import {
  openTab,
  selectBrowserViewOwners,
  showBrowserTabForChat,
} from "../../Workspace/workspaceSlice";
import {
  browserStatusInterest,
  selectProjectBrowserStatus,
} from "../browserViews";
import "./testUtils";

const ENGINE_A = "http://engine-a.test";
const ENGINE_B = "http://engine-b.test";

const tab = (tabId: string) => ({
  tab_id: tabId,
  url: `https://example.test/${tabId}`,
  title: tabId,
  active: false,
  name: null,
  opened_by_chat: null,
  last_chat: null,
  last_used_ms: null,
});

const status = (runtimeId: string, tabIds: string[]) => ({
  project_id: browserTestProjectId,
  running: true,
  connected: true,
  runtime_id: runtimeId,
  active_tab: tabIds[0] ?? null,
  tabs: tabIds.map(tab),
  new_tab_id: null,
});

function gate() {
  let open: () => void = () => undefined;
  const opened = new Promise<void>((resolve) => {
    open = resolve;
  });
  return { opened, open };
}

function storeOnEngineA(initialStatus?: unknown) {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const store = setUpStore({ chat });
  const bus = browserEventBus(initialStatus);
  store.dispatch(subscribeToBus(browserStatusInterest, () => undefined));
  bus.start(store);
  store.dispatch(updateConfig({ lspUrl: ENGINE_A, apiKey: "key-a" }));
  store.dispatch(openTab(`chat:${chatId}`));
  for (const tabId of ["t1", "t2"])
    store.dispatch(showBrowserTabForChat({ chatId, tabId }));
  return { store, chatId, bus };
}

async function switchToEngineB(
  store: AppStore,
  bus: ReturnType<typeof browserEventBus>,
) {
  store.dispatch(updateConfig({ lspUrl: ENGINE_B, apiKey: "key-b" }));
  bus.status(status("runtime-b", ["t1"]));
  await waitFor(() =>
    expect(
      selectProjectBrowserStatus(store.getState())?.tabs.map((t) => t.tab_id),
    ).toEqual(["t1"]),
  );
  expect(bus.opens.at(-1)?.startsWith(ENGINE_B)).toBe(true);
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 50));

function expectEngineBUntouched(store: AppStore, chatId: string) {
  const state = store.getState();
  expect(selectProjectBrowserStatus(state)).toMatchObject({
    runtime_id: "runtime-b",
    tabs: [expect.objectContaining({ tab_id: "t1" })],
  });
  expect(selectBrowserViewOwners(state)).toEqual({ t1: chatId, t2: chatId });
}

describe("late replies from an engine the GUI no longer uses", () => {
  it("never publish a tab operation's status into the new engine's scope", async () => {
    const held = gate();
    server.use(
      http.post(`${ENGINE_A}/v1/browser/project/tab`, async () => {
        await held.opened;
        return HttpResponse.json(status("runtime-a", ["a-only"]));
      }),
    );
    const { store, chatId, bus } = storeOnEngineA();
    const operation = store.dispatch(
      tabsApi.endpoints.browserTabOp.initiate({ op: "close", tab_id: "t9" }),
    );
    await switchToEngineB(store, bus);
    held.open();
    const outcome = await operation;
    await settle();
    expectEngineBUntouched(store, chatId);
    if (!("error" in outcome)) throw new Error("the late reply was delivered");
    expect(isShellScopeChanged(outcome.error)).toBe(true);
    expect(browserShellErrorMessage(outcome.error)).toBe(
      "The browser engine changed; try again",
    );
  });

  it("never publish a navigation's status into the new engine's scope", async () => {
    const held = gate();
    server.use(
      http.post(`${ENGINE_A}/v1/browser/project/navigate`, async () => {
        await held.opened;
        return HttpResponse.json(status("runtime-a", ["a-only"]));
      }),
    );
    const { store, chatId, bus } = storeOnEngineA();
    const navigation = store.dispatch(
      browserApi.endpoints.projectBrowserNavigate.initiate({
        op: "reload",
        tab_id: "t1",
      }),
    );
    await switchToEngineB(store, bus);
    held.open();
    const outcome = await navigation;
    await settle();
    expectEngineBUntouched(store, chatId);
    if (!("error" in outcome)) throw new Error("the late reply was delivered");
    expect(isShellScopeChanged(outcome.error)).toBe(true);
  });

  it("never keeps an old engine's status; the next bus connection asks the new engine", async () => {
    const { store, bus } = storeOnEngineA(status("runtime-a", ["a-only"]));
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())).toMatchObject({
        runtime_id: "runtime-a",
      }),
    );
    expect(bus.opens.at(-1)?.startsWith(ENGINE_A)).toBe(true);
    store.dispatch(updateConfig({ lspUrl: ENGINE_B, apiKey: "key-b" }));
    expect(selectProjectBrowserStatus(store.getState())).toBeUndefined();
    bus.status(status("runtime-b", ["t1", "t2"]));
    await waitFor(() =>
      expect(selectProjectBrowserStatus(store.getState())).toMatchObject({
        runtime_id: "runtime-b",
        tabs: [
          expect.objectContaining({ tab_id: "t1" }),
          expect.objectContaining({ tab_id: "t2" }),
        ],
      }),
    );
    expect(bus.opens.at(-1)?.startsWith(ENGINE_B)).toBe(true);
  });
});
