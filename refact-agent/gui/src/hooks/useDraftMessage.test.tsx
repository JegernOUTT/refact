import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react-dom/test-utils";
import { createDefaultChatState, render } from "../utils/test-utils";
import { ChatThreadProvider } from "../features/Chat/Thread";
import { setEventBusAccount } from "../services/refact/eventBus/account";
import { useDraftMessage } from "./useDraftMessage";
import { handOffQueuedMessageEdit } from "../utils/queuedMessageEdit";
import {
  clearDraftMessage,
  getDraftMessage,
  getDraftSnapshot,
  saveDraftMessage,
} from "../utils/threadStorage";

let current: ReturnType<typeof useDraftMessage>;

function DraftProbe({ label }: { label: string }) {
  const draft = useDraftMessage();
  if (label === "current") current = draft;
  return <div data-testid={label}>{draft.value}</div>;
}

function renderPanes(showCurrent = true) {
  const chat = createDefaultChatState();
  const currentId = chat.current_thread_id;
  const currentRuntime = chat.threads[currentId];
  chat.threads["thread-b"] = {
    ...currentRuntime,
    thread: { ...currentRuntime.thread, id: "thread-b" },
  };
  chat.open_thread_ids = [currentId, "thread-b"];
  const ui = (visible: boolean) => (
    <>
      {visible && (
        <ChatThreadProvider chatId={currentId}>
          <DraftProbe label="current" />
        </ChatThreadProvider>
      )}
      <ChatThreadProvider chatId="thread-b">
        <DraftProbe label="other" />
      </ChatThreadProvider>
    </>
  );
  const result = render(ui(showCurrent), { preloadedState: { chat } });
  return {
    currentId,
    show: (visible: boolean) => result.rerender(ui(visible)),
  };
}

function text(label: string) {
  return document.querySelector(`[data-testid="${label}"]`)?.textContent;
}

describe("useDraftMessage queued edit handoff", () => {
  beforeEach(() => {
    localStorage.clear();
  });

  afterEach(() => {
    setEventBusAccount(null);
    vi.useRealTimers();
  });

  it.each(["timer", "unmount"])(
    "binds a pending draft save to its originating account through %s",
    (flush) => {
      vi.useFakeTimers();
      const initial = { id: "a", role: "admin" } as const;
      setEventBusAccount(initial);
      const { currentId, show } = renderPanes();
      act(() => current.setValue("my draft"));
      setEventBusAccount(flush === "timer" ? { id: "a", role: "user" } : null);
      if (flush === "unmount") show(false);
      act(() => {
        vi.advanceTimersByTime(1000);
      });
      expect(getDraftMessage(currentId)).toBe("");
      setEventBusAccount(initial);
      expect(getDraftMessage(currentId)).toBe("my draft");
    },
  );

  it.each(["typed", "another draft"])(
    "does not flush over or claim a newer stored edit at capture: %s",
    (saved) => {
      vi.useFakeTimers();
      const { currentId, show } = renderPanes();
      act(() => current.setValue("typed"));
      saveDraftMessage(currentId, saved);
      const newer = getDraftSnapshot(currentId);
      const sent = current.captureDraft();
      expect(current.clearDraft(sent)).toBe(false);
      show(false);
      expect(getDraftSnapshot(currentId)).toEqual(newer);
    },
  );

  it.each(["timer", "unmount"])(
    "does not overwrite a more recent external save on %s",
    (flush) => {
      vi.useFakeTimers();
      const { currentId, show } = renderPanes();
      act(() => current.setValue("earlier typing"));
      saveDraftMessage(currentId, "newer save");
      const newer = getDraftSnapshot(currentId);
      if (flush === "unmount") show(false);
      else
        act(() => {
          vi.advanceTimersByTime(500);
        });
      expect(getDraftSnapshot(currentId)).toEqual(newer);
    },
  );

  it("captures the latest local edit after an external save during typing", () => {
    vi.useFakeTimers();
    const { currentId, show } = renderPanes();
    act(() => current.setValue("one"));
    saveDraftMessage(currentId, "other tab");
    act(() => current.setValue("one two"));
    saveDraftMessage("thread-b", "unrelated change");
    const sent = current.captureDraft();
    expect(getDraftSnapshot(currentId)).toEqual(sent);
    show(false);
    show(true);
    expect(text("current")).toBe("one two");
    expect(getDraftMessage("thread-b")).toBe("unrelated change");
  });

  it.each(["eviction", "earlier receipt"])(
    "keeps a pending replacement when the prior draft disappears through %s",
    (reason) => {
      vi.useFakeTimers();
      const { currentId, show } = renderPanes(false);
      saveDraftMessage(currentId, "prior");
      const prior = getDraftSnapshot(currentId);
      show(true);
      vi.advanceTimersByTime(1);
      act(() => current.setValue("pending replacement"));
      if (reason === "eviction") {
        for (let i = 0; i < 50; i++) saveDraftMessage(`other-${i}`, "newer");
      } else expect(clearDraftMessage(currentId, prior)).toBe(true);
      expect(getDraftMessage(currentId)).toBe("");
      show(false);
      show(true);
      expect(text("current")).toBe("pending replacement");
    },
  );

  it("captures a new local edit after the previous draft was evicted", () => {
    vi.useFakeTimers();
    const { currentId, show } = renderPanes(false);
    saveDraftMessage(currentId, "oldest draft");
    show(true);
    vi.advanceTimersByTime(1);
    for (let i = 0; i < 50; i++) saveDraftMessage(`other-${i}`, "newer");
    expect(getDraftMessage(currentId)).toBe("");
    act(() => current.setValue("after eviction"));
    current.captureDraft();
    show(false);
    show(true);
    expect(text("current")).toBe("after eviction");
  });

  it("does not cancel identical text retyped before the debounce fires", () => {
    vi.useFakeTimers();
    const { currentId, show } = renderPanes();
    act(() => current.setValue("typed"));
    const sent = current.captureDraft();
    act(() => current.setValue(""));
    act(() => current.setValue("typed"));
    expect(current.clearDraft(sent)).toBe(false);
    show(false);
    expect(getDraftMessage(currentId)).toBe("typed");
    expect(getDraftSnapshot(currentId).generation).not.toBe(sent.generation);
  });

  it("flushes the sending composer only and keeps a newer account's draft", () => {
    vi.useFakeTimers();
    const initial = { id: "a", role: "user" } as const;
    setEventBusAccount(initial);
    const { currentId, show } = renderPanes();
    act(() => current.setValue("typed"));
    expect(getDraftMessage(currentId)).toBe("");
    const sent = current.captureDraft();
    expect(getDraftMessage(currentId)).toBe("typed");
    setEventBusAccount({ id: "b", role: "user" });
    saveDraftMessage(currentId, "typed");
    expect(current.clearDraft(sent)).toBe(false);
    show(false);
    expect(getDraftMessage(currentId)).toBe("typed");
    setEventBusAccount(initial);
    expect(getDraftSnapshot(currentId)).toEqual(sent);
  });

  it("restores into an unmounted thread composer when it mounts", () => {
    const { currentId, show } = renderPanes(false);

    act(() => handOffQueuedMessageEdit(currentId, "queued text"));

    expect(text("other")).toBe("");
    show(true);
    expect(text("current")).toBe("queued text");
    expect(getDraftMessage("thread-b")).toBe("");
  });

  it("appends to the live draft and ignores stale pending saves", () => {
    vi.useFakeTimers();
    const { currentId } = renderPanes();

    act(() => current.setValue("typed"));
    act(() => handOffQueuedMessageEdit(currentId, "queued"));
    act(() => {
      vi.advanceTimersByTime(1000);
    });

    expect(text("current")).toBe("typed\n\nqueued");
    expect(getDraftMessage(currentId)).toBe("typed\n\nqueued");
    expect(text("other")).toBe("");
  });

  it("keeps queued text in every same-thread composer", () => {
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    saveDraftMessage(chatId, "saved");
    render(
      <>
        <ChatThreadProvider chatId={chatId}>
          <DraftProbe label="first" />
        </ChatThreadProvider>
        <ChatThreadProvider chatId={chatId}>
          <DraftProbe label="second" />
        </ChatThreadProvider>
      </>,
      { preloadedState: { chat } },
    );

    act(() => handOffQueuedMessageEdit(chatId, "queued"));

    expect(text("first")).toBe("saved\n\nqueued");
    expect(text("second")).toBe("saved\n\nqueued");
    expect(getDraftMessage(chatId)).toBe("saved\n\nqueued");
  });

  it("preserves divergent live drafts and synchronizes same-thread composers", () => {
    vi.useFakeTimers();
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    render(
      <>
        <ChatThreadProvider chatId={chatId}>
          <DraftProbe label="current" />
        </ChatThreadProvider>
        <ChatThreadProvider chatId={chatId}>
          <DraftProbe label="second" />
        </ChatThreadProvider>
      </>,
      { preloadedState: { chat } },
    );
    act(() => current.setValue("typed"));
    act(() => handOffQueuedMessageEdit(chatId, "queued"));
    act(() => {
      vi.advanceTimersByTime(1000);
    });
    expect(text("current")).toBe("typed\n\nqueued");
    expect(text("second")).toBe("typed\n\nqueued");
    expect(getDraftMessage(chatId)).toBe("typed\n\nqueued");
  });

  it("preserves an existing saved draft of the remounted composer", () => {
    const { currentId, show } = renderPanes();
    show(false);
    saveDraftMessage(currentId, "saved");

    act(() => handOffQueuedMessageEdit(currentId, "queued"));
    show(true);

    expect(text("current")).toBe("saved\n\nqueued");
  });
});
