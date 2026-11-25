import { describe, expect, it } from "vitest";
import fixture from "../services/refact/eventBus/event-bus-v1.fixture.json";
import {
  parseHistoryList,
  parseNotificationEvent,
  parseTaskEvent,
  parseTrajectoryEvent,
  parseWorkspaceRoots,
} from "../services/refact/sidebarSubscription";

function payload(topic: string, type: string) {
  return fixture.records.find(
    (record) => record.topic === topic && record.type === type,
  )?.payload;
}

describe("Core event bus payload adapters", () => {
  it("accepts the frozen history head, opaque cursor and deletion delta", () => {
    expect(
      parseHistoryList(payload("history.list", "snapshot"))?.pagination,
    ).toEqual({
      next_cursor: "opaque-fixture",
      has_more: true,
      total_count: 52,
    });
    expect(parseTrajectoryEvent(payload("history.list", "delta"))).toEqual({
      type: "deleted",
      id: "chat-fixture",
    });
    expect(
      parseHistoryList({ trajectories: [], pagination: { has_more: true } }),
    ).toBeUndefined();
  });
  it("decodes task envelopes without carrying the producer sequence into the Redux adapter", () => {
    expect(parseTaskEvent(payload("tasks.list", "snapshot"))).toEqual({
      type: "snapshot",
      tasks: [],
    });
    expect(parseTaskEvent(payload("tasks.list", "delta"))).toEqual({
      type: "task_deleted",
      task_id: "task-fixture",
    });
    expect(
      parseTaskEvent({
        type: "board_changed",
        task_id: "task",
        board: {},
        rev: 2,
      }),
    ).toBeUndefined();
  });
  it("recognizes native decision metadata and rejects malformed options", () => {
    expect(
      parseNotificationEvent(payload("notifications", "delta")),
    ).toMatchObject({
      type: "ask_questions",
      asked_at_ms: 1,
      tool_call_id: "call-question",
    });
    expect(
      parseNotificationEvent({
        type: "ask_questions",
        chat_id: "chat",
        tool_call_id: "call",
        questions: [{}],
      }),
    ).toBeUndefined();
  });
  it("accepts an explicitly empty workspace but not malformed roots", () => {
    expect(
      parseWorkspaceRoots({ workspace_roots: [], project_root: null }),
    ).toEqual({ workspace_roots: [], project_root: null });
    expect(
      parseWorkspaceRoots({ workspace_roots: [7], project_root: null }),
    ).toBeUndefined();
  });
});
