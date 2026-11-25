import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { setUpStore, type AppStore } from "../../../app/store";
import type {
  ShellAgentPhase,
  ShellEvent,
} from "../../../services/refact/browserShellEvents";
import { server } from "../../../utils/mockServer";
import {
  createDefaultChatState,
  fireEvent,
  screen,
  waitFor,
} from "../../../utils/test-utils";
import {
  insertBrowserTab,
  openTab,
  selectBrowserWindows,
  setActiveTab,
  showBrowserTabForChat,
} from "../../Workspace/workspaceSlice";
import { AgentActivityBanner } from "./AgentActivityBanner";
import {
  applyShellEvents,
  followAgentPaused,
  followAgentSet,
  selectFollowAgent,
} from "./browserShellSlice";
import {
  applyShellFixture,
  renderWithShell,
  shellHistory,
  shellTab,
} from "./testUtils";
import { FOLLOW_PAUSE_MS } from "./useFollowAgent";

const NOW = 1_700_000_000_000;
const STATUS = {
  project_id: "p",
  running: true,
  connected: true,
  runtime_id: "runtime-a",
  active_tab: "tab-1",
  tabs: [],
};

type History = ReturnType<typeof shellHistory>;

function setup() {
  const first = createDefaultChatState();
  const second = createDefaultChatState();
  const other = first.current_thread_id;
  const chatId = second.current_thread_id;
  const chat = {
    ...first,
    current_thread_id: chatId,
    open_thread_ids: [other, chatId],
    threads: { ...first.threads, ...second.threads },
  };
  const store = setUpStore({ chat });
  act(() => {
    store.dispatch(openTab(`chat:${other}`));
    store.dispatch(openTab(`chat:${chatId}`));
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-1" }));
    store.dispatch(
      insertBrowserTab({ chatId, tabId: "tab-2", activate: false }),
    );
  });
  const history = shellHistory("runtime-a");
  act(() => {
    applyShellFixture(
      store,
      history.snapshot([
        shellTab("tab-1"),
        shellTab("tab-2", { title: "Pricing" }),
      ]),
    );
  });
  const view = renderWithShell(
    <AgentActivityBanner runtimeId="runtime-a" tabId="tab-1" />,
    { store },
  );
  return { ...view, store, history, chatId, other };
}

const windowOf = (store: AppStore) =>
  selectBrowserWindows(store.getState()).filter((window) =>
    window.tabIds.includes("tab-1"),
  )[0];

function emit(store: AppStore, history: History, ...events: ShellEvent[]) {
  act(() => {
    store.dispatch(
      applyShellEvents(events.map((event) => history.next(event))),
    );
  });
}

const agent = (
  chatId: string,
  tabId: string,
  phase: ShellAgentPhase,
  summary?: string,
): ShellEvent => ({
  type: "agent_activity",
  tab_id: tabId,
  chat_id: chatId,
  root_chat_id: null,
  batch_id: "batch-1",
  phase,
  ...(summary === undefined
    ? {}
    : { step: { index: 1, action: "click", summary } }),
});

function tabRequests(failure?: { status: number; detail: string }) {
  const bodies: unknown[] = [];
  server.use(
    http.post("*/v1/browser/project/tab", async ({ request }) => {
      bodies.push(await request.json());
      return failure
        ? HttpResponse.json(
            { detail: failure.detail, code: "not_found" },
            { status: failure.status },
          )
        : HttpResponse.json(STATUS);
    }),
  );
  return bodies;
}

beforeEach(() => {
  vi.useFakeTimers({ toFake: ["Date"] });
  vi.setSystemTime(NOW);
});

afterEach(() => {
  vi.useRealTimers();
});

describe("AgentActivityBanner while the agent acts", () => {
  it("stays hidden until an agent acts on this tab and while it acts elsewhere", () => {
    const { store, history, chatId } = setup();
    expect(screen.queryByRole("group", { name: "Agent activity" })).toBeNull();
    emit(store, history, agent(chatId, "tab-2", "start"));
    expect(screen.queryByRole("group", { name: "Agent activity" })).toBeNull();
    emit(store, history, agent(chatId, "tab-1", "tab"));
    expect(
      screen.getByRole("group", { name: "Agent activity" }),
    ).toHaveTextContent("Agent: working on this tab…");
  });

  it("shows the current step and goes away when the batch ends", () => {
    const { store, history, chatId } = setup();
    emit(store, history, agent(chatId, "tab-1", "start"));
    emit(store, history, agent(chatId, "tab-1", "step", "clicking 'Submit'"));
    expect(screen.getByText("Agent: clicking 'Submit'…")).toBeInTheDocument();
    emit(store, history, agent(chatId, "tab-1", "step", "typing in 'Email'…"));
    expect(screen.getByText("Agent: typing in 'Email'…")).toBeInTheDocument();
    emit(store, history, agent(chatId, "tab-1", "end"));
    expect(screen.queryByRole("group", { name: "Agent activity" })).toBeNull();
  });

  it("drops the tab a batch moved away from even without an end event for it", () => {
    const { store, history, chatId } = setup();
    emit(store, history, agent(chatId, "tab-1", "start"));
    expect(
      screen.getByRole("group", { name: "Agent activity" }),
    ).toBeInTheDocument();
    emit(store, history, agent(chatId, "tab-2", "tab"));
    expect(screen.queryByRole("group", { name: "Agent activity" })).toBeNull();
  });

  it("shows page-provided step text with invisible characters made visible", () => {
    const { store, history, chatId } = setup();
    emit(
      store,
      history,
      agent(chatId, "tab-1", "step", "open evil\u202Etxt.exe"),
    );
    expect(
      screen.getByText("Agent: open evil⟨U+202E⟩txt.exe…"),
    ).toBeInTheDocument();
  });

  it("offers Stop following only while the window follows, and stops it", () => {
    const { store, history, chatId } = setup();
    emit(store, history, agent(chatId, "tab-1", "step", "clicking"));
    expect(screen.queryByRole("button", { name: "Stop following" })).toBeNull();
    act(() => {
      store.dispatch(
        followAgentSet({ leafId: windowOf(store).leafId, enabled: true }),
      );
    });
    fireEvent.click(screen.getByRole("button", { name: "Stop following" }));
    expect(
      selectFollowAgent(store.getState(), windowOf(store).leafId)?.enabled,
    ).toBe(false);
    expect(screen.queryByRole("button", { name: "Stop following" })).toBeNull();
    expect(
      screen.getByRole("button", { name: "Take over" }),
    ).toBeInTheDocument();
  });

  it("takes the tab over for the user", async () => {
    const bodies = tabRequests();
    const { store, history, chatId } = setup();
    emit(store, history, agent(chatId, "tab-1", "step", "clicking"));
    fireEvent.click(screen.getByRole("button", { name: "Take over" }));
    await waitFor(() =>
      expect(bodies).toEqual([
        { op: "set_access", tab_id: "tab-1", agent_access: "user_only" },
      ]),
    );
  });

  it("reports a failed take over, with invisible characters of the message made visible", async () => {
    tabRequests({ status: 404, detail: "No such tab\u202E" });
    const { store, history, chatId } = setup();
    emit(store, history, agent(chatId, "tab-1", "step", "clicking"));
    fireEvent.click(screen.getByRole("button", { name: "Take over" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "No such tab⟨U+202E⟩",
    );
  });

  it("cuts a long step to one line and keeps the whole text as the tooltip", () => {
    const { store, history, chatId } = setup();
    const long = "x".repeat(200);
    emit(store, history, agent(chatId, "tab-1", "step", long));
    const line = screen.getByText(`Agent: ${"x".repeat(119)}…`);
    expect(line).toHaveAttribute("title", long);
  });
});

describe("AgentActivityBanner after a take over", () => {
  it("tells the user the tab is theirs and gives it back", async () => {
    const bodies = tabRequests();
    const { store, history } = setup();
    emit(store, history, {
      type: "tab_updated",
      tab_id: "tab-1",
      patch: { agent_access: "user_only" },
    });
    const bar = screen.getByRole("group", { name: "Agent access" });
    expect(bar).toHaveTextContent("You took over this tab");
    expect(screen.queryByRole("button", { name: "Take over" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Give back" }));
    await waitFor(() =>
      expect(bodies).toEqual([
        { op: "set_access", tab_id: "tab-1", agent_access: "shared" },
      ]),
    );
    emit(store, history, {
      type: "tab_updated",
      tab_id: "tab-1",
      patch: { agent_access: "shared" },
    });
    expect(screen.queryByRole("group", { name: "Agent access" })).toBeNull();
  });
});

describe("AgentActivityBanner jump bar", () => {
  const paused = (store: AppStore) =>
    act(() => {
      store.dispatch(
        followAgentSet({ leafId: windowOf(store).leafId, enabled: true }),
      );
      store.dispatch(
        followAgentPaused({
          leafId: windowOf(store).leafId,
          until_ms: NOW + FOLLOW_PAUSE_MS,
        }),
      );
    });

  it("offers a jump to the tab the agent moved to while following is paused", () => {
    const { store, history, chatId } = setup();
    paused(store);
    emit(store, history, agent(chatId, "tab-2", "tab"));
    expect(windowOf(store).activeTabId).toBe("tab-1");
    expect(screen.getByRole("status")).toHaveTextContent(
      "Agent moved to Pricing",
    );
    fireEvent.click(screen.getByRole("button", { name: "Jump" }));
    expect(windowOf(store).activeTabId).toBe("tab-2");
    expect(screen.queryByRole("button", { name: "Jump" })).toBeNull();
  });

  it("jumps even though the pause is still running, and resumes following", () => {
    const { store, history, chatId } = setup();
    paused(store);
    emit(store, history, agent(chatId, "tab-2", "tab"));
    fireEvent.click(screen.getByRole("button", { name: "Jump" }));
    expect(
      selectFollowAgent(store.getState(), windowOf(store).leafId)
        ?.paused_until_ms,
    ).toBeNull();
  });

  it("shows nothing while the window does not follow, and appears once it does", () => {
    const { store, history, chatId } = setup();
    emit(store, history, agent(chatId, "tab-2", "tab"));
    expect(screen.queryByRole("button", { name: "Jump" })).toBeNull();
    act(() => {
      store.dispatch(
        followAgentSet({ leafId: windowOf(store).leafId, enabled: true }),
      );
    });
    expect(screen.getByRole("button", { name: "Jump" })).toBeInTheDocument();
  });

  it("goes away when the agent finishes", () => {
    const { store, history, chatId } = setup();
    paused(store);
    emit(store, history, agent(chatId, "tab-2", "tab"));
    expect(screen.getByRole("button", { name: "Jump" })).toBeInTheDocument();
    emit(store, history, agent(chatId, "tab-2", "end"));
    expect(screen.queryByRole("button", { name: "Jump" })).toBeNull();
  });

  it("is not offered for a tab another visible chat is showing", () => {
    const { store, history, chatId, other } = setup();
    act(() => {
      store.dispatch(showBrowserTabForChat({ chatId: other, tabId: "tab-3" }));
      store.dispatch(setActiveTab(`chat:${other}`));
    });
    emit(store, history, {
      type: "tab_created",
      tab: shellTab("tab-3"),
      opener_tab_id: null,
      disposition: "background",
      initiator: "agent",
    });
    paused(store);
    emit(store, history, agent(chatId, "tab-2", "tab"));
    expect(screen.getByRole("button", { name: "Jump" })).toBeInTheDocument();
    emit(store, history, agent(chatId, "tab-3", "tab"));
    expect(screen.queryByRole("button", { name: "Jump" })).toBeNull();
  });

  it("shows the target's title without invisible characters", () => {
    const { store, history, chatId } = setup();
    paused(store);
    emit(store, history, {
      type: "tab_updated",
      tab_id: "tab-2",
      patch: { title: "Pay\u200Bments" },
    });
    emit(store, history, agent(chatId, "tab-2", "tab"));
    expect(screen.getByRole("status")).toHaveTextContent(
      "Agent moved to Pay⟨U+200B⟩ments",
    );
  });
});
