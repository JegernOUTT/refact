import { STUB_CAPS_RESPONSE } from "../../__fixtures__/caps";
import { taskBusFixture, type TaskTestProjection } from "./taskBusFixture";
import type { Topic } from "../../services/refact/eventBus/protocol";
import type { RequestHandler } from "msw";
import { inactiveBuddyStateFrame } from "../Buddy/__tests__/inactiveBuddyStateFrame";
import {
  selectBusProjection,
  startEventBus,
  stopEventBus,
  subscribeToBus,
} from "../../services/refact/eventBus/store";
import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { delay, http, HttpResponse } from "msw";
import type { ComponentProps } from "react";
import { act } from "react-dom/test-utils";
import {
  cleanup,
  render as renderWithStore,
  screen,
  waitFor,
  within,
} from "../../utils/test-utils";
import { PlannerItem, TaskWorkspace } from "./TaskWorkspace";
import { TaskPlannerDialog } from "../../components/ChatForm/TaskPlannerDialog";
import { taskChatKindLabel } from "./linkedChat";
import {
  isActionableWorktree,
  resolveCardWorktree,
} from "./TaskWorkspaceWorktree";
import type { CardWorktreeTarget } from "./TaskWorkspaceWorktree";
import type { PlannerInfo } from "./tasksSlice";
import { openTask, taskSseEventReceived } from "./tasksSlice";
import {
  applyChatEvent,
  observeChatSettingsHeader,
  createChatWithId,
  switchToThread,
} from "../Chat/Thread";
import { push } from "../Pages/pagesSlice";
import { PaneSurfaceActivityProvider } from "../Workspace/PaneHeaderContext";
import {
  loadTaskWorkspaceTab,
  saveTaskWorkspaceTab,
  setProjectStorageNamespace,
} from "../../utils/chatUiPersistence";
import type { ChatThreadRuntime } from "../Chat/Thread/types";
import {
  tasksApi,
  selectTaskBoard,
  selectTaskDetail,
  type BoardCard,
  type TaskBoard,
  type TaskMeta,
  type TrajectoryInfo,
} from "../../services/refact/tasks";
import {
  useGetWorktreesSummaryQuery,
  type WorktreeListResponse,
  type WorktreeMeta,
  type WorktreeRecordView,
} from "../../services/refact";
import { inventorySnapshot } from "../Worktrees/worktreeBusTestFixture";
import { server } from "../../utils/mockServer";
import { updateConfig } from "../Config/configSlice";
import { change } from "../Pages/pagesSlice";
import { openTab, setContentTaskView } from "../Workspace/workspaceSlice";
import { selectContentRoute } from "../../utils/contentRoutes";
import { collectTabIds } from "../ChatPanes/panesTree";
import { worktreeDiffDescriptorFromSurfaceKey } from "../Workspace/surfaceKey";

const WINDOW =
  "12345678123442348223123456789abc.12345678123442348223123456789abc";

const TASK_ID = "task-1";

type TestTopic = Topic | "task-meta" | "planners" | "workers";
type TestProjection = {
  topic: TestTopic;
  taskId?: string;
  read: () => unknown;
};
const projections = new Map<string, TestProjection>();
const keyFor = (topic: string, taskId?: string) =>
  JSON.stringify([topic, taskId]);
const projection = (
  topic: TestTopic,
  arg: string | (() => unknown),
  read?: () => unknown,
): TestProjection => ({
  topic,
  ...(typeof arg === "string" ? { taskId: arg } : {}),
  read: typeof arg === "function" ? arg : read ?? (() => undefined),
});
let taskBus: ReturnType<typeof taskBusFixture>;
const stores: import("../../app/store").AppStore[] = [];
function registerHandlers(...handlers: (RequestHandler | TestProjection)[]) {
  for (const handler of handlers) {
    if ("read" in handler) {
      projections.set(keyFor(handler.topic, handler.taskId), handler);
    } else {
      server.use(handler);
    }
  }
}
function catalogSnapshots(values: Partial<Record<Topic, unknown>>) {
  for (const [topic, value] of Object.entries(values)) {
    registerHandlers(projection(topic as Topic, () => value));
  }
}
async function resolveProjection(
  topic: TestTopic,
  resourceId?: string,
): Promise<unknown> {
  const handler =
    projections.get(keyFor(topic, resourceId)) ??
    (resourceId === TASK_ID ? projections.get(keyFor(topic)) : undefined);
  const value = await handler?.read();
  if (value instanceof Response) {
    return value.ok ? ((await value.json()) as unknown) : undefined;
  }
  return value;
}
async function readTaskProjection(
  topic: Topic,
  resourceId?: string,
): Promise<TaskTestProjection | undefined> {
  if (topic === "buddy.state") return inactiveBuddyStateFrame;
  const frame = { topic, ...(resourceId ? { resource_id: resourceId } : {}) };
  if (topic === "task.detail") {
    const [task, planners, workers] = await Promise.all([
      resolveProjection("task-meta", resourceId),
      resolveProjection("planners", resourceId),
      resolveProjection("workers", resourceId),
    ]);
    return task && typeof task === "object"
      ? {
          ...frame,
          payload: {
            ...task,
            board_summary: {},
            planner_trajectories: planners ?? [],
            agent_trajectories: workers ?? [],
          },
        }
      : { ...frame, type: "unavailable", payload: { code: "not_found" } };
  }
  const data = await resolveProjection(topic, resourceId);
  if (topic === "task.goal") {
    return data === undefined
      ? { ...frame, type: "unavailable", payload: { code: "unavailable" } }
      : { ...frame, payload: { goal: data } };
  }
  return data === undefined ? undefined : { ...frame, payload: data };
}
async function publishTaskTopic(topic: Topic, taskId = TASK_ID) {
  const frame = await readTaskProjection(topic, taskId);
  if (frame) taskBus.push({ ...frame, type: frame.type ?? "delta" });
}
function render(...args: Parameters<typeof renderWithStore>) {
  const result = renderWithStore(...args);
  stores.push(result.store);
  void act(() => result.store.dispatch(startEventBus()));
  return result;
}

beforeEach(() => {
  projections.clear();
  taskBus = taskBusFixture(({ topic, scope }) =>
    readTaskProjection(
      topic,
      scope.kind === "project" ? scope.resource_id : undefined,
    ),
  );
  server.use(...taskBus.handlers);
});
afterEach(() => {
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  taskBus.close();
});

const CARD_ID = "T-1";
const PLANNER_ID = "planner-test-1";
const LEGACY_PATH = "/tmp/refact/legacy/wt-path";
const LEGACY_TOOLTIP =
  "This worktree was created before the registry; recreate it via `restart_agent(mode=fresh)` to enable actions.";

function readGuiSource(path: string): Promise<string> {
  return readFile(resolve(process.cwd(), "src", path), "utf8");
}

function readCssBlock(source: string, selector: string): string {
  const escapedSelector = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const match = new RegExp(`(^|\\n)\\s*${escapedSelector}\\s*{`).exec(source);
  if (match?.index === undefined) {
    throw new Error(`Missing CSS block for ${selector}`);
  }
  const start = source.indexOf("{", match.index);
  const end = source.indexOf("\n}", start);
  if (start === -1 || end === -1) {
    throw new Error(`Malformed CSS block for ${selector}`);
  }
  return source.slice(start + 1, end);
}

function expectCardWorktreeTarget(
  target: CardWorktreeTarget | null,
): asserts target is CardWorktreeTarget {
  expect(target).not.toBeNull();
}

type MockWorktreePanelProps = {
  open: boolean;
  worktreeId?: string | null;
};

const worktreeDiffPanelProps = vi.hoisted((): MockWorktreePanelProps[] => []);
const mergeWorktreeModalProps = vi.hoisted((): MockWorktreePanelProps[] => []);

vi.mock("../../hooks/useCopyToClipboard", () => ({
  useCopyToClipboard: () => vi.fn(),
}));

vi.mock("../Worktrees/BranchIcon", () => ({
  BranchIcon: () => <span data-testid="branch-icon" />,
}));

vi.mock("../Worktrees/WorktreeDiffPanel", () => ({
  WorktreeDiffPanel: (props: MockWorktreePanelProps) => {
    worktreeDiffPanelProps.push(props);
    return props.open ? (
      <div
        data-testid="worktree-diff-panel"
        data-worktree-id={props.worktreeId ?? ""}
      />
    ) : null;
  },
}));

vi.mock("../Worktrees/WorktreeStatusBadge", () => ({
  WorktreeStatusBadge: () => <span data-testid="worktree-status-badge" />,
}));

vi.mock("../Worktrees/worktreeConflict", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../Worktrees/worktreeConflict")>()),
  buildWorktreeConflictPrompt: () => "Resolve conflicts.",
}));

vi.mock("../Worktrees/worktreeError", () => ({
  worktreeErrorText: () => "worktree error",
}));

vi.mock("../Worktrees", async () => {
  const { MergeWorktreeModal } = await vi.importActual<
    typeof import("../Worktrees/MergeWorktreeModal")
  >("../Worktrees/MergeWorktreeModal");
  return {
    BranchIcon: () => <span data-testid="branch-icon" />,
    WorktreeDiffPanel: (props: MockWorktreePanelProps) => {
      worktreeDiffPanelProps.push(props);
      return props.open ? (
        <div
          data-testid="worktree-diff-panel"
          data-worktree-id={props.worktreeId ?? ""}
        />
      ) : null;
    },
    MergeWorktreeModal: (props: ComponentProps<typeof MergeWorktreeModal>) => {
      mergeWorktreeModalProps.push(props);
      return <MergeWorktreeModal {...props} />;
    },
    WorktreeStatusBadge: () => <span data-testid="worktree-status-badge" />,
    buildWorktreeConflictPrompt: () => "Resolve conflicts.",
    worktreeErrorText: () => "worktree error",
  };
});

const makePlanner = (waitingForCardIds?: string[]): PlannerInfo => ({
  id: PLANNER_ID,
  title: "Test Planner",
  createdAt: "2026-01-01T00:00:00Z",
  updatedAt: "2026-01-01T00:00:00Z",
  waitingForCardIds,
});

const makeRuntime = (
  sessionState?: string,
  id = PLANNER_ID,
  worktree?: WorktreeMeta | null,
): ChatThreadRuntime => ({
  thread: {
    id,
    messages: [],
    title: "Test Planner",
    model: "",
    last_user_message_id: "",
    new_chat_suggested: { wasSuggested: false },
    worktree,
  },
  streaming: false,
  waiting_for_response: false,
  prevent_send: false,
  error: null,
  queued_items: [],
  send_immediately: false,
  attached_images: [],
  attached_text_files: [],
  background_agents: {},
  confirmation: {
    pause: false,
    pause_reasons: [],
    status: { wasInteracted: false, confirmationStatus: true },
  },
  snapshot_received: true,
  settings_revision: "task-revision",
  admission_window: WINDOW,
  task_widget_expanded: false,
  memory_enrichment_user_touched: false,
  manual_preview_items: [],
  manual_preview_ran: false,
  session_state: sessionState,
});

const makePreloadedState = (sessionState?: string) => ({
  chat: {
    current_thread_id: PLANNER_ID,
    open_thread_ids: [PLANNER_ID],
    threads: { [PLANNER_ID]: makeRuntime(sessionState) },
    system_prompt: {},
    tool_use: "explore" as const,
    sse_refresh_requested: null,
    stream_version: 0,
  },
});

function configState() {
  return {
    host: "web" as const,
    lspPort: 8001,
    engineServed: true,
    lspUrl: "http://127.0.0.1:8001",
    apiKey: null,
    themeProps: { appearance: "dark" as const },
    features: { images: true, statistics: true, ast: true },
  };
}

function makeMeta(overrides: Partial<WorktreeMeta> = {}): WorktreeMeta {
  const id = overrides.id ?? "wt-name";
  return {
    id,
    kind: "task_agent",
    root: `/tmp/refact/${id}`,
    source_workspace_root: "/repo",
    repo_root: "/repo",
    branch: "refact/task/T-1",
    base_branch: "main",
    base_commit: "abc123",
    task_id: TASK_ID,
    card_id: CARD_ID,
    enforce: true,
    ...overrides,
  };
}

function makeRecord(
  metaOverrides: Partial<WorktreeMeta> = {},
  statusOverrides: Partial<WorktreeRecordView["status"]> = {},
  references: WorktreeRecordView["references"] = [],
): WorktreeRecordView {
  const meta = makeMeta(metaOverrides);
  const referenceCount = meta.reference_count ?? 1;
  return {
    meta,
    created_at: "2026-04-30T00:00:00Z",
    updated_at: "2026-04-30T00:00:00Z",
    references,
    reference_count: referenceCount,
    referencing_chat_ids: [],
    status: {
      path_exists: true,
      is_git_worktree: true,
      dirty: true,
      staged_count: 1,
      unstaged_count: 1,
      untracked_count: 0,
      branch: meta.branch,
      head_commit: "def456",
      ...statusOverrides,
    },
  };
}

function makeCard(overrides: Partial<BoardCard> = {}): BoardCard {
  return {
    id: CARD_ID,
    title: "Implement worktree",
    column: "doing",
    priority: "P1",
    depends_on: [],
    instructions: "Use a worktree.",
    assignee: "agent-1",
    agent_chat_id: "agent-T-1",
    status_updates: [],
    final_report: null,
    created_at: "2026-04-30T00:00:00Z",
    started_at: "2026-04-30T00:00:00Z",
    completed_at: null,
    target_files: [],
    ...overrides,
  };
}

function makeTask(): TaskMeta {
  return {
    id: TASK_ID,
    name: "Task with worktree",
    status: "active",
    created_at: "2026-04-30T00:00:00Z",
    updated_at: "2026-04-30T00:00:00Z",
    cards_total: 1,
    cards_done: 0,
    cards_failed: 0,
    agents_active: 1,
    base_branch: "main",
  };
}

function makeBoard(card: BoardCard): TaskBoard {
  return {
    schema_version: 1,
    rev: 1,
    columns: [
      { id: "planned", title: "Planned" },
      { id: "doing", title: "Doing" },
      { id: "done", title: "Done" },
      { id: "failed", title: "Failed" },
    ],
    cards: [card],
  };
}

function savedWorkersHandler(cards: BoardCard[]) {
  return projection("workers", () =>
    HttpResponse.json(
      cards
        .filter((card) => card.agent_chat_id && card.started_at)
        .map((card) => ({
          id: card.agent_chat_id,
          title: card.title,
          task_role: "agents",
          created_at: card.started_at,
          updated_at: card.started_at,
          parent_id: PLANNER_ID,
        })),
    ),
  );
}

function makeWorktreeList(records: WorktreeRecordView[]): WorktreeListResponse {
  return {
    project_hash: "project-hash",
    source_workspace_root: "/repo",
    source_current_branch: "main",
    worktrees: records,
  };
}

function taskWorkspaceHandlers(
  card: BoardCard,
  records: WorktreeRecordView[],
  openCalls: string[] = [],
  deleteCalls: string[] = [],
) {
  return [
    projection("task-meta", () => HttpResponse.json({ meta: makeTask() })),
    projection("task.board", () => HttpResponse.json(makeBoard(card))),
    projection("planners", () => HttpResponse.json([])),
    savedWorkersHandler([card]),
    http.get("*/v1/trajectories/:id", ({ params }) =>
      HttpResponse.json({
        id: String(params.id),
        title: "Stored chat",
        model: "",
        mode: "AGENT",
        tool_use: "agent",
        messages: [],
        created_at: "2026-01-01T00:00:00Z",
        updated_at: "2026-01-01T00:00:00Z",
      }),
    ),
    projection("workspace.worktrees", () => ({
      list: makeWorktreeList(records),
      summary: {},
    })),
    http.get("*/v1/ping", () => HttpResponse.json({ status: "ok" })),
    projection("catalog.modes", () => ({
      schema_version: 1,
      sections: { modes: { modes: [] } },
    })),
    http.get("*/v1/caps", () => HttpResponse.json({ chat_models: [] })),
    http.get("*/v1/task/:id/memories", () =>
      HttpResponse.json({
        task_id: TASK_ID,
        since: "",
        new_count: 0,
        memories: [],
        warnings: [],
      }),
    ),
    http.get("*/v1/task/:id/memories/facets", () =>
      HttpResponse.json({
        task_id: TASK_ID,
        namespaces: [],
        tags: [],
        kinds: [],
        total_count: 0,
        pinned_count: 0,
      }),
    ),
    projection("task.documents", () => ({ task_id: TASK_ID, documents: [] })),
    projection("task.memories", () => ({ revision: 1 })),
    http.post("*/v1/buddy/diagnostics/collect", () => HttpResponse.json({})),
    http.get("*/v1/worktrees/:id/diff", ({ params }) => {
      const id = String(params.id);
      return HttpResponse.json({
        id,
        branch: "refact/task/T-1",
        base_branch: "main",
        base_commit: "abc123",
        status: {
          path_exists: true,
          is_git_worktree: true,
          dirty: false,
          staged_count: 0,
          unstaged_count: 0,
          untracked_count: 0,
          branch: "refact/task/T-1",
        },
        files: [],
        stats: {
          committed_files: 0,
          staged_files: 0,
          unstaged_files: 0,
          untracked_files: 0,
          files_changed: 0,
        },
        patch: "",
        patch_truncated: false,
      });
    }),
    http.post("*/v1/worktrees/:id/open", ({ params }) => {
      const id = String(params.id);
      openCalls.push(id);
      return HttpResponse.json({
        id,
        path: `/tmp/refact/${id}`,
        branch: "refact/task/T-1",
        can_open_folder: false,
      });
    }),
    http.delete("*/v1/worktrees/:id", ({ params }) => {
      deleteCalls.push(String(params.id));
      return HttpResponse.json({
        deleted: true,
        branch_deleted: false,
        stale_path: false,
        affected_references: [],
        affected_reference_count: 1,
        warnings: [],
      });
    }),
  ];
}

function workspacePreloadedState(
  chatId = "agent-T-1",
  worktree?: WorktreeMeta | null,
) {
  return {
    config: configState(),
    chat: {
      current_thread_id: chatId,
      open_thread_ids: [chatId],
      threads: { [chatId]: makeRuntime(undefined, chatId, worktree) },
      system_prompt: {},
      tool_use: "agent" as const,
      sse_refresh_requested: null,
      stream_version: 0,
    },
    tasksUI: { openTasks: [] },
  };
}

async function openCardDetail(card: BoardCard) {
  const titles = await screen.findAllByText(card.title);
  await waitFor(() =>
    expect(screen.getAllByText(card.id).length).toBeGreaterThan(0),
  );
  const kanbanTitle = titles.find((title) =>
    title.closest("[class*='kanbanCard']"),
  );
  if (!kanbanTitle) {
    throw new Error(`Kanban card title not found for ${card.title}`);
  }
  return kanbanTitle;
}

function openedIds(props: MockWorktreePanelProps[]): string[] {
  const ids: string[] = [];
  for (const prop of props) {
    if (prop.open && prop.worktreeId) ids.push(prop.worktreeId);
  }
  return ids;
}

describe("TaskWorkspace owner workflow requests", () => {
  const ownerId = "actual-board-owner";
  const ownerBuses: import("../../app/store").AppStore[] = [];
  afterEach(() => {
    for (const store of ownerBuses.splice(0)) store.dispatch(stopEventBus());
  });
  function renderOwner(
    preloadedState: ReturnType<typeof setupOwnerRequest>["preloadedState"],
  ) {
    const rendered = render(
      <TaskWorkspace taskId={TASK_ID} cardId={CARD_ID} />,
      { preloadedState },
    );
    ownerBuses.push(rendered.store);
    act(() => {
      rendered.store.dispatch(startEventBus());
    });
    return rendered;
  }

  function setupOwnerRequest() {
    clearWorkspaceStorage();
    const card = makeCard({ column: "done" });
    let board: TaskBoard = { ...makeBoard(card), owner_chat_id: ownerId };
    const commands: { chatId: string; body: Record<string, unknown> }[] = [];
    const mutations: string[] = [];
    registerHandlers(...taskWorkspaceHandlers(card, []));
    catalogSnapshots({
      "catalog.caps": {
        schema_version: 1,
        sections: {
          caps: {
            ...STUB_CAPS_RESPONSE,
            chat_default_model: "test-provider/test-model",
            chat_models: {
              "test-provider/test-model": {
                ...STUB_CAPS_RESPONSE.chat_models["gpt-4o"],
                id: "test-provider/test-model",
              },
            },
          },
        },
      },
    });
    registerHandlers(
      projection("task.board", () => HttpResponse.json(board)),
      projection("planners", () =>
        HttpResponse.json([
          {
            id: ownerId,
            title: "Owner",
            created_at: "2026-01-01T00:00:00Z",
            updated_at: "2026-01-01T00:00:00Z",
          },
          {
            id: PLANNER_ID,
            title: "Selected planner",
            created_at: "2026-01-01T00:00:00Z",
            updated_at: "2026-01-02T00:00:00Z",
          },
        ]),
      ),
      http.get("*/v1/trajectories/:id", ({ params }) =>
        HttpResponse.json({
          id: String(params.id),
          title: "Owner",
          model: "test-provider/test-model",
          mode: "TASK_PLANNER",
          tool_use: "agent",
          messages: [],
          created_at: "t0",
          updated_at: "t0",
        }),
      ),
      http.get("*/v1/caps", () =>
        HttpResponse.json({
          metadata: null,
          chat_default_model: "test-provider/test-model",
          chat_models: { "test-provider/test-model": { enabled: true } },
        }),
      ),
      projection("catalog.tools", () =>
        HttpResponse.json([
          {
            name: "tasks",
            category: "builtin",
            description: "Task controls",
            tools: [
              {
                enabled: true,
                spec: {
                  name: "task_verify_card",
                  source: { source_type: "builtin", config_path: "" },
                  input_schema: {
                    type: "object",
                    properties: {
                      task_id: { type: "string" },
                      card_id: { type: "string" },
                    },
                    required: ["card_id"],
                  },
                },
              },
            ],
          },
        ]),
      ),
      http.post("*/v1/privacy/inspect", () =>
        HttpResponse.json({
          chat_id: board.owner_chat_id,
          destination: {
            id: "test-provider",
            kind: "provider",
            display_name: "test-provider/test-model",
          },
          sendable: true,
          records: [],
          blocked: [],
          refusal: null,
        }),
      ),
      http.post("*/v1/chats/:id/commands", async ({ params, request }) => {
        const body = (await request.json()) as Record<string, unknown>;
        commands.push({ chatId: String(params.id), body });
        return HttpResponse.json(
          {
            status: "queued",
            client_request_id: body.client_request_id,
            settings_revision: "task-revision",
          },
          { status: 202 },
        );
      }),
      http.post("*/v1/tasks/task-1/board", () => {
        mutations.push("board patch");
        return HttpResponse.json(board);
      }),
      http.post("*/v1/tasks/task-1/planner-chats", () => {
        mutations.push("create planner");
        return HttpResponse.json({ chat_id: "must-not-create" });
      }),
    );
    const preloaded = workspacePreloadedState(PLANNER_ID);
    const ownerRuntime = makeRuntime("idle", ownerId);
    ownerRuntime.thread.model = "test-provider/test-model";
    return {
      card,
      commands,
      mutations,
      preloadedState: {
        ...preloaded,
        tasksUI: {
          openTasks: [
            {
              id: TASK_ID,
              name: "Task",
              plannerChats: [makePlanner()],
              activeChat: { type: "planner" as const, chatId: PLANNER_ID },
            },
          ],
        },
        chat: {
          ...preloaded.chat,
          threads: {
            ...preloaded.chat.threads,
            [PLANNER_ID]: makeRuntime(),
            [ownerId]: ownerRuntime,
          },
        },
      },
      setBoard: (next: TaskBoard, publish = true) => {
        board = next;
        if (!publish) return;
        taskBus.push({
          topic: "task.board",
          resource_id: TASK_ID,
          payload: board,
          type: "delta",
        });
      },
      getBoard: () => board,
    };
  }

  it("sends the exact user-message request to the current owner, not the selected planner; ACK is not execution", async () => {
    const fixture = setupOwnerRequest();
    const { user, store } = renderOwner(fixture.preloadedState);
    const request = await screen.findByRole("button", {
      name: "Request verify card from owner planner",
    });
    await waitFor(() => expect(request).toBeEnabled());
    const text = screen.getByLabelText("Request text");
    await user.clear(text);
    await user.type(text, "Please verify without merging.");
    await user.click(request);
    await screen.findByText(/Request submitted; awaiting planner ACK/);
    expect(fixture.commands).toHaveLength(1);
    expect(fixture.commands[0].chatId).toBe(ownerId);
    expect(fixture.commands[0].body).toMatchObject({
      type: "user_message_versioned",
      settings: { revision: "task-revision" },
      priority: false,
      client_request_id: expect.any(String) as unknown,
    });
    expect(fixture.commands[0].body.content).toContain(
      'task_verify_card({"task_id":"task-1","card_id":"T-1"})',
    );
    expect(fixture.commands[0].body.content).toContain(
      "observed board revision: 1",
    );
    expect(fixture.commands[0].body.content).toContain(
      "Please verify without merging.",
    );
    expect(fixture.mutations).toEqual([]);
    act(() => {
      store.dispatch(
        applyChatEvent({
          type: "ack",
          chat_id: ownerId,
          seq: "1",
          client_request_id: String(fixture.commands[0].body.client_request_id),
          accepted: true,
          result: { queued: true },
        }),
      );
    });
    expect(await screen.findByText(/Planner ACK accepted/)).toHaveTextContent(
      "Workflow outcome pending",
    );
    expect(
      screen.getByText("No verifier report. Verification unknown; not a pass."),
    ).toBeInTheDocument();
    expect(
      store.getState().tasksUI.openTasks.find((task) => task.id === TASK_ID)
        ?.activeChat?.chatId,
    ).toBe(PLANNER_ID);
    await user.click(
      screen.getByLabelText(
        "I inspected the prior request and current board evidence",
      ),
    );
    await user.click(
      screen.getByRole("button", { name: "Prepare a separate request" }),
    );
    expect(fixture.commands).toHaveLength(1);
    expect(screen.getByLabelText("Request text")).toHaveValue(
      "Please verify without merging.",
    );
    await user.click(
      screen.getByText("Prior owner request receipts (most recent 5)"),
    );
    expect(screen.getByText(/Planner ACK accepted/)).toHaveTextContent(
      String(fixture.commands[0].body.client_request_id),
    );
    act(() => {
      store.dispatch(updateConfig({ apiKey: "synthetic-owner-principal" }));
      const runtime = store.getState().chat.threads[ownerId];
      if (!runtime) throw new Error("Expected owner chat runtime");
      store.dispatch(
        observeChatSettingsHeader({
          chatId: ownerId,
          supported: true,
          revision: "task-revision",
          thread: {
            ...runtime.thread,
            title: runtime.thread.title ?? "",
            mode: runtime.thread.mode ?? "agent",
            tool_use: runtime.thread.tool_use ?? "agent",
            context_tokens_cap: runtime.thread.context_tokens_cap ?? null,
            is_title_generated: false,
            include_project_info: true,
            auto_approve_editing_tools: false,
            auto_approve_dangerous_commands: false,
          },
        }),
      );
    });
    let releaseDelivery: () => void = () => undefined;
    const delivery = new Promise<void>((resolve) => {
      releaseDelivery = resolve;
    });
    registerHandlers(
      http.post("*/v1/chats/:id/commands", async ({ params, request }) => {
        const body = (await request.json()) as Record<string, unknown>;
        if (body.type === "open_chat") {
          const incarnation = "12345678123442348223123456789abc";
          return HttpResponse.json({
            status: "existing",
            client_request_id: body.client_request_id,
            incarnation,
            admission_window: WINDOW,
            settings_revision: `${incarnation}.0000000000000000`,
          });
        }
        fixture.commands.push({ chatId: String(params.id), body });
        await delivery;
        return HttpResponse.error();
      }),
    );
    const nextRequest = await screen.findByRole("button", {
      name: "Request verify card from owner planner",
    });
    await waitFor(() => expect(nextRequest).toBeEnabled());
    await user.click(nextRequest);
    await screen.findByText(/Sending owner request/);
    await waitFor(() => expect(fixture.commands).toHaveLength(2));
    const uncertainId = String(fixture.commands[1].body.client_request_id);
    expect(uncertainId).not.toBe(
      String(fixture.commands[0].body.client_request_id),
    );
    expect(
      screen.queryByRole("button", {
        name: "Request verify card from owner planner",
      }),
    ).not.toBeInTheDocument();
    await act(() => {
      releaseDelivery();
      return Promise.resolve();
    });
    expect(
      await screen.findByText(
        new RegExp(`Owner request delivery is unconfirmed.*${uncertainId}`),
      ),
    ).toBeInTheDocument();
    expect(fixture.commands).toHaveLength(2);
    expect(screen.getByLabelText("Request text")).toBeDisabled();
    act(() => {
      store.dispatch(updateConfig({ apiKey: "synthetic-third-principal" }));
      store.dispatch(
        applyChatEvent({
          type: "ack",
          chat_id: ownerId,
          seq: "2",
          client_request_id: uncertainId,
          accepted: true,
          result: { queued: true },
        }),
      );
    });
    expect(screen.queryByText(/Planner ACK accepted/)).not.toBeInTheDocument();
    expect(await screen.findByLabelText("Request text")).toBeEnabled();
    expect(fixture.commands).toHaveLength(2);
  });

  it("retains a rejected receipt while deliberately correcting and submitting to the reviewed current owner", async () => {
    const fixture = setupOwnerRequest();
    fixture.preloadedState.chat.threads[PLANNER_ID].thread.model =
      "test-provider/test-model";
    const { user, store } = renderOwner(fixture.preloadedState);
    const submit = await screen.findByRole("button", {
      name: "Request verify card from owner planner",
    });
    await waitFor(() => expect(submit).toBeEnabled());
    await user.clear(screen.getByLabelText("Request text"));
    await user.type(
      screen.getByLabelText("Request text"),
      "Keep the request draft",
    );
    await user.click(submit);
    await screen.findByText(/Request submitted; awaiting planner ACK/);
    const firstId = String(fixture.commands[0].body.client_request_id);
    act(() => {
      store.dispatch(
        applyChatEvent({
          type: "ack",
          chat_id: ownerId,
          seq: "1",
          client_request_id: firstId,
          accepted: false,
          result: { error: "Inspect updated evidence" },
        }),
      );
    });
    expect(await screen.findByText(/Planner ACK rejected/)).toHaveTextContent(
      firstId,
    );
    const prepare = screen.getByRole("button", {
      name: "Prepare a separate request",
    });
    expect(prepare).toBeDisabled();
    fixture.setBoard({
      ...fixture.getBoard(),
      owner_chat_id: PLANNER_ID,
      rev: 2,
    });
    await publishTaskTopic("task.board");
    await waitFor(() =>
      expect(selectTaskBoard(store.getState(), TASK_ID)?.rev).toBe(2),
    );
    await user.click(
      screen.getByLabelText(
        "I inspected the prior request and current board evidence",
      ),
    );
    await user.click(prepare);
    expect(fixture.commands).toHaveLength(1);
    expect(screen.getByLabelText("Request text")).toHaveValue(
      "Keep the request draft",
    );
    const nextSubmit = screen.getByRole("button", {
      name: "Request verify card from owner planner",
    });
    expect(nextSubmit).toBeDisabled();
    await user.click(
      screen.getByRole("button", {
        name: "Use current owner and revision after review",
      }),
    );
    await user.type(
      screen.getByLabelText("Request text"),
      " with corrected evidence",
    );
    await user.click(nextSubmit);
    await screen.findByText(/Request submitted; awaiting planner ACK/);
    expect(fixture.commands).toHaveLength(2);
    expect(fixture.commands[1].chatId).toBe(PLANNER_ID);
    expect(fixture.commands[1].body.client_request_id).not.toBe(firstId);
    expect(fixture.commands[1].body.content).toContain(
      `observed board revision: 2; owner: ${PLANNER_ID}`,
    );
    expect(fixture.commands[1].body.content).toContain(
      "Keep the request draft with corrected evidence",
    );
    await user.click(
      screen.getByText("Prior owner request receipts (most recent 5)"),
    );
    const prior = screen.getByText(/Planner ACK rejected/);
    expect(prior).toHaveTextContent(
      `Owner ${ownerId}, request ${firstId}, observed revision 1`,
    );
    expect(prior).toHaveTextContent("Inspect updated evidence");
    expect(fixture.mutations).toEqual([]);
  });

  it("requires inspection after uncertain delivery and reruns privacy before any separate request", async () => {
    const fixture = setupOwnerRequest();
    registerHandlers(
      http.post("*/v1/chats/:id/commands", async ({ params, request }) => {
        fixture.commands.push({
          chatId: String(params.id),
          body: (await request.json()) as Record<string, unknown>,
        });
        return HttpResponse.error();
      }),
    );
    const { user } = renderOwner(fixture.preloadedState);
    const submit = await screen.findByRole("button", {
      name: "Request verify card from owner planner",
    });
    await waitFor(() => expect(submit).toBeEnabled());
    await user.click(submit);
    await screen.findByText(/Owner request delivery is unconfirmed/);
    const firstId = String(fixture.commands[0].body.client_request_id);
    const draft =
      screen.getByLabelText<HTMLTextAreaElement>("Request text").value;
    expect(
      screen.getByText(/This request may already be queued or executed/),
    ).toBeVisible();
    const prepare = screen.getByRole("button", {
      name: "Prepare a separate request",
    });
    expect(prepare).toBeDisabled();
    await user.click(prepare);
    expect(screen.getByLabelText("Request text")).toBeDisabled();
    await user.click(
      screen.getByLabelText(
        "I inspected the prior request and current board evidence",
      ),
    );
    await user.click(prepare);
    expect(fixture.commands).toHaveLength(1);
    expect(screen.getByLabelText("Request text")).toHaveValue(draft);
    await user.click(
      screen.getByText("Prior owner request receipts (most recent 5)"),
    );
    expect(
      screen.getByText(/Owner request delivery is unconfirmed/),
    ).toHaveTextContent(firstId);
    let inspections = 0;
    registerHandlers(
      http.post("*/v1/privacy/inspect", () => {
        inspections += 1;
        return HttpResponse.json({
          chat_id: ownerId,
          destination: { id: "test-provider" },
          sendable: false,
          refusal: "Separate request privacy denied",
        });
      }),
    );
    await user.click(
      screen.getByRole("button", {
        name: "Request verify card from owner planner",
      }),
    );
    await screen.findByText(/Separate request privacy denied/);
    expect(inspections).toBe(1);
    expect(fixture.commands).toHaveLength(1);
    registerHandlers(
      http.post("*/v1/privacy/inspect", () =>
        HttpResponse.json({
          chat_id: ownerId,
          destination: { id: "test-provider" },
          sendable: true,
        }),
      ),
      http.post("*/v1/chats/:id/commands", async ({ params, request }) => {
        const body = (await request.json()) as Record<string, unknown>;
        fixture.commands.push({ chatId: String(params.id), body });
        return HttpResponse.json(
          {
            status: "queued",
            client_request_id: body.client_request_id,
            settings_revision: "task-revision",
          },
          { status: 202 },
        );
      }),
    );
    await user.click(
      screen.getByRole("button", {
        name: "Request verify card from owner planner",
      }),
    );
    await screen.findByText(/Request submitted; awaiting planner ACK/);
    expect(fixture.commands).toHaveLength(2);
    expect(fixture.commands[1].chatId).toBe(ownerId);
    expect(fixture.commands[1].body.client_request_id).not.toBe(firstId);
    expect(
      screen.getByText(/Owner request delivery is unconfirmed/),
    ).toHaveTextContent(firstId);
    expect(fixture.mutations).toEqual([]);
  });

  it("blocks missing owners without substituting or creating a planner", async () => {
    const fixture = setupOwnerRequest();
    fixture.setBoard({ ...fixture.getBoard(), owner_chat_id: undefined });
    const { user } = renderOwner(fixture.preloadedState);
    const request = await screen.findByRole("button", {
      name: "Request verify card from owner planner",
    });
    expect(request).toBeDisabled();
    await user.click(request);
    expect(
      screen.getByText(/No board owner is recorded. Requests are blocked/),
    ).toBeInTheDocument();
    expect(fixture.commands).toEqual([]);
    expect(fixture.mutations).toEqual([]);
  });

  it("retains request text when a fresh board changes owner and revision, with no automatic send", async () => {
    const fixture = setupOwnerRequest();
    const { user } = renderOwner(fixture.preloadedState);
    const request = await screen.findByRole("button", {
      name: "Request verify card from owner planner",
    });
    await waitFor(() => expect(request).toBeEnabled());
    await user.clear(screen.getByLabelText("Request text"));
    await user.type(
      screen.getByLabelText("Request text"),
      "Keep this request draft",
    );
    fixture.setBoard(
      {
        ...fixture.getBoard(),
        owner_chat_id: PLANNER_ID,
        rev: 2,
      },
      false,
    );
    await user.click(request);
    expect(
      await screen.findByText(/Request blocked or not confirmed:/),
    ).toHaveTextContent("Board owner or revision changed");
    expect(screen.getByLabelText("Request text")).toHaveValue(
      "Keep this request draft",
    );
    expect(fixture.commands).toEqual([]);
    expect(fixture.mutations).toEqual([]);
    expect(
      screen.getByRole("button", {
        name: "Use current owner and revision after review",
      }),
    ).toBeInTheDocument();
  });

  it("blocks denied model permission rather than delivering a workflow request", async () => {
    const fixture = setupOwnerRequest();
    registerHandlers(
      http.post("*/v1/privacy/inspect", () =>
        HttpResponse.json({
          chat_id: ownerId,
          destination: { id: "test-provider" },
          sendable: false,
          refusal: "Owner model privacy denied",
        }),
      ),
    );
    const { user } = renderOwner(fixture.preloadedState);
    const request = await screen.findByRole("button", {
      name: "Request verify card from owner planner",
    });
    await waitFor(() => expect(request).toBeEnabled());
    await user.click(request);
    expect(
      await screen.findByText(/Request blocked or not confirmed:/),
    ).toHaveTextContent("Owner model privacy denied");
    expect(fixture.commands).toEqual([]);
    expect(fixture.mutations).toEqual([]);
  });
});

beforeEach(() => {
  worktreeDiffPanelProps.length = 0;
  mergeWorktreeModalProps.length = 0;
});

function clearWorkspaceStorage() {
  localStorage.clear();
  sessionStorage.clear();
  setProjectStorageNamespace(undefined);
}

describe("PlannerItem waiting chips", () => {
  it("renders waiting card chips when session_state === 'waiting_user_input'", () => {
    const planner = makePlanner(["T-2", "T-3", "T-5"]);

    render(
      <PlannerItem
        planner={planner}
        isSelected={false}
        onSelect={vi.fn()}
        onRemove={vi.fn()}
      />,
      { preloadedState: makePreloadedState("waiting_user_input") },
    );

    expect(screen.getByText("T-2")).toBeInTheDocument();
    expect(screen.getByText("T-3")).toBeInTheDocument();
    expect(screen.getByText("T-5")).toBeInTheDocument();
  });

  it("caps chip list at 5 with '… and N more'", () => {
    const planner = makePlanner([
      "T-1",
      "T-2",
      "T-3",
      "T-4",
      "T-5",
      "T-6",
      "T-7",
      "T-8",
    ]);

    render(
      <PlannerItem
        planner={planner}
        isSelected={false}
        onSelect={vi.fn()}
        onRemove={vi.fn()}
      />,
      { preloadedState: makePreloadedState("waiting_user_input") },
    );

    expect(screen.getByText("T-1")).toBeInTheDocument();
    expect(screen.getByText("T-5")).toBeInTheDocument();
    expect(screen.queryByText("T-6")).not.toBeInTheDocument();
    expect(screen.getByText(/and 3 more/)).toBeInTheDocument();
  });

  it("does not render chips when session_state !== 'waiting_user_input'", () => {
    const planner = makePlanner(["T-2", "T-3", "T-5"]);

    render(
      <PlannerItem
        planner={planner}
        isSelected={false}
        onSelect={vi.fn()}
        onRemove={vi.fn()}
      />,
      { preloadedState: makePreloadedState("generating") },
    );

    expect(
      screen.queryByTestId(`planner-waiting-chips-${planner.id}`),
    ).not.toBeInTheDocument();
  });

  it("does not render chips when waitingForCardIds is empty", () => {
    const planner = makePlanner([]);

    render(
      <PlannerItem
        planner={planner}
        isSelected={false}
        onSelect={vi.fn()}
        onRemove={vi.fn()}
      />,
      { preloadedState: makePreloadedState("waiting_user_input") },
    );

    expect(
      screen.queryByTestId(`planner-waiting-chips-${planner.id}`),
    ).not.toBeInTheDocument();
  });

  it("does not render chips when waitingForCardIds is undefined", () => {
    const planner = makePlanner(undefined);

    render(
      <PlannerItem
        planner={planner}
        isSelected={false}
        onSelect={vi.fn()}
        onRemove={vi.fn()}
      />,
      { preloadedState: makePreloadedState("waiting_user_input") },
    );

    expect(
      screen.queryByTestId(`planner-waiting-chips-${planner.id}`),
    ).not.toBeInTheDocument();
  });

  it("pressing_enter_on_focused_planner_item_invokes_onSelect", async () => {
    const planner = makePlanner();
    const onSelect = vi.fn();

    const { user } = render(
      <PlannerItem
        planner={planner}
        isSelected={false}
        onSelect={onSelect}
        onRemove={vi.fn()}
      />,
      { preloadedState: makePreloadedState() },
    );

    const item = screen.getByRole("button", {
      name: /Open chat/,
    });
    item.focus();
    await user.keyboard("{Enter}");

    expect(onSelect).toHaveBeenCalledOnce();
  });

  it("renders a mode badge for non-planner chats", () => {
    const planner = { ...makePlanner(), mode: "agent" };

    render(
      <PlannerItem
        planner={planner}
        isSelected={false}
        onSelect={vi.fn()}
        onRemove={vi.fn()}
      />,
      { preloadedState: makePreloadedState("idle") },
    );

    expect(screen.getByText("agent")).toBeInTheDocument();
  });

  it("does not render a mode badge for task_planner chats", () => {
    const planner = { ...makePlanner(), mode: "task_planner" };

    render(
      <PlannerItem
        planner={planner}
        isSelected={false}
        onSelect={vi.fn()}
        onRemove={vi.fn()}
      />,
      { preloadedState: makePreloadedState("idle") },
    );

    expect(screen.queryByText("task_planner")).not.toBeInTheDocument();
    expect(screen.queryByText("Linked chat")).not.toBeInTheDocument();
  });

  it("labels linked chats distinctly from planners", () => {
    const planner = { ...makePlanner(), mode: "agent" };

    render(
      <PlannerItem
        planner={planner}
        isSelected={false}
        onSelect={vi.fn()}
        onRemove={vi.fn()}
      />,
      { preloadedState: makePreloadedState("idle") },
    );

    expect(screen.getByText("Linked chat")).toBeInTheDocument();
    expect(taskChatKindLabel("agent")).toBe("Linked chat");
    expect(taskChatKindLabel("task_planner")).toBe("Planner");
    expect(taskChatKindLabel("TASK_PLANNER")).toBe("Planner");
    expect(taskChatKindLabel("task_planner", "linked")).toBe("Linked chat");
  });
});

describe("PlannerItem linked cards", () => {
  it("renders linked card badges for cards whose agent the chat spawned", () => {
    const planner = makePlanner();

    render(
      <PlannerItem
        planner={planner}
        isSelected={false}
        linkedCardIds={["G-1", "G-2"]}
        onSelect={vi.fn()}
        onRemove={vi.fn()}
      />,
      { preloadedState: makePreloadedState("idle") },
    );

    expect(
      screen.getByTestId(`planner-linked-cards-${planner.id}`),
    ).toBeInTheDocument();
    expect(screen.getByText("G-1")).toBeInTheDocument();
    expect(screen.getByText("G-2")).toBeInTheDocument();
  });

  it("caps linked card badges at 4 with '+N'", () => {
    const planner = makePlanner();

    render(
      <PlannerItem
        planner={planner}
        isSelected={false}
        linkedCardIds={["G-1", "G-2", "G-3", "G-4", "G-5", "G-6"]}
        onSelect={vi.fn()}
        onRemove={vi.fn()}
      />,
      { preloadedState: makePreloadedState("idle") },
    );

    expect(screen.getByText("G-4")).toBeInTheDocument();
    expect(screen.queryByText("G-5")).not.toBeInTheDocument();
    expect(screen.getByText("+2")).toBeInTheDocument();
  });

  it("does not render the linked cards row when there are none", () => {
    const planner = makePlanner();

    render(
      <PlannerItem
        planner={planner}
        isSelected={false}
        onSelect={vi.fn()}
        onRemove={vi.fn()}
      />,
      { preloadedState: makePreloadedState("idle") },
    );

    expect(
      screen.queryByTestId(`planner-linked-cards-${planner.id}`),
    ).not.toBeInTheDocument();
  });
});

describe("TaskWorkspace worktree resolution", () => {
  it("resolves_worktree_by_agent_worktree_name_field", () => {
    const card = makeCard({
      agent_worktree: LEGACY_PATH,
      agent_worktree_name: "wt-name",
      agent_branch: "refact/task/by-name",
    });
    const record = makeRecord({ id: "wt-name", branch: "refact/task/by-name" });

    const target = resolveCardWorktree(TASK_ID, card, [record]);

    expect(target).toMatchObject({ id: "wt-name", record, legacy: false });
    expect(target?.id).not.toBe(LEGACY_PATH);
  });

  it("resolves_worktree_by_thread_metadata_when_name_missing", () => {
    const card = makeCard({ agent_worktree: LEGACY_PATH });
    const threadWorktree = makeMeta({ id: "wt-thread" });
    const record = makeRecord({ id: "wt-thread" });

    const target = resolveCardWorktree(TASK_ID, card, [record], threadWorktree);

    expect(target).toMatchObject({ id: "wt-thread", record, legacy: false });
    expect(target?.id).not.toBe(LEGACY_PATH);
  });

  it("resolves_worktree_by_task_card_pair_when_name_missing", () => {
    const card = makeCard({ agent_worktree: LEGACY_PATH });
    const record = makeRecord({
      id: "wt-card",
      task_id: TASK_ID,
      card_id: CARD_ID,
    });

    const target = resolveCardWorktree(TASK_ID, card, [record]);

    expect(target).toMatchObject({ id: "wt-card", record, legacy: false });
    expect(target?.id).not.toBe(LEGACY_PATH);
  });

  it("resolves_worktree_by_attached_references_when_meta_is_missing", () => {
    const card = makeCard({
      agent_worktree: LEGACY_PATH,
      agent_chat_id: "agent-chat-from-reference",
    });
    const record = makeRecord(
      {
        id: "wt-reference",
        task_id: null,
        card_id: null,
      },
      {},
      [
        {
          kind: "task_agent",
          task_id: TASK_ID,
          card_id: CARD_ID,
          chat_id: "agent-chat-from-reference",
        },
      ],
    );

    const target = resolveCardWorktree(TASK_ID, card, [record]);

    expect(target).toMatchObject({
      id: "wt-reference",
      record,
      legacy: false,
    });
    expectCardWorktreeTarget(target);
    expect(isActionableWorktree(target)).toBe(true);
  });

  it("unresolved_registry_id_is_stale_and_not_actionable", () => {
    const card = makeCard({
      agent_worktree: LEGACY_PATH,
      agent_worktree_name: "missing-wt",
      agent_branch: "refact/task/stale-id",
    });

    const target = resolveCardWorktree(TASK_ID, card, []);

    expect(target).toMatchObject({
      id: "missing-wt",
      legacy: false,
      stale: true,
    });
    expect(target?.record).toBeUndefined();
    expect(target?.label).toBe("missing-wt");
    expectCardWorktreeTarget(target);
    expect(isActionableWorktree(target)).toBe(false);
  });

  it("resolves_worktree_by_branch_for_legacy_cards", () => {
    const card = makeCard({
      agent_worktree: LEGACY_PATH,
      agent_branch: "refact/task/by-branch",
    });
    const record = makeRecord({
      id: "wt-branch",
      branch: "refact/task/by-branch",
      task_id: null,
      card_id: null,
    });

    const target = resolveCardWorktree(TASK_ID, card, [record]);

    expect(target).toMatchObject({ id: "wt-branch", record, legacy: false });
    expect(target?.id).not.toBe(LEGACY_PATH);
  });

  it("card_with_only_filesystem_path_returns_legacy_target", () => {
    const card = makeCard({ agent_worktree: LEGACY_PATH });

    const target = resolveCardWorktree(TASK_ID, card, []);

    expect(target).toMatchObject({ id: "", legacy: true, stale: false });
    expect(target?.id).not.toBe(LEGACY_PATH);
    expect(target?.label).toBe("legacy/wt-path");
  });
});

describe("TaskWorkspace worktree actions", () => {
  it("renders_server_defined_kanban_columns_and_card_detail_fields", async () => {
    const card = makeCard({
      title: "Current server column card",
      column: "blocked",
      priority: "P0",
      depends_on: ["T-0", "T-7"],
      instructions: "Follow the **server** card instructions.",
      assignee: "agent-2",
      agent_chat_id: "agent-blocked",
      status_updates: [
        { timestamp: "2026-01-02T00:00:00Z", message: "Waiting on review" },
      ],
      final_report: "Final parity report",
      comments: [
        {
          id: "comment-1",
          author_role: "planner",
          author_id: PLANNER_ID,
          timestamp: "2026-01-02T00:00:00Z",
          body: "Planner comment body",
          reply_to: null,
        },
      ],
    });
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      projection("task.board", () =>
        HttpResponse.json({
          ...makeBoard(card),
          columns: [
            { id: "blocked", title: "Blocked by Review" },
            { id: "qa", title: "QA Ready" },
          ],
        }),
      ),
    );

    const { user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState("planner-test-1"),
    });

    expect(await screen.findByText("Blocked by Review")).toBeInTheDocument();
    expect(screen.getByText("QA Ready")).toBeInTheDocument();
    expect(screen.getByText(card.title)).toBeInTheDocument();
    expect(screen.getByText("P0")).toBeInTheDocument();
    expect(screen.getByText("Agent")).toBeInTheDocument();
    expect(screen.getByText("2")).toBeInTheDocument();
    expect(screen.getAllByText("1").length).toBeGreaterThanOrEqual(2);

    await user.click(await openCardDetail(card));

    const dialog = await screen.findByRole("dialog", {
      name: /Current server column card/,
    });
    expect(dialog).toHaveTextContent(card.id);
    expect(dialog).toHaveTextContent("blocked");
    expect(dialog).toHaveTextContent("Dependencies");
    expect(dialog).toHaveTextContent("T-0");
    expect(dialog).toHaveTextContent("T-7");
    expect(dialog).toHaveTextContent("Instructions");
    expect(dialog).toHaveTextContent("Follow the server card instructions.");
    expect(dialog).toHaveTextContent(
      "Agent-reported final report (not verification)",
    );
    expect(dialog).toHaveTextContent("Final parity report");
    expect(dialog).toHaveTextContent("Updates");
    expect(dialog).toHaveTextContent("Waiting on review");
    expect(dialog).toHaveTextContent("Planner comment body");
  });

  it("legacy_target_disables_diff_merge_open_delete_buttons", async () => {
    const card = makeCard({ agent_worktree: LEGACY_PATH });
    registerHandlers(...taskWorkspaceHandlers(card, []));

    const { user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await user.click(await openCardDetail(card));

    expect(
      screen.getByText("Legacy / unregistered worktree"),
    ).toBeInTheDocument();
    const buttons = [
      screen.getByRole("button", { name: "View Diff" }),
      screen.getByRole("button", { name: "Merge" }),
      screen.getByRole("button", { name: "Open" }),
      screen.getByRole("button", { name: "Discard/Delete" }),
    ];
    for (const button of buttons) {
      expect(button).toBeDisabled();
      expect(button).toHaveAttribute("title", LEGACY_TOOLTIP);
    }
  });

  it("stale_record_disables_buttons_with_amber_text", async () => {
    const record = makeRecord(
      { id: "wt-stale", lifecycle_state: "deleted" },
      { path_exists: false },
    );
    const card = makeCard({ agent_worktree_name: record.meta.id });
    registerHandlers(...taskWorkspaceHandlers(card, [record]));

    const { user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await user.click(await openCardDetail(card));

    expect(
      screen.getByText("This worktree appears stale, missing, or deleted."),
    ).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "View Diff" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Merge" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Open" })).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "Discard/Delete" }),
    ).toBeDisabled();
  });

  it("unresolved_registry_id_renders_label_only_without_worktree_actions", async () => {
    const card = makeCard({
      agent_worktree: LEGACY_PATH,
      agent_worktree_name: "missing-wt",
      agent_branch: "refact/task/missing-wt",
    });
    const openCalls: string[] = [];
    const deleteCalls: string[] = [];
    registerHandlers(
      ...taskWorkspaceHandlers(card, [], openCalls, deleteCalls),
    );

    const { user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await user.click(await openCardDetail(card));

    expect(screen.getAllByTitle("Worktree: missing-wt").length).toBeGreaterThan(
      0,
    );
    expect(
      screen.getByText("This worktree appears stale, missing, or deleted."),
    ).toBeInTheDocument();
    const buttons = [
      screen.getByRole("button", { name: "View Diff" }),
      screen.getByRole("button", { name: "Merge" }),
      screen.getByRole("button", { name: "Open" }),
      screen.getByRole("button", { name: "Discard/Delete" }),
    ];
    for (const button of buttons) {
      expect(button).toBeDisabled();
    }
    await user.click(buttons[0]);
    await user.click(buttons[1]);
    await user.click(buttons[2]);
    await user.click(buttons[3]);
    expect(openedIds(worktreeDiffPanelProps)).toEqual([]);
    expect(openedIds(mergeWorktreeModalProps)).toEqual([]);
    expect(openCalls).toEqual([]);
    expect(deleteCalls).toEqual([]);
  });

  it("worktree_merge_and_delete_refresh_inventory_summary", async () => {
    const record = makeRecord(
      { id: "wt-inventory" },
      { dirty: false, staged_count: 0, unstaged_count: 0 },
    );
    const card = makeCard({ agent_worktree_name: record.meta.id });
    const list = makeWorktreeList([record]);
    const inspection = {
      id: record.meta.id,
      root: record.meta.root,
      branch: record.meta.branch,
      base_branch: record.meta.base_branch,
      source: "registered",
      status: record.status,
      references: record.references,
      reference_count: record.reference_count,
      shared: false,
      stale: false,
      conflicted: false,
      changed_files: 0,
      committed_files: 0,
      staged_files: 0,
      unstaged_files: 0,
      untracked_files: 0,
      additions: 0,
      deletions: 0,
      cleanup_candidate: false,
      cleanup_blockers: [],
      branch_merged: false,
      registry_missing: false,
      cache_dir_missing_from_registry: false,
      attached_chat_ids: [],
      attached_task_ids: [TASK_ID],
    };
    let inventory = inventorySnapshot(list, [inspection]);
    const legacyInventoryRead = vi.fn(() => HttpResponse.error());
    registerHandlers(
      ...taskWorkspaceHandlers(card, [record]),
      projection("workspace.worktrees", () => inventory),
      http.get("*/v1/worktrees", legacyInventoryRead),
      http.get("*/v1/worktrees/summary", legacyInventoryRead),
      http.post(
        `*/v1/worktrees/${record.meta.id}/merge`,
        async ({ request }) => {
          expect(await request.json()).toMatchObject({
            strategy: "merge",
            delete_after_merge: false,
          });
          inventory = inventorySnapshot(list, [
            { ...inspection, branch_merged: true },
          ]);
          inventory.summary.summary.merged_branches = 1;
          return HttpResponse.json({ status: "merged", merged: true });
        },
      ),
      http.delete(`*/v1/worktrees/${record.meta.id}`, () => {
        inventory = inventorySnapshot(makeWorktreeList([]));
        return HttpResponse.json({ deleted: true });
      }),
    );

    function InventorySummary() {
      const { data } = useGetWorktreesSummaryQuery(undefined);
      const counts = data?.summary;
      return counts ? (
        <output>
          {counts.total_registered} registered, {counts.merged_branches} merged
        </output>
      ) : null;
    }
    const { user } = render(
      <>
        <TaskWorkspace taskId={TASK_ID} />
        <InventorySummary />
      </>,
      { preloadedState: workspacePreloadedState() },
    );
    await screen.findByText("1 registered, 0 merged");
    await user.click(await openCardDetail(card));
    await user.click(screen.getByRole("button", { name: "Merge" }));
    const mergeDialog = within(
      await screen.findByRole("dialog", { name: "Merge worktree" }),
    );
    await user.click(mergeDialog.getByRole("radio", { name: /Regular merge/ }));
    await user.click(
      mergeDialog.getByRole("checkbox", {
        name: /^Delete worktree after merge/,
      }),
    );
    await user.click(mergeDialog.getByRole("button", { name: "Merge" }));
    await screen.findByText("Worktree merge completed.");
    expect(screen.getByText("1 registered, 0 merged")).toBeVisible();

    taskBus.push({ topic: "workspace.worktrees", payload: inventory });
    await screen.findByText("1 registered, 1 merged");
    await user.click(screen.getByRole("button", { name: "Discard/Delete" }));
    const deleteDialog = within(
      await screen.findByRole("dialog", { name: "Delete worktree" }),
    );
    await user.click(
      deleteDialog.getByRole("button", { name: "Delete worktree" }),
    );
    await screen.findByText("Worktree deleted.");
    expect(screen.getByText("1 registered, 1 merged")).toBeVisible();

    taskBus.push({ topic: "workspace.worktrees", payload: inventory });
    expect(await screen.findByText("0 registered, 0 merged")).toBeVisible();
    expect(
      screen.getByRole("button", { name: "Discard/Delete" }),
    ).toBeDisabled();
    expect(legacyInventoryRead).not.toHaveBeenCalled();
  });

  it("worktree_id_passed_to_apis_is_never_a_filesystem_path", async () => {
    const scenarios: {
      card: BoardCard;
      records: WorktreeRecordView[];
      threadWorktree?: WorktreeMeta | null;
      expectedId?: string;
    }[] = [
      {
        card: makeCard({
          title: "By name",
          agent_worktree: LEGACY_PATH,
          agent_worktree_name: "wt-name",
        }),
        records: [makeRecord({ id: "wt-name" })],
        expectedId: "wt-name",
      },
      {
        card: makeCard({ title: "By thread", agent_worktree: LEGACY_PATH }),
        records: [makeRecord({ id: "wt-thread" })],
        threadWorktree: makeMeta({ id: "wt-thread" }),
        expectedId: "wt-thread",
      },
      {
        card: makeCard({ title: "By task card", agent_worktree: LEGACY_PATH }),
        records: [
          makeRecord({ id: "wt-card", task_id: TASK_ID, card_id: CARD_ID }),
        ],
        expectedId: "wt-card",
      },
      {
        card: makeCard({
          title: "By branch",
          agent_worktree: LEGACY_PATH,
          agent_branch: "refact/task/by-branch",
        }),
        records: [
          makeRecord({
            id: "wt-branch",
            branch: "refact/task/by-branch",
            task_id: null,
            card_id: null,
          }),
        ],
        expectedId: "wt-branch",
      },
      {
        card: makeCard({ title: "Path only", agent_worktree: LEGACY_PATH }),
        records: [],
      },
    ];

    for (const scenario of scenarios) {
      cleanup();
      server.resetHandlers();
      server.use(...taskBus.handlers);
      worktreeDiffPanelProps.length = 0;
      mergeWorktreeModalProps.length = 0;
      const mergeCalls: string[] = [];
      const openCalls: string[] = [];
      const deleteCalls: string[] = [];
      registerHandlers(
        ...taskWorkspaceHandlers(
          scenario.card,
          scenario.records,
          openCalls,
          deleteCalls,
        ),
        http.post("*/v1/worktrees/:id/merge", async ({ params, request }) => {
          mergeCalls.push(String(params.id));
          expect(await request.json()).toMatchObject({
            delete_after_merge: false,
          });
          return HttpResponse.json({ status: "merged", merged: true });
        }),
      );

      const { user, store } = render(<TaskWorkspace taskId={TASK_ID} />, {
        preloadedState: workspacePreloadedState(
          scenario.card.agent_chat_id ?? "agent-T-1",
          scenario.threadWorktree,
        ),
      });

      await user.click(await openCardDetail(scenario.card));
      const viewDiff = screen.getByRole("button", { name: "View Diff" });
      const merge = screen.getByRole("button", { name: "Merge" });
      const open = screen.getByRole("button", { name: "Open" });
      const discard = screen.getByRole("button", { name: "Discard/Delete" });

      if (!scenario.expectedId) {
        expect(viewDiff).toBeDisabled();
        expect(merge).toBeDisabled();
        expect(open).toBeDisabled();
        expect(discard).toBeDisabled();
        expect(openedIds(worktreeDiffPanelProps)).toEqual([]);
        expect(openedIds(mergeWorktreeModalProps)).toEqual([]);
        expect(mergeCalls).toEqual([]);
        expect(openCalls).toEqual([]);
        expect(deleteCalls).toEqual([]);
        continue;
      }

      await user.click(viewDiff);
      expect(openedIds(worktreeDiffPanelProps)).toEqual([]);
      await waitFor(() =>
        expect(
          Object.values(store.getState().workspace.groups)
            .flatMap((group) => (group ? collectTabIds(group.root) : []))
            .map(worktreeDiffDescriptorFromSurfaceKey)
            .filter(Boolean),
        ).toEqual([
          expect.objectContaining({ worktreeId: scenario.expectedId }),
        ]),
      );
      const reviewDescriptors = Object.values(store.getState().workspace.groups)
        .flatMap((group) => (group ? collectTabIds(group.root) : []))
        .map(worktreeDiffDescriptorFromSurfaceKey)
        .filter(Boolean);
      expect(reviewDescriptors).not.toEqual(
        expect.arrayContaining([
          expect.objectContaining({ worktreeId: LEGACY_PATH }),
        ]),
      );
      expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
      document.body.style.pointerEvents = "";
      await user.click(await openCardDetail(scenario.card));
      await user.click(screen.getByRole("button", { name: "Merge" }));
      const mergeDialog = await screen.findByRole("dialog", {
        name: "Merge worktree",
      });
      expect(mergeDialog).toBeInTheDocument();
      expect(mergeDialog).toHaveTextContent(
        scenario.records[0].meta.branch ?? "",
      );
      expect(mergeDialog.innerHTML).not.toContain(LEGACY_PATH);

      const mergeContents = within(mergeDialog);
      await user.click(
        mergeContents.getByRole("checkbox", {
          name: /^Delete worktree after merge/,
        }),
      );
      await user.click(mergeContents.getByRole("button", { name: "Merge" }));
      await screen.findByText("Worktree merge completed.");
      expect(mergeCalls).toEqual([scenario.expectedId]);

      document.body.style.pointerEvents = "";
      await user.click(screen.getByRole("button", { name: "Open" }));
      await user.click(screen.getByRole("button", { name: "Discard/Delete" }));
      await user.click(
        await screen.findByRole("button", { name: "Delete worktree" }),
      );

      await waitFor(() => expect(openCalls).toEqual([scenario.expectedId]));
      await waitFor(() => expect(deleteCalls).toEqual([scenario.expectedId]));
      expect([
        ...mergeCalls,
        ...openCalls,
        ...deleteCalls,
        ...openedIds(worktreeDiffPanelProps),
        ...openedIds(mergeWorktreeModalProps),
      ]).not.toContain(LEGACY_PATH);
    }
  });
});

describe("TaskWorkspace layout and chat surfaces", () => {
  beforeEach(() => {
    clearWorkspaceStorage();
  });

  it.each([undefined, "chat"] as const)(
    "publishes persisted Board with an active planner unless URL view is %s",
    async (routedView) => {
      setProjectStorageNamespace("content-route-initial-view");
      saveTaskWorkspaceTab(TASK_ID, "board");
      expect(loadTaskWorkspaceTab(TASK_ID)).toBe("board");
      registerHandlers(...taskWorkspaceHandlers(makeCard(), []));
      registerHandlers(
        projection("planners", () =>
          HttpResponse.json([
            {
              id: PLANNER_ID,
              title: "Saved planner",
              created_at: "2026-01-01T00:00:00Z",
              updated_at: "2026-01-02T00:00:00Z",
            },
          ]),
        ),
      );
      const { store } = render(<TaskWorkspace taskId={TASK_ID} embedded />, {
        preloadedState: {
          ...workspacePreloadedState(PLANNER_ID),
          pages: [{ name: "chat" }],
          workspace: {
            tabs: [`task:${TASK_ID}`],
            activeTabId: `task:${TASK_ID}`,
            groups: {},
            ...(routedView
              ? { contentTaskView: { [TASK_ID]: routedView } }
              : {}),
          },
          tasksUI: {
            openTasks: [
              {
                id: TASK_ID,
                name: "Task",
                plannerChats: [makePlanner()],
                activeChat: { type: "planner", chatId: PLANNER_ID },
              },
            ],
          },
        },
      });
      await waitFor(() =>
        expect(
          screen.getByRole("tab", {
            name: routedView === "chat" ? "Chat" : /^Board/,
          }),
        ).toHaveAttribute("data-state", "active"),
      );
      expect(selectContentRoute(store.getState())).toEqual(
        routedView === "chat"
          ? { type: "chat", id: PLANNER_ID }
          : { type: "task", id: TASK_ID },
      );
      expect(store.getState().workspace.contentTaskView?.[TASK_ID]).toBe(
        routedView ?? "board",
      );
    },
  );

  it("waits for delayed saved planners before publishing the default Chat view", async () => {
    let releasePlanners: () => void = () => undefined;
    const heldPlanners = new Promise<void>((resolve) => {
      releasePlanners = resolve;
    });
    let requested = false;
    registerHandlers(...taskWorkspaceHandlers(makeCard(), []));
    registerHandlers(
      projection("planners", async () => {
        requested = true;
        await heldPlanners;
        return HttpResponse.json([
          {
            id: PLANNER_ID,
            title: "Delayed planner",
            created_at: "2026-01-01T00:00:00Z",
            updated_at: "2026-01-02T00:00:00Z",
          },
        ]);
      }),
    );
    const { store } = render(<TaskWorkspace taskId={TASK_ID} embedded />, {
      preloadedState: workspacePreloadedState(PLANNER_ID),
    });
    act(() => {
      store.dispatch(change({ name: "chat" }));
      store.dispatch(openTab(`task:${TASK_ID}`));
    });
    try {
      await waitFor(() => expect(requested).toBe(true));
      expect(
        store.getState().workspace.contentTaskView?.[TASK_ID],
      ).toBeUndefined();
    } finally {
      act(() => releasePlanners());
    }
    await waitFor(() =>
      expect(screen.getByRole("tab", { name: "Chat" })).toHaveAttribute(
        "data-state",
        "active",
      ),
    );
    expect(store.getState().workspace.contentTaskView?.[TASK_ID]).toBe("chat");
    expect(selectContentRoute(store.getState())).toEqual({
      type: "chat",
      id: PLANNER_ID,
    });
    act(() => {
      store.dispatch(setContentTaskView({ taskId: TASK_ID, view: "board" }));
    });
    expect(screen.getByRole("tab", { name: /^Board/ })).toHaveAttribute(
      "data-state",
      "active",
    );
    expect(selectContentRoute(store.getState())).toEqual({
      type: "task",
      id: TASK_ID,
    });
  });

  it("persists_workspace_tab_choice_round_trip", async () => {
    setProjectStorageNamespace("ds-204-layout");
    const card = makeCard();
    registerHandlers(...taskWorkspaceHandlers(card, []));

    const { user, unmount } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(PLANNER_ID),
    });

    await screen.findAllByText(card.title);
    setProjectStorageNamespace("ds-204-layout");
    await user.click(screen.getByRole("tab", { name: "Memories" }));

    await waitFor(() => expect(loadTaskWorkspaceTab(TASK_ID)).toBe("memories"));

    unmount();
    server.resetHandlers();
    server.use(...taskBus.handlers);
    registerHandlers(...taskWorkspaceHandlers(card, []));
    render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(PLANNER_ID),
    });

    await waitFor(() =>
      expect(screen.getByRole("tab", { name: "Memories" })).toHaveAttribute(
        "data-state",
        "active",
      ),
    );
  });

  it("defaults_to_board_tab_for_fresh_tasks_without_planners", async () => {
    const card = makeCard();
    registerHandlers(...taskWorkspaceHandlers(card, []));

    render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await screen.findAllByText(card.title);
    expect(screen.getByRole("tab", { name: /^Board/ })).toHaveAttribute(
      "data-state",
      "active",
    );
    expect(
      screen.getByRole("button", { name: "New task planner" }),
    ).toBeVisible();
  });

  it("defaults_to_chat_tab_when_saved_planners_exist", async () => {
    const card = makeCard();
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      projection("planners", () =>
        HttpResponse.json([
          {
            id: PLANNER_ID,
            title: "Saved planner",
            created_at: "2026-01-01T00:00:00Z",
            updated_at: "2026-01-02T00:00:00Z",
          },
        ]),
      ),
    );

    render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(PLANNER_ID),
    });

    await waitFor(() =>
      expect(screen.getByRole("tab", { name: "Chat" })).toHaveAttribute(
        "data-state",
        "active",
      ),
    );
    expect(
      screen.getByRole("button", { name: "Switch chat" }),
    ).toBeInTheDocument();
    expect(screen.queryByText(card.title)).not.toBeInTheDocument();
  });

  it("board_tab_shows_running_and_waiting_badges", async () => {
    const card = makeCard({ column: "doing", agent_chat_id: "agent-T-1" });
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      projection("planners", () =>
        HttpResponse.json([
          {
            id: PLANNER_ID,
            title: "Waiting planner",
            created_at: "2026-01-01T00:00:00Z",
            updated_at: "2026-01-02T00:00:00Z",
            session_state: "waiting_user_input",
            waiting_for_card_ids: [CARD_ID],
          },
        ]),
      ),
    );

    render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(PLANNER_ID),
    });

    const boardTab = await screen.findByRole("tab", { name: /^Board/ });
    await waitFor(() =>
      expect(within(boardTab).getByTitle(/running agent/)).toHaveTextContent(
        "1",
      ),
    );
    await waitFor(() =>
      expect(
        within(boardTab).getByTitle(/waiting for input/),
      ).toHaveTextContent("1"),
    );
  });

  it("paused_agents_are_not_running_and_regressed_chats_remain_in_rail_and_switcher", async () => {
    const paused = makeCard({
      id: "T-paused",
      title: "Paused work",
      agent_chat_id: "paused-chat",
      paused_at: "2026-01-02T00:00:00Z",
    });
    const regressed = makeCard({
      id: "T-regressed",
      title: "Regressed work",
      column: "regressed",
      agent_chat_id: "regressed-chat",
    });
    registerHandlers(...taskWorkspaceHandlers(makeCard(), []));
    registerHandlers(
      savedWorkersHandler([makeCard(), paused, regressed]),
      projection("task.board", () =>
        HttpResponse.json({
          ...makeBoard(makeCard()),
          cards: [makeCard(), paused, regressed],
        }),
      ),
    );
    const { store, user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });
    const boardTab = await screen.findByRole("tab", { name: /^Board/ });
    expect(within(boardTab).getByTitle("1 running agent")).toHaveTextContent(
      "1",
    );
    const rail = screen.getByRole("complementary", {
      name: "Chats and task agents",
    });
    expect(
      within(rail).getByRole("button", {
        name: "Open agent chat T-paused Paused work",
      }),
    ).toHaveTextContent("Paused");
    await user.click(
      within(rail).getByRole("button", {
        name: "Open agent chat T-regressed Regressed work",
      }),
    );
    await waitFor(() =>
      expect(store.getState().tasksUI.openTasks[0]?.activeChat).toEqual({
        type: "agent",
        cardId: "T-regressed",
        chatId: "regressed-chat",
      }),
    );
    expect(
      store.getState().chat.threads["regressed-chat"]?.thread.task_meta,
    ).toMatchObject({
      task_id: TASK_ID,
      role: "agents",
      card_id: "T-regressed",
    });
    await user.click(screen.getByRole("button", { name: "Switch chat" }));
    expect(
      await screen.findByRole("button", {
        name: "Open agent chat T-regressed Regressed work",
      }),
    ).toHaveTextContent("Regressed");
    expect(
      screen.getByRole("button", {
        name: "Open agent chat T-paused Paused work",
      }),
    ).toHaveTextContent("Paused");
  });

  it("board_rail_shows_linked_card_badge_for_agent_spawned_by_chat", async () => {
    const card = makeCard({ column: "doing", agent_chat_id: "agent-T-1" });
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      projection("planners", () =>
        HttpResponse.json([
          {
            id: PLANNER_ID,
            title: "Spawning planner",
            created_at: "2026-01-01T00:00:00Z",
            updated_at: "2026-01-02T00:00:00Z",
          },
        ]),
      ),
      projection("workers", () =>
        HttpResponse.json([
          {
            id: "agent-T-1",
            title: "Agent T-1",
            created_at: "2026-01-01T00:00:00Z",
            updated_at: "2026-01-02T00:00:00Z",
            parent_id: PLANNER_ID,
          },
        ]),
      ),
    );

    const { user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(PLANNER_ID),
    });

    await user.click(await screen.findByRole("tab", { name: /^Board/ }));

    const linkedCards = await screen.findByTestId(
      `planner-linked-cards-${PLANNER_ID}`,
    );
    expect(within(linkedCards).getByText(CARD_ID)).toBeInTheDocument();
  });

  it("planner_and_agents_overflow_inside_single_panel_scroll_owners", async () => {
    const planners = Array.from({ length: 18 }, (_, index) => ({
      id: `planner-overflow-${index}`,
      title: `Overflow planner ${index}`,
      created_at: `2026-01-01T00:${String(index).padStart(2, "0")}:00Z`,
      updated_at: `2026-01-01T00:${String(index).padStart(2, "0")}:00Z`,
    }));
    const cards = Array.from({ length: 24 }, (_, index) =>
      makeCard({
        id: `T-${index}`,
        title: `Overflow agent ${index}`,
        column: index % 3 === 0 ? "doing" : index % 3 === 1 ? "done" : "failed",
        agent_chat_id: `agent-overflow-${index}`,
      }),
    );
    registerHandlers(...taskWorkspaceHandlers(cards[0], []));
    registerHandlers(
      savedWorkersHandler(cards),
      projection("planners", () => HttpResponse.json(planners)),
      projection("task.board", () =>
        HttpResponse.json({ ...makeBoard(cards[0]), cards }),
      ),
    );

    const { user } = render(
      <div style={{ height: 360 }}>
        <TaskWorkspace taskId={TASK_ID} />
      </div>,
      {
        preloadedState: workspacePreloadedState("planner-overflow-0"),
      },
    );

    await user.click(await screen.findByRole("tab", { name: /^Board/ }));

    await screen.findByText("Overflow planner 1");
    await waitFor(() =>
      expect(screen.getAllByText("Overflow agent 23").length).toBeGreaterThan(
        1,
      ),
    );

    const plannerScrollOwners = screen.getAllByTestId(
      "planner-panel-scroll-owner",
    );
    const agentsScrollOwners = screen.getAllByTestId(
      "agents-panel-scroll-owner",
    );
    expect(plannerScrollOwners).toHaveLength(1);
    expect(agentsScrollOwners).toHaveLength(1);
    expect(plannerScrollOwners[0].parentElement?.className).toContain(
      "panelScrollArea",
    );
    expect(agentsScrollOwners[0].parentElement?.className).toContain(
      "panelScrollArea",
    );
    expect(plannerScrollOwners[0].querySelector("div")).not.toBeNull();
    expect(agentsScrollOwners[0].querySelector("div")).not.toBeNull();

    const css = await readGuiSource("features/Tasks/Tasks.module.css");
    const boardRail = readCssBlock(css, ".boardRail");
    const panelList = readCssBlock(css, ".panelList");
    const panelContent = readCssBlock(css, ".panelContent");
    const panelScrollArea = readCssBlock(css, ".panelScrollArea");

    expect(boardRail).toContain("min-height: 0");
    expect(boardRail).toContain("min-width: 0");
    expect(panelList).toContain("min-height: 0");
    expect(panelContent).toContain("min-height: 0");
    expect(panelScrollArea).toContain("flex: 1 1 0");
    expect(panelScrollArea).toContain("min-height: 0");
    expect(panelScrollArea).toContain("overflow: hidden");
  });

  it("selects_planner_and_agent_chats_and_renders_workspace_tabs", async () => {
    const reads = { task: 0, board: 0, planners: 0, metadata: 0 };
    let releaseMetadata: () => void = () => undefined;
    const metadataHeld = new Promise<void>((resolve) => {
      releaseMetadata = resolve;
    });
    const card = makeCard({
      title: "Agent selectable card",
      column: "doing",
      agent_chat_id: "agent-T-1",
      assignee: "agent-1",
    });
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      projection("task-meta", () => {
        reads.task++;
        return HttpResponse.json({ meta: makeTask() });
      }),
      projection("task.board", () => {
        reads.board++;
        return HttpResponse.json(makeBoard(card));
      }),
      http.get("*/v1/trajectories/:id", async ({ params }) => {
        reads.metadata++;
        await metadataHeld;
        return HttpResponse.json({
          id: String(params.id),
          title: "Stored chat",
          model: "",
          mode: "AGENT",
        });
      }),
      projection("planners", () => {
        reads.planners++;
        return HttpResponse.json([
          {
            id: PLANNER_ID,
            title: "Planner Restored",
            created_at: "2026-01-01T00:00:00Z",
            updated_at: "2026-01-02T00:00:00Z",
          },
        ]);
      }),
    );

    const { store, user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: {
        ...workspacePreloadedState(PLANNER_ID),
        tasksUI: {
          openTasks: [
            {
              id: TASK_ID,
              name: "Task with worktree",
              plannerChats: [
                {
                  id: PLANNER_ID,
                  title: "Planner Restored",
                  createdAt: "2026-01-01T00:00:00Z",
                  updatedAt: "2026-01-02T00:00:00Z",
                },
              ],
              activeChat: { type: "planner", chatId: PLANNER_ID },
            },
          ],
        },
      },
    });

    await waitFor(() =>
      expect(screen.getByRole("tab", { name: "Chat" })).toHaveAttribute(
        "data-state",
        "active",
      ),
    );
    expect(screen.getByRole("tab", { name: /^Board/ })).toBeInTheDocument();
    expect(screen.getByRole("tab", { name: "Memories" })).toBeInTheDocument();
    expect(screen.getByRole("tab", { name: "Documents" })).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Switch chat" }),
    ).toHaveTextContent("Planner");

    await user.click(screen.getByRole("tab", { name: /^Board/ }));
    await screen.findAllByText(card.title);
    const initialReads = { ...reads };
    await user.click(screen.getByRole("button", { name: "Agent" }));
    await waitFor(() => expect(reads.metadata).toBe(1));
    expect(
      screen.queryByText("Opening linked target..."),
    ).not.toBeInTheDocument();
    expect(store.getState().tasksUI.openTasks[0]?.activeChat?.chatId).toBe(
      PLANNER_ID,
    );
    releaseMetadata();

    await waitFor(() =>
      expect(
        store.getState().tasksUI.openTasks.find((task) => task.id === TASK_ID)
          ?.activeChat,
      ).toEqual({ type: "agent", cardId: CARD_ID, chatId: "agent-T-1" }),
    );
    await waitFor(() =>
      expect(screen.getByRole("tab", { name: "Chat" })).toHaveAttribute(
        "data-state",
        "active",
      ),
    );
    expect(
      screen.getByText(/Agent: T-1 Agent selectable card/),
    ).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Switch chat" }));
    await user.click(screen.getByRole("button", { name: /Open chat/ }));

    await waitFor(() =>
      expect(
        store.getState().tasksUI.openTasks.find((task) => task.id === TASK_ID)
          ?.activeChat,
      ).toEqual({ type: "planner", chatId: PLANNER_ID }),
    );
    expect(
      screen.getByRole("button", { name: "Switch chat" }),
    ).toHaveTextContent("Planner");
    expect(reads).toEqual({ ...initialReads, metadata: 2 });

    await user.click(screen.getByRole("tab", { name: "Memories" }));
    await screen.findByText(/memories shown/i);
    await user.click(screen.getByRole("tab", { name: "Documents" }));
    await screen.findByText(/No documents yet/);
    expect(screen.getByText(/Reference documents only/)).toBeVisible();

    let goalResponse: Record<string, unknown> | null = null;
    registerHandlers(
      projection("task.goal", () => HttpResponse.json(goalResponse)),
    );
    await user.click(screen.getByRole("button", { name: "Task goal" }));
    await screen.findByText(/No task goal installed/);
    goalResponse = {
      content: "Canonical task objective",
      version: 2,
      revision: 3,
      status: "active",
      owner: { kind: "task", id: TASK_ID },
      plan: {
        content: "Canonical goal-owned plan",
        version: 1,
        delta_count: 0,
        created_at_ms: 1,
        checkpoint: null,
      },
    };
    await user.click(screen.getByRole("button", { name: "Reload goal" }));
    await screen.findByText("Canonical task objective");
    await screen.findByText("Canonical goal-owned plan");
    expect(screen.getByText(/revision 3/)).toBeVisible();
    registerHandlers(
      projection("task.goal", () => new HttpResponse(null, { status: 409 })),
    );
    await user.click(screen.getByRole("button", { name: "Reload goal" }));
    await screen.findByRole("alert");
    expect(
      screen.queryByText("Canonical task objective"),
    ).not.toBeInTheDocument();
  });
});

describe("TaskWorkspace scoped projections", () => {
  it("updates the board from a live delta without requesting a new snapshot", async () => {
    const card = makeCard();
    const updatedCard = makeCard({ title: "Updated board card" });
    let snapshots = 0;
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      projection("task.board", () => {
        snapshots++;
        return HttpResponse.json(makeBoard(card));
      }),
    );

    render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await screen.findAllByText(card.title);
    const initialCount = snapshots;
    taskBus.push({
      topic: "task.board",
      resource_id: TASK_ID,
      payload: makeBoard(updatedCard),
      type: "delta",
    });

    await screen.findAllByText(updatedCard.title);
    expect(snapshots).toBe(initialCount);
  });

  it("selected_card_modal_shows_latest_data_after_board_refresh", async () => {
    const card = makeCard({ status_updates: [] });
    const updatedCard = makeCard({
      status_updates: [
        { timestamp: "2026-01-01T00:00:00Z", message: "Agent progress update" },
      ],
    });
    let returnUpdated = false;
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      projection("task.board", () =>
        HttpResponse.json(makeBoard(returnUpdated ? updatedCard : card)),
      ),
    );

    const { user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await user.click(await openCardDetail(card));
    expect(screen.queryByText(/Agent progress update/)).not.toBeInTheDocument();

    returnUpdated = true;
    taskBus.push({
      topic: "task.board",
      resource_id: TASK_ID,
      type: "delta",
      payload: makeBoard(updatedCard),
    });

    await screen.findByText(/Agent progress update/);
  });

  it("selected_card_modal_closes_with_notification_when_card_deleted", async () => {
    const card = makeCard({
      agent_worktree: undefined,
      agent_worktree_name: undefined,
      agent_branch: undefined,
    });
    registerHandlers(...taskWorkspaceHandlers(card, []));

    const { user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await user.click(await openCardDetail(card));
    expect(screen.getByRole("button", { name: "Close" })).toBeInTheDocument();

    registerHandlers(
      projection("task.board", () =>
        HttpResponse.json({ ...makeBoard(card), cards: [] }),
      ),
    );

    taskBus.push({
      topic: "task.board",
      resource_id: TASK_ID,
      type: "delta",
      payload: { ...makeBoard(card), cards: [] },
    });

    await waitFor(() =>
      expect(
        screen.queryByRole("button", { name: "Close" }),
      ).not.toBeInTheDocument(),
    );
    expect(
      screen.getByText("Card was deleted by another planner."),
    ).toBeInTheDocument();
  });

  it("task_updated_event_refreshes_task_meta", async () => {
    const card = makeCard();
    let returnActive = false;
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      projection("task-meta", () =>
        HttpResponse.json({
          meta: {
            ...makeTask(),
            status: returnActive ? "active" : "planning",
          },
        }),
      ),
    );

    const { store } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await screen.findAllByText(card.title);

    returnActive = true;
    const meta = { ...makeTask(), status: "active" };
    taskBus.push({
      topic: "task.detail",
      resource_id: TASK_ID,
      type: "delta",
      payload: { ...selectTaskDetail(store.getState(), TASK_ID), meta },
    });
    store.dispatch(
      taskSseEventReceived({
        type: "task_updated",
        task_id: TASK_ID,
        meta: { ...makeTask(), status: "active" },
      }),
    );

    await screen.findByText("Planning complete! You can now spawn agents.");
  });

  it("task_updated_event_replaces_stale_planner_session_state", async () => {
    const card = makeCard();
    registerHandlers(...taskWorkspaceHandlers(card, []));

    const { store } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await screen.findAllByText(card.title);
    const meta = { ...makeTask(), planner_session_state: "paused" };
    taskBus.push({
      topic: "task.detail",
      resource_id: TASK_ID,
      type: "delta",
      payload: { ...selectTaskDetail(store.getState(), TASK_ID), meta },
    });
    store.dispatch(
      taskSseEventReceived({
        type: "task_updated",
        task_id: TASK_ID,
        meta: { ...makeTask(), planner_session_state: "paused" },
      }),
    );

    await waitFor(() =>
      expect(store.getState().tasksUI.list?.[0].planner_session_state).toBe(
        "paused",
      ),
    );

    const updatedMeta = { ...makeTask(), updated_at: "2026-04-30T00:00:01Z" };
    taskBus.push({
      topic: "task.detail",
      resource_id: TASK_ID,
      type: "delta",
      payload: {
        ...selectTaskDetail(store.getState(), TASK_ID),
        meta: updatedMeta,
      },
    });
    store.dispatch(
      taskSseEventReceived({
        type: "task_updated",
        task_id: TASK_ID,
        meta: { ...makeTask(), updated_at: "2026-04-30T00:00:01Z" },
      }),
    );

    await waitFor(() =>
      expect(
        store.getState().tasksUI.list?.[0].planner_session_state,
      ).toBeUndefined(),
    );
    expect(
      selectTaskDetail(store.getState(), TASK_ID)?.meta.planner_session_state,
    ).toBeUndefined();
  });

  it("task_updated_event_refreshes_open_task_name_and_list_cache", async () => {
    const card = makeCard();
    registerHandlers(...taskWorkspaceHandlers(card, []));

    const { store } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await screen.findAllByText(card.title);

    const meta = {
      ...makeTask(),
      name: "Renamed task",
      updated_at: "2026-04-30T00:00:01Z",
    };
    taskBus.push({
      topic: "task.detail",
      resource_id: TASK_ID,
      type: "delta",
      payload: { ...selectTaskDetail(store.getState(), TASK_ID), meta },
    });
    store.dispatch(
      taskSseEventReceived({
        type: "task_updated",
        task_id: TASK_ID,
        meta: {
          ...makeTask(),
          name: "Renamed task",
          updated_at: "2026-04-30T00:00:01Z",
        },
      }),
    );

    await waitFor(() =>
      expect(store.getState().tasksUI.list?.[0].name).toBe("Renamed task"),
    );
    await waitFor(() =>
      expect(
        store.getState().tasksUI.openTasks.find((task) => task.id === TASK_ID)
          ?.name,
      ).toBe("Renamed task"),
    );
  });

  it("cleans up the open workspace and clears scoped projections after task deletion", async () => {
    const card = makeCard();
    let deleted = false;
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      projection("task-meta", () =>
        deleted
          ? HttpResponse.json({ error: "not found" }, { status: 404 })
          : HttpResponse.json({ meta: makeTask() }),
      ),
      projection("task.board", () =>
        deleted
          ? HttpResponse.json({ error: "not found" }, { status: 404 })
          : HttpResponse.json(makeBoard(card)),
      ),
      projection("planners", () =>
        deleted
          ? HttpResponse.json({ error: "not found" }, { status: 404 })
          : HttpResponse.json([]),
      ),
    );

    const { store } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await screen.findAllByText(card.title);
    store.dispatch(push({ name: "task workspace", taskId: TASK_ID }));
    store.dispatch(openTask({ id: TASK_ID, name: "Task with worktree" }));
    const taskThreadId = "agent-task-deleted";
    store.dispatch(
      createChatWithId({
        id: taskThreadId,
        title: "Deleted task agent",
        isTaskChat: true,
        mode: "TASK_AGENT",
        taskMeta: {
          task_id: TASK_ID,
          role: "agents",
          card_id: CARD_ID,
        },
      }),
    );
    store.dispatch(switchToThread({ id: taskThreadId, openTab: false }));

    const subresources = [
      { topic: "task.documents", payload: { task_id: TASK_ID, documents: [] } },
      { topic: "task.memories", payload: { revision: 1 } },
    ] as const;
    const subscriptions = subresources.map(({ topic }) => {
      const interest = { topic, resource_id: TASK_ID };
      return {
        interest,
        unsubscribe: store.dispatch(subscribeToBus(interest, () => undefined)),
      };
    });
    try {
      await waitFor(() => {
        expect(
          selectTaskDetail(store.getState(), TASK_ID)?.planner_trajectories,
        ).toEqual([]);
        for (const { topic, payload } of subresources)
          expect(
            selectBusProjection(store.getState(), {
              topic,
              resource_id: TASK_ID,
            }),
          ).toEqual(payload);
      });

      deleted = true;
      await publishTaskTopic("task.detail");
      for (const topic of [
        "task.board",
        ...subresources.map(({ topic }) => topic),
      ] as const)
        taskBus.push({
          topic,
          resource_id: TASK_ID,
          type: "unavailable",
          payload: { code: "not_found" },
        });
      store.dispatch(
        taskSseEventReceived({ type: "task_deleted", task_id: TASK_ID }),
      );

      await waitFor(() =>
        expect(
          store
            .getState()
            .tasksUI.openTasks.some((task) => task.id === TASK_ID),
        ).toBe(false),
      );
      expect(store.getState().pages.at(-1)).toEqual({ name: "history" });
      expect(store.getState().chat.threads[taskThreadId]).toBeUndefined();
      await screen.findByText(/Failed to load task workspace/);
      await waitFor(() => {
        expect(selectTaskDetail(store.getState(), TASK_ID)).toBeUndefined();
        expect(selectTaskBoard(store.getState(), TASK_ID)).toBeUndefined();
        for (const { interest } of subscriptions)
          expect(
            selectBusProjection(store.getState(), interest),
          ).toBeUndefined();
      });
    } finally {
      for (const { unsubscribe } of subscriptions) unsubscribe();
    }
  });

  it("updates open comments from task.board", async () => {
    const card = makeCard({ comments: [] });
    const updatedCard = makeCard({
      comments: [
        {
          id: "comment-2",
          author_role: "agents",
          author_id: "agent-2",
          timestamp: "2026-01-03T00:00:00Z",
          body: "External agent comment",
          reply_to: null,
        },
      ],
    });
    let returnUpdated = false;
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      projection("task.board", () =>
        HttpResponse.json(makeBoard(returnUpdated ? updatedCard : card)),
      ),
    );

    const { user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await user.click(await openCardDetail(card));
    expect(
      screen.queryByText("External agent comment"),
    ).not.toBeInTheDocument();

    returnUpdated = true;
    await publishTaskTopic("task.board");

    await screen.findByText("External agent comment");
  });

  it("updates open document metadata from task.documents", async () => {
    const card = makeCard();
    let returnUpdated = false;
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      projection("task.documents", () =>
        HttpResponse.json({
          task_id: TASK_ID,
          documents: returnUpdated
            ? [
                {
                  slug: "main-plan",
                  name: "Main Plan",
                  kind: "plan",
                  pinned: true,
                  version: 1,
                  updated_at: "2026-01-03T00:00:00Z",
                  created_at: "2026-01-03T00:00:00Z",
                  author_role: "planner",
                  relevant_cards: [],
                },
              ]
            : [],
        }),
      ),
    );

    const { user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await screen.findAllByText(card.title);
    await user.click(screen.getByRole("tab", { name: "Documents" }));
    await screen.findByText(/No documents yet/);

    returnUpdated = true;
    await publishTaskTopic("task.documents");

    await screen.findByText("Main Plan");
  });

  it("marks memories stale until explicitly refreshed", async () => {
    const card = makeCard();
    let returnUpdated = false;
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      http.get("*/v1/task/:id/memories", () =>
        HttpResponse.json({
          task_id: TASK_ID,
          since: "",
          new_count: returnUpdated ? 1 : 0,
          memories: returnUpdated
            ? [
                {
                  filename: "decision.md",
                  created_at: "2026-01-03T00:00:00Z",
                  created_at_known: true,
                  title: "External memory",
                  content: "Remember the refresh path.",
                  tags: ["refresh-tag"],
                  kind: "decision",
                  namespace: "task",
                  pinned: false,
                  status: "active",
                },
              ]
            : [],
          warnings: [],
        }),
      ),
      http.get("*/v1/task/:id/memories/facets", () =>
        HttpResponse.json({
          task_id: TASK_ID,
          namespaces: ["task"],
          tags: returnUpdated ? ["refresh-tag"] : [],
          kinds: ["decision"],
          total_count: returnUpdated ? 1 : 0,
          pinned_count: 0,
        }),
      ),
    );

    const { user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await screen.findAllByText(card.title);
    await user.click(screen.getByRole("tab", { name: "Memories" }));
    await screen.findByText(/No memories match/);

    returnUpdated = true;
    taskBus.push({
      topic: "task.memories",
      resource_id: TASK_ID,
      type: "delta",
      payload: { revision: 2 },
    });
    await screen.findByText(/Memories or filters may be out of date/);
    expect(screen.queryByText("External memory")).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Refresh memories" }));

    await screen.findByText("External memory");
    await screen.findByText(/Show all 1 tags/);
  });

  it("making the document visible does not request a board snapshot", async () => {
    const card = makeCard();
    let snapshots = 0;
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      projection("task.board", () => {
        snapshots++;
        return HttpResponse.json(makeBoard(card));
      }),
    );

    render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await screen.findAllByText(card.title);
    const initialCount = snapshots;

    document.dispatchEvent(new Event("visibilitychange"));

    await act(async () => Promise.resolve());
    expect(snapshots).toBe(initialCount);
  });
});

describe("TaskWorkspace revision-checked card management", () => {
  beforeEach(clearWorkspaceStorage);

  it("posts one flattened create patch and preserves every draft field through a 409 until explicit review", async () => {
    const dependency = makeCard({
      id: "T-base",
      title: "Foundation",
      column: "planned",
    });
    let revision = 7;
    const requests: unknown[] = [];
    registerHandlers(...taskWorkspaceHandlers(dependency, []));
    registerHandlers(
      projection("task.board", () =>
        HttpResponse.json({ ...makeBoard(dependency), rev: revision }),
      ),
      http.post(`*/v1/tasks/${TASK_ID}/board`, async ({ request }) => {
        requests.push(await request.json());
        revision = 8;
        if (requests.length === 1)
          return new HttpResponse("Board rev mismatch: expected 7, actual 8", {
            status: 409,
          });
        return HttpResponse.json({ ...makeBoard(dependency), rev: 9 });
      }),
    );
    const { user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });
    await user.click(
      await screen.findByRole("button", { name: "Create card" }),
    );
    const dialog = await screen.findByRole("dialog", { name: "Create card" });
    await user.type(within(dialog).getByLabelText("Card ID"), "T-new");
    await user.type(within(dialog).getByLabelText("Title"), "New card draft");
    const priorityTrigger = within(dialog).getByLabelText("Priority");
    act(() => priorityTrigger.focus());
    expect(priorityTrigger).toHaveFocus();
    await user.keyboard("p0");
    await waitFor(() => expect(priorityTrigger).toHaveTextContent("P0"));
    await user.type(
      within(dialog).getByLabelText("Instructions"),
      "Keep these instructions.",
    );
    await user.type(
      within(dialog).getByLabelText("Target files"),
      "src/first.ts\nsrc/second.ts",
    );
    await user.click(
      within(dialog).getByRole("checkbox", { name: "T-base: Foundation" }),
    );
    await user.click(
      within(dialog).getByRole("button", { name: "Create card" }),
    );
    const expectedPatch = {
      action: "create_card",
      rev: 7,
      id: "T-new",
      title: "New card draft",
      priority: "P0",
      instructions: "Keep these instructions.",
      target_files: ["src/first.ts", "src/second.ts"],
      depends_on: ["T-base"],
    };
    await within(dialog).findByText(/Create card failed: Board rev mismatch/);
    const review = await within(dialog).findByRole("button", {
      name: "Use revision 8 after review",
    });
    await waitFor(() => expect(review).toBeEnabled());
    expect(requests).toEqual([expectedPatch]);
    expect(within(dialog).getByLabelText("Card ID")).toHaveValue("T-new");
    expect(within(dialog).getByLabelText("Title")).toHaveValue(
      "New card draft",
    );
    expect(within(dialog).getByLabelText("Priority")).toHaveTextContent("P0");
    expect(within(dialog).getByLabelText("Instructions")).toHaveValue(
      "Keep these instructions.",
    );
    expect(within(dialog).getByLabelText("Target files")).toHaveValue(
      "src/first.ts\nsrc/second.ts",
    );
    expect(
      within(dialog).getByRole("checkbox", { name: "T-base: Foundation" }),
    ).toBeChecked();
    expect(
      within(dialog).getByRole("button", { name: "Create card" }),
    ).toBeDisabled();
    await user.click(review);
    expect(requests).toHaveLength(1);
    await user.click(
      within(dialog).getByRole("button", { name: "Create card" }),
    );
    await waitFor(() =>
      expect(requests).toEqual([expectedPatch, { ...expectedPatch, rev: 8 }]),
    );
  });

  it("keeps card identity immutable and posts an empty dependency replacement", async () => {
    const dependency = makeCard({
      id: "T-base",
      title: "Foundation",
      depends_on: [CARD_ID],
    });
    const card = makeCard({ depends_on: [dependency.id] });
    const requests: unknown[] = [];
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      projection("task.board", () =>
        HttpResponse.json({
          ...makeBoard(card),
          rev: 12,
          cards: [card, dependency],
        }),
      ),
      http.post(`*/v1/tasks/${TASK_ID}/board`, async ({ request }) => {
        requests.push(await request.json());
        return HttpResponse.json({ ...makeBoard(card), rev: 13 });
      }),
    );
    const { user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });
    await user.click(await openCardDetail(card));
    await user.click(screen.getByRole("button", { name: "Edit card" }));
    const dialog = await screen.findByRole("dialog", { name: "Edit card" });
    expect(within(dialog).getByLabelText("Card ID")).toHaveAttribute(
      "readonly",
    );
    await user.click(within(dialog).getByRole("button", { name: "Save card" }));
    expect(await within(dialog).findByRole("alert")).toHaveTextContent(
      "These dependencies would create a cycle.",
    );
    expect(requests).toEqual([]);
    await user.click(
      within(dialog).getByRole("button", { name: "Clear dependencies" }),
    );
    await user.click(within(dialog).getByRole("button", { name: "Save card" }));
    await waitFor(() =>
      expect(requests).toEqual([
        {
          action: "update_card",
          rev: 12,
          id: card.id,
          title: card.title,
          priority: card.priority,
          instructions: card.instructions,
          target_files: [],
          depends_on: [],
        },
      ]),
    );
  });

  it("sends an explicit metadata move and only a confirmed nonforce deletion, preserving server refusals", async () => {
    const card = makeCard();
    const requests: unknown[] = [];
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      http.post(`*/v1/tasks/${TASK_ID}/board`, async ({ request }) => {
        const body: unknown = await request.json();
        requests.push(body);
        return new HttpResponse(
          requests.length === 1
            ? "Card move is guarded"
            : "active agent card: T-1",
          { status: requests.length === 1 ? 400 : 409 },
        );
      }),
    );
    const { user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });
    await user.click(await openCardDetail(card));
    await user.click(screen.getByRole("button", { name: "Move card" }));
    let dialog = await screen.findByRole("dialog", { name: "Move card" });
    expect(dialog).toHaveTextContent("Done does not mean verified");
    // Keyboard typeahead on the closed Radix Select trigger (see create test).
    const columnTrigger = within(dialog).getByLabelText("Move to column");
    act(() => columnTrigger.focus());
    expect(columnTrigger).toHaveFocus();
    await user.keyboard("done");
    await waitFor(() => expect(columnTrigger).toHaveTextContent("Done"));
    await user.click(within(dialog).getByRole("button", { name: "Move card" }));
    expect(await within(dialog).findByRole("alert")).toHaveTextContent(
      "Card move is guarded",
    );
    expect(requests).toEqual([
      { action: "move_card", rev: 1, id: CARD_ID, column: "done" },
    ]);
    await user.click(within(dialog).getByRole("button", { name: "Cancel" }));
    await user.click(await openCardDetail(card));
    await user.click(screen.getByRole("button", { name: "Delete card" }));
    dialog = await screen.findByRole("dialog", { name: "Delete card" });
    expect(requests).toHaveLength(1);
    await user.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(requests).toHaveLength(1);
    await user.click(await openCardDetail(card));
    await user.click(screen.getByRole("button", { name: "Delete card" }));
    dialog = await screen.findByRole("dialog", { name: "Delete card" });
    await user.click(
      within(dialog).getByRole("button", { name: "Delete card" }),
    );
    await within(dialog).findByText(/Delete card failed: active agent card/);
    await waitFor(() =>
      expect(
        within(dialog).getByRole("button", {
          name: "Use revision 1 after review",
        }),
      ).toBeEnabled(),
    );
    expect(requests).toEqual([
      { action: "move_card", rev: 1, id: CARD_ID, column: "done" },
      { action: "delete_card", rev: 1, card_id: CARD_ID, force: false },
    ]);
    expect(
      within(dialog).getByRole("button", { name: "Delete card" }),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", {
        name: `Open card ${card.id}: ${card.title}`,
        hidden: true,
      }),
    ).toBeInTheDocument();
  });
});

describe("TaskWorkspace planner CRUD", () => {
  beforeEach(clearWorkspaceStorage);
  function makePlannerTrajectory(): TrajectoryInfo {
    return {
      id: PLANNER_ID,
      title: "Test Planner",
      created_at: "2026-01-01T00:00:00Z",
      updated_at: "2026-01-01T00:00:00Z",
    };
  }

  it("keeps the planner selected by the composer dialog while the list refetch lags", async () => {
    let releaseList: () => void = () => undefined;
    const heldList = new Promise<void>((resolve) => {
      releaseList = resolve;
    });
    let created = false;
    const newId = "dialog-planner";
    const card = makeCard();
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      projection("task.board", () =>
        HttpResponse.json({ ...makeBoard(card), owner_chat_id: PLANNER_ID }),
      ),
      projection("planners", async () => {
        if (created) await heldList;
        return HttpResponse.json([makePlannerTrajectory()]);
      }),
      http.post("*/v1/tasks/task-1/planner-chats", () => {
        created = true;
        return HttpResponse.json({
          chat_id: newId,
          mode: "task_planner",
          task_role: "planner",
          planner_chat_id: newId,
        });
      }),
    );
    const { store, user } = render(
      <>
        <TaskWorkspace taskId={TASK_ID} />
        <TaskPlannerDialog
          sourceChatId={PLANNER_ID}
          taskId={TASK_ID}
          open
          onOpenChange={() => undefined}
        />
      </>,
      { preloadedState: workspacePreloadedState(PLANNER_ID) },
    );
    try {
      await waitFor(() =>
        expect(store.getState().tasksUI.openTasks[0]?.activeChat?.chatId).toBe(
          PLANNER_ID,
        ),
      );
      await user.click(screen.getByRole("button", { name: "Create Planner" }));
      await waitFor(() =>
        expect(store.getState().chat.threads[newId]).toBeDefined(),
      );
      expect(store.getState().tasksUI.openTasks[0]?.activeChat?.chatId).toBe(
        newId,
      );
    } finally {
      act(() => releaseList());
    }
    await waitFor(() =>
      expect(selectTaskDetail(store.getState(), TASK_ID) !== undefined).toBe(
        true,
      ),
    );
    expect(store.getState().chat.current_thread_id).toBe(newId);
    expect(store.getState().tasksUI.openTasks[0]?.activeChat?.chatId).toBe(
      newId,
    );
  });

  it("delete_planner_cancel_sends_no_request", async () => {
    const deleteCalls: string[] = [];
    registerHandlers(...taskWorkspaceHandlers(makeCard(), []));
    registerHandlers(
      projection("planners", () =>
        HttpResponse.json([makePlannerTrajectory()]),
      ),
      http.delete(
        `*/v1/tasks/${TASK_ID}/planner-chats/${PLANNER_ID}`,
        ({ request }) => {
          deleteCalls.push(request.url);
          return HttpResponse.json({ deleted: true });
        },
      ),
    );
    const { store, user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });
    await user.click(await screen.findByRole("tab", { name: /^Board/ }));
    await user.click(
      await screen.findByRole("button", { name: "Delete chat" }),
    );
    const dialog = await screen.findByRole("dialog", {
      name: "Delete planner chat",
    });
    expect(deleteCalls).toEqual([]);
    await user.click(within(dialog).getByRole("button", { name: "Cancel" }));
    await waitFor(() =>
      expect(
        screen.queryByRole("dialog", { name: "Delete planner chat" }),
      ).not.toBeInTheDocument(),
    );
    expect(deleteCalls).toEqual([]);
    expect(store.getState().tasksUI.openTasks[0]?.activeChat).toEqual({
      type: "planner",
      chatId: PLANNER_ID,
    });
  });

  it("delete_planner_failure_keeps_planner_and_selection", async () => {
    let finishDelete: () => void = () => undefined;
    const pendingDelete = new Promise<void>((resolve) => {
      finishDelete = resolve;
    });
    const deleteCalls: string[] = [];
    registerHandlers(...taskWorkspaceHandlers(makeCard(), []));
    registerHandlers(
      projection("planners", () =>
        HttpResponse.json([makePlannerTrajectory()]),
      ),
      http.delete(
        `*/v1/tasks/${TASK_ID}/planner-chats/${PLANNER_ID}`,
        async ({ request }) => {
          deleteCalls.push(request.url);
          await pendingDelete;
          return HttpResponse.json(
            { error: "Internal error" },
            { status: 500 },
          );
        },
      ),
    );
    const { store, user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });
    await user.click(await screen.findByRole("tab", { name: /^Board/ }));
    await user.click(
      await screen.findByRole("button", { name: "Delete chat" }),
    );
    const dialog = await screen.findByRole("dialog", {
      name: "Delete planner chat",
    });
    const confirm = within(dialog).getByRole("button", {
      name: "Delete planner chat",
    });
    await user.click(confirm);
    await waitFor(() => expect(deleteCalls).toHaveLength(1));
    expect(confirm).toBeDisabled();
    expect(
      within(dialog).getByRole("button", { name: "Cancel" }),
    ).toBeDisabled();
    expect(store.getState().tasksUI.openTasks[0]).toMatchObject({
      plannerChats: [expect.objectContaining({ id: PLANNER_ID })],
      activeChat: { type: "planner", chatId: PLANNER_ID },
    });
    await user.click(confirm);
    expect(deleteCalls).toHaveLength(1);
    finishDelete();
    expect(await within(dialog).findByRole("alert")).toHaveTextContent(
      "Internal error",
    );
    expect(store.getState().tasksUI.openTasks[0]?.activeChat).toEqual({
      type: "planner",
      chatId: PLANNER_ID,
    });
    expect(store.getState().tasksUI.openTasks[0]?.plannerChats).toHaveLength(1);
  });

  it("delete_planner_409_is_nonforce_and_keeps_selection_with_safe_references", async () => {
    const deleteCalls: string[] = [];
    registerHandlers(...taskWorkspaceHandlers(makeCard(), []));
    registerHandlers(
      projection("planners", () =>
        HttpResponse.json([makePlannerTrajectory()]),
      ),
      http.delete(
        `*/v1/tasks/${TASK_ID}/planner-chats/${PLANNER_ID}`,
        ({ request }) => {
          deleteCalls.push(request.url);
          return HttpResponse.json(
            {
              error: "Referenced by agents",
              agent_refs: [{ chat_id: "agent-ref-1" }],
              hint: "Pass ?force=true to delete anyway.",
            },
            { status: 409 },
          );
        },
      ),
    );
    const { store, user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });
    await user.click(
      await screen.findByRole("button", { name: "Switch chat" }),
    );
    await user.click(
      await screen.findByRole("button", { name: "Delete chat" }),
    );
    const dialog = await screen.findByRole("dialog", {
      name: "Delete planner chat",
    });
    await user.click(
      within(dialog).getByRole("button", { name: "Delete planner chat" }),
    );
    expect(await within(dialog).findByRole("alert")).toHaveTextContent(
      "agent-ref-1",
    );
    expect(within(dialog).getByRole("alert")).toHaveTextContent(
      "Review the linked agent chats",
    );
    expect(dialog).not.toHaveTextContent("force=true");
    expect(deleteCalls).toHaveLength(1);
    expect(new URL(deleteCalls[0]).searchParams.has("force")).toBe(false);
    expect(store.getState().tasksUI.openTasks[0]).toMatchObject({
      plannerChats: [expect.objectContaining({ id: PLANNER_ID })],
      activeChat: { type: "planner", chatId: PLANNER_ID },
    });
  });

  it("successful_delete_removes_only_the_confirmed_planner_without_stale_resurrection", async () => {
    let deleted = false;
    registerHandlers(...taskWorkspaceHandlers(makeCard(), []));
    registerHandlers(
      projection("planners", () =>
        HttpResponse.json(deleted ? [] : [makePlannerTrajectory()]),
      ),
      http.delete(`*/v1/tasks/${TASK_ID}/planner-chats/${PLANNER_ID}`, () => {
        deleted = true;
        void publishTaskTopic("task.detail");
        return HttpResponse.json({ deleted: true });
      }),
    );
    const { store, user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });
    await user.click(await screen.findByRole("tab", { name: /^Board/ }));
    await user.click(
      await screen.findByRole("button", { name: "Delete chat" }),
    );
    const dialog = await screen.findByRole("dialog", {
      name: "Delete planner chat",
    });
    await user.click(
      within(dialog).getByRole("button", { name: "Delete planner chat" }),
    );
    await screen.findByText("Planner chat deleted.");
    await waitFor(() =>
      expect(store.getState().tasksUI.openTasks[0]).toMatchObject({
        plannerChats: [],
        activeChat: null,
      }),
    );
    expect(
      screen.queryByRole("dialog", { name: "Delete planner chat" }),
    ).not.toBeInTheDocument();
  });

  it("late_create_completion_does_not_select_a_chat_after_task_navigation", async () => {
    let finishCreate: () => void = () => undefined;
    const pendingCreate = new Promise<void>((resolve) => {
      finishCreate = resolve;
    });
    const completed = vi.fn();
    registerHandlers(...taskWorkspaceHandlers(makeCard(), []));
    registerHandlers(
      http.post(`*/v1/tasks/${TASK_ID}/planner-chats`, async () => {
        await pendingCreate;
        completed();
        return HttpResponse.json({ chat_id: "late-planner" });
      }),
      projection("task-meta", "task-2", () =>
        HttpResponse.json({ meta: { ...makeTask(), id: "task-2" } }),
      ),
      projection("task.board", "task-2", () =>
        HttpResponse.json({ ...makeBoard(makeCard()), cards: [] }),
      ),
      projection("planners", "task-2", () => HttpResponse.json([])),
    );
    const { store, user, rerender } = render(
      <TaskWorkspace taskId={TASK_ID} />,
      {
        preloadedState: workspacePreloadedState(),
      },
    );
    await user.click(
      await screen.findByRole("button", { name: "New task planner" }),
    );
    await screen.findByText("Creating planner chat...");
    const pendingRequests = store.dispatch(
      tasksApi.util.getRunningMutationsThunk(),
    );
    rerender(<TaskWorkspace taskId="task-2" />);
    await screen.findByText("No task agents yet");
    await act(async () => {
      finishCreate();
      await Promise.all(pendingRequests);
    });
    expect(completed).toHaveBeenCalledOnce();
    expect(
      store.getState().tasksUI.openTasks.find((task) => task.id === "task-2")
        ?.activeChat,
    ).toBeNull();
    expect(store.getState().chat.threads["late-planner"]).toBeUndefined();
  });

  it("cached_savedPlanners_does_not_resurrect_deleted_planner", async () => {
    registerHandlers(...taskWorkspaceHandlers(makeCard(), []));
    registerHandlers(projection("planners", () => HttpResponse.json([])));

    render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await screen.findAllByText(makeCard().title);

    await waitFor(() =>
      expect(screen.getByText("No chats yet")).toBeInTheDocument(),
    );
    expect(
      screen.queryByRole("button", {
        name: "Delete chat",
        hidden: true,
      }),
    ).not.toBeInTheDocument();
  });

  it("create_planner_pending_blocks_duplicates_and_failure_stays_visible", async () => {
    let finishCreate: () => void = () => undefined;
    const pendingCreate = new Promise<void>((resolve) => {
      finishCreate = resolve;
    });
    const createCalls = vi.fn();
    registerHandlers(...taskWorkspaceHandlers(makeCard(), []));
    registerHandlers(
      projection("planners", () => HttpResponse.json([])),
      http.post(`*/v1/tasks/${TASK_ID}/planner-chats`, async () => {
        createCalls();
        await pendingCreate;
        return HttpResponse.json({ error: "Server error" }, { status: 500 });
      }),
    );

    const { user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await screen.findAllByText(makeCard().title);

    await user.click(screen.getByRole("button", { name: "New task planner" }));

    await waitFor(() => expect(createCalls).toHaveBeenCalledOnce());
    const createButton = screen.getByRole("button", {
      name: "New task planner",
    });
    expect(createButton).toBeDisabled();
    expect(screen.getByRole("button", { name: "New chat" })).toBeDisabled();
    await user.click(createButton);
    expect(createCalls).toHaveBeenCalledOnce();
    finishCreate();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Create failed: Server error",
    );
  });
});

describe("TaskWorkspace planner restore race", () => {
  const owner = {
    id: PLANNER_ID,
    title: "Original planner",
    mode: "TASK_PLANNER",
    created_at: "2026-01-01T00:00:00Z",
    updated_at: "2026-01-01T00:00:00Z",
  };
  const linked = {
    ...owner,
    id: "linked-chat",
    title: "Newer linked chat",
    mode: "agent",
    updated_at: "2026-02-01T00:00:00Z",
  };
  const newerPlanner = {
    ...linked,
    id: "another-planner",
    title: "Newer planner",
    mode: "task_planner",
    task_role: "planner",
  };

  it("waits for the board before restoring the owner instead of the newest linked chat", async () => {
    clearWorkspaceStorage();
    const card = makeCard();
    let releaseBoard: () => void = () => undefined;
    const heldBoard = new Promise<void>((resolve) => {
      releaseBoard = resolve;
    });
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      projection("task.board", async () => {
        await heldBoard;
        return HttpResponse.json({
          ...makeBoard(card),
          owner_chat_id: owner.id,
        });
      }),
      projection("planners", () =>
        HttpResponse.json([linked, newerPlanner, owner]),
      ),
    );
    const { store, user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState("unrelated-chat"),
    });
    try {
      await waitFor(() =>
        expect(
          store.getState().tasksUI.openTasks[0]?.plannerChats,
        ).toHaveLength(3),
      );
      expect(store.getState().tasksUI.openTasks[0].activeChat).toBeNull();
      expect(store.getState().chat.current_thread_id).toBe("unrelated-chat");
    } finally {
      act(() => releaseBoard());
    }
    await waitFor(() =>
      expect(store.getState().chat.current_thread_id).toBe(owner.id),
    );
    await user.click(
      await screen.findByRole("button", { name: "Switch chat" }),
    );
    await user.click(
      screen.getByRole("button", { name: `Open chat ${linked.title}` }),
    );
    await waitFor(() =>
      expect(store.getState().chat.current_thread_id).toBe(linked.id),
    );
    expect(store.getState().tasksUI.openTasks[0].activeChat?.chatId).toBe(
      linked.id,
    );
  });

  it.each([
    { hint: linked.id, expected: linked.id },
    { hint: "stale-hint", expected: owner.id },
  ])(
    "validates the saved selection $hint against the current task list",
    async ({ hint, expected }) => {
      clearWorkspaceStorage();
      const card = makeCard();
      let releaseList: () => void = () => undefined;
      const heldList = new Promise<void>((resolve) => {
        releaseList = resolve;
      });
      registerHandlers(...taskWorkspaceHandlers(card, []));
      registerHandlers(
        projection("task.board", () =>
          HttpResponse.json({ ...makeBoard(card), owner_chat_id: owner.id }),
        ),
        projection("planners", async () => {
          await heldList;
          return HttpResponse.json([linked, owner]);
        }),
      );
      const { store } = render(<TaskWorkspace taskId={TASK_ID} />, {
        preloadedState: {
          ...workspacePreloadedState("unrelated-chat"),
          tasksUI: {
            openTasks: [
              {
                id: TASK_ID,
                name: "Task",
                plannerChats: [makePlanner()],
                activeChat: { type: "planner", chatId: hint },
              },
            ],
          },
        },
      });
      try {
        await waitFor(() =>
          expect(
            selectTaskBoard(store.getState(), TASK_ID)?.owner_chat_id,
          ).toBe(owner.id),
        );
        expect(store.getState().tasksUI.openTasks[0].activeChat?.chatId).toBe(
          hint,
        );
        expect(store.getState().chat.current_thread_id).toBe("unrelated-chat");
      } finally {
        act(() => releaseList());
      }
      await waitFor(() =>
        expect(store.getState().chat.current_thread_id).toBe(expected),
      );
    },
  );

  it.each([
    { boardOwner: "absent", expected: null },
    { boardOwner: linked.id, expected: null },
    { boardOwner: "legacy-ask", expected: "legacy-ask" },
    { boardOwner: undefined, expected: owner.id },
  ])(
    "does not substitute a linked chat when the recorded owner is $boardOwner",
    async ({ boardOwner, expected }) => {
      clearWorkspaceStorage();
      const card = makeCard();
      const createChat = vi.fn();
      registerHandlers(...taskWorkspaceHandlers(card, []));
      registerHandlers(
        projection("task.board", () =>
          HttpResponse.json({ ...makeBoard(card), owner_chat_id: boardOwner }),
        ),
        projection("planners", () =>
          HttpResponse.json([
            { ...linked, task_role: "linked", mode: "task_planner" },
            { ...owner, task_role: "planner", mode: "ask" },
            { ...linked, id: "legacy-ask", mode: "ask" },
          ]),
        ),
        http.post("*/v1/tasks/task-1/planner-chats", () => {
          createChat();
          return HttpResponse.json({ chat_id: "unexpected" });
        }),
      );
      const { store } = render(<TaskWorkspace taskId={TASK_ID} />, {
        preloadedState: workspacePreloadedState("unrelated-chat"),
      });
      await screen.findByRole("button", { name: "Switch chat" });
      await waitFor(() =>
        expect(
          store.getState().tasksUI.openTasks[0]?.plannerChats,
        ).toHaveLength(3),
      );
      expect(
        store.getState().tasksUI.openTasks[0].activeChat?.chatId ?? null,
      ).toBe(expected);
      expect(store.getState().chat.current_thread_id).toBe(
        expected ?? "unrelated-chat",
      );
      if (expected) {
        expect(
          store.getState().chat.threads[expected]?.thread.task_meta,
        ).toMatchObject({ role: "planner", planner_chat_id: expected });
        expect(
          screen.getByRole("button", { name: "Switch chat" }),
        ).toHaveTextContent("Planner");
      }
      expect(createChat).not.toHaveBeenCalled();
    },
  );

  it("prunes_stale_persisted_planner_without_switching_to_missing_runtime", async () => {
    const warnSpy = vi
      .spyOn(console, "warn")
      .mockImplementation(() => undefined);
    const card = makeCard();
    registerHandlers(...taskWorkspaceHandlers(card, []));

    try {
      const preloaded = workspacePreloadedState("unrelated-chat");
      const { store } = render(<TaskWorkspace taskId={TASK_ID} />, {
        preloadedState: {
          ...preloaded,
          tasksUI: {
            openTasks: [
              {
                id: TASK_ID,
                name: "Task with worktree",
                plannerChats: [
                  {
                    id: "planner-missing-runtime",
                    title: "Persisted planner",
                    createdAt: "2026-01-01T00:00:00Z",
                    updatedAt: "2026-01-02T00:00:00Z",
                  },
                ],
                activeChat: {
                  type: "planner",
                  chatId: "planner-missing-runtime",
                },
              },
            ],
          },
        },
      });

      await waitFor(() =>
        expect(
          store
            .getState()
            .tasksUI.openTasks.find((task) => task.id === TASK_ID),
        ).toMatchObject({ plannerChats: [], activeChat: null }),
      );
      expect(store.getState().chat.current_thread_id).toBe("unrelated-chat");
      expect(
        warnSpy.mock.calls.some(([message]) =>
          String(message).includes("[switchToThread] No runtime"),
        ),
      ).toBe(false);
    } finally {
      warnSpy.mockRestore();
    }
  });

  it("shows accepted setup without opening a nonexistent worker", async () => {
    const card = makeCard({
      title: "Pending setup",
      started_at: null,
    });
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      projection("task.board", () =>
        HttpResponse.json({ ...makeBoard(card), owner_chat_id: "linked-row" }),
      ),
      projection("planners", () =>
        HttpResponse.json([
          {
            id: "linked-row",
            task_role: "linked",
            mode: "agent",
            title: "Linked chat",
            created_at: card.created_at,
            updated_at: card.created_at,
          },
        ]),
      ),
    );
    const { user, store } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState("unrelated-chat"),
    });
    await user.click(await screen.findByRole("tab", { name: /^Board/ }));
    expect(await screen.findByText("Awaiting worker session")).toBeVisible();
    expect(
      screen.queryByRole("button", { name: "Agent" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /Open agent chat/ }),
    ).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Open owning planner" }),
    ).toBeDisabled();
    expect(
      screen.queryByRole("button", { name: "Inspect in owning planner" }),
    ).not.toBeInTheDocument();
    expect(store.getState().chat.threads["agent-T-1"]).toBeUndefined();
  });

  it("hydrates_persisted_active_agent_before_switching", async () => {
    const warnSpy = vi
      .spyOn(console, "warn")
      .mockImplementation(() => undefined);
    const card = makeCard({
      title: "Persisted active agent",
      column: "doing",
      agent_chat_id: "agent-T-1",
    });
    registerHandlers(...taskWorkspaceHandlers(card, []));

    try {
      const preloaded = workspacePreloadedState("unrelated-chat");
      const { store } = render(<TaskWorkspace taskId={TASK_ID} />, {
        preloadedState: {
          ...preloaded,
          tasksUI: {
            openTasks: [
              {
                id: TASK_ID,
                name: "Task with worktree",
                plannerChats: [],
                activeChat: {
                  type: "agent",
                  cardId: CARD_ID,
                  chatId: "agent-T-1",
                },
              },
            ],
          },
        },
      });

      await waitFor(() =>
        expect(store.getState().chat.threads["agent-T-1"]).toMatchObject({
          thread: {
            id: "agent-T-1",
            title: "Agent: T-1 Persisted active agent",
            is_task_chat: true,
            mode: "task_agent",
          },
        }),
      );
      await waitFor(() =>
        expect(store.getState().chat.current_thread_id).toBe("agent-T-1"),
      );
      expect(
        warnSpy.mock.calls.some(([message]) =>
          String(message).includes("[switchToThread] No runtime"),
        ),
      ).toBe(false);
    } finally {
      warnSpy.mockRestore();
    }
  });

  it("re_pins_active_chat_when_global_thread_switches_away", async () => {
    const card = makeCard({
      title: "Persisted active agent",
      column: "doing",
      agent_chat_id: "agent-T-1",
    });
    registerHandlers(...taskWorkspaceHandlers(card, []));

    const preloaded = workspacePreloadedState("unrelated-chat");
    const { store } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: {
        ...preloaded,
        tasksUI: {
          openTasks: [
            {
              id: TASK_ID,
              name: "Task with worktree",
              plannerChats: [],
              activeChat: {
                type: "agent",
                cardId: CARD_ID,
                chatId: "agent-T-1",
              },
            },
          ],
        },
      },
    });

    await waitFor(() =>
      expect(store.getState().chat.current_thread_id).toBe("agent-T-1"),
    );

    store.dispatch(switchToThread({ id: "unrelated-chat" }));

    await waitFor(() =>
      expect(store.getState().chat.current_thread_id).toBe("agent-T-1"),
    );
    expect(
      store.getState().tasksUI.openTasks.find((task) => task.id === TASK_ID)
        ?.activeChat,
    ).toEqual({ type: "agent", cardId: CARD_ID, chatId: "agent-T-1" });
  });

  it("waits_for_current_task_ui_before_restoring_saved_planner_selection", async () => {
    const card = makeCard();
    const taskPromise = delay(50).then(() =>
      HttpResponse.json({ meta: makeTask() }),
    );
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      projection("task-meta", () => taskPromise),
      projection("planners", () =>
        HttpResponse.json([
          {
            id: "planner-fast",
            title: "Fast saved planner",
            created_at: "2026-01-01T00:00:00Z",
            updated_at: "2026-01-03T00:00:00Z",
            session_state: "waiting_user_input",
            waiting_for_card_ids: [CARD_ID],
          },
        ]),
      ),
    );

    const { store, user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: {
        ...workspacePreloadedState("unrelated-chat"),
        tasksUI: { openTasks: [] },
      },
    });

    expect(
      store.getState().tasksUI.openTasks.find((task) => task.id === TASK_ID),
    ).toBeUndefined();
    expect(store.getState().chat.current_thread_id).toBe("unrelated-chat");

    await user.click(await screen.findByRole("tab", { name: /^Board/ }));
    await screen.findByText("Fast saved planner");

    await waitFor(() =>
      expect(
        store.getState().tasksUI.openTasks.find((task) => task.id === TASK_ID),
      ).toMatchObject({
        id: TASK_ID,
        plannerChats: [
          expect.objectContaining({
            id: "planner-fast",
            sessionState: "waiting_user_input",
            waitingForCardIds: [CARD_ID],
          }),
        ],
        activeChat: { type: "planner", chatId: "planner-fast" },
      }),
    );
    await waitFor(() =>
      expect(store.getState().chat.current_thread_id).toBe("planner-fast"),
    );
  });
});

describe("TaskWorkspace CardDetail dialog", () => {
  it("opens the exact linked card despite a persisted non-board tab", async () => {
    clearWorkspaceStorage();
    setProjectStorageNamespace("ui-n-card-link");
    saveTaskWorkspaceTab(TASK_ID, "documents");
    const card = makeCard();
    registerHandlers(...taskWorkspaceHandlers(card, []));
    render(<TaskWorkspace taskId={TASK_ID} cardId={CARD_ID} />, {
      preloadedState: workspacePreloadedState(),
    });
    expect(
      await screen.findByRole("dialog", { name: card.title }),
    ).toBeVisible();
    expect(
      screen.getByRole("tab", { name: /^Board/, hidden: true }),
    ).toHaveAttribute("data-state", "active");
  });

  it("keeps the card dialog and selection on unsupported and denied internal targets", async () => {
    clearWorkspaceStorage();
    const card = makeCard({
      instructions:
        "[unsupported](refact://card/T-9) [denied](refact://chat/denied-chat) [card](refact://task/task-1/card/T-1)",
    });
    registerHandlers(...taskWorkspaceHandlers(card, []));
    registerHandlers(
      http.get("*/v1/trajectories/denied-chat", () =>
        HttpResponse.json({ detail: "Access denied" }, { status: 403 }),
      ),
    );
    const { store, user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });
    await user.click(await openCardDetail(card));
    const dialog = await screen.findByRole("dialog", { name: card.title });
    const before = store.getState().chat.current_thread_id;
    await user.click(within(dialog).getByRole("link", { name: "unsupported" }));
    expect(dialog).toBeVisible();
    expect(within(dialog).getAllByRole("alert").length).toBeGreaterThan(0);
    await user.click(within(dialog).getByRole("link", { name: "denied" }));
    expect(
      await within(dialog).findByText(/Could not open link: Access denied/),
    ).toBeVisible();
    expect(dialog).toBeVisible();
    expect(store.getState().chat.current_thread_id).toBe(before);
    expect(store.getState().chat.threads["denied-chat"]).toBeUndefined();
    await user.click(within(dialog).getByRole("link", { name: "card" }));
    await waitFor(() =>
      expect(
        within(dialog).queryByText(/Could not open link:/),
      ).not.toBeInTheDocument(),
    );
    expect(dialog).toBeVisible();
    expect(store.getState().chat.current_thread_id).toBe(before);
  });

  it("escape_closes_card_detail_dialog", async () => {
    const card = makeCard();
    registerHandlers(...taskWorkspaceHandlers(card, []));

    const { user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await user.click(await openCardDetail(card));

    expect(
      await screen.findByRole("dialog", { name: /Implement worktree/ }),
    ).toBeInTheDocument();

    await user.keyboard("{Escape}");

    await waitFor(() => {
      expect(
        screen.queryByRole("dialog", { name: /Implement worktree/ }),
      ).not.toBeInTheDocument();
    });
  });

  it("tab_cycles_focus_within_card_detail_dialog", async () => {
    const record = makeRecord();
    const card = makeCard({ agent_worktree_name: record.meta.id });
    registerHandlers(...taskWorkspaceHandlers(card, [record]));

    const { user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: workspacePreloadedState(),
    });

    await user.click(await openCardDetail(card));

    const dialog = await screen.findByRole("dialog", {
      name: /Implement worktree/,
    });
    expect(dialog).toBeInTheDocument();

    await user.tab();
    expect(dialog.contains(document.activeElement)).toBe(true);

    await user.tab();
    expect(dialog.contains(document.activeElement)).toBe(true);
  });
});

describe("TaskWorkspace new-chat mode picker", () => {
  const stopTaskBuses: import("../../app/store").AppStore[] = [];
  afterEach(() => {
    for (const store of stopTaskBuses.splice(0)) store.dispatch(stopEventBus());
  });
  const RICH_MODES = {
    modes: [
      {
        id: "agent",
        title: "Agent",
        description: "Autonomous task execution with the full toolset enabled",
        tools_count: 57,
        thread_defaults: {
          include_project_info: true,
          auto_approve_editing_tools: false,
          auto_approve_dangerous_commands: false,
        },
        ui: { order: 1, tags: ["coding", "autonomous"] },
      },
      {
        id: "explore",
        title: "Explore",
        description: "Read-only context gathering with quick tools",
        tools_count: 20,
        thread_defaults: {
          include_project_info: true,
          auto_approve_editing_tools: false,
          auto_approve_dangerous_commands: false,
        },
        ui: { order: 2, tags: ["read-only"] },
      },
      {
        id: "task_planner",
        title: "Task Planner",
        description: "Plan and manage a task",
        tools_count: 0,
        thread_defaults: {
          include_project_info: false,
          auto_approve_editing_tools: false,
          auto_approve_dangerous_commands: false,
        },
        ui: { order: 999, tags: ["tasks"] },
      },
    ],
    errors: [],
  };

  function configWithModes(base: ReturnType<typeof workspacePreloadedState>) {
    return { ...base.config, dev: true };
  }

  it("renders rich mode rows and excludes planner/agent modes", async () => {
    registerHandlers(...taskWorkspaceHandlers(makeCard(), []));
    catalogSnapshots({
      "catalog.modes": { schema_version: 1, sections: { modes: RICH_MODES } },
    });

    const preloaded = workspacePreloadedState();
    const { store, user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: { ...preloaded, config: configWithModes(preloaded) },
    });

    stopTaskBuses.push(store);
    act(() => {
      store.dispatch(startEventBus());
    });
    await user.click(await screen.findByRole("button", { name: "New chat" }));

    // Rich row content reused from the chat composer's ModeSelect:
    // title + description + tags + tool count (not a bare title + tools list).
    expect(
      await screen.findByText(
        "Autonomous task execution with the full toolset enabled",
      ),
    ).toBeInTheDocument();
    expect(
      screen.getByText("Read-only context gathering with quick tools"),
    ).toBeInTheDocument();
    expect(screen.getByText(/coding/)).toBeInTheDocument();
    expect(screen.getByText(/read-only/)).toBeInTheDocument();
    expect(screen.getByText(/57 tools/)).toBeInTheDocument();

    // task_planner / task_agent must not appear in the new-chat menu.
    expect(screen.queryByText("Task Planner")).toBeNull();
  });

  it("stays on the just-created chat and does not bounce to an older planner", async () => {
    registerHandlers(...taskWorkspaceHandlers(makeCard(), []));
    registerHandlers(
      // The saved-planner list lags behind and never returns the new chat,
      // emulating the window before the trajectory index catches up.
      projection("task.board", () =>
        HttpResponse.json({
          ...makeBoard(makeCard()),
          owner_chat_id: "planner-existing",
        }),
      ),
      projection("planners", () =>
        HttpResponse.json([
          {
            id: "planner-existing",
            title: "Existing planner",
            created_at: "2026-01-01T00:00:00Z",
            updated_at: "2026-01-05T00:00:00Z",
          },
        ]),
      ),
      http.post(`*/v1/tasks/${TASK_ID}/planner-chats`, async ({ request }) => {
        const body = (await request.json()) as { mode?: string };
        return HttpResponse.json({
          chat_id: "planner-new",
          mode: body.mode ?? "agent",
          task_role: "linked",
          planner_chat_id: "planner-existing",
        });
      }),
    );

    catalogSnapshots({
      "catalog.modes": { schema_version: 1, sections: { modes: RICH_MODES } },
    });
    const preloaded = workspacePreloadedState("planner-existing");
    const { store, user } = render(<TaskWorkspace taskId={TASK_ID} />, {
      preloadedState: {
        ...preloaded,
        config: configWithModes(preloaded),
        tasksUI: {
          openTasks: [
            {
              id: TASK_ID,
              name: "Task",
              plannerChats: [
                {
                  id: "planner-existing",
                  title: "Existing planner",
                  createdAt: "2026-01-01T00:00:00Z",
                  updatedAt: "2026-01-05T00:00:00Z",
                },
              ],
              activeChat: { type: "planner", chatId: "planner-existing" },
            },
          ],
        },
      },
    });

    await waitFor(() =>
      expect(store.getState().chat.current_thread_id).toBe("planner-existing"),
    );

    stopTaskBuses.push(store);
    act(() => {
      store.dispatch(startEventBus());
    });
    await user.click(await screen.findByRole("button", { name: "New chat" }));
    const agentRow = await screen.findByText(
      "Autonomous task execution with the full toolset enabled",
    );
    const agentButton = agentRow.closest("button");
    if (!agentButton) throw new Error("Agent mode row button not found");
    await user.click(agentButton);

    await waitFor(() =>
      expect(store.getState().chat.threads["planner-new"]?.thread.mode).toBe(
        "agent",
      ),
    );

    await waitFor(() =>
      expect(
        store.getState().tasksUI.openTasks.find((t) => t.id === TASK_ID)
          ?.activeChat,
      ).toEqual({ type: "planner", chatId: "planner-new" }),
    );
    await waitFor(() =>
      expect(store.getState().chat.current_thread_id).toBe("planner-new"),
    );

    // The new chat must remain in the list (not removed by reconciliation).
    expect(
      store.getState().chat.threads["planner-new"]?.thread.task_meta,
    ).toMatchObject({
      task_id: TASK_ID,
      role: "linked",
      planner_chat_id: "planner-existing",
    });
    expect(selectTaskBoard(store.getState(), TASK_ID)?.owner_chat_id).toBe(
      "planner-existing",
    );
    expect(
      store
        .getState()
        .tasksUI.openTasks.find((t) => t.id === TASK_ID)
        ?.plannerChats.some((p) => p.id === "planner-new"),
    ).toBe(true);
  });
});

describe("TaskWorkspace embedded focus ownership", () => {
  it.each([
    { focused: false, active: true },
    { focused: true, active: false },
  ])(
    "does not steal a Chat pane thread when focused=$focused active=$active",
    async ({ focused, active }) => {
      clearWorkspaceStorage();
      saveTaskWorkspaceTab(TASK_ID, "board");
      registerHandlers(...taskWorkspaceHandlers(makeCard(), []));
      const { store, rerender } = render(
        <PaneSurfaceActivityProvider active={active}>
          <TaskWorkspace taskId={TASK_ID} embedded focused={focused} />
        </PaneSurfaceActivityProvider>,
        {
          preloadedState: {
            ...workspacePreloadedState("unrelated-chat"),
            tasksUI: {
              openTasks: [
                {
                  id: TASK_ID,
                  name: "Task",
                  plannerChats: [],
                  activeChat: {
                    type: "agent",
                    cardId: CARD_ID,
                    chatId: "agent-T-1",
                  },
                },
              ],
            },
          },
        },
      );
      await screen.findByRole("tab", { name: /^Board/ });
      await waitFor(() =>
        expect(store.getState().chat.threads["agent-T-1"]).toBeDefined(),
      );
      expect(store.getState().chat.current_thread_id).toBe("unrelated-chat");
      rerender(
        <PaneSurfaceActivityProvider active>
          <TaskWorkspace taskId={TASK_ID} embedded focused />
        </PaneSurfaceActivityProvider>,
      );
      await waitFor(() =>
        expect(store.getState().chat.current_thread_id).toBe("agent-T-1"),
      );
    },
  );
});
