import { describe, it, expect } from "vitest";
import type {
  AssistantMessage,
  ChatMessages,
} from "../../services/refact/types";
import { createTranscriptProjection } from "./transcriptProjection";
import { buildDisplayItems } from "./ChatContentDisplayItems";
import { groupToolRuns } from "./toolRunGroups";

const prefix: ChatMessages = [
  { role: "user", message_id: "request", content: "Read" },
  {
    role: "assistant",
    message_id: "actions",
    content: null,
    tool_calls: [
      { id: "a", index: 0, function: { name: "cat", arguments: "{}" } },
      { id: "b", index: 1, function: { name: "cat", arguments: "{}" } },
    ],
  },
  { role: "tool", tool_call_id: "a", content: "result" },
  { role: "tool", tool_call_id: "b", content: "result" },
];
const tail: AssistantMessage = {
  role: "assistant",
  message_id: "tail",
  content: "A",
};

it("does not refold visible tools on a combined prose row when leaving follow", () => {
  const project = createTranscriptProjection(false, 0);
  const messages: ChatMessages = [
    ...prefix,
    {
      role: "event",
      message_id: "late",
      source: "context",
      subkind: "system_notice",
      content: "Late notice",
    },
  ];
  messages[1] = {
    ...(messages[1] as AssistantMessage),
    content: "Looking around",
  };
  const initial = project("left", messages, false);
  expect(initial.rows.map((row) => row.key)).toEqual([
    "request",
    "actions",
    "late",
  ]);
  expect(project("left", messages, false, false).rows).toEqual(initial.rows);
  const next: ChatMessages = [...messages, tail];
  expect(
    project("left", next, false, false).rows.map((row) => row.key),
  ).toEqual(["request", "actions", "late", "tail"]);
  expect(project("left", next, false, true).rows.map((row) => row.key)).toEqual(
    ["request", "actions", "run:actions:post", "tail"],
  );
});

it("holds reading boundaries across new reports without freezing edits, then releases on Follow", () => {
  const project = createTranscriptProjection(false, 100000);
  const initial: ChatMessages = [...prefix, tail];
  project("left", initial, false);
  project("left", initial, false, false);
  const next: ChatMessages = [
    ...prefix,
    { ...tail, content: "Changed in a snapshot" },
    { ...tail, message_id: "report", content: "All done" },
  ];
  const held = project("left", next, false, false);
  expect(held.rows.find((row) => row.key === "tail")).toMatchObject({
    type: "assistant",
    message: { content: "Changed in a snapshot" },
  });
  const latest = project("left", next, false, true);
  expect(latest.rows.map((row) => row.key)).toEqual([
    "request",
    "run:actions",
    "report",
  ]);
});

it("holds later replies only as far as the reader got, until Follow", () => {
  const project = createTranscriptProjection(false, 100000);
  let messages: ChatMessages = [...prefix, tail];
  const keys = (following: boolean) =>
    project("left", messages, true, following).rows.map((row) => row.key);
  const reply = (id: string, following = false) => {
    messages = [...messages, { ...tail, message_id: id }];
    return keys(following);
  };
  keys(true);
  keys(false);
  expect(reply("b")).toEqual(["request", "run:actions", "tail", "b"]);
  project.reach(3);
  project.reach(0);
  expect(reply("c")).toEqual(["request", "run:actions", "tail", "b", "c"]);
  expect(reply("d")).toEqual([
    "request",
    "run:actions",
    "tail",
    "b",
    "run:c",
    "d",
  ]);

  expect(reply("e", true)).toEqual(["request", "run:actions", "e"]);
  expect(reply("f")).toEqual(["request", "run:actions", "e", "f"]);
  expect(reply("g")).toEqual(["request", "run:actions", "e", "run:f", "g"]);
});

it("leaves the rows of a returning reader unfolded until they follow again", () => {
  const step: AssistantMessage = { ...tail, message_id: "step" };
  const messages: ChatMessages = [...prefix, step, tail];
  const keys = (
    project: ReturnType<typeof createTranscriptProjection>,
    following: boolean,
  ) => project("chat", messages, true, following).rows.map((row) => row.key);
  const reading = createTranscriptProjection(false, 100000);
  reading("chat", [...prefix, step], true);
  reading("chat", [...prefix, step], true, false);
  const unfolded = ["request", "run:actions", "step", "tail"];
  expect(keys(reading, false)).toEqual(unfolded);

  const returned = createTranscriptProjection(
    false,
    100000,
    reading.boundaries(),
  );
  expect(keys(returned, false)).toEqual(unfolded);
  expect(keys(returned, false)).toEqual(unfolded);
  expect(returned.boundaries().has("step")).toBe(true);

  const folded = ["request", "run:actions", "tail"];
  expect(keys(returned, true)).toEqual(folded);
  expect(keys(returned, false)).toEqual(folded);
  expect(returned.boundaries().has("step")).toBe(false);
});

it("includes every source message in Trace without applying conversation visibility or grouping", () => {
  const messages: ChatMessages = [
    { role: "system", content: "instructions" },
    ...prefix,
    { role: "cd_instruction", content: "directive" },
    { role: "assistant", content: "" },
    { role: "error", content: "first" },
    { role: "error", content: "second" },
    {
      role: "event",
      source: "review.comment",
      subkind: "system_notice",
      content: "comment",
    },
    tail,
  ];
  const { rows } = createTranscriptProjection(true, 0)("a", messages, false);
  expect(rows).toHaveLength(messages.length);
  rows.forEach((row, index) => {
    expect(row.type).toBe("trace");
    if (row.type === "trace") expect(row.message).toBe(messages[index]);
  });
});

describe.each([true, false])("per-pane projection (trace=%s)", (trace) => {
  it("preserves the historical projection across text deltas and invalidates it at completion", () => {
    const project = createTranscriptProjection(trace, 100000);
    const initial = project("left", [...prefix, tail], true);
    const messages: ChatMessages = [...prefix, { ...tail, content: "A reply" }];
    const delta = project("left", messages, true);
    expect(delta.structure).toBe(initial.structure);
    expect(delta.rows[1]).toBe(initial.rows[1]);
    expect(delta.rows.at(-1)).toMatchObject({
      message: { content: "A reply" },
      isStreaming: true,
    });
    expect(initial.rows.at(-1)).toMatchObject({ message: { content: "A" } });
    const finished = project("left", messages, false);
    expect(finished.structure).not.toBe(initial.structure);
    const display = buildDisplayItems(messages, false, trace);
    expect(finished.rows).toEqual(
      trace ? display : groupToolRuns(display, [], 100000),
    );
  });
  it("does not reuse a different pane, a changed prefix, a new tool or a hidden reply", () => {
    const project = createTranscriptProjection(trace, 0);
    let prev = project("left", [...prefix, tail], true);
    for (const messages of [
      [...prefix, tail],
      [
        { role: "user", content: "New" },
        ...prefix.slice(1),
        { ...tail, content: "Edited" },
      ],
      [
        ...prefix,
        {
          ...tail,
          tool_calls: [
            { id: "c", index: 0, function: { name: "shell", arguments: "{}" } },
          ],
        },
      ],
      [...prefix, { ...tail, content: "" }],
    ] as ChatMessages[]) {
      const next = project("right", messages, true);
      const display = buildDisplayItems(messages, true, trace);
      expect(next.rows).toEqual(trace ? display : groupToolRuns(display));
      expect(next.structure).not.toBe(prev.structure);
      prev = next;
    }
  });
});
