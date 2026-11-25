import { describe, expect, it } from "vitest";
import { clampPaneZoom, paneDeviceMetrics, stepBrowserZoom } from "./zoomMath";

describe("browser zoom geometry", () => {
  it("walks the Chrome steps in either direction and resets to 100%", () => {
    const steps = [
      0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1, 1.1, 1.25, 1.5, 1.75, 2, 2.5, 3,
      4, 5,
    ];
    expect(steps.map((z) => stepBrowserZoom(z, "in"))).toEqual([
      ...steps.slice(1),
      5,
    ]);
    expect(steps.map((z) => stepBrowserZoom(z, "out"))).toEqual([
      0.25,
      ...steps.slice(0, -1),
    ]);
    expect(stepBrowserZoom(1.35, "in")).toBe(1.5);
    expect(stepBrowserZoom(1.35, "out")).toBe(1.25);
    expect(stepBrowserZoom(5, "reset")).toBe(1);
  });

  it("rounds CSS dimensions and multiplies DPR without rounding it", () => {
    expect(
      paneDeviceMetrics(
        { width: 801, height: 405, device_scale_factor: 1.8 },
        2,
      ),
    ).toEqual({
      width: 401,
      height: 203,
      device_scale_factor: 3.6,
    });
  });

  it.each([
    [{ width: 240, height: 360, device_scale_factor: 2 }, 5],
    [{ width: 4096, height: 900, device_scale_factor: 2 }, 0.25],
    [{ width: 720, height: 120, device_scale_factor: 1 }, 0.67],
    [{ width: 4096, height: 4095, device_scale_factor: 2 }, 1.5],
  ] as const)(
    "clamps only toward 100%% when %j at zoom %s exceeds limits",
    (pane, requested) => {
      const zoom = clampPaneZoom(pane, requested);
      expect(Math.abs(1 - zoom)).toBeLessThan(Math.abs(1 - requested));
      const {
        width,
        height,
        device_scale_factor: dsf,
      } = paneDeviceMetrics(pane, zoom);
      expect(Math.min(width, height)).toBeGreaterThanOrEqual(120);
      expect(Math.max(width, height)).toBeLessThanOrEqual(4096);
      expect(Math.max(width, height)).toBeLessThanOrEqual(
        6 * Math.min(width, height),
      );
      expect(Math.max(width, height) * dsf).toBeLessThanOrEqual(8192);
      expect(dsf).toBeGreaterThanOrEqual(0.25);
      expect(dsf).toBeLessThanOrEqual(10);
    },
  );
});
