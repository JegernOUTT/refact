import { describe, expect, it } from "vitest";
import type {
  AssistantMessage,
  CDInstructionMessage,
  ChatMessages,
  CompressionReportMessage,
  EventMessage,
  UserMessage,
} from "../../services/refact";
import {
  buildDisplayItems,
  nativeToolJobResult,
  tryIncrementalDisplayItemsUpdate,
} from "./ChatContentDisplayItems";
import {
  agentFinished,
  agentResult,
  execResult,
  processCompleted,
  toolCallMessage,
} from "../../__fixtures__/foldedEvents";

function assistantMessage(
  overrides: Partial<AssistantMessage> = {},
): AssistantMessage {
  return {
    role: "assistant",
    content: "assistant content",
    message_id: "assistant-1",
    ...overrides,
  };
}

function userMessage(overrides: Partial<UserMessage> = {}): UserMessage {
  return {
    role: "user",
    content: "user content",
    message_id: "user-1",
    ...overrides,
  };
}

function compressedAssistantMessage(
  overrides: Partial<AssistantMessage> = {},
): AssistantMessage {
  return assistantMessage({
    content: "internal compressed summary",
    message_id: "compressed-assistant-1",
    extra: {
      compression: {
        kind: "llm_segment_summary",
        source_message_ids: ["assistant-old-1"],
        summary_model: "summary-model",
      },
    },
    ...overrides,
  });
}

function matchingCompressedAssistantMessage(
  overrides: Partial<AssistantMessage> = {},
): AssistantMessage {
  return compressedAssistantMessage({
    extra: {
      compression: {
        kind: "llm_segment_summary",
        insert_mode: "source_preserving",
        source_hash: "source-hash-1",
        source_message_ids: ["user-before", "assistant-old-1"],
        summarized_source_message_ids: ["user-before", "assistant-old-1"],
        preserved_source_message_ids: [],
        summary_model: "summary-model",
      },
    },
    ...overrides,
  });
}

function activateSkillOnlyAssistantMessage(
  overrides: Partial<AssistantMessage> = {},
): AssistantMessage {
  return assistantMessage({
    content: "",
    tool_calls: [
      {
        id: "activate-skill-1",
        index: 0,
        type: "function",
        function: {
          name: "activate_skill",
          arguments: JSON.stringify({ skill_name: "frog-skill" }),
        },
      },
    ],
    ...overrides,
  });
}

function expectIncrementalSameIndexMatchesFull(
  previousMessages: ChatMessages,
  nextMessages: ChatMessages,
): void {
  const previousItems = buildDisplayItems(previousMessages, false);

  const incrementalItems = tryIncrementalDisplayItemsUpdate(
    previousMessages,
    nextMessages,
    previousItems,
    false,
  );

  expect(incrementalItems).not.toBeNull();
  expect(incrementalItems).toEqual(buildDisplayItems(nextMessages, false));
}

function compressionReportMessage(
  overrides: Partial<CompressionReportMessage> = {},
): CompressionReportMessage {
  return {
    role: "compression_report",
    content: "## Chat compression report\n\n- Context files removed: 1",
    message_id: "compression-report-1",
    summarization_tier: "tier2_reactive",
    summarized_token_estimate: 42,
    extra: {
      compression_report: {
        kind: "chat_compression_report",
      },
    },
    ...overrides,
  };
}

function matchingLlmCompressionReportMessage(
  overrides: Partial<CompressionReportMessage> = {},
): CompressionReportMessage {
  return compressionReportMessage({
    content:
      "## Chat context compressed\n\nOriginal messages remain visible in this chat.",
    extra: {
      compression_report: {
        kind: "chat_compression_report",
        compression_kind: "llm_segment_summary",
        insert_mode: "source_preserving",
        source_hash: "source-hash-1",
        source_message_ids: ["user-before", "assistant-old-1"],
        summarized_source_message_ids: ["user-before", "assistant-old-1"],
        preserved_source_message_ids: [],
        source_message_count: 2,
        summary_model: "summary-model",
        estimated_tokens_saved: 1000,
      },
    },
    ...overrides,
  });
}

function legacyLlmCompressionReportMessage(
  overrides: Partial<CompressionReportMessage> = {},
): CompressionReportMessage {
  return compressionReportMessage({
    content:
      "## Chat context compressed\n\nOlder messages were summarized for future model context.",
    extra: {
      compression_report: {
        kind: "chat_compression_report",
        compression_kind: "llm_segment_summary",
        source_hash: "legacy-source-hash-1",
        source_message_ids: ["assistant-old-1"],
        source_message_count: 1,
        summary_model: "summary-model",
        estimated_tokens_saved: 1000,
      },
    },
    ...overrides,
  });
}

function eventMessage(overrides: Partial<EventMessage> = {}): EventMessage {
  const subkind = overrides.subkind ?? "system_notice";
  const source = overrides.source ?? "chat.summarizer";
  return {
    role: "event",
    content: "Context compression failed: provider timeout",
    message_id: "event-1",
    subkind,
    source,
    extra: {
      event: {
        subkind,
        source,
        payload: {},
      },
    },
    ...overrides,
  };
}

function cdInstructionMessage(content: string): CDInstructionMessage {
  return {
    role: "cd_instruction",
    content,
  };
}

function expectIncrementalAppendMatchesFull(
  appendedMessage: ChatMessages[number],
): void {
  const previousMessages: ChatMessages = [
    assistantMessage({ message_id: "assistant-before" }),
  ];
  const nextMessages: ChatMessages = [...previousMessages, appendedMessage];
  const previousItems = buildDisplayItems(previousMessages, false);

  const incrementalItems = tryIncrementalDisplayItemsUpdate(
    previousMessages,
    nextMessages,
    previousItems,
    false,
  );

  expect(incrementalItems).not.toBeNull();
  expect(incrementalItems).toEqual(buildDisplayItems(nextMessages, false));
}

describe("ChatContent display items", () => {
  const completion: EventMessage = {
    role: "event",
    content: "## Native completed output",
    subkind: "system_notice",
    source: "tool_job.completed",
    message_id: "tool_job:job:2:0",
    extra: {
      event: {
        subkind: "system_notice",
        source: "tool_job.completed",
        payload: { actor: "tool_completion", job_id: "job" },
      },
      tool_job_result: {
        actor: "tool_completion",
        job_id: "job",
        revision: 2,
        tool_name: "code_health",
        tool_call_id: "call",
        original_role: "tool",
      },
      delivery: { source: "tool_job.completed", id: "tool_job:job:2" },
    },
  };

  it("renders exact native completion once, preserving body and provenance, not as a human or event", () => {
    const items = buildDisplayItems([completion], false);
    expect(items).toHaveLength(1);
    expect(items[0]).toMatchObject({
      type: "tool_job_result",
      result: {
        toolName: "code_health",
        message: {
          role: "tool",
          content: completion.content,
          extra: completion.extra,
        },
      },
    });
    expectIncrementalAppendMatchesFull(completion);
  });

  it("preserves native multimodal bodies and context files outside the original call", () => {
    const content = [
      { m_type: "text", m_content: "native text" },
      { m_type: "image/png", m_content: "aGVsbG8=" },
    ];
    const imageEvent = { ...completion, content } as unknown as EventMessage;
    expect(nativeToolJobResult(imageEvent)?.message.content).toBe(content);
    const files = [
      {
        file_name: "src/native.ts",
        file_content: "native file",
        line1: 1,
        line2: 1,
      },
    ];
    const context = {
      ...completion,
      role: "context_file",
      content: files,
      tool_call_id: "call",
      extra: {
        ...completion.extra,
        tool_job_result: {
          ...(completion.extra?.tool_job_result as object),
          original_role: "context_file",
        },
      },
    } as unknown as ChatMessages[number];
    const items = buildDisplayItems(
      [toolCallMessage("call", "cat"), context],
      false,
    );
    expect(items.map((item) => item.type)).toEqual([
      "assistant",
      "tool_job_result",
    ]);
    expect(nativeToolJobResult(context)?.message).toBe(context);
  });

  it.each([
    { delivery: { source: "other", id: "tool_job:job:2" } },
    { delivery: { source: "tool_job.completed", id: "tool_job:other:2" } },
    { tool_job_result: { actor: "human" } },
    { event: { subkind: "system_notice", source: "other", payload: {} } },
  ])(
    "leaves unrelated or malformed completion metadata on the ordinary event path: %j",
    (extra) => {
      const message = {
        ...completion,
        extra: { ...completion.extra, ...extra },
      };
      expect(nativeToolJobResult(message)).toBeNull();
      expect(buildDisplayItems([message], false)[0]?.type).toBe("event");
    },
  );

  it("keeps canonical Review replies visible without rendering internal contribution context", () => {
    const reply = assistantMessage({ content: "Canonical rich reply" });
    const items = buildDisplayItems(
      [
        eventMessage({
          source: "review.comment",
          content: "Review contribution context: internal JSON",
        }),
        reply,
        eventMessage({ source: "review.failure", content: "Review failed" }),
      ],
      false,
    );
    expect(items.filter((item) => item.type === "assistant")).toHaveLength(1);
    const events = items.filter((item) => item.type === "event");
    expect(events).toHaveLength(1);
    expect(events[0].event.source).toBe("review.failure");
  });
  it("rebuilds a same-index assistant update into a summarization item when it becomes compressed", () => {
    const previousMessages: ChatMessages = [assistantMessage()];
    const nextMessages: ChatMessages = [
      assistantMessage({
        content: "compressed summary",
        extra: { compression: { kind: "llm_segment_summary" } },
      }),
    ];
    const previousItems = buildDisplayItems(previousMessages, false);

    const nextItems = tryIncrementalDisplayItemsUpdate(
      previousMessages,
      nextMessages,
      previousItems,
      false,
    );

    expect(nextItems).not.toBeNull();
    expect(nextItems).toHaveLength(1);
    expect(nextItems?.[0]?.type).toBe("summarization");
    expect(nextItems?.[0]?.messageIndex).toBe(0);
  });

  it("matches full rebuild when an assistant message becomes a compressed summary", () => {
    const previousMessages: ChatMessages = [assistantMessage()];
    const nextMessages: ChatMessages = [
      assistantMessage({
        content: "compressed summary",
        extra: { compression: { kind: "llm_segment_summary" } },
      }),
    ];
    const previousItems = buildDisplayItems(previousMessages, false);

    const incrementalItems = tryIncrementalDisplayItemsUpdate(
      previousMessages,
      nextMessages,
      previousItems,
      false,
    );

    expect(incrementalItems).not.toBeNull();
    expect(incrementalItems).toEqual(buildDisplayItems(nextMessages, false));
  });

  it("renders assistant messages with top-level compression as summarization display items", () => {
    const messages: ChatMessages = [
      assistantMessage({
        content: "persisted compressed summary",
        compression: {
          kind: "llm_segment_summary",
          source_message_ids: ["user-1", "assistant-1"],
          summary_model: "summary-model",
        },
      }),
    ];

    const items = buildDisplayItems(messages, false);

    expect(items).toHaveLength(1);
    expect(items[0]?.type).toBe("summarization");
    if (items[0]?.type !== "summarization") {
      throw new Error("Expected summarization item");
    }
    expect(items[0].message.extra).toEqual({
      compression: {
        kind: "llm_segment_summary",
        source_message_ids: ["user-1", "assistant-1"],
        summary_model: "summary-model",
      },
    });
  });

  it("matches full rebuild when same-index activate_skill-only assistant becomes visible", () => {
    const previousMessages: ChatMessages = [
      activateSkillOnlyAssistantMessage(),
    ];
    const nextMessages: ChatMessages = [
      activateSkillOnlyAssistantMessage({ content: "Skill is activated now." }),
    ];

    expectIncrementalSameIndexMatchesFull(previousMessages, nextMessages);
  });

  it("matches full rebuild when same-index visible assistant becomes activate_skill-only hidden", () => {
    const previousMessages: ChatMessages = [
      activateSkillOnlyAssistantMessage({ content: "Skill is activated now." }),
    ];
    const nextMessages: ChatMessages = [activateSkillOnlyAssistantMessage()];

    expectIncrementalSameIndexMatchesFull(previousMessages, nextMessages);
  });

  it("keeps ordinary same-index assistant updates on the incremental assistant path", () => {
    const previousMessages: ChatMessages = [assistantMessage()];
    const nextMessages: ChatMessages = [
      assistantMessage({ content: "streamed assistant content" }),
    ];
    const previousItems = buildDisplayItems(previousMessages, true);

    const nextItems = tryIncrementalDisplayItemsUpdate(
      previousMessages,
      nextMessages,
      previousItems,
      true,
    );

    expect(nextItems).not.toBeNull();
    expect(nextItems).toHaveLength(1);
    expect(nextItems?.[0]?.type).toBe("assistant");
    expect(nextItems?.[0]).not.toBe(previousItems[0]);
  });

  it("renders compression_report messages as summarization display items", () => {
    const messages: ChatMessages = [
      assistantMessage({ message_id: "assistant-before" }),
      compressionReportMessage(),
      assistantMessage({ message_id: "assistant-after" }),
    ];

    const items = buildDisplayItems(messages, false);

    expect(items).toHaveLength(3);
    expect(items[1]?.type).toBe("summarization");
    if (items[1]?.type !== "summarization") {
      throw new Error("Expected summarization item");
    }
    expect(items[1].messageIndex).toBe(1);
    expect(items[1].message.summarization_tier).toBe("tier2_reactive");
    expect(items[1].message.summarized_token_estimate).toBe(42);
    expect(items[1].message.extra).toEqual({
      compression_report: { kind: "chat_compression_report" },
    });
  });

  it("renders compression_report messages with top-level metadata as summarization display items", () => {
    const messages: ChatMessages = [
      compressionReportMessage({
        extra: undefined,
        compression_report: {
          kind: "chat_compression_report",
          context_files_removed: 2,
          estimated_tokens_saved: 3000,
        },
      }),
    ];

    const items = buildDisplayItems(messages, false);

    expect(items).toHaveLength(1);
    expect(items[0]?.type).toBe("summarization");
    if (items[0]?.type !== "summarization") {
      throw new Error("Expected summarization item");
    }
    expect(items[0].message.extra).toEqual({
      compression_report: {
        kind: "chat_compression_report",
        context_files_removed: 2,
        estimated_tokens_saved: 3000,
      },
    });
  });

  it("renders source-preserving compression report without hiding original source messages", () => {
    const messages: ChatMessages = [
      userMessage({ message_id: "user-before", content: "source user" }),
      assistantMessage({
        message_id: "assistant-old-1",
        content: "source assistant",
      }),
      matchingLlmCompressionReportMessage({
        message_id: "compression-report",
      }),
      matchingCompressedAssistantMessage({ message_id: "internal-summary" }),
      userMessage({ message_id: "user-after", content: "after" }),
    ];

    const items = buildDisplayItems(messages, false);

    expect(items.map((item) => item.type)).toEqual([
      "user",
      "assistant",
      "summarization",
      "user",
    ]);
    expect(items[1]?.type).toBe("assistant");
    if (items[1]?.type !== "assistant") {
      throw new Error("Expected original assistant item");
    }
    expect(items[1].message.content).toBe("source assistant");
  });

  it("hides paired source-preserving internal summary", () => {
    const messages: ChatMessages = [
      userMessage({ message_id: "user-before" }),
      assistantMessage({ message_id: "assistant-old-1" }),
      matchingLlmCompressionReportMessage({
        message_id: "compression-report",
      }),
      matchingCompressedAssistantMessage({ message_id: "internal-summary" }),
      userMessage({ message_id: "user-after" }),
    ];

    const items = buildDisplayItems(messages, false);

    expect(
      items.some(
        (item) =>
          item.type === "summarization" &&
          item.message.content === "internal compressed summary",
      ),
    ).toBe(false);
    expect(items.filter((item) => item.type === "summarization")).toHaveLength(
      1,
    );
    const reportItem = items.find((item) => item.type === "summarization");
    expect(reportItem?.type).toBe("summarization");
    if (reportItem?.type !== "summarization") {
      throw new Error("Expected summarization item");
    }
    expect(reportItem.message.paired_summary_content).toBe(
      "internal compressed summary",
    );
  });

  it("legacy replacement-style report and summary intentionally collapse to one report card", () => {
    const messages: ChatMessages = [
      userMessage({ message_id: "user-before" }),
      legacyLlmCompressionReportMessage({
        message_id: "compression-report",
      }),
      compressedAssistantMessage({
        message_id: "legacy-internal-summary",
        extra: {
          compression: {
            kind: "llm_segment_summary",
            source_hash: "legacy-source-hash-1",
            source_message_ids: ["assistant-old-1"],
          },
        },
      }),
      userMessage({ message_id: "user-after" }),
    ];

    const items = buildDisplayItems(messages, false);
    const reportItem = items.find((item) => item.type === "summarization");

    expect(items.map((item) => item.type)).toEqual([
      "user",
      "summarization",
      "user",
    ]);
    expect(items.filter((item) => item.type === "summarization")).toHaveLength(
      1,
    );
    expect(reportItem?.type).toBe("summarization");
    if (reportItem?.type !== "summarization") {
      throw new Error("Expected legacy report summarization item");
    }
    expect(reportItem.message.content).toContain(
      "Older messages were summarized",
    );
    expect(reportItem.message.content).not.toContain(
      "Original messages remain visible",
    );
    expect(
      (
        reportItem.message.compression_report as
          | { insert_mode?: string }
          | undefined
      )?.insert_mode,
    ).toBeUndefined();
  });

  it("matching_llm_report_and_summary_render_single_report_card", () => {
    const messages: ChatMessages = [
      userMessage({ message_id: "user-before" }),
      matchingLlmCompressionReportMessage({
        message_id: "compression-report",
      }),
      matchingCompressedAssistantMessage({ message_id: "internal-summary" }),
      userMessage({ message_id: "user-after" }),
    ];

    const items = buildDisplayItems(messages, false);
    const reportItem = items.find((item) => item.type === "summarization");

    expect(items.map((item) => item.type)).toEqual([
      "user",
      "summarization",
      "user",
    ]);
    expect(items.filter((item) => item.type === "summarization")).toHaveLength(
      1,
    );
    expect(reportItem?.type).toBe("summarization");
    if (reportItem?.type !== "summarization") {
      throw new Error("Expected report summarization item");
    }
    expect(reportItem.messageIndex).toBe(1);
    expect(reportItem.message.content).toContain(
      "Original messages remain visible",
    );
  });

  it("forward_llm_report_hides_legacy_summary_using_source_message_ids", () => {
    const messages: ChatMessages = [
      userMessage({ message_id: "user-before" }),
      matchingLlmCompressionReportMessage({
        message_id: "compression-report",
      }),
      compressedAssistantMessage({
        message_id: "legacy-internal-summary",
        extra: {
          compression: {
            kind: "llm_segment_summary",
            source_message_ids: ["user-before", "assistant-old-1"],
            summary_model: "summary-model",
          },
        },
      }),
      userMessage({ message_id: "user-after" }),
    ];

    const items = buildDisplayItems(messages, false);
    const summarizationItems = items.filter(
      (item) => item.type === "summarization",
    );
    const reportItem = summarizationItems[0];

    expect(items.map((item) => item.type)).toEqual([
      "user",
      "summarization",
      "user",
    ]);
    expect(summarizationItems).toHaveLength(1);
    expect(reportItem.messageIndex).toBe(1);
    expect(reportItem.message.content).toContain(
      "Original messages remain visible",
    );
  });

  it("matching_llm_report_after_summary_does_not_hide_legacy_summary", () => {
    const messages: ChatMessages = [
      userMessage({ message_id: "user-before" }),
      matchingCompressedAssistantMessage({ message_id: "legacy-summary" }),
      matchingLlmCompressionReportMessage({
        message_id: "compression-report",
      }),
      userMessage({ message_id: "user-after" }),
    ];

    const items = buildDisplayItems(messages, false);
    const summarizationItems = items.filter(
      (item) => item.type === "summarization",
    );

    expect(items.map((item) => item.type)).toEqual([
      "user",
      "summarization",
      "summarization",
      "user",
    ]);
    expect(summarizationItems).toHaveLength(2);
    expect(summarizationItems[0]?.messageIndex).toBe(1);
    expect(summarizationItems[1]?.messageIndex).toBe(2);
  });

  it("incremental_appending_matching_report_after_summary_preserves_summary", () => {
    const userBefore = userMessage({ message_id: "user-before" });
    const summary = matchingCompressedAssistantMessage({
      message_id: "legacy-summary",
    });
    const previousMessages: ChatMessages = [userBefore, summary];
    const nextMessages: ChatMessages = [
      ...previousMessages,
      matchingLlmCompressionReportMessage({
        message_id: "compression-report",
      }),
    ];
    const previousItems = buildDisplayItems(previousMessages, false);

    const incrementalItems = tryIncrementalDisplayItemsUpdate(
      previousMessages,
      nextMessages,
      previousItems,
      false,
    );

    expect(incrementalItems).not.toBeNull();
    expect(incrementalItems).toEqual(buildDisplayItems(nextMessages, false));
    expect(
      (incrementalItems ?? []).filter((item) => item.type === "summarization"),
    ).toHaveLength(2);
  });

  it("incremental_appending_matching_summary_after_report_attaches_paired_content", () => {
    const userBefore = userMessage({ message_id: "user-before" });
    const report = matchingLlmCompressionReportMessage({
      message_id: "compression-report",
    });
    const previousMessages: ChatMessages = [userBefore, report];
    const summary = matchingCompressedAssistantMessage({
      message_id: "paired-summary",
    });
    const nextMessages: ChatMessages = [...previousMessages, summary];
    const previousItems = buildDisplayItems(previousMessages, false);

    const incrementalItems = tryIncrementalDisplayItemsUpdate(
      previousMessages,
      nextMessages,
      previousItems,
      false,
    );

    expect(incrementalItems).not.toBeNull();
    expect(incrementalItems).toEqual(buildDisplayItems(nextMessages, false));
    const summarizationItems = (incrementalItems ?? []).filter(
      (item) => item.type === "summarization",
    );
    expect(summarizationItems).toHaveLength(1);
    const reportItem = summarizationItems[0];
    expect(reportItem.message.paired_summary_content).toBe(
      typeof summary.content === "string" ? summary.content.trim() : "",
    );
  });

  it("adjacent_deterministic_report_does_not_hide_legacy_compressed_assistant", () => {
    const messages: ChatMessages = [
      userMessage({ message_id: "user-before" }),
      compressionReportMessage({
        message_id: "manual-compression-report",
        extra: {
          compression_report: {
            kind: "chat_compression_report",
            compression_kind: "deterministic",
            source_hash: "source-hash-1",
            source_message_ids: ["user-before", "assistant-old-1"],
          },
        },
      }),
      compressedAssistantMessage({ message_id: "legacy-internal-summary" }),
      userMessage({ message_id: "user-after" }),
    ];

    const items = buildDisplayItems(messages, false);
    const summarizationItems = items.filter(
      (item) => item.type === "summarization",
    );

    expect(items.map((item) => item.type)).toEqual([
      "user",
      "summarization",
      "summarization",
      "user",
    ]);
    expect(summarizationItems).toHaveLength(2);
  });

  it("adjacent_llm_report_with_mismatched_source_hash_does_not_hide_summary", () => {
    const messages: ChatMessages = [
      userMessage({ message_id: "user-before" }),
      matchingLlmCompressionReportMessage({
        message_id: "compression-report",
        extra: {
          compression_report: {
            kind: "chat_compression_report",
            compression_kind: "llm_segment_summary",
            source_hash: "source-hash-1",
            source_message_ids: ["user-before", "assistant-old-1"],
          },
        },
      }),
      matchingCompressedAssistantMessage({
        message_id: "mismatched-internal-summary",
        extra: {
          compression: {
            kind: "llm_segment_summary",
            source_hash: "different-source-hash",
            source_message_ids: ["user-before", "assistant-old-1"],
          },
        },
      }),
      userMessage({ message_id: "user-after" }),
    ];

    const items = buildDisplayItems(messages, false);
    const summarizationItems = items.filter(
      (item) => item.type === "summarization",
    );

    expect(items.map((item) => item.type)).toEqual([
      "user",
      "summarization",
      "summarization",
      "user",
    ]);
    expect(summarizationItems).toHaveLength(2);
  });

  it("adjacent_report_missing_compression_kind_does_not_hide_summary", () => {
    const messages: ChatMessages = [
      userMessage({ message_id: "user-before" }),
      compressionReportMessage({
        message_id: "compression-report",
        extra: {
          compression_report: {
            kind: "chat_compression_report",
            source_hash: "source-hash-1",
            source_message_ids: ["user-before", "assistant-old-1"],
          },
        },
      }),
      matchingCompressedAssistantMessage({ message_id: "internal-summary" }),
      userMessage({ message_id: "user-after" }),
    ];

    const items = buildDisplayItems(messages, false);
    const summarizationItems = items.filter(
      (item) => item.type === "summarization",
    );

    expect(items.map((item) => item.type)).toEqual([
      "user",
      "summarization",
      "summarization",
      "user",
    ]);
    expect(summarizationItems).toHaveLength(2);
  });

  it("legacy_compressed_assistant_without_report_still_renders_summary_card", () => {
    const messages: ChatMessages = [
      userMessage({ message_id: "user-before" }),
      compressedAssistantMessage({ message_id: "legacy-internal-summary" }),
      userMessage({ message_id: "user-after" }),
    ];

    const items = buildDisplayItems(messages, false);

    expect(items.map((item) => item.type)).toEqual([
      "user",
      "summarization",
      "user",
    ]);
    expect(items[1]?.type).toBe("summarization");
    if (items[1]?.type !== "summarization") {
      throw new Error("Expected legacy summarization item");
    }
    expect(items[1].messageIndex).toBe(1);
    expect(items[1].message.content).toBe("internal compressed summary");
  });

  it("incremental_report_and_summary_replacement_does_not_render_duplicate_cards", () => {
    const userBefore = userMessage({ message_id: "user-before" });
    const userAfter = userMessage({ message_id: "user-after" });
    const previousMessages: ChatMessages = [
      userBefore,
      assistantMessage({ message_id: "assistant-old" }),
      userAfter,
    ];
    const nextMessages: ChatMessages = [
      userBefore,
      matchingLlmCompressionReportMessage({
        message_id: "compression-report",
      }),
      matchingCompressedAssistantMessage({ message_id: "internal-summary" }),
      userAfter,
    ];
    const previousItems = buildDisplayItems(previousMessages, false);

    const incrementalItems = tryIncrementalDisplayItemsUpdate(
      previousMessages,
      nextMessages,
      previousItems,
      false,
    );

    expect(incrementalItems).not.toBeNull();
    expect(incrementalItems).toEqual(buildDisplayItems(nextMessages, false));
    expect(
      (incrementalItems ?? []).filter((item) => item.type === "summarization"),
    ).toHaveLength(1);
  });

  it("incremental report+summary inserted after existing source matches full rebuild", () => {
    const userBefore = userMessage({ message_id: "user-before" });
    const sourceAssistant = assistantMessage({ message_id: "assistant-old-1" });
    const userAfter = userMessage({ message_id: "user-after" });
    const previousMessages: ChatMessages = [
      userBefore,
      sourceAssistant,
      userAfter,
    ];
    const nextMessages: ChatMessages = [
      userBefore,
      sourceAssistant,
      matchingLlmCompressionReportMessage({
        message_id: "compression-report",
      }),
      matchingCompressedAssistantMessage({ message_id: "internal-summary" }),
      userAfter,
    ];
    const previousItems = buildDisplayItems(previousMessages, false);

    const incrementalItems = tryIncrementalDisplayItemsUpdate(
      previousMessages,
      nextMessages,
      previousItems,
      false,
    );

    expect(incrementalItems).not.toBeNull();
    expect(incrementalItems).toEqual(buildDisplayItems(nextMessages, false));
    expect(incrementalItems?.map((item) => item.type)).toEqual([
      "user",
      "assistant",
      "summarization",
      "user",
    ]);
  });

  it("matches full rebuild when appending a compression_report message", () => {
    expectIncrementalAppendMatchesFull(compressionReportMessage());
  });

  it("renders chat summarizer compression failure events as error display items", () => {
    const failure = eventMessage();
    const messages: ChatMessages = [
      assistantMessage({ message_id: "assistant-before" }),
      failure,
      assistantMessage({ message_id: "assistant-after" }),
    ];

    const items = buildDisplayItems(messages, false);

    expect(items).toHaveLength(3);
    expect(items[1]?.type).toBe("error");
    if (items[1]?.type !== "error") {
      throw new Error("Expected error item");
    }
    expect(items[1].messageIndex).toBe(1);
    expect(items[1].errors).toHaveLength(1);
    expect(items[1].errors[0]?.content).toBe(failure.content);
  });

  it("matches full rebuild when appending a visible compression failure event", () => {
    expectIncrementalAppendMatchesFull(eventMessage());
  });

  it("renders ordinary events inline while plan messages stay hidden", () => {
    const messages: ChatMessages = [
      eventMessage({
        message_id: "unrelated-system-notice",
        content: "System notice unrelated to compression",
      }),
      eventMessage({
        message_id: "other-source-failure",
        source: "scheduler.cron",
      }),
      eventMessage({
        message_id: "plan-delta",
        subkind: "plan_delta",
        source: "tool.update_plan",
        content: "Context compression failed: not a summarizer notice",
      }),
      { role: "plan", content: "hidden plan body", message_id: "plan-1" },
    ];

    const items = buildDisplayItems(messages, false);

    expect(items.map((item) => item.type)).toEqual(["event", "event", "event"]);
    expect(
      items.map((item) => (item.type === "event" ? item.run : null)),
    ).toEqual(["start", "middle", "end"]);
  });

  it("computes run positions from rendered adjacency, not message indices", () => {
    const messages: ChatMessages = [
      eventMessage({ message_id: "lonely-event", content: "Agent woke up" }),
      assistantMessage({ message_id: "assistant-between" }),
      eventMessage({ message_id: "run-first", content: "Agent woke up" }),
      { role: "plan", content: "hidden plan", message_id: "plan-between" },
      eventMessage({ message_id: "run-second", content: "Agent woke up" }),
      userMessage({ message_id: "user-after" }),
    ];

    const items = buildDisplayItems(messages, false);

    expect(
      items.map((item) => (item.type === "event" ? item.run : item.type)),
    ).toEqual(["single", "assistant", "start", "end", "user"]);
  });

  it("promotes the previous event from single to start when an event is appended", () => {
    const previousMessages: ChatMessages = [
      assistantMessage({ message_id: "assistant-before" }),
      eventMessage({ message_id: "event-first", content: "Agent woke up" }),
    ];
    const nextMessages: ChatMessages = [
      ...previousMessages,
      eventMessage({ message_id: "event-second", subkind: "tick" }),
    ];
    const previousItems = buildDisplayItems(previousMessages, false);

    expect(previousItems.at(-1)).toMatchObject({
      type: "event",
      run: "single",
    });

    const incrementalItems = tryIncrementalDisplayItemsUpdate(
      previousMessages,
      nextMessages,
      previousItems,
      false,
    );

    expect(incrementalItems).toEqual(buildDisplayItems(nextMessages, false));
    expect(
      (incrementalItems ?? []).map((item) =>
        item.type === "event" ? item.run : item.type,
      ),
    ).toEqual(["assistant", "start", "end"]);
  });

  it("promotes the previous event from end to middle when a third event is appended", () => {
    const previousMessages: ChatMessages = [
      eventMessage({ message_id: "event-first", content: "Agent woke up" }),
      eventMessage({ message_id: "event-second", subkind: "tick" }),
    ];
    const nextMessages: ChatMessages = [
      ...previousMessages,
      eventMessage({ message_id: "event-third", subkind: "cron_fire" }),
    ];
    const previousItems = buildDisplayItems(previousMessages, false);

    const incrementalItems = tryIncrementalDisplayItemsUpdate(
      previousMessages,
      nextMessages,
      previousItems,
      false,
    );

    expect(incrementalItems).toEqual(buildDisplayItems(nextMessages, false));
    expect(
      (incrementalItems ?? []).map((item) =>
        item.type === "event" ? item.run : item.type,
      ),
    ).toEqual(["start", "middle", "end"]);
  });

  it("matches full rebuild when appending an event after an assistant message", () => {
    expectIncrementalAppendMatchesFull(
      eventMessage({ message_id: "appended-event", subkind: "tick" }),
    );
  });

  it("normalizes backend event metadata onto the display item", () => {
    const messages: ChatMessages = [
      {
        role: "event",
        content: "Mode switched",
        message_id: "backend-event",
        extra: {
          event: {
            subkind: "mode_switch",
            source: "chat.session",
            payload: { from: "agent", to: "task_planner" },
          },
        },
      } as unknown as EventMessage,
    ];

    const items = buildDisplayItems(messages, false);

    expect(items[0]?.type).toBe("event");
    if (items[0]?.type !== "event") throw new Error("Expected event item");
    expect(items[0].event).toMatchObject({
      subkind: "mode_switch",
      source: "chat.session",
      payload: { from: "agent", to: "task_planner" },
    });
  });

  it("renders compression failure content once when appended incrementally", () => {
    const failure = eventMessage();
    const previousMessages: ChatMessages = [assistantMessage()];
    const nextMessages: ChatMessages = [...previousMessages, failure];
    const previousItems = buildDisplayItems(previousMessages, false);

    const items = tryIncrementalDisplayItemsUpdate(
      previousMessages,
      nextMessages,
      previousItems,
      false,
    );

    expect(items).not.toBeNull();
    const matchingErrors = (items ?? []).flatMap((item) =>
      item.type === "error"
        ? item.errors.filter((error) => error.content === failure.content)
        : [],
    );
    expect(matchingErrors).toHaveLength(1);
  });

  it.each(["slash", "model"])(
    "renders a metadata-only %s skill receipt",
    (origin) => {
      const receipt = eventMessage({
        source: "skill.activation",
        content: "private instructions must not be displayed",
        extra: {
          event: {
            source: "skill.activation",
            subkind: "system_notice",
            payload: {
              id: "pebble-notes",
              origin,
              arguments: "private argument",
            },
          },
        },
      });
      const before: ChatMessages = [assistantMessage()];
      const messages = [...before, receipt];
      const items = buildDisplayItems(messages, false);
      const incremental = tryIncrementalDisplayItemsUpdate(
        before,
        messages,
        buildDisplayItems(before, false),
        false,
      );
      expect(incremental).toEqual(items);
      expect(items.filter((item) => item.type === "skill_activated")).toEqual([
        expect.objectContaining({
          name: "pebble-notes",
          origin,
          body: "",
          allowedTools: [],
          modelOverride: null,
        }),
      ]);
      expect(JSON.stringify(items)).not.toContain("private");
    },
  );

  it("still renders skill activation cd_instruction messages", () => {
    const header = JSON.stringify({
      name: "frog-skill",
      allowed_tools: ["cat"],
      model_override: null,
    });
    const messages: ChatMessages = [
      cdInstructionMessage(`💿 SKILL_ACTIVATED ${header}\nSkill body`),
    ];

    const items = buildDisplayItems(messages, false);

    expect(items).toHaveLength(1);
    expect(items[0]?.type).toBe("skill_activated");
  });

  describe("ask_questions answer replies", () => {
    const toolCallId = "toolu_01K3TWmB6ooX36c3eEXQkVWB";

    function askQuestionsExchange(answerContent: string): ChatMessages {
      return [
        assistantMessage({
          message_id: "assistant-ask",
          content: "",
          tool_calls: [
            {
              id: toolCallId,
              index: 0,
              type: "function",
              function: { name: "ask_questions", arguments: "{}" },
            },
          ],
        }),
        {
          role: "tool",
          message_id: "tool-ask",
          tool_call_id: toolCallId,
          content: JSON.stringify({
            type: "ask_questions",
            tool_call_id: toolCallId,
            questions: [],
          }),
        },
        userMessage({ message_id: "user-answer", content: answerContent }),
      ];
    }

    it("hides the native ask_questions_answer reply so only the tool card renders", () => {
      const messages = askQuestionsExchange(
        JSON.stringify({
          type: "ask_questions_answer",
          tool_call_id: toolCallId,
          answers: [
            { id: "count_method", answer: "A) Crown-lobe clustering" },
            { id: "delete_scope", answer: true },
          ],
        }),
      );

      const items = buildDisplayItems(messages, false);

      expect(items.some((item) => item.type === "user")).toBe(false);
    });

    it("still hides the legacy [QA:] marker reply", () => {
      const messages = askQuestionsExchange(
        `[QA:${toolCallId}] answered via form`,
      );

      const items = buildDisplayItems(messages, false);

      expect(items.some((item) => item.type === "user")).toBe(false);
    });

    it("keeps an answer reply addressed to a different tool call visible", () => {
      const messages = askQuestionsExchange(
        JSON.stringify({
          type: "ask_questions_answer",
          tool_call_id: "some-other-tool-call",
          answers: [{ id: "count_method", answer: "nope" }],
        }),
      );

      const items = buildDisplayItems(messages, false);

      expect(items.some((item) => item.type === "user")).toBe(true);
    });

    it("keeps an ordinary user reply visible", () => {
      const messages = askQuestionsExchange("just a normal follow-up message");

      const items = buildDisplayItems(messages, false);

      expect(items.some((item) => item.type === "user")).toBe(true);
    });

    it("hides the appended native answer on the incremental live path", () => {
      const answered = askQuestionsExchange(
        JSON.stringify({
          type: "ask_questions_answer",
          tool_call_id: toolCallId,
          answers: [{ id: "delete_scope", answer: true }],
        }),
      );
      const base = answered.slice(0, 2);
      const previousItems = buildDisplayItems(base, false);

      const incremental = tryIncrementalDisplayItemsUpdate(
        base,
        answered,
        previousItems,
        false,
      );
      const full = buildDisplayItems(answered, false);

      expect(full.some((item) => item.type === "user")).toBe(false);
      expect(incremental?.some((item) => item.type === "user") ?? false).toBe(
        false,
      );
    });

    it("hides the native answer carried in a multimodal text block", () => {
      const messages = askQuestionsExchange("placeholder");
      messages[2] = userMessage({
        message_id: "user-answer",
        content: [
          {
            type: "text",
            text: JSON.stringify({
              type: "ask_questions_answer",
              tool_call_id: toolCallId,
              answers: [{ id: "delete_scope", answer: true }],
            }),
          },
        ],
      });

      const items = buildDisplayItems(messages, false);

      expect(items.some((item) => item.type === "user")).toBe(false);
    });
  });

  describe("finished events folded into their start rows", () => {
    function resolved(
      previousMessages: ChatMessages,
      nextMessages: ChatMessages,
    ) {
      return (
        tryIncrementalDisplayItemsUpdate(
          previousMessages,
          nextMessages,
          buildDisplayItems(previousMessages, false),
          false,
        ) ?? buildDisplayItems(nextMessages, false)
      );
    }

    function eventIds(messages: ChatMessages): (string | undefined)[] {
      return buildDisplayItems(messages, false).flatMap((item) =>
        item.type === "event" ? [item.event.message_id] : [],
      );
    }

    it("drops a process_completed event when the thread has the start row", () => {
      const messages: ChatMessages = [
        toolCallMessage("call-start", "process_start"),
        execResult("call-start", "proc-1"),
        processCompleted("proc-1"),
      ];

      expect(eventIds(messages)).toEqual([]);
    });

    it("keeps a process_completed event without a start row in the thread", () => {
      const messages: ChatMessages = [
        toolCallMessage("call-start", "process_start"),
        execResult("call-start", "proc-other"),
        processCompleted("proc-1"),
      ];

      expect(eventIds(messages)).toEqual(["event-proc-1"]);
    });

    it("keeps the event when only reads refer to the process", () => {
      const messages: ChatMessages = [
        toolCallMessage("call-read", "process_read", { process_id: "proc-1" }),
        execResult("call-read", "proc-1"),
        toolCallMessage("call-wait", "process_wait", { process_id: "proc-1" }),
        execResult("call-wait", "proc-1", "exited"),
        processCompleted("proc-1"),
      ];

      expect(eventIds(messages)).toEqual(["event-proc-1"]);
    });

    it("drops a subagent finished event only for launches in the same thread", () => {
      const messages: ChatMessages = [
        toolCallMessage("call-agent", "subagent", { task: "Investigate" }),
        agentResult("call-agent", "agent-1"),
        agentFinished("agent-1"),
        agentFinished("agent-elsewhere"),
      ];

      expect(eventIds(messages)).toEqual(["event-agent-elsewhere"]);
    });

    it("matches full rebuild when a completion event is appended after the start row", () => {
      const previousMessages: ChatMessages = [
        toolCallMessage("call-start", "process_start"),
        execResult("call-start", "proc-1"),
        userMessage({ message_id: "user-between" }),
      ];
      const nextMessages: ChatMessages = [
        ...previousMessages,
        processCompleted("proc-1"),
      ];
      const incremental = resolved(previousMessages, nextMessages);

      expect(incremental).toEqual(buildDisplayItems(nextMessages, false));
      expect(incremental.some((item) => item.type === "event")).toBe(false);
    });

    it("removes an already rendered event when its start result arrives later", () => {
      const previousMessages: ChatMessages = [
        processCompleted("proc-1", "early-event"),
        toolCallMessage("call-start", "process_start"),
      ];
      const nextMessages: ChatMessages = [
        ...previousMessages,
        execResult("call-start", "proc-1"),
      ];
      expect(buildDisplayItems(previousMessages, false)[0]?.type).toBe("event");

      const incremental = resolved(previousMessages, nextMessages);

      expect(incremental).toEqual(buildDisplayItems(nextMessages, false));
      expect(incremental.some((item) => item.type === "event")).toBe(false);
    });

    it("restores a completion row when the assistant update drops the start call", () => {
      const start = toolCallMessage("call-c", "process_start");
      const previousMessages: ChatMessages = [
        processCompleted("proc-p", "completion"),
        start,
        execResult("call-c", "proc-p"),
      ];
      const nextMessages: ChatMessages = [
        previousMessages[0],
        { ...start, tool_calls: [], content: "changed my mind" },
        previousMessages[2],
      ];
      expect(eventIds(previousMessages)).toEqual([]);

      const incremental = resolved(previousMessages, nextMessages);

      expect(incremental).toEqual(buildDisplayItems(nextMessages, false));
      expect(
        incremental.flatMap((item) =>
          item.type === "event" ? [item.event.message_id] : [],
        ),
      ).toEqual(["completion"]);
    });

    it("rebuilds when only shell_service args change whether a call starts a process", () => {
      const service = (action: string) =>
        toolCallMessage("call-svc", "shell_service", {
          action,
          service_name: "api",
        });
      const previousMessages: ChatMessages = [
        processCompleted("proc-svc", "svc-done"),
        service("status"),
        execResult("call-svc", "proc-svc"),
      ];
      const nextMessages: ChatMessages = [
        previousMessages[0],
        service("start"),
        previousMessages[2],
      ];
      expect(eventIds(previousMessages)).toEqual(["svc-done"]);

      const incremental = resolved(previousMessages, nextMessages);

      expect(incremental).toEqual(buildDisplayItems(nextMessages, false));
      expect(incremental.some((item) => item.type === "event")).toBe(false);
    });

    it("never folds events into a compressed assistant that renders as a summary", () => {
      const compressed: AssistantMessage = {
        ...toolCallMessage("call-old", "process_start"),
        content: "Summary of earlier work",
        extra: {
          compression: {
            kind: "llm_segment_summary",
            source_hash: "h1",
            source_message_ids: ["m1"],
          },
        },
      };
      const messages: ChatMessages = [
        compressed,
        execResult("call-old", "proc-old"),
        processCompleted("proc-old"),
      ];

      expect(eventIds(messages)).toEqual(["event-proc-old"]);
    });
  });

  describe("no empty rows", () => {
    it("skips non-skill cd_instruction messages", () => {
      expect(
        buildDisplayItems([cdInstructionMessage("plain instruction")], false),
      ).toEqual([]);
    });

    it("skips context file messages with no files", () => {
      const messages: ChatMessages = [
        { role: "context_file", content: [], message_id: "ctx-empty" },
        {
          role: "context_file",
          content: [],
          tool_call_id: "buddy_project_memory_pulse",
          message_id: "pulse-empty",
        },
      ];

      expect(buildDisplayItems(messages, false)).toEqual([]);
    });

    it("skips context files trailing an assistant when they hold no files", () => {
      const messages: ChatMessages = [
        assistantMessage({ message_id: "assistant-ctx" }),
        { role: "context_file", content: [], message_id: "ctx-after" },
      ];

      expect(
        buildDisplayItems(messages, false).map((item) => item.type),
      ).toEqual(["assistant"]);
    });

    it("skips assistant messages without content, reasoning or tool calls", () => {
      const messages: ChatMessages = [
        assistantMessage({ message_id: "empty", content: "  " }),
        assistantMessage({
          message_id: "empty-arrays",
          content: null,
          tool_calls: [],
          thinking_blocks: [{ thinking: "  " }],
        }),
        assistantMessage({
          message_id: "reasoning",
          content: "",
          reasoning_content: "thinking",
        }),
      ];

      expect(
        buildDisplayItems(messages, false).map((item) => item.key),
      ).toEqual(["reasoning"]);
    });

    it("matches full rebuild when a streamed assistant gains content", () => {
      expectIncrementalSameIndexMatchesFull(
        [assistantMessage({ content: "" })],
        [assistantMessage({ content: "now visible" })],
      );
    });

    it("skips blank system, plain text, user and diff messages", () => {
      const messages: ChatMessages = [
        { role: "system", content: " ", message_id: "system-blank" },
        { role: "plain_text", content: "", message_id: "plain-blank" },
        userMessage({ message_id: "user-blank", content: "  " }),
        {
          role: "diff",
          content: [],
          tool_call_id: "call-x",
          message_id: "diff-empty",
        },
      ];

      expect(buildDisplayItems(messages, false)).toEqual([]);
    });

    it("skips events with neither content nor payload", () => {
      const messages: ChatMessages = [
        eventMessage({ message_id: "event-blank", content: " " }),
        eventMessage({
          message_id: "event-payload",
          content: "",
          subkind: "tick",
          extra: {
            event: { subkind: "tick", source: "", payload: { elapsed_ms: 1 } },
          },
        }),
      ];

      expect(
        buildDisplayItems(messages, false).map((item) => item.key),
      ).toEqual(["event-payload"]);
    });
  });
});
