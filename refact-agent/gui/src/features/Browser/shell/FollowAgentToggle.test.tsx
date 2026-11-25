import { act } from "react-dom/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { setUpStore, type AppStore } from "../../../app/store";
import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  within,
} from "../../../utils/test-utils";
import {
  insertBrowserTab,
  openTab,
  selectBrowserWindows,
  showBrowserTabForChat,
} from "../../Workspace/workspaceSlice";
import type { ShellEvent } from "../../../services/refact/browserShellEvents";
import {
  applyShellEvents,
  followAgentSet,
  selectFollowAgent,
} from "./browserShellSlice";
import { BrowserShell } from "./BrowserShell";
import { FollowAgentToggle } from "./FollowAgentToggle";
import {
  applyShellFixture,
  renderWithShell,
  shellHistory,
  shellTab,
} from "./testUtils";
import { createShellCommandBus } from "./shellCommands";
import { FOLLOW_PAUSE_MS } from "./useFollowAgent";

const NOW = 1_700_000_000_000;

function setup(tabId = "tab-1") {
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const store = setUpStore({ chat });
  act(() => {
    store.dispatch(openTab(`chat:${chatId}`));
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-1" }));
    store.dispatch(
      insertBrowserTab({ chatId, tabId: "tab-2", activate: false }),
    );
  });
  const view = renderWithShell(
    <FollowAgentToggle runtimeId="runtime-a" tabId={tabId} />,
    { store },
  );
  return { ...view, store, chatId };
}

const leafOf = (store: AppStore) => selectBrowserWindows(store.getState())[0];
const followOf = (store: AppStore) =>
  selectFollowAgent(store.getState(), leafOf(store).leafId);
const toggle = () => screen.getByRole("button", { name: "Follow agent" });

function agentActsOn(store: AppStore, tabId: string) {
  const history = shellHistory("runtime-a");
  const event: ShellEvent = {
    type: "agent_activity",
    tab_id: tabId,
    chat_id: leafOf(store).chatId,
    root_chat_id: null,
    batch_id: "batch-1",
    phase: "step",
    step: { index: 1, action: "click", summary: "clicking 'Submit'" },
  };
  act(() => {
    applyShellFixture(
      store,
      history.snapshot([shellTab("tab-1"), shellTab("tab-2")]),
    );
    store.dispatch(applyShellEvents([history.next(event)]));
  });
}

beforeEach(() => {
  vi.useFakeTimers({ toFake: ["Date"] });
  vi.setSystemTime(NOW);
});

afterEach(() => {
  vi.useRealTimers();
});

describe("FollowAgentToggle", () => {
  it("shows the switch for a tab in a browser window and nothing for any other tab", () => {
    const shown = setup();
    expect(toggle()).toBeInTheDocument();
    expect(shown.commands.handles("toggleFollow")).toBe(true);
    shown.unmount();
    const hidden = setup("tab-unknown");
    expect(screen.queryByRole("button", { name: "Follow agent" })).toBeNull();
    expect(hidden.commands.handles("toggleFollow")).toBe(false);
  });

  it("reflects the window's switch and flips it on click", () => {
    const { store } = setup();
    expect(toggle()).toHaveAttribute("aria-pressed", "false");
    fireEvent.click(toggle());
    expect(toggle()).toHaveAttribute("aria-pressed", "true");
    expect(followOf(store)?.enabled).toBe(true);
    fireEvent.click(toggle());
    expect(toggle()).toHaveAttribute("aria-pressed", "false");
    expect(followOf(store)?.enabled).toBe(false);
  });

  it("is pressed for a window the agent opened", () => {
    const { store } = setup();
    act(() => {
      store.dispatch(
        followAgentSet({ leafId: leafOf(store).leafId, enabled: true }),
      );
    });
    expect(toggle()).toHaveAttribute("aria-pressed", "true");
  });

  it("handles the toggleFollow command for the menu and shortcuts", () => {
    const { commands, store } = setup();
    expect(commands.handles("toggleFollow")).toBe(true);
    act(() => {
      expect(commands.dispatch("toggleFollow")).toBe(true);
    });
    expect(followOf(store)?.enabled).toBe(true);
    act(() => {
      commands.dispatch("toggleFollow");
    });
    expect(followOf(store)?.enabled).toBe(false);
  });

  it("jumps to the tab the agent is working on when it is switched on", () => {
    const { store } = setup();
    agentActsOn(store, "tab-2");
    expect(leafOf(store).activeTabId).toBe("tab-1");
    fireEvent.click(toggle());
    expect(leafOf(store).activeTabId).toBe("tab-2");
  });

  it("stays where it is when the agent works on the tab already shown", () => {
    const { store } = setup();
    agentActsOn(store, "tab-1");
    fireEvent.click(toggle());
    expect(leafOf(store).activeTabId).toBe("tab-1");
    expect(followOf(store)?.enabled).toBe(true);
  });

  it("pauses following for five seconds after user input, refreshed at most once a second", () => {
    const { commands, store } = setup();
    fireEvent.click(toggle());
    act(() => commands.signal("userActivity"));
    expect(followOf(store)?.paused_until_ms).toBe(NOW + FOLLOW_PAUSE_MS);
    vi.setSystemTime(NOW + 500);
    act(() => commands.signal("userActivity"));
    expect(followOf(store)?.paused_until_ms).toBe(NOW + FOLLOW_PAUSE_MS);
    vi.setSystemTime(NOW + 1500);
    act(() => commands.signal("userActivity"));
    expect(followOf(store)?.paused_until_ms).toBe(NOW + 1500 + FOLLOW_PAUSE_MS);
  });

  it("does not pause a window that is not following", () => {
    const { commands, store } = setup();
    act(() => commands.signal("userActivity"));
    expect(followOf(store)).toBeUndefined();
    fireEvent.click(toggle());
    fireEvent.click(toggle());
    vi.setSystemTime(NOW + 2 * 1000);
    act(() => commands.signal("userActivity"));
    expect(followOf(store)?.enabled).toBe(false);
    expect(followOf(store)?.paused_until_ms).toBeNull();
  });

  it("clears a pause when following is switched on again", () => {
    const { commands, store } = setup();
    fireEvent.click(toggle());
    act(() => commands.signal("userActivity"));
    expect(followOf(store)?.paused_until_ms).not.toBeNull();
    fireEvent.click(toggle());
    fireEvent.click(toggle());
    expect(followOf(store)?.paused_until_ms).toBeNull();
  });
});

describe("FollowAgentToggle inside the browser shell", () => {
  function shell() {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const store = setUpStore({ chat });
    act(() => {
      store.dispatch(openTab(`chat:${chatId}`));
      store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-1" }));
    });
    render(
      <BrowserShell
        tabId="tab-1"
        runtimeId="runtime-a"
        url="https://example.test/start"
        live
        disabled={false}
        run={() => Promise.resolve(true)}
        onError={vi.fn()}
        commands={createShellCommandBus()}
      >
        <div data-testid="page">page</div>
      </BrowserShell>,
      { store },
    );
    return store;
  }

  it("sits in the toolbar and follows user input anywhere in the surface", () => {
    const store = shell();
    const toolbar = screen.getByRole("toolbar", { name: "Browser toolbar" });
    fireEvent.click(
      within(toolbar).getByRole("button", { name: "Follow agent" }),
    );
    expect(followOf(store)?.enabled).toBe(true);
    expect(followOf(store)?.paused_until_ms).toBeNull();
    fireEvent.pointerDown(screen.getByTestId("page"));
    expect(followOf(store)?.paused_until_ms).toBe(NOW + FOLLOW_PAUSE_MS);
  });

  it("shows the agent's activity on the page and its Stop following action", () => {
    const store = shell();
    fireEvent.click(screen.getByRole("button", { name: "Follow agent" }));
    agentActsOn(store, "tab-1");
    const banner = screen.getByRole("group", { name: "Agent activity" });
    expect(banner).toHaveTextContent("Agent: clicking 'Submit'…");
    fireEvent.click(
      within(banner).getByRole("button", { name: "Stop following" }),
    );
    expect(followOf(store)?.enabled).toBe(false);
  });
});
