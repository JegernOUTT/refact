import { describe, expect, it } from "vitest";
import { waitingApprovals, waitingSummary } from "../buddyHomeStatus";

const tool = {
  type: "confirmation" as const,
  tool_call_id: "tool-1",
  tool_name: "shell",
  command: "ls",
  rule: "ask",
};

describe("Buddy Home waiting summary", () => {
  it("says what is waiting with singular and plural forms", () => {
    expect(waitingSummary(1, 0)).toBe("1 question is waiting for you.");
    expect(waitingSummary(2, 0)).toBe("2 questions are waiting for you.");
    expect(waitingSummary(0, 1)).toBe("1 approval is waiting for you.");
    expect(waitingSummary(1, 1)).toBe(
      "1 question and 1 approval are waiting for you.",
    );
    expect(waitingSummary(0, 0)).toBe(
      "No questions or approvals are waiting for you.",
    );
  });

  it("stays silent while either source is unknown", () => {
    expect(waitingSummary(undefined, 0)).toBe("");
    expect(waitingSummary(3, undefined)).toBe("");
  });

  it("never reassures from a partial snapshot and says counts are a floor", () => {
    expect(waitingSummary(0, 0, true)).toBe("");
    expect(waitingSummary(1, 0, true)).toBe(
      "At least 1 question is waiting for you.",
    );
    expect(waitingSummary(2, 1, true)).toBe(
      "At least 2 questions and 1 approval are waiting for you.",
    );
  });

  it("counts only chats that wait on a tool or browser decision", () => {
    expect(
      waitingApprovals([
        { tools: [], browser_request_id: null },
        { tools: [tool], browser_request_id: null },
        { tools: [], browser_request_id: "browser-1" },
      ]),
    ).toBe(2);
  });

  it("counts a chat waiting on several tools once", () => {
    expect(
      waitingApprovals([
        {
          tools: [tool, { ...tool, tool_call_id: "tool-2" }],
          browser_request_id: "browser-1",
        },
      ]),
    ).toBe(1);
  });
});
