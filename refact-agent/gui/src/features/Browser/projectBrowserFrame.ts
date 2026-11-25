import {
  PROJECT_BROWSER_POINTER_EVENTS_MAX,
  type ProjectBrowserFrame,
  type ProjectBrowserInputFence,
  type ProjectBrowserInputRequest,
  type ProjectBrowserModifier,
  type ProjectBrowserPointerEvent,
} from "../../services/refact/browser";

/** Where `clientX/Y` falls on the page, in CSS pixels; `clamp` pins points outside the frame to its edge. */
export function framePosition(
  frame: Pick<ProjectBrowserFrame, "width" | "height" | "viewport">,
  bounds: Pick<DOMRect, "left" | "top" | "width" | "height">,
  clientX: number,
  clientY: number,
  clamp = false,
) {
  const scale = Math.min(
    bounds.width / frame.width,
    bounds.height / frame.height,
  );
  const width = frame.width * scale;
  const height = frame.height * scale;
  let x = clientX - bounds.left - (bounds.width - width) / 2;
  let y = clientY - bounds.top - (bounds.height - height) / 2;
  if (width <= 0 || height <= 0) return null;
  if (clamp) {
    x = Math.min(Math.max(x, 0), width * EDGE);
    y = Math.min(Math.max(y, 0), height * EDGE);
  }
  if (x < 0 || x >= width || y < 0 || y >= height) return null;
  return {
    x: (x / width) * frame.viewport.width,
    y: (y / height) * frame.viewport.height,
  };
}

const EDGE = 1 - 1e-6;

/**
 * How one queued input ended: `dropped` was never posted, `refused` was posted and refused by the engine
 * before anything was dispatched, `failed` was posted and may have been applied in part.
 */
export type BrowserInputOutcome =
  | { status: "sent"; defaultPrevented?: boolean | null }
  | { status: "dropped" }
  | { status: "refused" }
  | { status: "failed" };

export type PointerButton = Exclude<
  ProjectBrowserPointerEvent["button"],
  "none"
>;

export type PointerSample = ProjectBrowserPointerEvent & {
  modifiers: ProjectBrowserModifier[];
  /** The press a down starts and its up ends. */
  press?: number;
};

/** Pointer input as the frame produces it; the input queue turns it into `/input` pointer events when it is sent. */
export type BrowserPointerInput = ProjectBrowserInputFence & {
  kind: "pointer_samples";
  spatial_revision?: string;
  modifiers: ProjectBrowserModifier[];
  samples: PointerSample[];
};

/** Releases every button the page holds for this view (blur, hidden window, unmount). */
export type BrowserPointerRelease = ProjectBrowserInputFence & {
  kind: "pointer_release";
};

export type BrowserInput =
  | ProjectBrowserInputRequest
  | BrowserPointerInput
  | BrowserPointerRelease;

export type BrowserInputSink = (
  input: BrowserInput,
) => Promise<BrowserInputOutcome> | undefined;

let lastPress = 0;
export const nextPointerPress = () => (lastPress += 1);

/** How long spatial input made against a stale or refreshing frame waits for the next same-geometry frame. */
export const SPATIAL_HOLD_MS = 500;

/**
 * What maps a pointer position to page coordinates: the CSS viewport and the raster's aspect ratio (the raster
 * size itself does not matter; a capture can come at CSS or device pixels).
 */
export const frameGeometry = (frame: {
  width: number;
  height: number;
  viewport: { width: number; height: number; device_scale_factor: number };
}) =>
  JSON.stringify([
    frame.viewport.width,
    frame.viewport.height,
    Math.fround(frame.viewport.device_scale_factor),
    Math.round((100 * frame.width) / frame.height),
  ]);

export type PointerBatch = {
  modifiers: ProjectBrowserModifier[];
  samples: PointerSample[];
};

/** Moves while a button is held are kept only when they are at least this far from the last kept point. */
export const POINTER_PATH_MIN_PX = 2;
const POINTER_PENDING_MAX = 64;

const BUTTON_BITS = { none: 0, left: 1, right: 2, middle: 4 } as const;

export function pointerButtonBit(button: ProjectBrowserPointerEvent["button"]) {
  return BUTTON_BITS[button];
}

export function heldPointerButton(
  buttons: number,
): ProjectBrowserPointerEvent["button"] {
  if (buttons & 1) return "left";
  if (buttons & 4) return "middle";
  if (buttons & 2) return "right";
  return "none";
}

const sameModifiers = (
  a: readonly ProjectBrowserModifier[],
  b: readonly ProjectBrowserModifier[],
) => a.length === b.length && a.every((modifier, i) => modifier === b[i]);

/**
 * Collects pointer events for one animation frame: hover moves coalesce to the latest, the path of a held
 * button is kept (decimated to POINTER_PATH_MIN_PX), presses and releases are never dropped. A flush hands
 * the events over in batches of at most PROJECT_BROWSER_POINTER_EVENTS_MAX with one set of modifiers.
 */
export class PointerBatcher {
  private pending: PointerSample[] = [];
  private frame: number | undefined;
  private lastHeld: { x: number; y: number } | undefined;

  constructor(
    private readonly deliver: (batch: PointerBatch) => void,
    private readonly requestFrame: (callback: () => void) => number = (
      callback,
    ) => requestAnimationFrame(callback),
    private readonly cancelFrame: (handle: number) => void = (handle) => {
      cancelAnimationFrame(handle);
    },
  ) {}

  push(sample: PointerSample) {
    const last = this.pending.at(-1);
    if (sample.phase === "move" && sample.buttons === 0) {
      if (last?.phase === "move" && last.buttons === 0)
        this.pending[this.pending.length - 1] = sample;
      else this.pending.push(sample);
    } else if (sample.phase === "move") {
      if (
        this.lastHeld &&
        Math.hypot(sample.x - this.lastHeld.x, sample.y - this.lastHeld.y) <
          POINTER_PATH_MIN_PX
      )
        return;
      this.lastHeld = { x: sample.x, y: sample.y };
      if (
        this.pending.length >= POINTER_PENDING_MAX &&
        last?.phase === "move" &&
        last.buttons !== 0
      )
        this.pending[this.pending.length - 1] = sample;
      else this.pending.push(sample);
    } else {
      this.lastHeld =
        sample.buttons !== 0 ? { x: sample.x, y: sample.y } : undefined;
      this.pending.push(sample);
    }
    this.frame ??= this.requestFrame(() => {
      this.frame = undefined;
      this.flush();
    });
  }

  /** Hands every pending event over now (before a key, wheel or menu so the order is kept). */
  flush() {
    if (this.frame !== undefined) this.cancelFrame(this.frame);
    this.frame = undefined;
    while (this.pending.length > 0) {
      const { modifiers } = this.pending[0];
      let count = 1;
      while (
        count < PROJECT_BROWSER_POINTER_EVENTS_MAX &&
        count < this.pending.length &&
        sameModifiers(this.pending[count].modifiers, modifiers)
      )
        count += 1;
      this.deliver({ modifiers, samples: this.pending.splice(0, count) });
    }
  }

  /** The frame under the pointer changed: presses and moves seen on the old one are not sent; releases are. */
  discardStale() {
    this.pending = this.pending.filter((sample) => sample.phase === "up");
    this.lastHeld = undefined;
  }

  dispose() {
    if (this.frame !== undefined) this.cancelFrame(this.frame);
    this.frame = undefined;
    this.pending = [];
  }
}

const isMove = (event: ProjectBrowserPointerEvent | undefined) =>
  event?.phase === "move";

function deviation(
  before: ProjectBrowserPointerEvent,
  point: ProjectBrowserPointerEvent,
  after: ProjectBrowserPointerEvent,
) {
  const dx = after.x - before.x;
  const dy = after.y - before.y;
  const length = Math.hypot(dx, dy);
  if (length === 0) return Math.hypot(point.x - before.x, point.y - before.y);
  return (
    Math.abs(dx * (before.y - point.y) - dy * (before.x - point.x)) / length
  );
}

/**
 * Joins two waiting pointer batches into one of at most PROJECT_BROWSER_POINTER_EVENTS_MAX events; hover moves
 * collapse to the latest. A longer result is refused (the new batch is queued as its own chunk) unless the
 * queue is `full`: then the moves whose removal bends the path least are dropped, so corners survive.
 * Presses and releases are never dropped; undefined when they alone do not fit.
 */
export function mergePointerSamples<T extends ProjectBrowserPointerEvent>(
  first: readonly T[],
  second: readonly T[],
  full: boolean,
) {
  const events: T[] = [];
  for (const event of [...first, ...second]) {
    const last = events.at(-1);
    if (
      event.phase === "move" &&
      event.buttons === 0 &&
      last?.phase === "move" &&
      last.buttons === 0
    )
      events[events.length - 1] = event;
    else events.push(event);
  }
  if (events.length <= PROJECT_BROWSER_POINTER_EVENTS_MAX) return events;
  if (!full) return undefined;
  while (events.length > PROJECT_BROWSER_POINTER_EVENTS_MAX) {
    let flattest = -1;
    let least = Infinity;
    for (let index = 1; index < events.length - 1; index += 1) {
      const [before, point, after] = events.slice(index - 1, index + 2);
      if (!isMove(before) || !isMove(point) || !isMove(after)) continue;
      const cost = deviation(before, point, after);
      if (cost < least) {
        least = cost;
        flattest = index;
      }
    }
    if (flattest < 0) return undefined;
    events.splice(flattest, 1);
  }
  return events;
}

/** A pointer event as it is posted, with the press it belongs to (stripped before sending). */
export type LedgerEvent = ProjectBrowserPointerEvent & { press?: number };

type HeldPress = {
  press: number;
  x: number;
  y: number;
  /** The user released it, but the page has not confirmed the release yet. */
  owed: boolean;
  attempts: number;
};

/** How often a release is sent before the engine's own cleanup (10 s after the last pointer event) is left to it. */
export const POINTER_RELEASE_ATTEMPTS = 3;

export const ledgerWireEvent = ({
  phase,
  x,
  y,
  button,
  buttons,
  click_count,
  t,
}: LedgerEvent): ProjectBrowserPointerEvent => ({
  phase,
  x,
  y,
  button,
  buttons,
  click_count,
  t,
});

/**
 * The buttons the page holds for one view, by press. Pointer input is reconciled against it when it is sent:
 * a release goes out only for the press the page holds (a release whose press was refused or never sent is
 * dropped, and a late release can never end a newer press), releases the page has not confirmed are sent
 * again first, and `buttons` masks describe what the page holds.
 */
export class PointerPressLedger {
  private held = new Map<PointerButton, HeldPress>();

  get owed() {
    return [...this.held.values()].some((press) => press.owed);
  }

  get pressed() {
    return this.held.size > 0;
  }

  clear() {
    this.held.clear();
  }

  private static mask(held: ReadonlyMap<PointerButton, unknown>) {
    let mask = 0;
    for (const button of held.keys()) mask |= pointerButtonBit(button);
    return mask;
  }

  private static release(
    held: Map<PointerButton, HeldPress>,
    button: PointerButton,
    press: HeldPress,
    t: number,
  ): LedgerEvent {
    held.delete(button);
    return {
      phase: "up",
      x: press.x,
      y: press.y,
      button,
      buttons: PointerPressLedger.mask(held),
      click_count: 1,
      t,
      press: press.press,
    };
  }

  /** The events to post for `samples`, in order: unconfirmed releases first, then what still applies. */
  reconcile(samples: readonly PointerSample[], now: number): LedgerEvent[] {
    const local = new Map(this.held);
    const events: LedgerEvent[] = [];
    for (const [button, press] of [...local])
      if (press.owed)
        events.push(PointerPressLedger.release(local, button, press, now));
    for (const sample of samples) {
      const { modifiers: _modifiers, press, ...event } = sample;
      if (sample.phase === "move") {
        const buttons = sample.buttons & PointerPressLedger.mask(local);
        events.push({ ...event, buttons, button: heldPointerButton(buttons) });
        continue;
      }
      if (sample.button === "none" || press === undefined) continue;
      const button = sample.button;
      const current = local.get(button);
      if (sample.phase === "down") {
        if (current)
          events.push(
            PointerPressLedger.release(local, button, current, sample.t),
          );
        local.set(button, {
          press,
          x: sample.x,
          y: sample.y,
          owed: false,
          attempts: 0,
        });
        events.push({
          ...event,
          buttons: PointerPressLedger.mask(local),
          press,
        });
      } else if (current?.press === press) {
        local.delete(button);
        events.push({
          ...event,
          buttons: PointerPressLedger.mask(local),
          press,
        });
      }
    }
    return events;
  }

  /** The view lets go of every button (blur, hidden window, unmount): each press the page holds is owed. */
  releaseAll() {
    for (const press of this.held.values()) press.owed = true;
  }

  /**
   * Records how posted events ended. A sent press is held and a sent release ends it. A press that was refused or
   * failed is not held (the engine releases what a failed batch pressed). A release that was not confirmed stays
   * owed for a few attempts; the engine drops a release of a button it does not hold.
   */
  settle(
    events: readonly LedgerEvent[],
    outcome: "sent" | "refused" | "failed",
  ) {
    for (const event of events) {
      if (event.button === "none" || event.press === undefined) {
        if (event.phase === "move" && outcome === "sent")
          for (const press of this.held.values())
            if (!press.owed) {
              press.x = event.x;
              press.y = event.y;
            }
        continue;
      }
      const current = this.held.get(event.button);
      if (event.phase === "down") {
        if (outcome === "sent")
          this.held.set(event.button, {
            press: event.press,
            x: event.x,
            y: event.y,
            owed: false,
            attempts: 0,
          });
        continue;
      }
      if (!current || current.press !== event.press) continue;
      if (outcome === "sent") this.held.delete(event.button);
      else this.owe(event.button, current, true);
    }
  }

  /** Samples that were never posted: their releases are still owed; their presses never happened. */
  unsent(samples: readonly PointerSample[]) {
    for (const sample of samples) {
      if (sample.phase !== "up" || sample.button === "none") continue;
      const current = this.held.get(sample.button);
      if (current && current.press === sample.press)
        this.owe(sample.button, current, false);
    }
  }

  private owe(button: PointerButton, press: HeldPress, attempted: boolean) {
    press.owed = true;
    if (attempted) press.attempts += 1;
    if (press.attempts >= POINTER_RELEASE_ATTEMPTS) this.held.delete(button);
  }
}
