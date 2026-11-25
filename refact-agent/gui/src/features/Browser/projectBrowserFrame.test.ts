import { describe, expect, it } from "vitest";
import type { ProjectBrowserPointerEvent } from "../../services/refact/browser";
import {
  framePosition,
  mergePointerSamples,
  POINTER_RELEASE_ATTEMPTS,
  PointerPressLedger,
  type PointerSample,
} from "./projectBrowserFrame";

const event = (
  phase: ProjectBrowserPointerEvent["phase"],
  x: number,
  buttons = 0,
  y = 0,
): ProjectBrowserPointerEvent => ({
  phase,
  x,
  y,
  button: phase === "move" && buttons === 0 ? "none" : "left",
  buttons,
  click_count: phase === "move" ? 0 : 1,
  t: x,
});

const sample = (
  phase: PointerSample["phase"],
  press: number | undefined,
  x = 10,
  buttons = phase === "down" ? 1 : 0,
): PointerSample => ({
  phase,
  x,
  y: 5,
  button: phase === "move" ? (buttons ? "left" : "none") : "left",
  buttons,
  click_count: phase === "move" ? 0 : 1,
  t: 1,
  modifiers: [],
  ...(press === undefined ? {} : { press }),
});

const phases = (events: readonly ProjectBrowserPointerEvent[]) =>
  events.map(({ phase, button, buttons }) => `${phase}:${button}:${buttons}`);

describe("PointerPressLedger", () => {
  it("posts a release only for the press the page holds", () => {
    const ledger = new PointerPressLedger();
    const down = ledger.reconcile([sample("down", 1)], 0);
    expect(phases(down)).toEqual(["down:left:1"]);
    ledger.settle(down, "sent");
    expect(ledger.reconcile([sample("up", 2)], 0)).toEqual([]);
    const up = ledger.reconcile([sample("up", 1)], 0);
    expect(phases(up)).toEqual(["up:left:0"]);
    ledger.settle(up, "sent");
    expect(ledger.pressed).toBe(false);
  });

  it("drops the release of a press the engine refused and masks the drag that followed", () => {
    const ledger = new PointerPressLedger();
    ledger.settle(ledger.reconcile([sample("down", 1)], 0), "refused");
    expect(
      phases(
        ledger.reconcile(
          [sample("move", undefined, 30, 1), sample("up", 1)],
          0,
        ),
      ),
    ).toEqual(["move:none:0"]);
  });

  it("sends an unconfirmed release before a newer press and never after it", () => {
    const ledger = new PointerPressLedger();
    ledger.settle(ledger.reconcile([sample("down", 1, 10)], 0), "sent");
    ledger.settle(ledger.reconcile([sample("up", 1, 10)], 0), "failed");
    expect(ledger.owed).toBe(true);
    const next = ledger.reconcile([sample("down", 2, 50)], 7);
    expect(next.map(({ phase, x, press }) => [phase, x, press])).toEqual([
      ["up", 10, 1],
      ["down", 50, 2],
    ]);
    ledger.settle(next, "sent");
    expect(ledger.reconcile([sample("up", 1, 10)], 0)).toEqual([]);
    expect(phases(ledger.reconcile([sample("up", 2, 50)], 0))).toEqual([
      "up:left:0",
    ]);
  });

  it("gives up an unconfirmed release after a few attempts", () => {
    const ledger = new PointerPressLedger();
    ledger.settle(ledger.reconcile([sample("down", 1)], 0), "sent");
    ledger.settle(ledger.reconcile([sample("up", 1)], 0), "refused");
    for (let attempt = 1; attempt < POINTER_RELEASE_ATTEMPTS; attempt += 1) {
      const retry = ledger.reconcile([], 0);
      expect(phases(retry)).toEqual(["up:left:0"]);
      ledger.settle(retry, "refused");
    }
    expect(ledger.reconcile([], 0)).toEqual([]);
    expect(ledger.pressed).toBe(false);
  });

  it("does not hold a press whose batch failed, since the engine releases it", () => {
    const ledger = new PointerPressLedger();
    ledger.settle(ledger.reconcile([sample("down", 1)], 0), "failed");
    expect(ledger.reconcile([sample("up", 1)], 0)).toEqual([]);
    expect(ledger.pressed).toBe(false);
  });

  it("owes the release of a release that was never posted, without counting an attempt", () => {
    const ledger = new PointerPressLedger();
    ledger.settle(ledger.reconcile([sample("down", 1)], 0), "sent");
    ledger.unsent([sample("up", 1)]);
    for (let attempt = 0; attempt < POINTER_RELEASE_ATTEMPTS; attempt += 1)
      ledger.unsent([sample("up", 1)]);
    expect(phases(ledger.reconcile([], 0))).toEqual(["up:left:0"]);
  });

  it("releases every held press when the view lets go", () => {
    const ledger = new PointerPressLedger();
    const right: PointerSample = {
      ...sample("down", 2),
      button: "right",
      buttons: 3,
    };
    ledger.settle(ledger.reconcile([sample("down", 1), right], 0), "sent");
    ledger.releaseAll();
    expect(phases(ledger.reconcile([], 0))).toEqual([
      "up:left:2",
      "up:right:0",
    ]);
  });
});

describe("mergePointerSamples", () => {
  it("collapses hover moves of two waiting batches to the latest", () => {
    expect(
      mergePointerSamples(
        [event("move", 1), event("move", 2)],
        [event("move", 3)],
        false,
      ),
    ).toEqual([event("move", 3)]);
  });

  it("keeps every event by refusing a merge over 16 events while the queue has room", () => {
    const path = Array.from({ length: 20 }, (_, i) => event("move", i + 1, 1));
    expect(
      mergePointerSamples(path.slice(0, 10), path.slice(10), false),
    ).toBeUndefined();
  });

  it("thins a full queue's path to 16 events and keeps its sharp corner", () => {
    const right = Array.from({ length: 12 }, (_, i) =>
      event("move", (i + 1) * 10, 1, 0),
    );
    const down = Array.from({ length: 12 }, (_, i) =>
      event("move", 120, 1, (i + 1) * 10),
    );
    const merged = mergePointerSamples(
      [event("down", 0, 1), ...right],
      [...down, event("up", 120)],
      true,
    );
    expect(merged).toHaveLength(16);
    expect(merged?.[0]).toEqual(event("down", 0, 1));
    expect(merged?.at(-1)).toEqual(event("up", 120));
    expect(merged).toContainEqual(event("move", 120, 1, 0));
  });

  it("refuses to merge when presses and releases alone exceed 16 events", () => {
    const clicks = Array.from({ length: 9 }, (_, i) => [
      event("down", i, 1),
      event("up", i),
    ]).flat();
    expect(
      mergePointerSamples(clicks.slice(0, 10), clicks.slice(10), true),
    ).toBeUndefined();
  });
});

describe("framePosition", () => {
  const frame = {
    width: 400,
    height: 200,
    viewport: { width: 800, height: 400, device_scale_factor: 1 },
  };
  const bounds = { left: 0, top: 0, width: 400, height: 200 };

  it("rejects points outside the frame unless asked to clamp them to its edge", () => {
    expect(framePosition(frame, bounds, 500, 100)).toBeNull();
    const clamped = framePosition(frame, bounds, 500, -20, true);
    expect(clamped?.x).toBeCloseTo(800, 2);
    expect(clamped?.x).toBeLessThan(800);
    expect(clamped?.y).toBe(0);
    expect(framePosition(frame, bounds, 100, 50, true)).toEqual({
      x: 200,
      y: 100,
    });
  });
});
