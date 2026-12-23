import { afterEach, describe, expect, test, vi } from "vitest";

describe("block sizes", () => {
  afterEach(() => {
    vi.useRealTimers();
    localStorage.clear();
  });

  test("a remembered size survives a reload", async () => {
    vi.useFakeTimers();
    const before = await import("./blockSizes");
    before.clearBlockSizes();
    before.rememberBlockSize("diagram", { width: 640, height: 480 });
    vi.advanceTimersByTime(1000);
    vi.resetModules();
    const after = await import("./blockSizes");
    expect(after.blockSize("diagram")).toEqual({ width: 640, height: 480 });
  });

  test("keeps only the most recently used sizes", async () => {
    const { blockSize, clearBlockSizes, rememberBlockSize } = await import(
      "./blockSizes"
    );
    clearBlockSizes();
    for (let i = 0; i < 2000; i++)
      rememberBlockSize(`block-${i}`, { width: 0, height: i });
    expect(blockSize("block-0")).toEqual({ width: 0, height: 0 });
    rememberBlockSize("block-2000", { width: 0, height: 2000 });
    expect(blockSize("block-0")).toEqual({ width: 0, height: 0 });
    expect(blockSize("block-1")).toBeUndefined();
  });
});
