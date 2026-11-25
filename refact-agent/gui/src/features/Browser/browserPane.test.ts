import { describe, expect, it } from "vitest";
import {
  MAX_PANE_ASPECT,
  MAX_PANE_SIDE,
  MIN_PANE_SIDE,
  clampPaneSize,
  newBrowserViewerId,
} from "./browserPane";

const roomy = { width: 10_000, height: 10_000 };

describe("clampPaneSize", () => {
  it("exports the engine's pane limits", () => {
    expect([MIN_PANE_SIDE, MAX_PANE_SIDE, MAX_PANE_ASPECT]).toEqual([
      120, 4096, 6,
    ]);
  });

  it.each([
    [[800, 400], roomy, [800, 400]],
    [[287, 2615], roomy, [287, 1722]],
    [[2615, 287], roomy, [1722, 287]],
    [[100, 2000], roomy, [120, 720]],
    [[50, 50], roomy, [120, 120]],
    [[5000, 5000], roomy, [4096, 4096]],
    [[2000, 1500], { width: 1024, height: 768 }, [1024, 768]],
    [[287, 2615], { width: 1440, height: 900 }, [287, 900]],
    [[640.4, 359.6], roomy, [640, 360]],
  ] as const)(
    "clamps %j in window %j to %j",
    ([width, height], bounds, expected) => {
      const size = clampPaneSize(width, height, bounds);
      expect([size.width, size.height]).toEqual(expected);
      expect(Math.max(size.width, size.height)).toBeLessThanOrEqual(
        MAX_PANE_ASPECT * Math.min(size.width, size.height),
      );
    },
  );
});

describe("clampPaneSize below the engine minimum", () => {
  it("requests the engine minimum of 120 px in a window smaller than that and leaves the frame letterboxed", () => {
    expect(clampPaneSize(300, 300, { width: 90, height: 60 })).toEqual({
      width: MIN_PANE_SIDE,
      height: MIN_PANE_SIDE,
    });
  });
});

describe("newBrowserViewerId", () => {
  it("creates distinct opaque ids the engine accepts", () => {
    const ids = new Set(Array.from({ length: 50 }, newBrowserViewerId));
    expect(ids.size).toBe(50);
    for (const id of ids) expect(id).toMatch(/^[A-Za-z0-9_-]{1,64}$/);
  });
});
