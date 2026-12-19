import { afterEach, describe, expect, it, vi } from "vitest";
import { act as testingAct, renderHook } from "@testing-library/react";
import type { act as domAct } from "react-dom/test-utils";
import { setEventBusAccount } from "../../services/refact/eventBus/account";
import {
  DEFAULT_TRANSCRIPT_PRESENTATION,
  TRANSCRIPT_PRESENTATION_STORAGE_KEY,
  readTranscriptPresentation,
  useTranscriptPresentationPreference,
  useTranscriptPresentationState,
  writeTranscriptPresentation,
} from "./transcriptPresentation";

const act = testingAct as typeof domAct;

afterEach(() => {
  vi.restoreAllMocks();
  setEventBusAccount(null);
  localStorage.clear();
});

describe("transcript presentation preference", () => {
  it("defaults to Standard and ignores unknown stored values", () => {
    expect(readTranscriptPresentation()).toBe("standard");
    expect(DEFAULT_TRANSCRIPT_PRESENTATION).toBe("standard");
    localStorage.setItem(TRANSCRIPT_PRESENTATION_STORAGE_KEY, "compact");
    expect(readTranscriptPresentation()).toBe("standard");
  });

  it("persists the choice and notifies every pane", () => {
    const first = renderHook(() => useTranscriptPresentationPreference());
    const second = renderHook(() => useTranscriptPresentationPreference());
    act(() => first.result.current[1]("focus"));
    expect(first.result.current[0]).toBe("focus");
    expect(second.result.current[0]).toBe("focus");
    expect(localStorage.getItem(TRANSCRIPT_PRESENTATION_STORAGE_KEY)).toBe(
      "focus",
    );
  });

  it("keeps each signed-in account's preference separate", () => {
    setEventBusAccount({ id: "ann", role: "user" });
    const view = renderHook(() => useTranscriptPresentationPreference());
    act(() => view.result.current[1]("detailed"));
    expect(view.result.current[0]).toBe("detailed");
    act(() => setEventBusAccount({ id: "bob", role: "user" }));
    expect(view.result.current[0]).toBe("standard");
    act(() => setEventBusAccount({ id: "ann", role: "user" }));
    expect(view.result.current[0]).toBe("detailed");
  });

  it("follows a change made in another window", () => {
    const view = renderHook(() => useTranscriptPresentationPreference());
    act(() => {
      localStorage.setItem(TRANSCRIPT_PRESENTATION_STORAGE_KEY, "focus");
      window.dispatchEvent(
        new StorageEvent("storage", {
          key: TRANSCRIPT_PRESENTATION_STORAGE_KEY,
        }),
      );
    });
    expect(view.result.current[0]).toBe("focus");
  });

  it("still applies a choice for the session when storage rejects it", () => {
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new DOMException("quota", "QuotaExceededError");
    });
    writeTranscriptPresentation("detailed");
    expect(readTranscriptPresentation()).toBe("detailed");
    vi.restoreAllMocks();
    writeTranscriptPresentation("standard");
    expect(readTranscriptPresentation()).toBe("standard");
  });
});

describe("useTranscriptPresentationState", () => {
  it("tracks per-group choices only within one mode and chat", () => {
    const view = renderHook(
      ({ mode, scope }) => useTranscriptPresentationState(mode, scope),
      {
        initialProps: {
          mode: "focus" as "focus" | "detailed",
          scope: "chat-a",
        },
      },
    );
    expect(view.result.current.groupOpen("run:1")).toBeUndefined();
    act(() => view.result.current.setGroupOpen("run:1", true));
    expect(view.result.current.groupOpen("run:1")).toBe(true);
    const settled = view.result.current;
    act(() => view.result.current.setGroupOpen("run:1", true));
    expect(view.result.current).toBe(settled);

    view.rerender({ mode: "detailed", scope: "chat-a" });
    expect(view.result.current.mode).toBe("detailed");
    expect(view.result.current.groupOpen("run:1")).toBeUndefined();

    act(() => view.result.current.setGroupOpen("run:1", false));
    view.rerender({ mode: "detailed", scope: "chat-b" });
    expect(view.result.current.groupOpen("run:1")).toBeUndefined();
  });
});
