import { isRecord } from "../../utils/isRecord";
import type { TrajectoryMeta, TrajectoryEvent } from "./trajectories";
import { normalizeTaskBoard, type TaskMeta, type TaskBoard } from "./tasks";

export const workspaceInterest = { topic: "workspace.roots" };
export const historyInterest = { topic: "history.list" };
export const tasksInterest = { topic: "tasks.list" };
export const notificationsInterest = { topic: "notifications" };

export const historyPageInterest = (cursor: string) => ({
  ...historyInterest,
  variant: cursor,
});

export type WorkspaceRootsPayload = {
  workspace_roots: string[];
  project_root: string | null;
};

export type HistoryListPayload = {
  trajectories: TrajectoryMeta[];
  pagination: {
    next_cursor: string | null;
    has_more: boolean;
    total_count: number;
  };
};

export type TaskEvent =
  | { type: "snapshot"; tasks: TaskMeta[] }
  | { type: "task_created"; task_id: string; meta: TaskMeta }
  | { type: "task_updated"; task_id: string; meta: TaskMeta }
  | { type: "task_deleted"; task_id: string }
  | { type: "board_changed"; task_id: string; rev: number; board: TaskBoard }
  | { type: "task_comments_changed"; task_id: string; card_id: string }
  | { type: "task_document_changed"; task_id: string; slug?: string }
  | { type: "task_memories_changed"; task_id: string };

export type NotificationEvent =
  | {
      type: "task_done";
      chat_id: string;
      tool_call_id: string;
      summary: string;
      knowledge_path?: string;
    }
  | {
      type: "ask_questions";
      chat_id: string;
      tool_call_id: string;
      asked_at_ms?: number;
      questions: {
        id: string;
        type: string;
        text: string;
        options?: string[];
      }[];
    };

export function parseWorkspaceRoots(
  payload: unknown,
): WorkspaceRootsPayload | undefined {
  if (
    isRecord(payload) &&
    Array.isArray(payload.workspace_roots) &&
    payload.workspace_roots.every((root) => typeof root === "string") &&
    (typeof payload.project_root === "string" || payload.project_root === null)
  )
    return payload as WorkspaceRootsPayload;
}

export function parseHistoryList(
  payload: unknown,
): HistoryListPayload | undefined {
  if (
    !isRecord(payload) ||
    !Array.isArray(payload.trajectories) ||
    !isRecord(payload.pagination)
  )
    return;
  const { pagination } = payload;
  if (
    (typeof pagination.next_cursor === "string" ||
      pagination.next_cursor === null) &&
    typeof pagination.has_more === "boolean" &&
    typeof pagination.total_count === "number" &&
    payload.trajectories.every(
      (row) =>
        isRecord(row) &&
        typeof row.id === "string" &&
        typeof row.updated_at === "string",
    )
  )
    return payload as HistoryListPayload;
}

export function parseTrajectoryEvent(
  value: unknown,
): TrajectoryEvent | undefined {
  if (
    isRecord(value) &&
    typeof value.id === "string" &&
    (value.type === "created" ||
      value.type === "updated" ||
      value.type === "deleted")
  )
    return value as TrajectoryEvent;
}

function isTaskMeta(value: unknown): value is TaskMeta {
  return (
    isRecord(value) &&
    typeof value.id === "string" &&
    typeof value.name === "string" &&
    typeof value.updated_at === "string"
  );
}

export function parseTaskEvent(value: unknown): TaskEvent | undefined {
  if (!isRecord(value)) return;
  if (value.type === "snapshot") {
    if (Array.isArray(value.tasks) && value.tasks.every(isTaskMeta))
      return { type: "snapshot", tasks: value.tasks };
    return;
  }
  const { task_id } = value;
  if (typeof task_id !== "string") return;
  switch (value.type) {
    case "task_created":
    case "task_updated":
      if (isTaskMeta(value.meta) && value.meta.id === task_id)
        return { type: value.type, task_id, meta: value.meta };
      return;
    case "task_deleted":
    case "task_memories_changed":
      return { type: value.type, task_id };
    case "board_changed": {
      const board = normalizeTaskBoard(value.board);
      if (board && typeof value.rev === "number")
        return { type: value.type, task_id, rev: value.rev, board };
      return;
    }
    case "task_comments_changed":
      if (typeof value.card_id === "string")
        return { type: value.type, task_id, card_id: value.card_id };
      return;
    case "task_document_changed":
      if (value.slug === undefined || typeof value.slug === "string")
        return { type: value.type, task_id, slug: value.slug };
  }
}

export function parseNotificationEvent(
  value: unknown,
): NotificationEvent | undefined {
  if (
    !isRecord(value) ||
    typeof value.chat_id !== "string" ||
    typeof value.tool_call_id !== "string"
  )
    return;
  if (
    value.type === "task_done" &&
    typeof value.summary === "string" &&
    (value.knowledge_path === undefined ||
      typeof value.knowledge_path === "string")
  )
    return value as NotificationEvent;
  if (
    value.type === "ask_questions" &&
    Array.isArray(value.questions) &&
    value.questions.every(
      (question) =>
        isRecord(question) &&
        typeof question.id === "string" &&
        typeof question.type === "string" &&
        typeof question.text === "string" &&
        (question.options === undefined ||
          (Array.isArray(question.options) &&
            question.options.every((option) => typeof option === "string"))),
    ) &&
    (value.asked_at_ms === undefined || typeof value.asked_at_ms === "number")
  )
    return value as NotificationEvent;
}
