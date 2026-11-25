import { MAX_PANE_ASPECT, MAX_PANE_SIDE, MIN_PANE_SIDE } from "../browserPane";

export const BROWSER_ZOOM_STEPS = [
  0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1, 1.1, 1.25, 1.5, 1.75, 2, 2.5, 3, 4,
  5,
] as const;
export const DEFAULT_BROWSER_ZOOM = 1;
const MIN_ZOOM = BROWSER_ZOOM_STEPS[0];
const MAX_ZOOM = 5;
const MIN_DEVICE_SCALE_FACTOR = 0.25;
const MAX_DEVICE_SCALE_FACTOR = 10;
const MAX_RASTER_SIDE = 8192;

type Metrics = { width: number; height: number; device_scale_factor: number };
export type BrowserZoomAction = "in" | "out" | "reset";

export function stepBrowserZoom(zoom: number, action: BrowserZoomAction) {
  if (action === "reset") return DEFAULT_BROWSER_ZOOM;
  if (action === "in")
    return BROWSER_ZOOM_STEPS.find((step) => step > zoom) ?? MAX_ZOOM;
  for (let i = BROWSER_ZOOM_STEPS.length - 1; i >= 0; i -= 1)
    if (BROWSER_ZOOM_STEPS[i] < zoom) return BROWSER_ZOOM_STEPS[i];
  return MIN_ZOOM;
}

export function paneDeviceMetrics(pane: Metrics, zoom: number): Metrics {
  return {
    width: Math.round(pane.width / zoom),
    height: Math.round(pane.height / zoom),
    device_scale_factor: pane.device_scale_factor * zoom,
  };
}

function fitsPane({ width, height, device_scale_factor: scale }: Metrics) {
  const small = Math.min(width, height);
  const large = Math.max(width, height);
  return (
    small >= MIN_PANE_SIDE &&
    large <= MAX_PANE_SIDE &&
    large <= MAX_PANE_ASPECT * small &&
    scale >= MIN_DEVICE_SCALE_FACTOR &&
    scale <= MAX_DEVICE_SCALE_FACTOR &&
    large * scale <= MAX_RASTER_SIDE
  );
}

export function clampPaneZoom(pane: Metrics, requested: number) {
  let candidate = Number.isFinite(requested)
    ? Math.min(MAX_ZOOM, Math.max(MIN_ZOOM, requested))
    : DEFAULT_BROWSER_ZOOM;
  while (candidate !== DEFAULT_BROWSER_ZOOM) {
    if (fitsPane(paneDeviceMetrics(pane, candidate))) return candidate;
    candidate = stepBrowserZoom(
      candidate,
      candidate < DEFAULT_BROWSER_ZOOM ? "in" : "out",
    );
  }
  return DEFAULT_BROWSER_ZOOM;
}
