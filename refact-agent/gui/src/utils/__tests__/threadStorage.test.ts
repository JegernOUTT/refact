import { describe, it, expect, beforeEach, onTestFinished } from "vitest";
import { setEventBusAccount } from "../../services/refact/eventBus/account";
import {
  saveLastThreadParams,
  getLastThreadParams,
  saveModeParams,
  getModeParams,
  saveDraftMessage,
  getDraftMessage,
  getDraftSnapshot,
  clearDraftMessage,
  clearAllDraftMessages,
  pruneStaleDraftMessages,
} from "../threadStorage";

describe("threadStorage", () => {
  beforeEach(() => {
    localStorage.clear();
  });

  it("isolates shared-chat drafts and mode parameters by account and role without migrating legacy values", () => {
    onTestFinished(() => setEventBusAccount(null));
    const save = (value: string) => {
      saveDraftMessage("shared", value);
      saveModeParams("agent", { model: value });
    };
    const check = (value?: string) => {
      expect(getDraftMessage("shared")).toBe(value ?? "");
      expect(getModeParams("agent").model).toBe(value);
    };
    save("host");
    setEventBusAccount({ id: "a", role: "admin" });
    check();
    save("admin");
    setEventBusAccount({ id: "a", role: "user" });
    check();
    save("member");
    setEventBusAccount({ id: "b", role: "user" });
    check();
    save("other");
    clearAllDraftMessages();
    expect(getDraftMessage("shared")).toBe("");
    setEventBusAccount({ id: "a", role: "user" });
    check("member");
    clearDraftMessage("shared");
    setEventBusAccount({ id: "a", role: "admin" });
    check("admin");
    setEventBusAccount(null);
    check("host");
    expect(localStorage.getItem("refact_mode_params_agent")).toContain("host");
    expect(localStorage.getItem("refact_draft_messages")).toContain("host");
  });

  describe("thread parameters", () => {
    it("should save and retrieve thread params per mode", () => {
      const params = {
        model: "gpt-4",
        boost_reasoning: true,
        mode: "agent" as const,
      };

      saveLastThreadParams(params);
      const retrieved = getLastThreadParams("agent");

      expect(retrieved.model).toBe("gpt-4");
      expect(retrieved.boost_reasoning).toBe(true);
      expect(retrieved.mode).toBe("agent");
    });

    it("should keep params separate per mode", () => {
      saveModeParams("agent", { model: "gpt-4", temperature: 0.7 });
      saveModeParams("explore", { model: "claude-3", temperature: 0.5 });

      expect(getModeParams("agent").model).toBe("gpt-4");
      expect(getModeParams("agent").temperature).toBe(0.7);
      expect(getModeParams("explore").model).toBe("claude-3");
      expect(getModeParams("explore").temperature).toBe(0.5);
    });

    it("should merge with existing params for same mode", () => {
      saveModeParams("agent", { model: "gpt-4" });
      saveModeParams("agent", { boost_reasoning: true });

      const retrieved = getModeParams("agent");
      expect(retrieved).toEqual({
        model: "gpt-4",
        boost_reasoning: true,
      });
    });

    it.each(["persistent", "ultra"] as const)(
      "never reuses %s across chats or replaces a saved fixed effort with it",
      (reasoning_effort) => {
        const key = "refact_mode_params_agent";
        localStorage.setItem(key, JSON.stringify({ reasoning_effort }));
        expect(getLastThreadParams("agent").reasoning_effort).toBeUndefined();
        saveModeParams("agent", { reasoning_effort: "max" });
        saveModeParams("agent", { reasoning_effort });
        expect(getLastThreadParams("agent").reasoning_effort).toBe("max");
      },
    );

    it("drops a retired checkpoint preference without losing other saved defaults", () => {
      const key = "refact_mode_params_agent";
      localStorage.setItem(
        key,
        JSON.stringify({ model: "gpt-4", checkpoints_enabled: true }),
      );

      expect(getModeParams("agent")).toEqual({ model: "gpt-4" });
      saveModeParams("agent", { boost_reasoning: true });
      expect(localStorage.getItem(key)).toBe(
        JSON.stringify({ model: "gpt-4", boost_reasoning: true }),
      );
    });
  });

  describe("draft messages", () => {
    it("can settle a legacy draft without tagging or changing any other saved draft", () => {
      const key = "refact_draft_messages";
      const legacy = { content: "same text", timestamp: Date.now() };
      const original = JSON.stringify({ submitted: legacy, other: legacy });
      localStorage.setItem(key, original);
      const submitted = getDraftSnapshot("submitted");
      expect(submitted.content).toBe(legacy.content);
      expect(localStorage.getItem(key)).toBe(original);
      expect(clearDraftMessage("submitted", submitted)).toBe(true);
      expect(localStorage.getItem(key)).toBe(JSON.stringify({ other: legacy }));
    });

    it("should save and retrieve draft message", () => {
      const threadId = "thread-123";
      const content = "Hello, world!";

      saveDraftMessage(threadId, content);
      const retrieved = getDraftMessage(threadId);

      expect(retrieved).toBe(content);
    });

    it("should retrieve draft immediately after saving (simulating page refresh)", () => {
      const threadId = "thread-456";
      const content = "Draft before refresh";

      saveDraftMessage(threadId, content);

      const retrievedAfterRefresh = getDraftMessage(threadId);
      expect(retrievedAfterRefresh).toBe(content);
    });

    it("should return empty string for non-existent draft", () => {
      const retrieved = getDraftMessage("non-existent");
      expect(retrieved).toBe("");
    });

    it("should clear draft when content is empty", () => {
      saveDraftMessage("thread-123", "Some content");
      saveDraftMessage("thread-123", "");

      const retrieved = getDraftMessage("thread-123");
      expect(retrieved).toBe("");
    });

    it("should clear specific draft message", () => {
      saveDraftMessage("thread-1", "Content 1");
      saveDraftMessage("thread-2", "Content 2");

      clearDraftMessage("thread-1");

      expect(getDraftMessage("thread-1")).toBe("");
      expect(getDraftMessage("thread-2")).toBe("Content 2");
    });

    it("should clear all draft messages", () => {
      saveDraftMessage("thread-1", "Content 1");
      saveDraftMessage("thread-2", "Content 2");

      clearAllDraftMessages();

      expect(getDraftMessage("thread-1")).toBe("");
      expect(getDraftMessage("thread-2")).toBe("");
    });

    it("should prune stale drafts", () => {
      const now = Date.now();
      const eightDaysAgo = now - 8 * 24 * 60 * 60 * 1000;

      localStorage.setItem(
        "refact_draft_messages",
        JSON.stringify({
          "thread-old": { content: "Old content", timestamp: eightDaysAgo },
          "thread-new": { content: "New content", timestamp: now },
        }),
      );

      pruneStaleDraftMessages();

      expect(getDraftMessage("thread-old")).toBe("");
      expect(getDraftMessage("thread-new")).toBe("New content");
    });

    it("should limit draft messages to MAX_DRAFT_MESSAGES", () => {
      for (let i = 0; i < 60; i++) {
        saveDraftMessage(`thread-${i}`, `Content ${i}`);
      }

      const stored = JSON.parse(
        localStorage.getItem("refact_draft_messages") ?? "{}",
      ) as Record<string, unknown>;
      expect(Object.keys(stored).length).toBeLessThanOrEqual(50);
    });
  });
});
