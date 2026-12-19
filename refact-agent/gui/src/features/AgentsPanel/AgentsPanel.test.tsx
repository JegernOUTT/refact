import { readFileSync } from "node:fs";

import { afterEach, describe, expect, test, vi } from "vitest";
import { act } from "react-dom/test-utils";
import { screen, waitFor, within } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { coreBusFixture } from "../../__tests__/coreBusFixture";
import {
  selectBusProjection,
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import type { AppStore } from "../../app/store";

import type { BackgroundAgentSummary } from "../../services/refact";
import type { ChatMessages } from "../../services/refact/types";
import {
  receiveAgentRosterEvent,
  rejectAgentRosterStream,
} from "../../services/refact/backgroundAgents";
import { applyChatEvent } from "../Chat/Thread";
import { agentsPanelSlice, selectAgentRosterSource } from "./agentsPanelSlice";
import { setApiKey, updateConfig } from "../Config/configSlice";
import { setCurrentProjectInfo } from "../Chat/currentProject";
import { clearError } from "../Errors/errorsSlice";
import { clearInformation } from "../Errors/informationSlice";
import {
  createDefaultChatState,
  render as renderWithStore,
} from "../../utils/test-utils";
import { server } from "../../utils/mockServer";
import { AgentsSection } from "./AgentsPanel";

const chatId = "parent-chat";

const agentsPanelCss = readFileSync(
  "src/features/AgentsPanel/AgentsPanel.module.css",
  "utf8",
);
function agent(
  id: string,
  parentChatId: string,
  childChatId: string | null,
  overrides: Partial<BackgroundAgentSummary> = {},
): BackgroundAgentSummary {
  return {
    agent_id: id,
    parent_chat_id: parentChatId,
    child_chat_id: childChatId,
    kind: "subagent",
    status: "running",
    title: id,
    progress: null,
    step_count: 0,
    last_activity: "2026-08-31T10:00:00Z",
    target_files: [],
    edited_files: [],
    diff_summary: null,
    conflict_summary: null,
    result_summary: null,
    error: null,
    started_at: null,
    finished_at: null,
    change_seq: 1,
    ...overrides,
  };
}

function panelState(agents: BackgroundAgentSummary[]) {
  const chat = createDefaultChatState();
  const [sourceRuntime] = Object.values(chat.threads);
  chat.current_thread_id = chatId;
  chat.open_thread_ids = [chatId];
  chat.threads = {
    [chatId]: {
      ...sourceRuntime,
      thread: { ...sourceRuntime.thread, id: chatId },
      background_agents: Object.fromEntries(
        agents.map((item) => [item.agent_id, item]),
      ),
    },
  };
  return {
    chat,
    config: { host: "web" as const, dev: true, lspPort: 8001, themeProps: {} },
    agentsPanel: {
      ...agentsPanelSlice.getInitialState(),
      liveAgents: Object.fromEntries(
        agents.map((item) => [item.agent_id, item]),
      ),
    },
  };
}

const roster = (payload: unknown, id = chatId) => ({
  topic: "agents.status" as const,
  chat_id: id,
  payload,
});
const rootsInterest = { topic: "workspace.roots" } as const;
const rootsKey = {
  ...rootsInterest,
  scope: { kind: "project", project_id: "project-test" },
};
const roots = (root = "") => ({
  ...rootsInterest,
  payload: { workspace_roots: root ? [root] : [], project_root: root || null },
});
const stores: AppStore[] = [];
const buses: ReturnType<typeof coreBusFixture>[] = [];

function installRosterBus(
  initial: Parameters<typeof coreBusFixture>[0] = [roster([])],
  snapshot: Parameters<typeof coreBusFixture>[1] = (key) =>
    key.topic === rootsInterest.topic ? roots() : undefined,
) {
  const bus = coreBusFixture(initial, snapshot);
  buses.push(bus);
  server.use(...bus.handlers);
  return bus;
}

function render(
  ui: Parameters<typeof renderWithStore>[0],
  options?: Parameters<typeof renderWithStore>[1],
  bus = installRosterBus([
    roster(
      Object.values(options?.preloadedState?.agentsPanel?.liveAgents ?? {}),
    ),
  ]),
) {
  const view = renderWithStore(ui, options);
  stores.push(view.store);
  act(() => {
    view.store.dispatch(startEventBus());
  });
  return { ...view, bus };
}

describe("AgentsSection", () => {
  afterEach(() => {
    for (const store of stores.splice(0)) store.dispatch(stopEventBus());
    for (const bus of buses.splice(0)) bus.close();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  test("prompts for a chat when the dock has no focused chat", () => {
    render(<AgentsSection chatId={null} />);

    expect(
      screen.getByText("Open a chat to see its agents"),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("radiogroup", { name: "Agents filter" }),
    ).not.toBeInTheDocument();
  });

  test("shows loading before an empty state when the focused chat has no agents", async () => {
    const { bus } = render(
      <AgentsSection chatId={chatId} />,
      {
        preloadedState: panelState([]),
      },
      installRosterBus([]),
    );

    expect(
      screen.getByRole("status", { name: "Loading agents…" }),
    ).toBeInTheDocument();
    expect(screen.queryByText("No agents")).not.toBeInTheDocument();
    await waitFor(() =>
      expect(bus.controls.at(-1)?.replace).toEqual([
        rootsKey,
        {
          topic: "agents.status",
          scope: {
            kind: "project",
            project_id: "project-test",
            chat_id: chatId,
          },
        },
      ]),
    );
    bus.push(roster([]));
    expect(await screen.findByText("No agents")).toBeInTheDocument();
    expect(screen.getByText("No agents are running.")).toBeInTheDocument();
  });

  test("reconciles bus roster and live rows, counts, and usage by sequence with terminal ties", async () => {
    const running = agent("worker", chatId, "worker-chat", {
      title: "Worker",
      current_tool: "cat",
      tokens_used: 100,
    });
    const restOnly = agent("rest-only", chatId, null, { tokens_used: 200 });
    const liveDone = agent("live-done", chatId, null, { status: "completed" });
    const restDone = agent("rest-done", chatId, null);
    const bus = installRosterBus([
      roster([
        running,
        restOnly,
        { ...liveDone, status: "running" },
        { ...restDone, status: "completed" },
      ]),
    ]);
    const { user, store } = render(
      <AgentsSection chatId={chatId} />,
      {
        preloadedState: panelState([running, liveDone, restDone]),
      },
      bus,
    );

    expect(await screen.findByText("rest-only")).toBeInTheDocument();
    act(() => {
      const source = selectAgentRosterSource(store.getState());
      store.dispatch(
        agentsPanelSlice.actions.agentRosterReceived({
          source,
          agents: [running, liveDone, restDone],
        }),
      );
    });
    expect(
      screen.getByRole("radio", { name: "Active (2)" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("radio", { name: "All (4)" })).toBeInTheDocument();
    expect(screen.getByTestId("agents-aggregate-usage")).toHaveTextContent(
      "300 tokens",
    );
    act(() => {
      store.dispatch(
        receiveAgentRosterEvent(selectAgentRosterSource(store.getState()), {
          type: "background_agent_updated",
          chat_id: chatId,
          seq: "1",
          agent: {
            ...running,
            status: "completed",
            change_seq: 2,
            tokens_used: 800,
          },
        }),
      );
    });
    expect(
      screen.getByRole("radio", { name: "Active (1)" }),
    ).toBeInTheDocument();
    expect(screen.queryByText("Worker")).not.toBeInTheDocument();
    expect(screen.getByTestId("agents-aggregate-usage")).toHaveTextContent(
      "1.0k tokens",
    );
    await user.click(screen.getByRole("radio", { name: /^All/ }));
    expect(screen.getByText("Worker")).toBeInTheDocument();
    expect(
      screen
        .getAllByTestId(/^agent-state-/u)
        .filter((line) => line.textContent === "Completed"),
    ).toHaveLength(3);
    expect(store.getState().agentsPanel.tab).toBe("all");
    expect(screen.queryByText("cat")).not.toBeInTheDocument();
    expect(screen.queryByLabelText("Message Worker")).not.toBeInTheDocument();
    expect(screen.queryByLabelText("Cancel Worker")).not.toBeInTheDocument();
  });

  test("keeps compact filter counts and keyboard selection wired to Redux", async () => {
    expect(agentsPanelCss).toMatch(
      /\.tabs\s*\{[^}]*grid-auto-columns: minmax\(0, 1fr\)[^}]*min-width: 0[^}]*max-width: 100%/u,
    );
    const { user, store } = render(<AgentsSection chatId={chatId} />, {
      preloadedState: panelState([
        agent("active", chatId, null),
        agent("finished", chatId, null, { status: "completed" }),
      ]),
    });
    const active = await screen.findByRole("radio", { name: "Active (1)" });
    const all = screen.getByRole("radio", { name: "All (2)" });
    const timeline = screen.getByRole("radio", { name: "Timeline" });
    expect(
      screen.getByRole("radiogroup", { name: "Agents filter" }),
    ).toHaveAttribute("data-layout", "content");
    expect(screen.getByLabelText("1 running agents")).toBeInTheDocument();
    expect(active).toBeChecked();
    // user-event walks every following radio on an arrow key, so drive the
    // native radios with Space, which selects exactly the focused option.
    all.focus();
    await user.keyboard(" ");
    expect(all).toHaveFocus();
    expect(all).toBeChecked();
    expect(store.getState().agentsPanel.tab).toBe("all");
    expect(screen.getByText("finished")).toBeInTheDocument();
    timeline.focus();
    await user.keyboard(" ");
    expect(timeline).toBeChecked();
    expect(store.getState().agentsPanel.tab).toBe("timeline");
    expect(
      screen.getByRole("region", { name: "Agent timeline" }),
    ).toBeVisible();
    active.focus();
    await user.keyboard(" ");
    expect(active).toBeChecked();
    expect(store.getState().agentsPanel.tab).toBe("active");
    expect(screen.queryByText("finished")).not.toBeInTheDocument();
  });

  test("does not carry status rows or expanded details into another chat or revive stale cached records on return", async () => {
    const worker = agent("worker", chatId, null, {
      progress: "Old chat progress",
    });
    const otherChat = "other-chat";
    const bus = installRosterBus([roster([worker]), roster([], otherChat)]);
    const { user, store, rerender } = render(
      <AgentsSection chatId={chatId} />,
      { preloadedState: panelState([]) },
      bus,
    );
    await screen.findByText("worker");
    await user.click(screen.getByLabelText("Expand worker"));
    rerender(<AgentsSection chatId={otherChat} />);
    expect(screen.queryByText("worker")).not.toBeInTheDocument();
    expect(screen.queryByText("Old chat progress")).not.toBeInTheDocument();
    await screen.findByText("No agents");
    act(() => {
      store.dispatch(
        receiveAgentRosterEvent(selectAgentRosterSource(store.getState()), {
          type: "background_agent_updated",
          chat_id: chatId,
          seq: "1",
          agent: { ...worker, status: "completed", change_seq: 2 },
        }),
      );
    });
    rerender(<AgentsSection chatId={chatId} />);
    expect(
      screen.getByRole("radio", { name: "Active (0)" }),
    ).toBeInTheDocument();
    expect(screen.queryByText("worker")).not.toBeInTheDocument();
    await user.click(screen.getByRole("radio", { name: /^All/ }));
    expect(await screen.findByLabelText("Expand worker")).toHaveAttribute(
      "aria-expanded",
      "false",
    );
    expect(screen.queryByLabelText("Cancel worker")).not.toBeInTheDocument();
  });

  test("shows transport errors without declaring an empty roster and retries explicitly", async () => {
    const projections: NonNullable<Parameters<typeof coreBusFixture>[0]> = [
      { ...roster({ code: "unavailable" }), type: "unavailable" },
    ];
    const bus = installRosterBus(projections);
    const { user, store } = render(
      <AgentsSection chatId={chatId} />,
      {
        preloadedState: panelState([]),
      },
      bus,
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Agent data is unavailable",
    );
    expect(screen.queryByText("No agents")).not.toBeInTheDocument();
    projections[0] = roster([agent("cached", chatId, null)]);
    await user.click(screen.getByRole("button", { name: "Retry" }));
    await screen.findByText("cached");
    bus.push({ ...roster({ code: "unavailable" }), type: "unavailable" });
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Showing last known agent data",
    );
    expect(screen.getByText("cached")).toBeInTheDocument();
    expect(screen.queryByText("No agents")).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() =>
      expect(screen.queryByRole("alert")).not.toBeInTheDocument(),
    );
    act(() => {
      store.dispatch(
        rejectAgentRosterStream(
          selectAgentRosterSource(store.getState()),
          new Error("SSE idle timeout"),
        ),
      );
    });
    expect(screen.getByRole("alert")).toHaveTextContent(
      "Showing last known agent data",
    );
    expect(screen.getByText("cached")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() =>
      expect(screen.queryByRole("alert")).not.toBeInTheDocument(),
    );
    expect(bus.controls.filter((control) => control.reset)).toHaveLength(3);
  });

  test("fences endpoint, token and project switches on the same chat, including old live receipts and controls", async () => {
    const worker = agent("private-worker", chatId, "private-child", {
      tokens_used: 900,
      cost_usd: 7,
    });
    const freshWorker = agent("fresh-project-worker", chatId, null);
    const projections: NonNullable<Parameters<typeof coreBusFixture>[0]> = [
      roster([worker]),
      roots("/old-project"),
    ];
    const bus = installRosterBus(projections);
    const withhold = () => {
      projections[0] = { ...roster({ code: "revoked" }), type: "unavailable" };
    };
    const allow = () => {
      projections[0] = roster([worker]);
    };
    const onNavigate = vi.fn();
    const { user, store } = render(
      <AgentsSection chatId={chatId} onNavigate={onNavigate} />,
      {
        preloadedState: {
          ...panelState([]),
          current_project: {
            name: "old-project",
            projectRoot: "/old-project",
          },
        },
      },
      bus,
    );
    await screen.findByText("private-worker");
    const oldSource = selectAgentRosterSource(store.getState());
    const oldTitle = screen.getByRole("button", { name: "private-worker" });
    const oldCancel = screen.getByLabelText("Cancel private-worker");
    withhold();
    act(() => {
      store.dispatch(
        updateConfig({ dev: false, lspUrl: "http://127.0.0.1:8124" }),
      );
    });
    expect(screen.queryByText("private-worker")).not.toBeInTheDocument();
    expect(screen.getByTestId("agents-aggregate-usage")).not.toHaveTextContent(
      "$7",
    );
    await user.click(oldTitle);
    await user.click(oldCancel);
    expect(onNavigate).not.toHaveBeenCalled();
    expect(screen.queryByText("Cancel subtree")).not.toBeInTheDocument();
    await screen.findByRole("alert");
    allow();
    await user.click(screen.getByRole("button", { name: "Retry" }));
    await screen.findByText("private-worker");
    withhold();
    act(() => {
      store.dispatch(setApiKey("new-secret-principal"));
    });
    expect(screen.queryByText("private-worker")).not.toBeInTheDocument();
    await screen.findByRole("alert");
    act(() => {
      store.dispatch(
        receiveAgentRosterEvent(oldSource, {
          type: "background_agent_updated",
          chat_id: chatId,
          seq: "200",
          agent: { ...worker, change_seq: 200 },
        }),
      );
      store.dispatch(
        applyChatEvent({
          type: "background_agent_updated",
          chat_id: chatId,
          seq: "201",
          agent: worker,
        }),
      );
    });
    expect(screen.queryByText("private-worker")).not.toBeInTheDocument();
    allow();
    await user.click(screen.getByRole("button", { name: "Retry" }));
    await screen.findByText("private-worker");
    expect(selectBusProjection(store.getState(), rootsInterest)).toEqual(
      roots("/old-project").payload,
    );
    expect(bus.requests).toHaveLength(3);
    const previousRequest = bus.requests[2];
    expect(previousRequest.signal.aborted).toBe(false);
    expect(previousRequest.headers.get("authorization")).toBe(
      "Bearer new-secret-principal",
    );
    expect(new URL(previousRequest.url).port).toBe("8124");
    const previousConnection = bus.controls.at(-1)?.connection_id;
    const previousProjectSource = selectAgentRosterSource(store.getState());
    const previousProjectTitle = screen.getByRole("button", {
      name: "private-worker",
    });
    const previousProjectCancel = screen.getByLabelText(
      "Cancel private-worker",
    );
    const firstProjectControl = bus.controls.length;
    const interest = {
      topic: "agents.status",
      scope: { kind: "project", project_id: "project-test", chat_id: chatId },
    };
    const rejectOldReceipt = (seq: number) => {
      act(() => {
        expect(
          store.dispatch(
            receiveAgentRosterEvent(previousProjectSource, {
              type: "background_agent_updated",
              chat_id: chatId,
              seq: String(seq),
              agent: { ...worker, change_seq: seq },
            }),
          ),
        ).toBe(false);
      });
      expect(screen.queryByText("private-worker")).not.toBeInTheDocument();
    };
    projections[0] = roster([worker]);
    act(() => {
      store.dispatch(
        setCurrentProjectInfo({
          name: "other-project",
          projectRoot: "/other-project",
        }),
      );
    });
    expect(screen.queryByText("private-worker")).not.toBeInTheDocument();
    expect(screen.queryByText("No agents")).not.toBeInTheDocument();
    expect(JSON.stringify(store.getState().backgroundAgentsApi)).not.toContain(
      "new-secret-principal",
    );
    expect(store.getState().chat.threads[chatId]).toBeUndefined();
    rejectOldReceipt(202);
    await user.click(previousProjectTitle);
    await user.click(previousProjectCancel);
    expect(onNavigate).not.toHaveBeenCalled();
    expect(screen.queryByText("Cancel subtree")).not.toBeInTheDocument();
    await waitFor(() => {
      expect(previousRequest.signal.aborted).toBe(true);
      expect(bus.requests).toHaveLength(4);
      expect(store.getState().eventBus.status).toBe("connected");
    });
    const replacement = bus.requests[3];
    const replacementControl = bus.controls[firstProjectControl];
    expect(replacement.method).toBe("GET");
    expect(replacement.url).toBe(previousRequest.url);
    expect(replacement.headers.get("authorization")).toBe(
      previousRequest.headers.get("authorization"),
    );
    expect(replacementControl.connection_id).not.toBe(previousConnection);
    expect(replacementControl.reset).toBeUndefined();
    expect(replacementControl.replace).toEqual([rootsKey]);
    expect(
      selectBusProjection(store.getState(), rootsInterest),
    ).toBeUndefined();
    expect(screen.queryByText("private-worker")).not.toBeInTheDocument();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Agent data is unavailable",
    );

    projections.splice(0, projections.length, roots("/other-project"));
    bus.push(roots("/other-project"));
    await waitFor(() =>
      expect(bus.controls[firstProjectControl + 1]?.replace).toEqual([
        rootsKey,
        interest,
      ]),
    );
    await waitFor(() =>
      expect(selectBusProjection(store.getState(), rootsInterest)).toEqual(
        roots("/other-project").payload,
      ),
    );

    bus.topicError("agents.status", "revoked", undefined, chatId);
    await waitFor(() =>
      expect(screen.getByRole("alert")).toHaveTextContent(
        "Agent data is hidden",
      ),
    );
    expect(screen.queryByText("No agents")).not.toBeInTheDocument();
    await act(async () => {
      bus.push(roster([worker]));
      await Promise.resolve();
    });
    expect(screen.getByRole("alert")).toHaveTextContent("Agent data is hidden");
    expect(screen.queryByText("private-worker")).not.toBeInTheDocument();
    await waitFor(() =>
      expect(
        bus.controls
          .slice(firstProjectControl + 2)
          .map(({ replace, reset }) => ({ replace, reset })),
      ).toEqual([{ replace: [] }]),
    );
    const retryFrom = bus.controls.length;
    projections.push(roster([freshWorker]));
    await user.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByText("fresh-project-worker")).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    rejectOldReceipt(203);
    expect(screen.getByText("fresh-project-worker")).toBeInTheDocument();
    expect(bus.requests).toHaveLength(4);
    expect(replacement.signal.aborted).toBe(false);
    expect(
      bus.controls
        .slice(retryFrom)
        .map(({ replace, reset }) => ({ replace, reset })),
    ).toEqual([{ replace: [rootsKey] }, { replace: [rootsKey, interest] }]);
    expect(
      bus.controls
        .slice(firstProjectControl)
        .every(
          (control) =>
            control.connection_id === replacementControl.connection_id,
        ),
    ).toBe(true);
    expect(
      bus.controls
        .flatMap((control) => control.replace ?? [])
        .filter((entry) => entry.topic === "agents.status")
        .every(
          (entry) =>
            entry.scope.kind === "project" && entry.scope.chat_id === chatId,
        ),
    ).toBe(true);
  });

  test("denial clears bus and live rows and old receipts cannot restore them before or after fresh recovery", async () => {
    const worker = agent("rest-private", chatId, null, { cost_usd: 5 });
    const live = agent("live-private", chatId, null, { cost_usd: 3 });
    const bus = installRosterBus([roster([worker])]);
    const { user, store } = render(
      <AgentsSection chatId={chatId} />,
      {
        preloadedState: panelState([]),
      },
      bus,
    );
    await screen.findByText("rest-private");
    const source = selectAgentRosterSource(store.getState());
    act(() => {
      store.dispatch(
        receiveAgentRosterEvent(source, {
          type: "background_agent_updated",
          chat_id: chatId,
          seq: "1",
          agent: live,
        }),
      );
    });
    expect(screen.getByText("live-private")).toBeInTheDocument();
    bus.send({
      v: 1,
      topic: "_bus",
      type: "topic_error",
      payload: {
        topic: "agents.status",
        scope: { kind: "project", project_id: "project-test", chat_id: chatId },
        code: "revoked",
      },
    });
    bus.push(roster([agent("queued-old-agent", chatId, null)]));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Agent data is hidden",
    );
    act(() => {
      store.dispatch(
        receiveAgentRosterEvent(source, {
          type: "background_agent_updated",
          chat_id: chatId,
          seq: "2",
          agent: { ...live, change_seq: 2 },
        }),
      );
    });
    expect(screen.queryByText("rest-private")).not.toBeInTheDocument();
    expect(screen.queryByText("live-private")).not.toBeInTheDocument();
    expect(screen.getByTestId("agents-aggregate-usage")).toHaveTextContent(
      "0 tokens",
    );
    await user.click(screen.getByRole("button", { name: "Retry" }));
    await screen.findByText("rest-private");
    act(() => {
      store.dispatch(
        receiveAgentRosterEvent(source, {
          type: "background_agent_updated",
          chat_id: chatId,
          seq: "3",
          agent: { ...live, change_seq: 3 },
        }),
      );
    });
    expect(screen.queryByText("live-private")).not.toBeInTheDocument();
    expect(screen.queryByText("queued-old-agent")).not.toBeInTheDocument();
    act(() => {
      store.dispatch(
        receiveAgentRosterEvent(selectAgentRosterSource(store.getState()), {
          type: "background_agent_updated",
          chat_id: chatId,
          seq: "4",
          agent: { ...live, change_seq: 4 },
        }),
      );
    });
    expect(screen.getByText("live-private")).toBeInTheDocument();
  });

  test("hides a previously accepted roster when the authenticated connection is revoked", async () => {
    const bus = installRosterBus([
      roster([agent("private-agent", chatId, null)]),
    ]);
    const { store } = render(
      <AgentsSection chatId={chatId} />,
      {
        preloadedState: panelState([]),
      },
      bus,
    );
    await screen.findByText("private-agent");
    const source = selectAgentRosterSource(store.getState());
    bus.send({
      v: 1,
      topic: "_bus",
      type: "closing",
      payload: { code: "revoked" },
    });
    expect(await screen.findByRole("alert")).toBeInTheDocument();
    expect(screen.queryByText("private-agent")).not.toBeInTheDocument();
    expect(
      screen.queryByLabelText("Cancel private-agent"),
    ).not.toBeInTheDocument();
    expect(store.getState().agentsPanel.rosters).toEqual({});
    expect(
      selectAgentRosterSource(store.getState()).generation,
    ).toBeGreaterThan(source.generation);
  });

  test("keeps a same-identity reconnect non-actionable until both fresh roots and fresh roster arrive", async () => {
    const previous = agent("previous-agent", chatId, "previous-child");
    const next = agent("fresh-agent", chatId, "fresh-child");
    const projections = [roots(), roster([previous])];
    const bus = installRosterBus(projections, () => undefined);
    const onNavigate = vi.fn();
    const { store, user } = render(
      <AgentsSection chatId={chatId} onNavigate={onNavigate} />,
      { preloadedState: panelState([]) },
      bus,
    );
    const oldTitle = await screen.findByRole("button", {
      name: "previous-agent",
    });
    const oldCancel = screen.getByLabelText("Cancel previous-agent");
    const oldSource = selectAgentRosterSource(store.getState());
    const identity = store.getState().eventBus.identity;
    const beforeReconnect = bus.controls.length;
    projections.length = 0;
    bus.close();

    await waitFor(() => {
      expect(bus.requests).toHaveLength(2);
      expect(bus.controls[beforeReconnect]?.replace).toEqual([rootsKey]);
      expect(store.getState().eventBus.status).toBe("connected");
    });
    expect(store.getState().eventBus.identity).toEqual(identity);
    expect(store.getState().agentsPanel.rosters).toEqual({});
    expect(screen.queryByText("previous-agent")).not.toBeInTheDocument();
    expect(
      screen.queryByLabelText("Cancel previous-agent"),
    ).not.toBeInTheDocument();
    await user.click(oldTitle);
    await user.click(oldCancel);
    expect(onNavigate).not.toHaveBeenCalled();
    expect(screen.queryByText("Cancel subtree")).not.toBeInTheDocument();

    bus.push(roots());
    const key = {
      topic: "agents.status",
      scope: { ...rootsKey.scope, chat_id: chatId },
    };
    await waitFor(() =>
      expect(bus.controls[beforeReconnect + 1]?.replace).toEqual([
        rootsKey,
        key,
      ]),
    );
    expect(screen.queryByText("previous-agent")).not.toBeInTheDocument();
    expect(
      screen.queryByLabelText("Cancel previous-agent"),
    ).not.toBeInTheDocument();
    const currentSource = selectAgentRosterSource(store.getState());
    expect(currentSource.generation).toBeGreaterThan(oldSource.generation);
    for (const source of [oldSource, currentSource]) {
      expect(
        store.dispatch(
          receiveAgentRosterEvent(source, {
            type: "background_agent_updated",
            chat_id: chatId,
            seq: "200",
            agent: previous,
          }),
        ),
      ).toBe(false);
    }
    expect(store.getState().agentsPanel.liveAgents).toEqual({});

    bus.push(roster([next]));
    await user.click(
      await screen.findByRole("button", { name: "fresh-agent" }),
    );
    expect(onNavigate).toHaveBeenCalledExactlyOnceWith("fresh-child");
    expect(screen.getByLabelText("Cancel fresh-agent")).toBeInTheDocument();
    expect(screen.queryByText("previous-agent")).not.toBeInTheDocument();
    expect(store.getState().agentsPanel.acceptedDisclosure).toBe(
      currentSource.disclosure,
    );
    expect(bus.requests).toHaveLength(2);
    expect(bus.controls.slice(beforeReconnect)).toHaveLength(2);
  });

  test("uses one authenticated feed and sends no recurring network requests over five minutes", async () => {
    vi.useFakeTimers();
    const fetchSpy = vi.spyOn(globalThis, "fetch");
    const initial = panelState([]);
    const { bus } = render(<AgentsSection chatId={chatId} />, {
      preloadedState: {
        ...initial,
        config: { ...initial.config, apiKey: "roster-bus-test" },
      },
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(100);
    });
    expect(screen.getByText("No agents")).toBeInTheDocument();
    expect(bus.requests).toHaveLength(1);
    expect(bus.requests[0].headers.get("authorization")).toBe(
      "Bearer roster-bus-test",
    );
    expect(bus.controls).toHaveLength(2);
    expect(bus.controls[0].replace).toEqual([rootsKey]);
    expect(fetchSpy).toHaveBeenCalledTimes(3);
    for (let elapsed = 0; elapsed < 300_000; elapsed += 15_000) {
      await act(async () => {
        await vi.advanceTimersByTimeAsync(15_000);
        bus.send({ v: 1, topic: "_bus", type: "heartbeat", payload: {} });
        window.dispatchEvent(new Event("focus"));
        document.dispatchEvent(new Event("visibilitychange"));
      });
    }
    expect(bus.requests).toHaveLength(1);
    expect(bus.controls).toHaveLength(2);
    expect(fetchSpy).toHaveBeenCalledTimes(3);
  });

  test("renders a three-level hierarchy and aggregate usage", async () => {
    const root = agent("root", chatId, "child-chat", {
      title: "Root agent",
      tokens_used: 1200,
      cost_usd: 0.34,
    });
    const child = agent("child", "child-chat", "grandchild-chat", {
      title: "Child agent",
      tokens_used: 800,
    });
    const grandchild = agent("grandchild", "grandchild-chat", null, {
      title: "Grandchild agent",
    });
    const { user } = render(<AgentsSection chatId={chatId} />, {
      preloadedState: panelState([root, child, grandchild]),
    });

    expect(await screen.findByText("Root agent")).toBeInTheDocument();
    expect(screen.getByTestId("agents-aggregate-usage")).toHaveTextContent(
      "2.0k tokens · $0.34",
    );
    await user.click(screen.getByLabelText("Expand Root agent"));
    expect(screen.getByText("Child agent")).toBeInTheDocument();
    await user.click(screen.getByLabelText("Expand Child agent"));
    expect(screen.getByText("Grandchild agent")).toBeInTheDocument();
    const collapse = screen.getByLabelText("Collapse Root agent");
    await user.click(collapse);
    expect(collapse).toHaveAttribute("aria-expanded", "false");
    expect(
      screen.queryByRole("button", { name: "Grandchild agent" }),
    ).not.toBeInTheDocument();
  });

  test("expands leaf details with the keyboard independently of navigation and retains summaries and every file", async () => {
    const onNavigate = vi.fn();
    const worker = agent("leaf", chatId, "leaf-chat", {
      progress: "Checking the source",
      goal_summary: "Repair the sidebar",
      error: "Safe failure detail",
      result_summary: "Result remains inspectable",
      diff_summary: "Five files changed",
      conflict_summary: "Merge conflict detail",
      target_files: ["one.ts", "two.ts", "three.ts", "four.ts", "five.ts"],
      questions: [{ id: "q1", text: "Which model?" }],
      started_at: "2026-08-31T09:00:00Z",
      finished_at: "2026-08-31T11:00:00Z",
      merge_status: "conflict",
    });
    const { user } = render(
      <AgentsSection chatId={chatId} onNavigate={onNavigate} />,
      {
        preloadedState: panelState([worker]),
      },
    );
    const expand = await screen.findByRole("button", { name: "Expand leaf" });
    expand.focus();
    await user.keyboard("{Enter}");
    expect(onNavigate).not.toHaveBeenCalled();
    const details = document.getElementById(
      expand.getAttribute("aria-controls") ?? "",
    );
    if (!details) throw new Error("details region missing");
    const inDetails = within(details);
    expect(inDetails.getByText("Checking the source")).toBeInTheDocument();
    expect(inDetails.getByText("Repair the sidebar")).toBeInTheDocument();
    expect(inDetails.getByText("Safe failure detail")).toBeInTheDocument();
    expect(
      inDetails.getByText("Result remains inspectable"),
    ).toBeInTheDocument();
    expect(inDetails.getByText("Five files changed")).toBeInTheDocument();
    expect(inDetails.getByText("Merge conflict detail")).toBeInTheDocument();
    expect(inDetails.getByText("five.ts")).toBeInTheDocument();
    expect(inDetails.getAllByText("Which model?").length).toBeGreaterThan(0);
    expect(inDetails.getByText("Awaiting answer")).toBeInTheDocument();
    expect(inDetails.getByText(/^Started /)).toBeInTheDocument();
    expect(inDetails.getByText(/^Active \d/)).toBeInTheDocument();
    expect(inDetails.getByText(/^Finished /)).toBeInTheDocument();
    expect(inDetails.getByText("Merge conflict")).toBeInTheDocument();
    await user.keyboard("{Enter}");
    expect(details).toHaveAttribute("aria-hidden", "true");
    expect(details).toHaveAttribute("inert");
    await user.click(screen.getByRole("button", { name: "leaf" }));
    expect(onNavigate).toHaveBeenCalledExactlyOnceWith("leaf-chat");
  });

  test("navigates once from the title, posts a message, copies agent details, and confirms cancellation", async () => {
    const onNavigate = vi.fn();
    let cancelBody: unknown;
    let messageBody: unknown;
    server.use(
      http.post("*/v1/background-agents/worker/cancel", async ({ request }) => {
        cancelBody = await request.json();
        return HttpResponse.json({});
      }),
      http.post(
        "*/v1/background-agents/worker/message",
        async ({ request }) => {
          messageBody = await request.json();
          return HttpResponse.json({});
        },
      ),
    );
    const worker = agent("worker", chatId, "worker-chat", {
      title: "Worker",
      worktree_branch: "refact/task/worker",
    });
    const { user, store } = render(
      <AgentsSection chatId={chatId} onNavigate={onNavigate} />,
      {
        preloadedState: panelState([worker]),
      },
    );

    await user.click(await screen.findByRole("button", { name: "Worker" }));
    expect(onNavigate).toHaveBeenCalledExactlyOnceWith("worker-chat");
    await user.click(screen.getByLabelText("Copy agent ID"));
    expect(
      screen.getByLabelText("Copy agent ID").querySelector("svg"),
    ).toBeInTheDocument();
    await user.click(screen.getByLabelText("Copy branch"));
    expect(
      screen.getByLabelText("Copy branch").querySelector("svg"),
    ).toBeInTheDocument();
    act(() => {
      store.dispatch(clearInformation());
    });
    await user.click(screen.getByLabelText("Message Worker"));
    await user.type(
      screen.getByLabelText("Message for Worker"),
      "Please check tests",
    );
    await user.click(screen.getByLabelText("Send message"));
    await waitFor(() => {
      expect(messageBody).toEqual({
        chat_id: chatId,
        text: "Please check tests",
      });
      expect(store.getState().information.message).toBe(
        "Message accepted for delivery to agent.",
      );
    });
    act(() => {
      store.dispatch(clearInformation());
    });
    await user.click(screen.getByLabelText("Cancel Worker"));
    expect(screen.getByText("Cancel this agent subtree?")).toBeInTheDocument();
    expect(cancelBody).toBeUndefined();
    await user.click(screen.getByText("Cancel subtree"));
    await waitFor(() => {
      expect(cancelBody).toEqual({ chat_id: chatId, subtree: true });
      expect(store.getState().information.message).toBe(
        "Cancellation requested for this agent subtree.",
      );
    });
    expect(onNavigate).toHaveBeenCalledTimes(1);
    expect(screen.getByLabelText("Cancel Worker")).toBeInTheDocument();
  });

  test("retains backend mutation errors and message drafts without implying successful control", async () => {
    const token = "a2-ui-fixture-credential";
    const opaque = "Q7bR9nVm4kXa2cDf8pLs6tHy3wUz5eGj";
    const messageDetail = `Message not accepted: ownership changed ${token} ${opaque}`;
    const cancelDetail = `Cancellation denied: ownership changed ${token} ${opaque}`;
    expect(token.length).toBeGreaterThan(0);
    expect(messageDetail).toContain(token);
    expect(cancelDetail).toContain(token);
    server.use(
      http.post("*/v1/background-agents/worker/message", () =>
        HttpResponse.json(
          { detail: messageDetail, nested: { credential: token } },
          { status: 409 },
        ),
      ),
      http.post("*/v1/background-agents/worker/cancel", () =>
        HttpResponse.json(
          { error: cancelDetail, nested: { credential: token } },
          { status: 401 },
        ),
      ),
    );
    const initial = panelState([agent("worker", chatId, null)]);
    const { user, store } = render(<AgentsSection chatId={chatId} />, {
      preloadedState: {
        ...initial,
        config: { ...initial.config, apiKey: token },
      },
    });
    await user.click(await screen.findByLabelText("Message worker"));
    await user.type(
      screen.getByLabelText("Message for worker"),
      "Keep this draft",
    );
    await user.click(screen.getByLabelText("Send message"));
    await waitFor(() => {
      expect(store.getState().error.message).toBe(
        "Message not accepted: ownership changed [REDACTED] [REDACTED]",
      );
    });
    expect(screen.getByLabelText("Message for worker")).toHaveValue(
      "Keep this draft",
    );
    expect(store.getState().information.message).toBeNull();
    expect(JSON.stringify(store.getState().backgroundAgentsApi)).not.toContain(
      token,
    );
    expect(store.getState().error.message).not.toContain(token);
    expect(store.getState().error.message).not.toContain(opaque);
    expect(document.body.textContent).not.toContain(token);
    act(() => {
      store.dispatch(clearError());
    });
    await user.click(screen.getByLabelText("Cancel worker"));
    await user.click(screen.getByText("Cancel subtree"));
    await waitFor(() => {
      expect(store.getState().error.message).toBe(
        "Cancellation denied: ownership changed [REDACTED] [REDACTED]",
      );
      expect(screen.getByRole("alert")).toHaveTextContent(
        "Agent data is hidden",
      );
    });
    expect(store.getState().information.message).toBeNull();
    expect(screen.queryByLabelText("Cancel worker")).not.toBeInTheDocument();
    expect(JSON.stringify(store.getState().backgroundAgentsApi)).not.toContain(
      token,
    );
    expect(store.getState().error.message).not.toContain(token);
    expect(store.getState().error.message).not.toContain(opaque);
    expect(document.body.textContent).not.toContain(token);
  });

  test("hides message and cancel actions for terminal agents", async () => {
    const done = agent("done", chatId, "done-chat", {
      status: "completed",
      title: "Finished agent",
    });
    const { user } = render(<AgentsSection chatId={chatId} />, {
      preloadedState: panelState([done]),
    });

    await user.click(await screen.findByRole("radio", { name: "All (1)" }));
    expect(await screen.findByText("Finished agent")).toBeInTheDocument();
    expect(
      screen.queryByLabelText("Message Finished agent"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByLabelText("Cancel Finished agent"),
    ).not.toBeInTheDocument();
    expect(screen.getByLabelText("Copy agent ID")).toBeInTheDocument();
  });

  test("strips agent-kind prefixes and markdown emphasis from displayed titles", async () => {
    const worker = agent("worker", chatId, "worker-chat", {
      title: "Subagent: **Fix the flaky test**",
    });
    render(<AgentsSection chatId={chatId} />, {
      preloadedState: panelState([worker]),
    });

    const title = await screen.findByRole("button", {
      name: "Fix the flaky test",
    });
    expect(title).toBeInTheDocument();
    expect(title).toHaveAttribute("title", "Subagent: **Fix the flaky test**");
    expect(
      screen.getByLabelText("Message Subagent: **Fix the flaky test**"),
    ).toBeInTheDocument();
  });

  test("formats aggregate usage above a million tokens with an M suffix", async () => {
    const heavy = agent("heavy", chatId, null, {
      title: "Heavy agent",
      tokens_used: 4_996_000,
    });
    const { user } = render(<AgentsSection chatId={chatId} />, {
      preloadedState: panelState([heavy]),
    });

    await waitFor(() =>
      expect(screen.getByTestId("agents-aggregate-usage")).toHaveTextContent(
        "5.0M tokens",
      ),
    );
    const row = screen.getByTestId("agent-row-heavy");
    expect(row).not.toHaveTextContent("5.0M");
    await user.click(screen.getByLabelText("Expand Heavy agent"));
    expect(
      within(screen.getByTestId("agent-details-heavy")).getByLabelText("Usage"),
    ).toHaveTextContent("5.0M tokens");
  });

  test("hides terminal tool state and costs without a positive finite value", async () => {
    const done = agent("done", chatId, "done-chat", {
      status: "completed",
      current_tool: "shell",
      cost_usd: 0,
      title: "Finished agent",
    });
    const { user } = render(<AgentsSection chatId={chatId} />, {
      preloadedState: panelState([done]),
    });

    await user.click(screen.getByRole("radio", { name: /^All/ }));
    expect(screen.queryByText("shell")).not.toBeInTheDocument();
    expect(screen.getByTestId("agents-aggregate-usage")).not.toHaveTextContent(
      "$",
    );
  });

  test("reserves no chevron slot on leaf rows and overlays row actions", () => {
    expect(agentsPanelCss).not.toMatch(/\.expandSpacer/u);
    expect(agentsPanelCss).toMatch(
      /\.nodeActions\s*\{[\s\S]*position: absolute[\s\S]*pointer-events: none/u,
    );
    expect(agentsPanelCss).toMatch(
      /@media \(hover: none\), \(pointer: coarse\)[\s\S]*\.nodeActions[\s\S]*pointer-events: auto/u,
    );
  });

  test("honours reduced motion through both the media query and the html attribute", () => {
    expect(agentsPanelCss).toMatch(
      /@media \(prefers-reduced-motion: reduce\)[\s\S]*\.nodeRow,[\s\S]*transition: none/u,
    );
    expect(agentsPanelCss).toMatch(
      /html\[data-reduced-motion="on"\] \.nodeRow/u,
    );
  });
});

describe("AgentsSection supervision", () => {
  afterEach(() => {
    for (const store of stores.splice(0)) store.dispatch(stopEventBus());
    for (const bus of buses.splice(0)) bus.close();
    localStorage.clear();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  const project = { name: "supervised", projectRoot: "/private/repo" };
  const time = (minute: number) =>
    `2026-08-31T10:${String(minute).padStart(2, "0")}:00Z`;

  test("leads collapsed rows with activity, blockers, claims and observed evidence while demoting raw tool, model and cost", async () => {
    const editing = agent("editing", chatId, "editing-chat", {
      title: "Subagent: Redesign rows",
      current_tool:
        "update_textdoc: src/features/AgentsPanel/AgentTreeNode.tsx",
      progress: "Rewriting the row",
      model: "opus-model-x",
      tokens_used: 1500,
      cost_usd: 0.25,
      step_count: 4,
    });
    const blocked = agent("blocked", chatId, null, {
      title: "Port probe",
      current_tool: "shell: npm test",
      questions: [{ id: "q1", text: "Which port should I use?" }],
    });
    const finished = agent("finished", chatId, "finished-chat", {
      title: "Flaky fix",
      status: "completed",
      result_summary: "Fixed the flaky test\nLong explanation",
      edited_files: ["a.ts", "b.ts"],
      diff_summary: " 2 files changed, 5 insertions(+), 1 deletion(-)",
      merge_status: "merged",
      current_tool: "shell: stale",
    });
    const { user } = render(<AgentsSection chatId={chatId} />, {
      preloadedState: panelState([editing, blocked, finished]),
    });

    const row = await screen.findByTestId("agent-row-editing");
    const state = within(row).getByTestId("agent-state-editing");
    expect(within(state).getByText("Editing")).toHaveAttribute(
      "data-tone",
      "accent",
    );
    expect(within(state).getByText("AgentTreeNode.tsx")).toHaveAttribute(
      "title",
      "src/features/AgentsPanel/AgentTreeNode.tsx",
    );
    expect(within(row).getByText("Rewriting the row")).toBeInTheDocument();
    expect(within(row).getByText("Reported")).toHaveAttribute(
      "title",
      "Reported by the agent; not verified by the engine",
    );
    expect(within(row).getByText("4 steps")).toBeInTheDocument();
    for (const demoted of ["update_textdoc", "opus-model-x", "$0.25", "1.5k"])
      expect(row).not.toHaveTextContent(demoted);

    await user.click(screen.getByLabelText("Expand Subagent: Redesign rows"));
    const details = screen.getByTestId("agent-details-editing");
    expect(within(details).getByTitle("Raw tool call")).toHaveTextContent(
      "update_textdoc: src/features/AgentsPanel/AgentTreeNode.tsx",
    );
    const usage = within(details).getByLabelText("Usage");
    expect(within(usage).getByText("opus-model-x")).toBeInTheDocument();
    expect(within(usage).getByText("1.5k tokens")).toBeInTheDocument();
    expect(within(usage).getByText("$0.25")).toBeInTheDocument();

    const blockedState = screen.getByTestId("agent-state-blocked");
    expect(
      within(blockedState).getByText("Waiting for your answer"),
    ).toHaveAttribute("data-tone", "warning");
    expect(
      within(blockedState).getByText("Which port should I use?"),
    ).toBeInTheDocument();
    expect(blockedState).not.toHaveTextContent("npm test");
    expect(
      screen.getByLabelText("1 agent waiting for you"),
    ).toBeInTheDocument();

    await user.click(screen.getByRole("radio", { name: /^All/ }));
    const done = screen.getByTestId("agent-row-finished");
    expect(within(done).getByTestId("agent-state-finished")).toHaveTextContent(
      /^Completed$/u,
    );
    expect(within(done).getByText("Fixed the flaky test")).toHaveAttribute(
      "title",
      "Fixed the flaky test\nLong explanation",
    );
    expect(within(done).getByText("2 files · +5 −1")).toBeInTheDocument();
    expect(within(done).getByText("Merged")).toBeInTheDocument();
    expect(done).not.toHaveTextContent("stale");
  });

  test("summarizes unseen milestones, persists an explicit mark-read as a hashed cursor, and resurfaces later milestones", async () => {
    const done = agent("done", chatId, "done-chat", {
      title: "Finished work",
      status: "completed",
      started_at: time(1),
      finished_at: time(5),
      last_activity: time(5),
    });
    const running = agent("running", chatId, "running-chat", {
      title: "Still going",
      started_at: time(2),
      last_activity: time(6),
    });
    const { user, store, rerender } = render(
      <AgentsSection chatId={chatId} />,
      {
        preloadedState: {
          ...panelState([done, running]),
          current_project: project,
        },
      },
      installRosterBus([roster([done, running]), roster([], "other-chat")]),
    );

    const digest = await screen.findByRole("region", { name: "Agent digest" });
    expect(digest).toHaveTextContent("Not marked read yet");
    expect(digest).toHaveTextContent("1 finished · 2 started");
    expect(within(digest).getAllByRole("listitem")).toHaveLength(3);
    expect(
      within(screen.getByTestId("agent-row-running")).getByText("New"),
    ).toBeInTheDocument();
    expect(localStorage.length).toBe(0);

    await user.click(within(digest).getByRole("button", { name: "Mark read" }));
    await waitFor(() =>
      expect(
        screen.queryByRole("region", { name: "Agent digest" }),
      ).not.toBeInTheDocument(),
    );
    expect(screen.queryByText("New")).not.toBeInTheDocument();
    const stored = JSON.stringify(
      Array.from({ length: localStorage.length }, (_, index) => {
        const key = localStorage.key(index) ?? "";
        return [key, localStorage.getItem(key)];
      }),
    );
    expect(stored).toContain("refact:agents-panel:last-seen:v1:");
    expect(stored).toContain(String(Date.parse(time(6))));
    for (const secret of [chatId, "Finished work", "/private/repo", "done"])
      expect(stored).not.toContain(secret);

    rerender(<AgentsSection chatId="other-chat" />);
    await screen.findByText("No agents");
    rerender(<AgentsSection chatId={chatId} />);
    await screen.findByTestId("agent-row-running");
    expect(
      screen.queryByRole("region", { name: "Agent digest" }),
    ).not.toBeInTheDocument();

    act(() => {
      store.dispatch(
        receiveAgentRosterEvent(selectAgentRosterSource(store.getState()), {
          type: "background_agent_updated",
          chat_id: chatId,
          seq: "2",
          agent: {
            ...running,
            status: "failed",
            error: "Exit code 1",
            finished_at: time(9),
            change_seq: 2,
          },
        }),
      );
    });
    const resurfaced = await screen.findByRole("region", {
      name: "Agent digest",
    });
    expect(resurfaced).toHaveTextContent("Since you last marked read");
    expect(resurfaced).toHaveTextContent("1 failed");
    expect(within(resurfaced).getAllByRole("listitem")).toHaveLength(1);
    expect(resurfaced).toHaveTextContent("FailedStill going");
  });

  test("does not advance read state while agent data may be stale", async () => {
    const done = agent("done", chatId, null, {
      status: "completed",
      finished_at: time(5),
    });
    const { user, store } = render(<AgentsSection chatId={chatId} />, {
      preloadedState: {
        ...panelState([done]),
        current_project: project,
      },
    });
    const digest = await screen.findByRole("region", { name: "Agent digest" });
    act(() => {
      store.dispatch(
        rejectAgentRosterStream(
          selectAgentRosterSource(store.getState()),
          new Error("SSE idle timeout"),
        ),
      );
    });
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Showing last known agent data",
    );
    const markRead = within(digest).getByRole("button", { name: "Mark read" });
    expect(markRead).toBeDisabled();
    await user.click(markRead);
    expect(localStorage.length).toBe(0);
    expect(digest).toHaveTextContent("Not marked read yet");
  });

  test("filters the recorded timeline and drills into the nested agent or its chat", async () => {
    const onNavigate = vi.fn();
    const root = agent("root", chatId, "root-chat", {
      title: "Coordinator",
      started_at: time(1),
      last_activity: time(8),
    });
    const child = agent("child", "root-chat", "child-chat", {
      title: "Broken worker",
      status: "failed",
      error: "Exit code 2\nstack",
      started_at: time(2),
      finished_at: time(7),
    });
    const winner = agent("winner", chatId, null, {
      title: "Good worker",
      status: "completed",
      started_at: time(3),
      finished_at: time(6),
      result_summary: "Shipped it",
    });
    const { user, store } = render(
      <AgentsSection chatId={chatId} onNavigate={onNavigate} />,
      { preloadedState: panelState([root, child, winner]) },
    );

    await user.click(await screen.findByRole("radio", { name: "Timeline" }));
    const timeline = screen.getByRole("region", { name: "Agent timeline" });
    const filters = within(timeline).getByRole("group", {
      name: "Timeline filter",
    });
    expect(
      within(filters).getByRole("button", { name: "All 6" }),
    ).toHaveAttribute("aria-pressed", "true");
    const entries = within(timeline).getAllByRole("listitem");
    expect(entries.map((entry) => entry.textContent)).toEqual([
      expect.stringMatching(/^Last active.*Coordinator/u),
      expect.stringMatching(/^Failed.*Broken worker.*Exit code 2$/u),
      expect.stringMatching(/^Completed.*Good worker.*ReportedShipped it$/u),
      expect.stringMatching(/^Started.*Good worker/u),
      expect.stringMatching(/^Started.*Broken worker/u),
      expect.stringMatching(/^Started.*Coordinator/u),
    ]);

    await user.click(
      within(filters).getByRole("button", { name: "Problems 1" }),
    );
    expect(store.getState().agentsPanel.timelineFilter).toBe("problems");
    const [problem] = within(timeline).getAllByRole("listitem");
    expect(within(timeline).getAllByRole("listitem")).toHaveLength(1);

    await user.click(
      within(problem).getByRole("button", {
        name: "Open chat for Broken worker",
      }),
    );
    expect(onNavigate).toHaveBeenCalledExactlyOnceWith("child-chat");

    await user.click(within(problem).getByTitle("Show in agent tree"));
    expect(store.getState().agentsPanel.tab).toBe("all");
    expect(screen.getByLabelText("Collapse Coordinator")).toHaveAttribute(
      "aria-expanded",
      "true",
    );
    const revealed = await screen.findByTestId("agent-row-child");
    await waitFor(() => expect(revealed).toHaveFocus());
    expect(revealed).toHaveAttribute("data-revealed", "true");
    await user.click(screen.getByRole("radio", { name: "Timeline" }));
    expect(
      within(screen.getByRole("region", { name: "Agent timeline" })).getByRole(
        "button",
        { name: "Problems 1" },
      ),
    ).toHaveAttribute("aria-pressed", "true");
  });

  test("drills from a waiting digest entry and fences stale timeline controls", async () => {
    const onNavigate = vi.fn();
    const waiting = agent("asker", chatId, "asker-chat", {
      title: "Asking agent",
      started_at: time(1),
      questions: [{ id: "q", text: "Proceed?", asked_at: time(2) }],
    });
    const bus = installRosterBus([roster([waiting])]);
    const { user } = render(
      <AgentsSection chatId={chatId} onNavigate={onNavigate} />,
      { preloadedState: panelState([]) },
      bus,
    );
    const digest = await screen.findByRole("region", { name: "Agent digest" });
    await user.click(
      within(
        within(digest).getByRole("list", { name: "Waiting for you" }),
      ).getByRole("button"),
    );
    await waitFor(() =>
      expect(screen.getByTestId("agent-row-asker")).toHaveFocus(),
    );

    await user.click(screen.getByRole("radio", { name: "Timeline" }));
    const needsYou = within(
      screen.getByRole("region", { name: "Agent timeline" }),
    ).getByRole("button", { name: "Needs you 1" });
    await user.click(needsYou);
    const openChat = screen.getByRole("button", {
      name: "Open chat for Asking agent",
    });
    bus.send({
      v: 1,
      topic: "_bus",
      type: "closing",
      payload: { code: "revoked" },
    });
    expect(await screen.findByRole("alert")).toBeInTheDocument();
    expect(
      screen.queryByRole("region", { name: "Agent timeline" }),
    ).not.toBeInTheDocument();
    await user.click(openChat);
    expect(onNavigate).not.toHaveBeenCalled();
  });

  test("keeps digest and timeline usable in a narrow IDE pane", () => {
    expect(agentsPanelCss).toMatch(/container: agents-panel \/ inline-size/u);
    expect(agentsPanelCss).toMatch(
      /@container agents-panel \(max-width: 260px\)[\s\S]*\.digestHeader,[\s\S]*flex-wrap: wrap/u,
    );
    expect(agentsPanelCss).toMatch(
      /\.timelineFilters\s*\{[^}]*flex-wrap: wrap/u,
    );
    expect(agentsPanelCss).not.toMatch(/min-width:\s*\d+px/u);
    expect(agentsPanelCss).toMatch(
      /html\[data-reduced-motion="on"\] \.timelineMain/u,
    );
  });
});

describe("AgentsSection communication", () => {
  afterEach(() => {
    for (const store of stores.splice(0)) store.dispatch(stopEventBus());
    for (const bus of buses.splice(0)) bus.close();
    localStorage.clear();
    vi.restoreAllMocks();
  });

  const at = (minute: number) =>
    Date.parse(`2026-08-31T10:${String(minute).padStart(2, "0")}:00Z`);
  const self = { chat_id: chatId, alias: "fern-27" };
  const worker = {
    chat_id: "worker-chat",
    agent_id: "worker",
    alias: "otter-41",
  };
  const stranger = {
    chat_id: "stranger-chat",
    agent_id: "stranger",
    alias: "ghost-1",
  };
  type Endpoint = { chat_id: string; alias: string; agent_id?: string };
  const route = (
    kind: string,
    from: Endpoint,
    to: Endpoint,
    extra: Record<string, string> = {},
  ) => ({ kind, from, to, ...extra });

  function call(
    id: string,
    name: string,
    args: Record<string, unknown>,
    result: Record<string, unknown>,
    startedAt?: number,
  ): ChatMessages {
    return [
      {
        role: "assistant",
        message_id: `assistant-${id}`,
        content: `ASSISTANT-PROSE ${id}`,
        reasoning_content: `PRIVATE-REASONING ${id}`,
        tool_calls: [
          {
            id,
            index: 0,
            type: "function",
            function: { name, arguments: JSON.stringify(args) },
            ...(startedAt === undefined ? {} : { started_at_ms: startedAt }),
          },
        ],
      },
      {
        role: "tool",
        tool_call_id: id,
        content: `TOOL-OUTPUT ${id}`,
        ...result,
      },
    ];
  }

  function message(
    id: string,
    to: Endpoint,
    args: Record<string, unknown>,
    outcome: string,
    kind = "agent_message",
    toolFailed = false,
  ) {
    return call(id, "agent_message", args, {
      tool_failed: toolFailed,
      extra: {
        delivery_receipt: {
          kind: "agent_message",
          route: route(kind, self, to, {
            ...(typeof args.reply_to === "string"
              ? { question_id: args.reply_to }
              : {}),
          }),
          to,
          delivery_id: `delivery-${id}`,
          outcome,
          accepted: outcome === "duplicate" ? false : true,
        },
      },
    });
  }

  function notice(
    source: string,
    content: string | { m_type: string; m_content: string }[],
    noticeRoute: ReturnType<typeof route>,
    payload: Record<string, unknown> = {},
  ) {
    const metadata = { source, subkind: "system_notice", payload };
    return {
      role: "event" as const,
      content,
      ...metadata,
      event: metadata,
      route: noticeRoute,
    };
  }

  const assignment = call(
    "launch",
    "subagent",
    { task: "Check the palette.\nUse design tokens only." },
    {
      background_agent_id: worker.agent_id,
      background_agent_kind: "subagent",
      background_agent_status: "queued",
      background_agent_parent_chat_id: chatId,
      child_chat_id: worker.chat_id,
      extra: {
        delivery_receipt: {
          kind: "subagent",
          route: route("subagent_brief", self, worker),
          to: worker,
          outcome: "queued",
          accepted: true,
        },
      },
    },
    at(2),
  );
  const question = notice(
    "agents.notice",
    [
      {
        m_type: "text",
        m_content: `[subagent question] agent worker (otter-41, chat_id worker-chat) asks: Which swatch should I use? — answer with agent_message(to="worker", reply_to="q-1", text=...)`,
      },
      { m_type: "image/png", m_content: "aW1hZ2U=" },
    ],
    route("subagent_question", worker, self, { question_id: "q-1" }),
    { created_at_ms: at(5) },
  );
  const answer = message(
    "answer",
    worker,
    { to: worker.agent_id, text: "Use the cobalt swatch.", reply_to: "q-1" },
    "queued",
    "agent_answer",
  );
  const nudge = message(
    "nudge",
    worker,
    { to: worker.agent_id, text: "Ping" },
    "consumed",
  );
  const result = notice(
    "agents.spawn",
    "[background subagent finished]\nagent_id: worker\nsmall_name: otter-41\nstatus: completed\n\nSummary:\nCobalt confirmed.",
    route("subagent_finished", worker, self, { status: "completed" }),
    {
      agent_id: worker.agent_id,
      parent_chat_id: chatId,
      child_chat_id: worker.chat_id,
      status: "completed",
      created_at_ms: 1e30,
      at_ms: -5,
      timestamp: "not a date",
      ts: 1e300,
    },
  );
  const excluded: ChatMessages = [
    ...message(
      "stray",
      stranger,
      { to: stranger.agent_id, text: "STRANGER-BODY" },
      "delivered",
    ),
    ...message(
      "failed",
      worker,
      { to: worker.agent_id, text: "FAILED-BODY" },
      "queued",
      "agent_message",
      true,
    ),
    ...message(
      "duplicate",
      worker,
      { to: worker.agent_id, text: "DUPLICATE-BODY" },
      "duplicate",
    ),
    notice(
      "agents.notice",
      "[subagent question] agent stranger (ghost-1, chat_id stranger-chat) asks: STRANGER-QUESTION",
      route("subagent_question", stranger, self, { question_id: "q-9" }),
    ),
    { role: "user", content: "USER-PROMPT" },
  ];

  function stateWith(
    agents: BackgroundAgentSummary[],
    messages: ChatMessages,
    threadId = chatId,
  ) {
    const state = panelState(agents);
    const runtime = state.chat.threads[chatId];
    state.chat.threads = {
      [threadId]: {
        ...runtime,
        thread: { ...runtime.thread, id: threadId, messages },
      },
    };
    return state;
  }

  const workerAgent = agent("worker", chatId, "worker-chat", {
    title: "Palette worker",
    started_at: "2026-08-31T10:01:00Z",
  });
  const strangerAgent = agent("stranger", "other-chat", "stranger-chat");

  test("lists recorded exchanges with participants, previews, replies, receipts and attachments, newest first", async () => {
    const onNavigate = vi.fn();
    const { user, store } = render(
      <AgentsSection chatId={chatId} onNavigate={onNavigate} />,
      {
        preloadedState: stateWith(
          [workerAgent],
          [...assignment, question, ...answer, ...excluded, ...nudge, result],
        ),
      },
    );

    await user.click(await screen.findByRole("radio", { name: "Timeline" }));
    const section = screen.getByRole("region", { name: "Agent messages" });
    expect(within(section).getByRole("heading")).toHaveTextContent("Messages5");
    const entries = within(section).getAllByRole("article");
    expect(entries.map((entry) => entry.getAttribute("aria-label"))).toEqual([
      "Result from Palette worker to This chat",
      "Message from This chat to Palette worker",
      "Answer from This chat to Palette worker",
      "Question from Palette worker to This chat",
      "Assignment from This chat to Palette worker",
    ]);
    const [done, ping, reply, asked, brief] = entries;

    expect(done).toHaveTextContent("Cobalt confirmed.");
    expect(within(done).queryByRole("list")).not.toBeInTheDocument();
    expect(done.querySelector("time")).toBeNull();
    expect(
      within(ping).getByRole("list", { name: "Message details" }),
    ).toHaveTextContent("Consumed by the recipient");

    expect(reply).toHaveTextContent(
      "In reply to question: Which swatch should I use?",
    );
    expect(reply).toHaveTextContent("Use the cobalt swatch.");
    expect(reply).toHaveTextContent("Queued · not yet delivered");
    expect(reply).not.toHaveTextContent(/Delivered|Consumed/u);

    expect(asked).toHaveTextContent("Which swatch should I use?");
    expect(asked).not.toHaveTextContent("answer with agent_message");
    expect(asked).toHaveTextContent("1 reply recorded");
    expect(asked).toHaveTextContent("1 attachment");
    expect(asked.querySelector("time")).toHaveAttribute(
      "dateTime",
      new Date(at(5)).toISOString(),
    );
    for (const entry of [done, ping, reply, brief])
      expect(entry).not.toHaveTextContent(/attachment/u);

    expect(brief).toHaveTextContent(
      "Check the palette. Use design tokens only.",
    );
    expect(brief).toHaveTextContent("Queued · not yet delivered");
    expect(brief.querySelector("time")).toHaveAttribute(
      "dateTime",
      new Date(at(2)).toISOString(),
    );
    await user.click(within(brief).getByText("Full message"));
    expect(
      within(brief).getByText((_, node) =>
        node?.tagName === "P"
          ? node.textContent === "Check the palette.\nUse design tokens only."
          : false,
      ),
    ).toBeVisible();

    for (const text of [
      "PRIVATE-REASONING",
      "ASSISTANT-PROSE",
      "TOOL-OUTPUT",
      "USER-PROMPT",
      "STRANGER",
      "ghost-1",
      "FAILED-BODY",
      "DUPLICATE-BODY",
      "reply_to",
      "fern-27",
    ])
      expect(section).not.toHaveTextContent(text);

    await user.click(
      within(ping.closest("li") as HTMLElement).getByRole("button", {
        name: "Open chat for Palette worker",
      }),
    );
    expect(onNavigate).toHaveBeenCalledExactlyOnceWith("worker-chat");
    await user.click(
      within(asked).getByRole("button", {
        name: "Show Palette worker in agent tree",
      }),
    );
    expect(store.getState().agentsPanel.tab).toBe("all");
    await waitFor(() =>
      expect(screen.getByTestId("agent-row-worker")).toHaveFocus(),
    );
  });

  test("shows nothing recorded for other chats, unlisted agents, or unproven sends", async () => {
    const { user } = render(<AgentsSection chatId={chatId} />, {
      preloadedState: stateWith(
        [workerAgent, strangerAgent],
        [...excluded, ...assignment, question],
        "other-chat",
      ),
    });

    await user.click(await screen.findByRole("radio", { name: "Timeline" }));
    const section = screen.getByRole("region", { name: "Agent messages" });
    expect(section).toHaveTextContent("No agent messages");
    expect(within(section).queryByRole("article")).not.toBeInTheDocument();
  });

  test("claims no delivery without a receipt and drops unrecognized results and agents outside this chat's roster", async () => {
    const approval = call(
      "approve",
      "agent_approval",
      { action: "approve", request_id: "req-1" },
      {
        content: JSON.stringify({
          request_id: "req-1",
          agent_id: "worker",
          decision: "approved",
        }),
      },
    );
    const unrecognized = call(
      "continue",
      "agent_lifecycle",
      { action: "continue", agent_id: "worker", instruction: "Keep going." },
      { content: "not a recognized receipt" },
    );
    const { user } = render(<AgentsSection chatId={chatId} />, {
      preloadedState: stateWith(
        [workerAgent],
        [
          ...approval,
          ...unrecognized,
          ...message(
            "peer",
            stranger,
            { to: stranger.agent_id, text: "STRANGER-BODY" },
            "delivered",
          ),
          ...nudge,
        ],
      ),
    });

    await user.click(await screen.findByRole("radio", { name: "Timeline" }));
    const section = screen.getByRole("region", { name: "Agent messages" });
    const entries = within(section).getAllByRole("article");
    expect(entries.map((entry) => entry.getAttribute("aria-label"))).toEqual([
      "Message from This chat to Palette worker",
      "Approved from This chat to Palette worker",
    ]);
    expect(entries[1]).toHaveTextContent("Approved request req-1");
    expect(
      within(entries[1]).queryByRole("list", { name: "Message details" }),
    ).not.toBeInTheDocument();
    expect(entries[1]).not.toHaveTextContent(/Queued|Delivered|Consumed/u);
    expect(section).not.toHaveTextContent(/Keep going|STRANGER/u);
  });

  test("hides exchanges and fences their controls once agent access is revoked", async () => {
    const onNavigate = vi.fn();
    const bus = installRosterBus([roster([workerAgent])]);
    const { user } = render(
      <AgentsSection chatId={chatId} onNavigate={onNavigate} />,
      { preloadedState: stateWith([], [...nudge]) },
      bus,
    );

    await user.click(await screen.findByRole("radio", { name: "Timeline" }));
    const openChat = within(
      screen.getByRole("region", { name: "Agent messages" }),
    ).getByRole("button", { name: "Open chat for Palette worker" });
    bus.send({
      v: 1,
      topic: "_bus",
      type: "closing",
      payload: { code: "revoked" },
    });
    expect(await screen.findByRole("alert")).toBeInTheDocument();
    expect(
      screen.queryByRole("region", { name: "Agent messages" }),
    ).not.toBeInTheDocument();
    await user.click(openChat);
    expect(onNavigate).not.toHaveBeenCalled();
  });

  test("keeps exchanges readable in a narrow IDE pane", () => {
    expect(agentsPanelCss).toMatch(
      /@container agents-panel \(max-width: 260px\)[\s\S]*\.commHead\s*\{[\s\S]*flex-wrap: wrap/u,
    );
    expect(agentsPanelCss).toMatch(/\.commParties\s*\{[^}]*flex-wrap: wrap/u);
    expect(agentsPanelCss).toMatch(/\.commMeta\s*\{[^}]*flex-wrap: wrap/u);
    expect(agentsPanelCss).toMatch(
      /\.commBody\s*\{[^}]*overflow-wrap: anywhere/u,
    );
  });
});
