export const MAX_PANE_ASPECT = 6;
export const MIN_PANE_SIDE = 120;
export const MAX_PANE_SIDE = 4096;

export type PaneBounds = { width: number; height: number };

const side = (value: number, bound: number) =>
  Math.min(
    MAX_PANE_SIDE,
    Math.max(
      MIN_PANE_SIDE,
      Math.round(bound > 0 ? Math.min(value, bound) : value),
    ),
  );

export function clampPaneSize(
  width: number,
  height: number,
  bounds: PaneBounds,
) {
  const clamped = {
    width: side(width, bounds.width),
    height: side(height, bounds.height),
  };
  if (clamped.width > clamped.height * MAX_PANE_ASPECT)
    clamped.width = clamped.height * MAX_PANE_ASPECT;
  else if (clamped.height > clamped.width * MAX_PANE_ASPECT)
    clamped.height = clamped.width * MAX_PANE_ASPECT;
  return clamped;
}

export function newBrowserViewerId() {
  return Array.from(crypto.getRandomValues(new Uint8Array(16)), (byte) =>
    byte.toString(16).padStart(2, "0"),
  ).join("");
}
