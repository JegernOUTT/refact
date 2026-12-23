import { describe, it, expect } from "vitest";
import { flattenedPythonDeliveryEvent } from "../../__tests__/pythonWireFixtures";
import { pythonApproval, pythonCall } from "../../__tests__/pythonFixtures";
import type {
  ChatMessages,
  ToolCall,
  UserMessage,
} from "../../services/refact/types";
import { indexResults } from "./ArchivedResults";
import { buildDisplayItems } from "./ChatContentDisplayItems";
import { groupToolRuns } from "./toolRunGroups";
import {
  trajectoryIndex,
  destinations,
  locate,
  locateUpTo,
  formatIteration,
  iterationBounds,
} from "./trajectoryIndex";

const first: UserMessage = {
  role: "user",
  message_id: "first",
  content: "Add a paperclip",
  author: { name: "Sam", id: "u1", at_ms: 1000 },
};
const second: UserMessage = {
  role: "user",
  message_id: "second",
  content: "Test it",
  author: { name: "Sam", id: "u2", at_ms: 9000 },
};
const call: ToolCall = {
  id: "inspect",
  index: 0,
  function: {
    name: "python",
    arguments: JSON.stringify({
      description: "Trace the upload",
      code: "print(123)",
    }),
  },
  started_at_ms: 2000,
  completed_at_ms: 7500,
};
const script: ChatMessages = [
  {
    role: "assistant",
    message_id: "script",
    content: "I’ll check",
    reasoning_content: "Review file consent",
    tool_calls: [call],
  },
  {
    role: "tool",
    tool_call_id: "inspect",
    content: "read files",
    extra: {
      python: {
        ...flattenedPythonDeliveryEvent.python,
        calls_total: 2,
        calls: [
          {
            ...pythonCall,
            status: "ok",
            tool: "cat",
            args_preview: '{"path":"before.rs"}',
          },
          {
            ...pythonCall,
            seq: 2,
            status: "ok",
            tool: "cat",
            args_preview: '{"path":"openai_chat.rs"}',
          },
        ],
      },
    },
  },
  {
    role: "event",
    subkind: "system_notice",
    source: "skill.activation",
    payload: { id: "code-navigation", origin: "model" },
    content: "Activated",
  },
  { role: "assistant", content: "Complete", message_id: "final" },
];
function project(messages: ChatMessages) {
  const trace = buildDisplayItems(messages, false, true);
  const rows = groupToolRuns(buildDisplayItems(messages, false));
  return {
    trace,
    rows,
    ...trajectoryIndex(rows, "main", indexResults(messages)),
  };
}

describe("trajectory destinations", () => {
  it("does not attribute current work across an evicted history gap", () => {
    const gap = {
      type: "archived" as const,
      key: "gap",
      height: 80,
      messageOffset: -5,
    };
    const rows = [...project([first]).rows, gap, ...project(script).rows];
    expect(iterationBounds(rows)).toMatchObject({
      request: undefined,
      start: 2000,
      approximate: true,
    });
  });
  it("uses the delivered run interval after the outer call completes", () => {
    const rows = project([first, ...script]).rows;
    expect(iterationBounds(rows, indexResults(script)).last).toBe(
      flattenedPythonDeliveryEvent.python.finished_at_ms,
    );
  });
  it("indexes known process failures even when transport reported success", () => {
    const { entries } = project([
      first,
      {
        role: "assistant",
        content: "",
        tool_calls: [
          {
            ...call,
            function: { name: "shell", arguments: '{"command":"check"}' },
          },
        ],
      },
      {
        role: "tool",
        tool_call_id: "inspect",
        tool_failed: false,
        content: "",
        extra: { exec: { process_id: "p", status: "exited", exit_code: 2 } },
      },
    ]);
    expect(
      destinations(entries, "issues", "").map((e) => e.location.toolId),
    ).toEqual(["inspect"]);
  });
  it("keeps distinct authors, requests and last lead replies across trailing notices", () => {
    const { entries, people } = project([
      first,
      ...script,
      {
        role: "event",
        content: "A notice",
        source: "test",
        subkind: "system_notice",
      },
      second,
      {
        role: "assistant",
        message_id: "reporter",
        content: null,
        tool_calls: [
          {
            ...call,
            id: "done",
            function: { name: "t_finish", arguments: "{}" },
          },
        ],
      },
      {
        role: "event",
        content: "Checks passed",
        source: "verifier",
        subkind: "verifier_report",
      },
    ]);
    expect(
      people
        .filter((person) => person.kind === "person")
        .map((person) => person.id),
    ).toEqual(["u1", "u2"]);
    expect(destinations(entries, "sections", "").map((e) => e.label)).toEqual([
      "Request · Sam",
      "Reply",
      "Request · Sam",
      "Report",
      "Verifier report",
    ]);
    expect(destinations(entries, "reports", "").map((e) => e.text)).toContain(
      "Complete",
    );
    expect(destinations(entries, "events", "code-navigation")).toHaveLength(1);
  });
  it("targets the correct call, not its prose sibling, across merged and unmerged views", () => {
    const { rows, trace, entries } = project([first, ...script]);
    const hit = destinations(entries, "all", "openai_chat.rs")[0];
    expect(hit.location.nested).toEqual({ id: "c", seq: 2 });
    const grouped = locate(rows, hit.location);
    expect(grouped).toBeDefined();
    expect(rows[grouped?.index ?? -1].type).toBe("tool_run");
    expect(locate(trace, hit.location)).toEqual({ index: 1, key: "script" });
    expect(
      destinations(entries, "thoughts", "consent")[0].location.thought,
    ).toBe(true);
    expect(destinations(entries, "people", "openai_chat.rs")).toEqual([]);
    expect(destinations(entries, "sections", "openai_chat.rs")).toEqual([]);
    expect(
      locate(project([second, first, ...script]).trace, hit.location)?.index,
    ).toBe(2);
    expect(
      locate(project([first, second]).trace, hit.location),
    ).toBeUndefined();
  });
  it("goes on from the last loaded message before one that is gone", () => {
    const { rows } = project([first, ...script]);
    // Message 2 is a tool result, which has no row of its own.
    expect(locateUpTo(rows, 2)).toEqual({ index: 1, key: "script" });
    // Nothing that old is loaded.
    expect(locateUpTo(rows.slice(1), 0)).toBeUndefined();
  });
  it("keeps live confirmations searchable without duplicating nested approvals", () => {
    const messages: ChatMessages = [
      first,
      {
        role: "assistant",
        content: "",
        tool_calls: [
          {
            ...call,
            id: "shell",
            function: { name: "shell", arguments: "{}" },
          },
          call,
        ],
      },
    ];
    const { rows } = project(messages);
    const { entries } = trajectoryIndex(rows, "main", new Map(), {
      pauses: [{ tool_call_id: "shell" }],
      approvals: [{ ...pythonApproval, tool_call_id: "inspect" }],
    });
    expect(
      destinations(entries, "issues", "").map((e) => e.location.toolId),
    ).toEqual(["shell", "inspect"]);
    expect(
      destinations(
        trajectoryIndex(rows, "main", new Map()).entries,
        "issues",
        "",
      ),
    ).toEqual([]);
  });
  it.each(["agent_finish", "task_done"])(
    "finds a failed %s under both reports and failures",
    (name) => {
      const { entries } = project([
        {
          role: "assistant",
          content: "",
          tool_calls: [{ ...call, function: { name, arguments: "{}" } }],
        },
        {
          role: "tool",
          tool_call_id: "inspect",
          content: "Request failed",
          tool_failed: true,
        },
      ]);
      const reports = destinations(entries, "reports", "");
      expect(reports).toHaveLength(1);
      expect(destinations(entries, "issues", "")).toEqual(reports);
      expect(destinations(entries, "all", "")).toEqual(reports);
    },
  );
  it("removes an approval destination when the matching run resumes", () => {
    const { rows } = project([first, script[0]]);
    const run = {
      inspect: {
        run_id: "r",
        status: "running" as const,
        background: false,
        started_at_ms: 2000,
        calls: [pythonCall],
        stdout: "",
      },
    };
    const pending = { ...pythonApproval, tool_call_id: "inspect" };
    const waiting = trajectoryIndex(rows, "main", new Map(), {
      live: run,
      approvals: [pending],
    });
    expect(destinations(waiting.entries, "issues", "")).toHaveLength(1);
    expect(
      destinations(waiting.entries, "issues", "")[0].location.nested?.id,
    ).toBe("c");
    expect(
      destinations(
        trajectoryIndex(rows, "main", new Map(), { live: run }).entries,
        "issues",
        "",
      ),
    ).toEqual([]);
  });
  it("never indexes signatures, hidden plan data, or non-text attachments", () => {
    const { entries } = project([
      {
        ...first,
        content: [
          { type: "text", text: "request" },
          { type: "image_url", image_url: { url: "secret" } },
        ],
      },
      {
        role: "assistant",
        content: "ok",
        thinking_blocks: [{ thinking: "thought", signature: "secret" }],
      },
      { role: "plan", content: "secret" },
    ]);
    expect(destinations(entries, "all", "secret")).toEqual([]);
    expect(destinations(entries, "thoughts", "thought")).toHaveLength(1);
  });
  it("anchors a new iteration at the last request, ignoring missing or reversed times", () => {
    expect(iterationBounds([]).start).toBeUndefined();
    expect(iterationBounds(project([first, ...script]).rows)).toMatchObject({
      start: 1000,
      last: 7500,
      approximate: false,
    });
    expect(
      iterationBounds(project([first, ...script, second]).rows),
    ).toMatchObject({ start: 9000, last: undefined, approximate: false });
    expect(
      iterationBounds(
        project([
          { ...second, author: undefined },
          {
            role: "assistant",
            content: "",
            tool_calls: [{ ...call, completed_at_ms: 3 }],
          },
        ]).rows,
      ),
    ).toMatchObject({ start: 2000, last: undefined, approximate: true });
    expect([9000, 65000, 3692000].map(formatIteration)).toEqual([
      "9s",
      "1m 05s",
      "1h 01m 32s",
    ]);
  });
});
