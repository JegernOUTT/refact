import { renderHook } from "@testing-library/react";
import { act } from "react-dom/test-utils";
import { afterEach, describe, expect, it, vi } from "vitest";
import { useStreamingMarkdown } from "./useStreamingMarkdown";

describe("useStreamingMarkdown", () => {
  afterEach(() => vi.useRealTimers());

  it("paints first text without advancing the clock and resets on completion", async () => {
    vi.useFakeTimers();
    const { result, rerender } = renderHook(
      ({ text, streaming }) => useStreamingMarkdown(text, streaming),
      { initialProps: { text: "", streaming: true } },
    );

    rerender({ text: "first", streaming: true });
    expect(result.current).toBe("first");
    rerender({ text: "first two", streaming: true });
    rerender({ text: "first two three", streaming: true });
    expect(result.current).toBe("first");

    await act(async () => vi.advanceTimersByTimeAsync(150));
    expect(result.current).toBe("first two three");

    rerender({ text: "first two three four", streaming: true });
    rerender({ text: "final", streaming: false });
    expect(result.current).toBe("final");
    rerender({ text: "next stream", streaming: true });
    expect(result.current).toBe("next stream");

    await act(async () => vi.advanceTimersByTimeAsync(150));
    expect(result.current).toBe("next stream");
  });
});
