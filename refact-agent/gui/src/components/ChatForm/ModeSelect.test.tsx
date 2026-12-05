import React from "react";
import { describe, expect, test, vi } from "vitest";
import { http, HttpResponse } from "msw";
import { screen, waitFor } from "../../utils/test-utils";
import { server } from "../../utils/mockServer";
import { createDefaultChatState } from "../../utils/test-utils";
import { composerRenderer } from "./composerBusFixture";
import { ModeSelect } from "./ModeSelect";
import type { ChatModeInfo } from "../../services/refact/chatModes";
import type { Page } from "../../features/Pages/pagesSlice";

const modeDefaults = {
  include_project_info: true,
  auto_approve_editing_tools: false,
  auto_approve_dangerous_commands: false,
};

const modes: ChatModeInfo[] = [
  {
    id: "agent",
    title: "Agent",
    description: "Autonomous coding mode",
    tools_count: 12,
    thread_defaults: modeDefaults,
    ui: { order: 1, tags: ["editing", "tools"] },
  },
  {
    id: "plan",
    title: "Plan",
    description: "Plan without creating a task board",
    tools_count: 7,
    thread_defaults: modeDefaults,
    ui: { order: 3, tags: ["tools"] },
  },
  {
    id: "review",
    title: "Review",
    description: "Review in the Review Canvas",
    tools_count: 12,
    thread_defaults: { ...modeDefaults, auto_approve_editing_tools: true },
    ui: { order: 4, tags: ["review"] },
  },
  {
    id: "ask",
    title: "Ask",
    description: "Quick answers without edits",
    tools_count: 0,
    thread_defaults: { ...modeDefaults, include_project_info: false },
    ui: { order: 2, tags: ["chat"] },
  },
];

const render = composerRenderer({ modes });

const config = {
  apiKey: "test",
  host: "web" as const,
  dev: true,
  themeProps: {},
  lspPort: 8001,
};

function renderModeSelect(
  ui: React.ReactElement,
  chat = createDefaultChatState(),
  pages?: Page[],
) {
  return render(ui, {
    preloadedState: {
      chat,
      config,
      ...(pages ? { pages } : {}),
    },
  });
}

function chatStateWithMessages() {
  const chat = createDefaultChatState();
  const threadId = chat.current_thread_id;
  const runtime = chat.threads[threadId];
  runtime.thread.mode = "agent";
  runtime.thread.messages = [
    { role: "user", content: "hello", message_id: "user-1" },
  ];
  return chat;
}

function taskChatStateWithMessages() {
  const chat = chatStateWithMessages();
  const threadId = chat.current_thread_id;
  chat.threads[threadId].thread.task_meta = {
    task_id: "task-1",
    role: "agents",
    card_id: "T-1",
  };
  return chat;
}

describe("ModeSelect", () => {
  test("lists modes with descriptions, tags, tool counts, synthetic task planner, and create action", async () => {
    const { user } = renderModeSelect(
      <ModeSelect selectedMode="agent" onModeChange={vi.fn()} />,
    );

    await user.click(await screen.findByRole("button", { name: /Agent/ }));

    expect(screen.getByText("Autonomous coding mode")).toBeInTheDocument();
    expect(screen.getByText("Quick answers without edits")).toBeInTheDocument();
    expect(screen.getByText(/editing/)).toBeInTheDocument();
    expect(screen.getAllByText("12 tools").length).toBeGreaterThan(0);
    expect(screen.getByText("Task Planner")).toBeInTheDocument();
    expect(screen.getByText("Create mode")).toBeInTheDocument();
  });

  test("selecting a mode before chat starts applies mode and thread defaults directly", async () => {
    const onModeChange = vi.fn();
    const { user } = renderModeSelect(
      <ModeSelect selectedMode="agent" onModeChange={onModeChange} />,
    );

    await user.click(await screen.findByRole("button", { name: /Agent/ }));
    await user.click(screen.getByRole("button", { name: /Ask/ }));

    expect(onModeChange).toHaveBeenCalledWith("ask", {
      ...modeDefaults,
      include_project_info: false,
    });
  });

  test.each([
    { label: "Review", id: "review", autoApproveEditingTools: true },
    { label: "Plan", id: "plan", autoApproveEditingTools: false },
  ])("selects $label by mode ID, separately from Task Planner", async ({ label, id, autoApproveEditingTools }) => {
    const onModeChange = vi.fn();
    const { user } = renderModeSelect(
      <ModeSelect selectedMode="agent" onModeChange={onModeChange} />,
    );
    await user.click(await screen.findByRole("button", { name: /Agent/ }));
    expect(screen.getByText("Task Planner")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: new RegExp(`^${label} `) }));
    expect(onModeChange).toHaveBeenCalledOnce();
    expect(onModeChange).toHaveBeenCalledWith(id, {
      ...modeDefaults,
      auto_approve_editing_tools: autoApproveEditingTools,
    });
  });

  test("selecting a non-task mode after messages opens the mode transition dialog", async () => {
    const onModeChange = vi.fn();
    const { user } = renderModeSelect(
      <ModeSelect selectedMode="agent" onModeChange={onModeChange} />,
      chatStateWithMessages(),
    );

    await user.click(await screen.findByRole("button", { name: /Agent/ }));
    await user.click(screen.getByRole("button", { name: /Ask/ }));

    expect(onModeChange).not.toHaveBeenCalled();
    expect(
      await screen.findByRole("button", { name: "Switch Mode" }),
    ).toBeInTheDocument();
  });

  test("selecting a non-task mode in a task workspace still uses the generic transition dialog", async () => {
    let genericTransitionCalled = false;
    let plannerTransitionCalled = false;
    server.use(
      http.post("*/v1/chats/*/trajectory/mode-transition/apply", () => {
        genericTransitionCalled = true;
        return HttpResponse.json({
          new_chat_id: "new-chat",
          messages_count: 1,
        });
      }),
      http.post("*/v1/tasks/task-1/planner-chats/from-transition", () => {
        plannerTransitionCalled = true;
        return HttpResponse.json({
          new_chat_id: "planner-chat",
          messages_count: 1,
        });
      }),
      http.get("*/v1/trajectories/all", () => HttpResponse.json([])),
      http.post("*/v1/chats/new-chat/commands", () =>
        HttpResponse.json({ status: "queued" }),
      ),
    );
    const { user } = renderModeSelect(
      <ModeSelect selectedMode="agent" onModeChange={vi.fn()} />,
      taskChatStateWithMessages(),
      [{ name: "chat" }, { name: "task workspace", taskId: "task-1" }],
    );

    await user.click(await screen.findByRole("button", { name: /Agent/ }));
    await user.click(screen.getByRole("button", { name: /Ask/ }));

    expect(
      await screen.findByRole("button", { name: "Switch Mode" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByText("Create Task Planner Chat"),
    ).not.toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Switch Mode" }));

    await waitFor(() => expect(genericTransitionCalled).toBe(true));
    expect(plannerTransitionCalled).toBe(false);
  });

  test("Create mode navigates to customization modes page", async () => {
    const { user, store } = renderModeSelect(
      <ModeSelect selectedMode="agent" onModeChange={vi.fn()} />,
    );

    await user.click(await screen.findByRole("button", { name: /Agent/ }));
    await user.click(screen.getByText("Create mode"));

    expect(store.getState().pages.at(-1)).toEqual({
      name: "customization",
      kind: "modes",
    });
  });
});
