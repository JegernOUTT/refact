import { expect, it } from "vitest";
import { decodeChatThreadEvent } from "./chatSubscription";
import { pythonApproval, pythonCall } from "../../__tests__/pythonFixtures";
import { chatSnapshot } from "../../__tests__/chatBusFixture";

it("filters malformed Python snapshot entries without losing the snapshot or valid siblings", () => {
  const run = {
    tool_call_id: "t",
    run_id: "r",
    status: "running",
    started_at_ms: 1,
    calls: [pythonCall],
    stdout_tail: "",
  };
  const snapshot = chatSnapshot("chat");
  const event = decodeChatThreadEvent(
    {
      ...snapshot,
      runtime: {
        ...snapshot.runtime,
        python_runs: [run, {}],
        python_approvals: [null, pythonApproval],
      },
    },
    "chat",
    "snapshot",
  );
  expect(event?.envelope).toMatchObject({
    runtime: { python_runs: [run], python_approvals: [pythonApproval] },
  });
});

it("maps future call status and approval enums to neutral unknown on live events", () => {
  const event = decodeChatThreadEvent(
    {
      type: "python_run_update",
      chat_id: "chat",
      seq: "1",
      tool_call_id: "t",
      run_id: "r",
      update: {
        kind: "call_finished",
        record: { ...pythonCall, status: "future", approval: "future" },
      },
    },
    "chat",
    "delta",
  );
  expect(event?.envelope).toMatchObject({
    update: { record: { status: "unknown", approval: "unknown" } },
  });
});

it("keeps engine approval requests on the wire and never downgrades an unreadable one", () => {
  const engine = {
    function: "settings.set",
    class: "future-class",
    title: "change engine settings",
    items: [{ label: "a", old: 1, new: 2 }],
  };
  const events = [
    { ...pythonApproval, request_id: "ok", engine },
    { ...pythonApproval, request_id: "bad", engine: { title: 1 } },
  ].map(
    (request, i) =>
      decodeChatThreadEvent(
        {
          type: "python_approval_requested",
          chat_id: "chat",
          seq: String(i + 1),
          request,
        },
        "chat",
        "delta",
      )?.envelope,
  );
  expect(events[0]).toMatchObject({
    request: { request_id: "ok", engine: { class: "risky" } },
  });
  expect(events[1]).toMatchObject({
    request: {
      request_id: "bad",
      engine: { class: "risky", title: "change the engine", items: [] },
    },
  });
});
