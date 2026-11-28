export const taskId = "nav-task";
export const plannerA = "nav-planner-a";
export const plannerB = "nav-planner-b";
export const agentChat = "nav-agent-chat";
export const cardId = "C1";
export const cardTitle = "Wire linked navigation";
const now = "2026-06-07T10:00:00Z";
const earlier = "2026-06-07T09:00:00Z";

export const transcript: Record<string, string> = {
  [plannerA]: "Planner A transcript sentinel",
  [plannerB]: "Planner B transcript sentinel",
  [agentChat]: "Agent C1 transcript sentinel",
};
export const titles: Record<string, string> = {
  [plannerA]: "Planner Alpha",
  [plannerB]: "Planner Beta",
  [agentChat]: `Agent: ${cardId} ${cardTitle}`,
};
export const taskMeta: Record<string, Record<string, string>> = {
  [plannerA]: { task_id: taskId, role: "planner" },
  [plannerB]: { task_id: taskId, role: "planner" },
  [agentChat]: { task_id: taskId, role: "agents", card_id: cardId },
};

const task = {
  id: taskId,
  name: "Linked navigation task",
  status: "active",
  created_at: earlier,
  updated_at: now,
  cards_total: 1,
  cards_done: 0,
  cards_failed: 0,
  agents_active: 1,
};
const board = {
  schema_version: 1,
  rev: 1,
  owner_chat_id: plannerA,
  columns: [
    { id: "planned", title: "Planned" },
    { id: "doing", title: "Doing" },
    { id: "done", title: "Done" },
  ],
  cards: [
    {
      id: cardId,
      title: cardTitle,
      column: "doing",
      priority: "P1",
      depends_on: [],
      instructions: "",
      assignee: "agent-1",
      agent_chat_id: agentChat,
      status_updates: [],
      final_report: null,
      created_at: earlier,
      started_at: earlier,
      completed_at: null,
      target_files: [],
    },
  ],
};
const planners = [
  {
    id: plannerA,
    title: titles[plannerA],
    created_at: earlier,
    updated_at: now,
  },
  {
    id: plannerB,
    title: titles[plannerB],
    created_at: earlier,
    updated_at: earlier,
  },
];

function snapshotEvent(chatId: string) {
  const event = {
    type: "snapshot",
    seq: "1",
    chat_id: chatId,
    thread: {
      id: chatId,
      title: titles[chatId],
      model: "",
      mode: chatId === agentChat ? "TASK_AGENT" : "TASK_PLANNER",
      tool_use: "agent",
      boost_reasoning: false,
      context_tokens_cap: null,
      include_project_info: true,
      is_title_generated: true,
      task_meta: taskMeta[chatId],
    },
    runtime: {
      state: "idle",
      paused: false,
      error: null,
      queue_size: 0,
      pause_reasons: [],
      queued_items: [],
    },
    messages: [
      { role: "user", message_id: `${chatId}-u`, content: "Status?" },
      {
        role: "assistant",
        message_id: `${chatId}-a`,
        content: transcript[chatId],
      },
    ],
    background_agents: [],
  };
  return event;
}

export async function linkedTaskBus(onSubscribe: (id: string) => void) {
  const { fakeEventBus } = await import("./fakeEventBus");
  const projectId = "linked-navigation";
  const bus = fakeEventBus(projectId, {
    readSnapshot(key) {
      if (key.topic !== "chat.thread" || key.scope.kind !== "project") return;
      const id = key.scope.chat_id;
      if (!id || !transcript[id]) return;
      onSubscribe(id);
      return snapshotEvent(id);
    },
  });
  for (const { topic, resource_id, payload } of [
    {
      topic: "task.detail",
      resource_id: taskId,
      payload: {
        meta: task,
        planner_trajectories: planners,
        agent_trajectories: [
          {
            id: agentChat,
            title: titles[agentChat],
            created_at: earlier,
            updated_at: earlier,
            parent_id: plannerA,
          },
        ],
      },
    },
    { topic: "task.board", resource_id: taskId, payload: board },
  ] as const) {
    bus.snapshot(
      { topic, scope: { kind: "project", project_id: projectId, resource_id } },
      payload,
    );
  }
  return bus;
}
