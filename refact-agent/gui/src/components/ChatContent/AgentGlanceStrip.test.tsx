import { afterEach, describe, expect, it, onTestFinished } from "vitest";
import { act as testingAct } from "@testing-library/react";
import type { act as domAct } from "react-dom/test-utils";
import {
  createDefaultChatState,
  render,
  screen,
  waitFor,
} from "../../utils/test-utils";
import type { BackgroundAgentSummary } from "../../services/refact/types";
import type { AttentionQueue } from "../../services/refact/attentionTypes";
import { setEventBusAccount } from "../../services/refact/eventBus/account";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import { applyChatEvent } from "../../features/Chat/Thread/actions";
import { createThreadMetadata } from "../../features/Chat/Thread/metadata";
import {
  peekSupervisionRequest,
  resetSupervisionRequests,
} from "../../features/Workspace/WorkPanel/supervisionNavigation";
import { coordinationBusFixture } from "../../features/Workspace/WorkPanel/coordinationBusTestFixture";
import { AgentGlanceStrip } from "./AgentGlanceStrip";

const act = testingAct as typeof domAct;

function agent(
  id: string,
  parent: string,
  overrides: Partial<BackgroundAgentSummary> = {},
): BackgroundAgentSummary {
  return {
    agent_id: id,
    parent_chat_id: parent,
    child_chat_id: `child-${id}`,
    kind: "subagent",
    status: "running",
    title: `Agent ${id}`,
    progress: null,
    step_count: 1,
    last_activity: null,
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

function waitingQueue(count: number): AttentionQueue {
  return {
    waiting: Array.from({ length: count }, (_, index) => ({
      question_id: `q${index}`,
      text: "Ship it?",
      kind: "question",
      priority: index === 0 ? ("blocking" as const) : ("normal" as const),
      state: "waiting" as const,
      rank: index + 1,
      rank_reason: "oldest",
      blocked_runs: 1,
      waiters: [],
      asked_by: "agent",
      merged_waiters: [],
      presented: true,
      irreversible: false,
      project: "p",
      asked_at_ms: 1,
    })),
    settled: [],
    outstanding: count,
    cap: 8,
    batch_window_ms: 0,
    default_timeout_secs: 60,
    silent_defaults: 0,
    generated_at_ms: 1,
  };
}

function renderStrip(
  agents: (lead: string) => BackgroundAgentSummary[] = () => [],
  companion = false,
) {
  const chat = createDefaultChatState();
  const threadId = chat.current_thread_id;
  const runtime = chat.threads[threadId];
  runtime.background_agents = Object.fromEntries(
    agents(threadId).map((entry) => [entry.agent_id, entry]),
  );
  if (companion)
    runtime.thread.buddy_meta = {
      ...runtime.thread.buddy_meta,
      buddy_chat_kind: "companion",
    } as NonNullable<typeof runtime.thread.buddy_meta>;
  const view = render(<AgentGlanceStrip chatId={threadId} />, {
    preloadedState: {
      config: {
        host: "web",
        engineServed: true,
        lspPort: 8001,
        themeProps: {},
      },
      chat: { ...chat, metadata: createThreadMetadata(chat.threads) },
    },
  });
  view.store.dispatch(startEventBus());
  onTestFinished(() => {
    view.store.dispatch(stopEventBus());
  });
  return { threadId, ...view };
}

const subscribedTopics = (bus: ReturnType<typeof coordinationBusFixture>) =>
  bus.controls.flatMap((control) =>
    (control.replace ?? []).map((interest) => interest.topic),
  );

afterEach(() => {
  resetSupervisionRequests();
  setEventBusAccount(null);
});

describe("AgentGlanceStrip", () => {
  it("stays out of the way without agent work or waiting questions", async () => {
    const bus = coordinationBusFixture([
      { topic: "attention", payload: waitingQueue(0) },
    ]);
    renderStrip();
    await waitFor(() => expect(subscribedTopics(bus)).toContain("attention"));
    expect(screen.queryByTestId("agent-glance-strip")).toBeNull();
  });

  it("aggregates live and finished agents including nested descendants", () => {
    coordinationBusFixture();
    renderStrip((lead) => [
      agent("parent", lead, {
        status: "running",
        current_tool: "shell",
        last_activity: "2025-01-02T00:00:00Z",
      }),
      agent("nested", "child-parent", {
        status: "waiting_for_approval",
        title: "Deploy preview",
      }),
      agent("asker", lead, { status: "running", pending_questions: 2 }),
      agent("done", lead, { status: "completed" }),
      agent("broken", lead, { status: "failed" }),
      agent("elsewhere", "other-chat", { status: "running" }),
    ]);
    const strip = screen.getByRole("region", { name: "Agent activity" });
    expect(strip).toHaveAttribute("data-tone", "attention");
    expect(screen.getByTestId("agent-glance-needs_you")).toHaveAttribute(
      "data-count",
      "2",
    );
    expect(screen.getByTestId("agent-glance-working")).toHaveAttribute(
      "data-count",
      "1",
    );
    expect(screen.getByTestId("agent-glance-done")).toHaveAttribute(
      "data-count",
      "1",
    );
    expect(screen.getByTestId("agent-glance-failed")).toHaveAttribute(
      "data-count",
      "1",
    );
    expect(screen.getByTestId("agent-glance-summary")).toHaveAccessibleName(
      "5 agents, 2 need you, 1 working, 1 failed, 1 done, 1 approval pending, 2 questions unanswered. Open agent supervision",
    );
    expect(screen.getByTestId("agent-glance-activity")).toHaveTextContent(
      /Waiting for (approval|your answer)/,
    );
  });

  it("follows live background-agent updates", () => {
    coordinationBusFixture();
    const running = (lead: string) =>
      agent("worker", lead, { status: "running", current_tool: "patch" });
    const { store, threadId } = renderStrip((lead) => [running(lead)]);
    expect(screen.getByTestId("agent-glance-working")).toHaveAttribute(
      "data-count",
      "1",
    );
    expect(screen.getByTestId("agent-glance-activity")).toHaveTextContent(
      "Agent worker · patch",
    );
    act(() => {
      store.dispatch(
        applyChatEvent({
          chat_id: threadId,
          seq: "1",
          type: "background_agent_updated",
          agent: { ...running(threadId), status: "completed", change_seq: 2 },
        }),
      );
    });
    expect(screen.queryByTestId("agent-glance-working")).toBeNull();
    expect(screen.getByTestId("agent-glance-done")).toHaveAttribute(
      "data-count",
      "1",
    );
    expect(screen.queryByTestId("agent-glance-activity")).toBeNull();
    expect(screen.getByTestId("agent-glance-strip")).toHaveAttribute(
      "data-tone",
      "settled",
    );
  });

  it("opens the agents dock on the chosen supervision view", async () => {
    coordinationBusFixture([{ topic: "attention", payload: waitingQueue(3) }]);
    const { store, user } = renderStrip((lead) => [agent("worker", lead)]);
    expect(store.getState().workspace.dock).toMatchObject({ open: false });

    await user.click(screen.getByTestId("agent-glance-summary"));
    expect(store.getState().workspace.dock).toMatchObject({
      open: true,
      section: "agents",
    });
    expect(peekSupervisionRequest()).toMatchObject({ view: "agents" });

    const attention = await screen.findByRole("button", {
      name: "Attention: 3 questions waiting, 1 blocking. Open attention inbox",
    });
    expect(attention).toHaveAttribute("data-count", "3");
    await user.click(attention);
    expect(peekSupervisionRequest()).toMatchObject({ view: "attention" });

    await user.click(screen.getByTestId("agent-glance-project"));
    expect(peekSupervisionRequest()).toMatchObject({ view: "work" });
  });

  it("appears for waiting questions before this chat starts agents", async () => {
    coordinationBusFixture([{ topic: "attention", payload: waitingQueue(2) }]);
    const { user } = renderStrip();
    expect(await screen.findByTestId("agent-glance-summary")).toHaveTextContent(
      "2 questions waiting",
    );
    expect(screen.getByTestId("agent-glance-strip")).toHaveAttribute(
      "data-tone",
      "attention",
    );
    await user.click(screen.getByTestId("agent-glance-attention"));
    expect(peekSupervisionRequest()).toMatchObject({ view: "attention" });
  });

  it("never subscribes members to operator coordination topics", async () => {
    setEventBusAccount({ id: "member", role: "user" });
    const bus = coordinationBusFixture([
      { topic: "attention", payload: waitingQueue(4) },
    ]);
    renderStrip((lead) => [agent("worker", lead)]);
    await waitFor(() => expect(bus.requests.length).toBeGreaterThan(0));
    await act(() => new Promise((resolve) => setTimeout(resolve, 50)));
    expect(subscribedTopics(bus)).not.toContain("attention");
    expect(screen.getByTestId("agent-glance-summary")).toBeInTheDocument();
    expect(screen.queryByTestId("agent-glance-attention")).toBeNull();
    expect(screen.queryByTestId("agent-glance-project")).toBeNull();
  });

  it("is not shown in companion chats and does not subscribe there", async () => {
    const bus = coordinationBusFixture([
      { topic: "attention", payload: waitingQueue(2) },
    ]);
    renderStrip((lead) => [agent("worker", lead)], true);
    await waitFor(() => expect(bus.requests.length).toBeGreaterThan(0));
    await act(() => new Promise((resolve) => setTimeout(resolve, 50)));
    expect(screen.queryByTestId("agent-glance-strip")).toBeNull();
    expect(subscribedTopics(bus)).not.toContain("attention");
  });
});
