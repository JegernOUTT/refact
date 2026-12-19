import { renderHook } from "@testing-library/react";
import { act } from "react-dom/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  HOST_IDLE_LOW_POWER_MS,
  useHostLowPower,
  watchHostIdle,
} from "./useHostIdleLowPower";
import { useBuddyPresencePreferences } from "../features/Buddy/buddyPresenceMotion";

describe("watchHostIdle", () => {
  let stop: (() => void) | undefined;

  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    act(() => stop?.());
    stop = undefined;
    vi.useRealTimers();
  });

  it("enters low power after the idle period and leaves on the next input", () => {
    const { result } = renderHook(() => useHostLowPower());
    act(() => {
      stop = watchHostIdle(() => true);
    });

    act(() => {
      vi.advanceTimersByTime(HOST_IDLE_LOW_POWER_MS - 1);
    });
    expect(result.current).toBe(false);
    expect(document.documentElement.dataset.lowPower).toBeUndefined();

    act(() => {
      vi.advanceTimersByTime(1);
    });
    expect(result.current).toBe(true);
    expect(document.documentElement.dataset.lowPower).toBe("on");

    act(() => {
      window.dispatchEvent(new Event("pointermove"));
    });
    expect(result.current).toBe(false);
    expect(document.documentElement.dataset.lowPower).toBeUndefined();

    act(() => {
      vi.advanceTimersByTime(HOST_IDLE_LOW_POWER_MS);
    });
    expect(result.current).toBe(true);
  });

  it("restarts the idle period on input while still active", () => {
    const { result } = renderHook(() => useHostLowPower());
    act(() => {
      stop = watchHostIdle(() => true);
    });
    act(() => {
      vi.advanceTimersByTime(HOST_IDLE_LOW_POWER_MS - 1000);
      window.dispatchEvent(new KeyboardEvent("keydown"));
      vi.advanceTimersByTime(HOST_IDLE_LOW_POWER_MS - 1000);
    });
    expect(result.current).toBe(false);
    act(() => {
      vi.advanceTimersByTime(1000);
    });
    expect(result.current).toBe(true);
  });

  it("stays at full power outside the JetBrains host and after cleanup", () => {
    const { result } = renderHook(() => useHostLowPower());
    act(() => {
      stop = watchHostIdle(() => false);
      vi.advanceTimersByTime(HOST_IDLE_LOW_POWER_MS * 2);
    });
    expect(result.current).toBe(false);

    act(() => {
      stop?.();
      stop = watchHostIdle(() => true);
      vi.advanceTimersByTime(HOST_IDLE_LOW_POWER_MS);
    });
    expect(result.current).toBe(true);
    act(() => {
      stop?.();
      stop = undefined;
    });
    expect(result.current).toBe(false);
    expect(document.documentElement.dataset.lowPower).toBeUndefined();
  });

  it("switches Buddy presence to low power while the host is idle", () => {
    const { result } = renderHook(() => useBuddyPresencePreferences());
    expect(result.current.lowPower).toBe(false);
    act(() => {
      stop = watchHostIdle(() => true);
      vi.advanceTimersByTime(HOST_IDLE_LOW_POWER_MS);
    });
    expect(result.current.lowPower).toBe(true);
    act(() => {
      window.dispatchEvent(new Event("pointerdown"));
    });
    expect(result.current.lowPower).toBe(false);
  });
});
