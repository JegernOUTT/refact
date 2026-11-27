import { act as rtlAct, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import type { ProjectionFrame } from "../../services/refact/eventBus/protocol";
import { useBusTopic } from "../../services/refact/eventBus/store";
import { ChatPersistenceWarning } from "./ChatPersistenceWarning";

vi.mock("../../services/refact/eventBus/store", () => ({
  useBusTopic: vi.fn(),
}));

vi.hoisted(() => vi.resetModules());

const act = rtlAct as unknown as (callback: () => void) => void;

function publish(type: "snapshot" | "delta", payload: unknown) {
  const [, receive] = vi.mocked(useBusTopic).mock.lastCall ?? [];
  const frame: ProjectionFrame = {
    v: 1,
    topic: "chat.persistence",
    scope: { kind: "project", project_id: "project", chat_id: "chat" },
    epoch: "event-epoch",
    seq: "1",
    subscription_revision: 1,
    type,
    payload,
  };
  act(() => receive?.(frame));
}

beforeEach(() => vi.useFakeTimers());
afterEach(() => vi.useRealTimers());

test("warns after the original unsaved deadline, not thirty seconds after the last change", () => {
  render(<ChatPersistenceWarning chatId="chat" />);
  const pending = {
    status: "pending",
    incarnation: "owner",
    live_version: 2,
    saved_version: 1,
    pending_since: Date.now(),
  };
  publish("snapshot", pending);
  act(() => vi.advanceTimersByTime(29_999));
  publish("delta", { ...pending, live_version: 3 });
  expect(screen.queryByRole("status")).not.toBeInTheDocument();
  act(() => vi.advanceTimersByTime(1));
  expect(screen.getByRole("status")).toHaveTextContent("unsaved changes");
  publish("delta", {
    ...pending,
    status: "saved",
    pending_since: null,
    live_version: 3,
    saved_version: 3,
  });
  expect(screen.queryByRole("status")).not.toBeInTheDocument();
});

test("warns immediately on failure and ignores late deltas from a displaced source", () => {
  render(<ChatPersistenceWarning chatId="chat" />);
  const failed = {
    status: "failed",
    reason: "source_conflict",
    incarnation: "old_owner",
    live_version: 7,
    saved_version: 6,
    pending_since: Date.now(),
  };
  publish("snapshot", failed);
  expect(screen.getByRole("status")).toHaveTextContent("changed on disk");
  publish("snapshot", {
    status: "saved",
    incarnation: "new_owner",
    live_version: 1,
    saved_version: 1,
    pending_since: null,
  });
  publish("delta", failed);
  expect(screen.queryByRole("status")).not.toBeInTheDocument();
});
