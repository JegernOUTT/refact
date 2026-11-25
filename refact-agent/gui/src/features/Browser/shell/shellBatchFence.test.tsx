import { addListener } from "@reduxjs/toolkit";
import { act } from "react-dom/test-utils";
import { afterEach, describe, expect, it, vi } from "vitest";
import { setUpStore, type AppStore } from "../../../app/store";
import type {
  ShellEnvelope,
  ShellEvent,
} from "../../../services/refact/browserShellEvents";
import { createDefaultChatState, render } from "../../../utils/test-utils";
import { findLeafByTab } from "../../ChatPanes/panesTree";
import { setApiKey } from "../../Config/configSlice";
import {
  insertBrowserTab,
  openTab,
  selectBrowserViewOwners,
  selectBrowserWindows,
  showBrowserTabForChat,
} from "../../Workspace/workspaceSlice";
import { selectBrowserAgentRecentlyActive } from "../browserViews";
import {
  applyShellEvents,
  selectShellGeneration,
  selectShellTab,
  selectShellTabs,
} from "./browserShellSlice";
import { applyShellFixture, shellHistory, shellTab } from "./testUtils";
import { useFollowAgentDriver } from "./useFollowAgent";

const PREVIOUS_GENERATION = 1;

function Driver() {
  useFollowAgentDriver();
  return null;
}

function chatStore() {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const store = setUpStore({ chat });
  store.dispatch(openTab(`chat:${chatId}`));
  return { store, chatId };
}

function leafOf(store: AppStore, chatId: string, tabId: string) {
  const group = store.getState().workspace.groups[`chat:${chatId}`];
  return group ? findLeafByTab(group.root, `browser:${tabId}`) : null;
}

function changeCredentialsAndCatchUp(store: AppStore, tabIds: string[]) {
  act(() => {
    store.dispatch(setApiKey("rotated-key"));
  });
  const current = shellHistory("runtime-a");
  act(() => {
    applyShellFixture(
      store,
      current.snapshot(tabIds.map((tabId) => shellTab(tabId))),
      ...[1, 2, 3, 4, 5].map((index) =>
        current.next({
          type: "tab_updated",
          tab_id: tabIds[0],
          patch: { title: `Title ${index}` },
        }),
      ),
    );
  });
  expect(store.getState().browserShell.position).toEqual({
    runtime_id: "runtime-a",
    epoch: 1,
    seq: 5,
  });
}

function staleBatch(...events: [number, ShellEvent][]): ShellEnvelope[] {
  const history = shellHistory("runtime-a");
  return events.map(([seq, event]) => history.at(seq, event));
}

const snapshotEvent = (tabIds: string[]): ShellEvent => ({
  type: "snapshot",
  tabs: tabIds.map((tabId) => shellTab(tabId)),
  downloads: [],
});

afterEach(() => {
  vi.useRealTimers();
});

describe("batches of an earlier credential generation", () => {
  it("never close, open or record tabs in the workspace, even when runtime, epoch and seq overlap", () => {
    const { store, chatId } = chatStore();
    for (const tabId of ["t1", "t2"])
      store.dispatch(showBrowserTabForChat({ chatId, tabId }));
    applyShellFixture(
      store,
      shellHistory("runtime-a").snapshot([shellTab("t1"), shellTab("t2")]),
    );
    changeCredentialsAndCatchUp(store, ["t1", "t2"]);
    const tabsBefore = leafOf(store, chatId, "t1")?.tabIds;
    store.dispatch(
      applyShellEvents(
        staleBatch(
          [3, snapshotEvent(["t1", "t2"])],
          [4, { type: "tab_closed", tab_id: "t2", reason: "page" }],
          [
            5,
            {
              type: "tab_created",
              tab: shellTab("p1", { opener_tab_id: "t1", initiator: "page" }),
              opener_tab_id: "t1",
              disposition: "foreground",
              initiator: "page",
            },
          ],
        ),
        PREVIOUS_GENERATION,
      ),
    );
    store.dispatch(
      applyShellEvents(
        staleBatch(
          [2, snapshotEvent(["t1", "t2"])],
          [
            3,
            {
              type: "agent_activity",
              tab_id: "t1",
              chat_id: chatId,
              root_chat_id: null,
              batch_id: "batch-stale",
              phase: "end",
              ok: true,
            },
          ],
        ),
        PREVIOUS_GENERATION,
      ),
    );
    const state = store.getState();
    expect(selectBrowserViewOwners(state)).toEqual({ t1: chatId, t2: chatId });
    expect(leafOf(store, chatId, "t1")?.tabIds).toEqual(tabsBefore);
    expect(
      selectShellTabs(state, "runtime-a").map((tab) => tab.tab_id),
    ).toEqual(["t1", "t2"]);
    expect(selectShellTab(state, "runtime-a", "t1")?.title).toBe("Title 5");
    expect(
      selectBrowserAgentRecentlyActive(state, "runtime-a", "t1", Date.now()),
    ).toBe(false);
    expect(selectShellGeneration(state)).toBe(PREVIOUS_GENERATION + 1);
  });

  it("never make a window follow the agent", () => {
    vi.useFakeTimers({ toFake: ["Date"] });
    vi.setSystemTime(1_700_000_000_000);
    const { store, chatId } = chatStore();
    render(<Driver />, { store });
    act(() => {
      store.dispatch(
        showBrowserTabForChat({ chatId, tabId: "tab-1", automatic: true }),
      );
      for (const tabId of ["tab-2", "tab-3"])
        store.dispatch(insertBrowserTab({ chatId, tabId, activate: false }));
    });
    const window = () =>
      selectBrowserWindows(store.getState()).find(
        (candidate) => candidate.chatId === chatId,
      );
    act(() => {
      applyShellFixture(
        store,
        shellHistory("runtime-a").snapshot(
          ["tab-1", "tab-2", "tab-3"].map((tabId) => shellTab(tabId)),
        ),
      );
    });
    changeCredentialsAndCatchUp(store, ["tab-1", "tab-2", "tab-3"]);
    expect(window()?.activeTabId).toBe("tab-1");
    const placements: string[] = [];
    store.dispatch(
      addListener({
        predicate: () => true,
        effect: (action) => {
          if (
            insertBrowserTab.match(action) ||
            showBrowserTabForChat.match(action)
          )
            placements.push(action.payload.tabId);
        },
      }),
    );
    act(() => {
      store.dispatch(
        applyShellEvents(
          staleBatch(
            [2, snapshotEvent(["tab-1", "tab-2", "tab-3"])],
            [
              3,
              {
                type: "agent_activity",
                tab_id: "tab-3",
                chat_id: chatId,
                root_chat_id: null,
                batch_id: "batch-stale",
                phase: "start",
              },
            ],
          ),
          PREVIOUS_GENERATION,
        ),
      );
    });
    expect(window()?.activeTabId).toBe("tab-1");
    expect(placements).toEqual([]);
    expect(selectShellGeneration(store.getState())).toBe(
      PREVIOUS_GENERATION + 1,
    );
  });
});
