import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import type {
  KeyboardEvent,
  MouseEvent as ReactMouseEvent,
  MutableRefObject,
} from "react";
import type {
  ProjectBrowserEditCommand,
  ProjectBrowserKeyInput,
  ProjectBrowserModifier,
} from "../../services/refact/browser";
import {
  frameGeometry,
  framePosition,
  heldPointerButton,
  nextPointerPress,
  PointerBatcher,
  pointerButtonBit,
  type BrowserInput,
  type BrowserInputOutcome,
  type BrowserInputSink,
  type PointerBatch,
  type PointerButton,
} from "./projectBrowserFrame";
import {
  pageKeyValue,
  routeBrowserKey,
  type BrowserKeyAction,
  type BrowserKeyEvent,
} from "./shell/keyRouting";
import type { ShellContextMenuRequest } from "./shell/shellCommands";
import type { BrowserClipboardBridge } from "./shell/useClipboardBridge";
import {
  runBrowserKeyAction,
  useBrowserKeyContext,
} from "./shell/useShellShortcuts";
import type { DisplayedBrowserFrame } from "./useBrowserFrameStream";
import styles from "./ProjectBrowserTabSurface.module.css";

/** Ctrl+wheel (and trackpad pinch) pixels per zoom step; a line or page step zooms once. */
const ZOOM_WHEEL_STEP_PX = 100;
const WHEEL_LINE_PX = 16;
const MAX_WHEEL_DELTA = 10_000;

const MOUSE_BUTTONS: Partial<Record<number, PointerButton>> = {
  0: "left",
  1: "middle",
  2: "right",
};
const HELD_BUTTONS = ["left", "middle", "right"] as const;
const TRACKED_BUTTONS = HELD_BUTTONS.reduce(
  (mask, button) => mask | pointerButtonBit(button),
  0,
);

type Modifiers = Pick<
  MouseEvent,
  "altKey" | "ctrlKey" | "metaKey" | "shiftKey"
>;
type Point = { x: number; y: number };
type LiveFrame = {
  frame: DisplayedBrowserFrame;
  disabled: boolean;
  onInput: BrowserInputSink;
  readSpatialEpoch: () => number | undefined;
  spatialBlocked: boolean;
  /** Spatial input is queued against this frame and waits for its next same-geometry token. */
  holding: () => boolean;
};

function eventModifiers(event: Modifiers): ProjectBrowserModifier[] {
  const modifiers: ProjectBrowserModifier[] = [];
  if (event.altKey) modifiers.push("Alt");
  if (event.ctrlKey) modifiers.push("Ctrl");
  if (event.metaKey) modifiers.push("Meta");
  if (event.shiftKey) modifiers.push("Shift");
  return modifiers;
}

function keyInput(
  event: globalThis.KeyboardEvent,
  extra: Partial<ProjectBrowserKeyInput> = {},
): ProjectBrowserKeyInput | undefined {
  const key = pageKeyValue(event);
  if (key === undefined) return undefined;
  return {
    kind: "key",
    key,
    modifiers: eventModifiers(event),
    ...(event.code ? { code: event.code.slice(0, 32) } : {}),
    ...(event.location ? { location: event.location } : {}),
    ...(event.repeat ? { auto_repeat: true } : {}),
    ...extra,
  };
}

const copyKey = (event: globalThis.KeyboardEvent): BrowserKeyEvent => ({
  key: event.key,
  code: event.code,
  altKey: event.altKey,
  ctrlKey: event.ctrlKey,
  metaKey: event.metaKey,
  shiftKey: event.shiftKey,
  repeat: event.repeat,
});

const eventTime = (event: { timeStamp: number }) => Math.round(event.timeStamp);

const frameDocument = (frame: DisplayedBrowserFrame) =>
  JSON.stringify([
    frame.runtime_id,
    frame.tab_id,
    frame.url,
    frame.spatial_revision,
  ]);

/** The shell acts on a page-first key only when the page saw it and did not prevent it, or never got it. */
function pageDeclined(outcome: BrowserInputOutcome | undefined) {
  if (!outcome) return true;
  if (outcome.status === "sent") return outcome.defaultPrevented !== true;
  return outcome.status !== "failed";
}

/**
 * Pointer input v2 for one frame: a press starts a drag that follows the pointer outside the frame (clamped to
 * its edge) until every button is released. Each press gets an id so its release can be matched by the input
 * queue, which posts a release only for the press the page holds. Blur, a hidden window and unmount let go of
 * every button through the queue's release-only path.
 */
function createPointerInput(live: MutableRefObject<LiveFrame>) {
  let drag:
    | { buttons: number; last: Point; presses: Map<PointerButton, number> }
    | undefined;

  const deliver = (batch: PointerBatch) => {
    const { frame, onInput } = live.current;
    void onInput({
      runtime_id: frame.runtime_id,
      tab_id: frame.tab_id,
      ...(frame.spatial_revision
        ? { spatial_revision: frame.spatial_revision }
        : {}),
      kind: "pointer_samples",
      modifiers: batch.modifiers,
      samples: batch.samples,
    });
  };
  const batcher = new PointerBatcher(deliver);

  const position = (clientX: number, clientY: number, clamp = false) => {
    const { frame, readSpatialEpoch, spatialBlocked, holding } = live.current;
    if (!holding() && (spatialBlocked || readSpatialEpoch() === undefined))
      return null;
    return framePosition(
      frame,
      frame.image.getBoundingClientRect(),
      clientX,
      clientY,
      clamp,
    );
  };

  const release = (event: MouseEvent, only: number) => {
    if (!drag) return;
    const held = drag;
    for (const button of HELD_BUTTONS) {
      const bit = pointerButtonBit(button);
      if (!(held.buttons & bit) || !(only & bit)) continue;
      held.buttons &= ~bit;
      const press = held.presses.get(button);
      held.presses.delete(button);
      batcher.push({
        phase: "up",
        ...held.last,
        button,
        buttons: held.buttons,
        click_count: Math.max(1, event.detail),
        t: eventTime(event),
        modifiers: eventModifiers(event),
        press,
      });
    }
    if (held.buttons === 0) stop();
  };
  const move = (event: MouseEvent) => {
    const held = drag;
    if (!held) return;
    const lost = held.buttons & ~event.buttons;
    if (lost) release(event, lost);
    if (held.buttons === 0) return;
    const point = position(event.clientX, event.clientY, true);
    if (!point) return;
    held.last = point;
    batcher.push({
      phase: "move",
      ...point,
      button: heldPointerButton(held.buttons),
      buttons: held.buttons,
      click_count: 0,
      t: eventTime(event),
      modifiers: eventModifiers(event),
    });
  };
  const up = (event: MouseEvent) => {
    const button = MOUSE_BUTTONS[event.button];
    if (!drag || !button || !(drag.buttons & pointerButtonBit(button))) return;
    event.preventDefault();
    const point = position(event.clientX, event.clientY, true);
    if (point) drag.last = point;
    release(event, pointerButtonBit(button));
  };
  function stop() {
    drag = undefined;
    window.removeEventListener("mousemove", move, true);
    window.removeEventListener("mouseup", up, true);
  }
  const letGo = () => {
    batcher.flush();
    stop();
    const { frame, onInput } = live.current;
    void onInput({
      runtime_id: frame.runtime_id,
      tab_id: frame.tab_id,
      kind: "pointer_release",
    });
  };

  return {
    batcher,
    position,
    down(event: MouseEvent, button: PointerButton) {
      const point = position(event.clientX, event.clientY);
      if (!point) return false;
      const buttons =
        (drag?.buttons ?? 0) |
        (event.buttons & TRACKED_BUTTONS) |
        pointerButtonBit(button);
      if (!drag) {
        window.addEventListener("mousemove", move, true);
        window.addEventListener("mouseup", up, true);
      }
      const press = nextPointerPress();
      const presses = drag?.presses ?? new Map<PointerButton, number>();
      presses.set(button, press);
      drag = { buttons, last: point, presses };
      batcher.push({
        phase: "down",
        ...point,
        button,
        buttons,
        click_count: Math.max(1, event.detail),
        t: eventTime(event),
        modifiers: eventModifiers(event),
        press,
      });
      return true;
    },
    hover(event: MouseEvent) {
      if (drag) return;
      const point = position(event.clientX, event.clientY);
      if (!point) return;
      batcher.push({
        phase: "move",
        ...point,
        button: "none",
        buttons: 0,
        click_count: 0,
        t: eventTime(event),
        modifiers: eventModifiers(event),
      });
    },
    letGo,
    dispose() {
      letGo();
      batcher.dispose();
    },
  };
}

export function BrowserTabFrame({
  frame,
  disabled,
  keepInputFocus = false,
  holdable = false,
  readSpatialHoldable,
  inputPaused = false,
  inputStatusId,
  readSpatialEpoch,
  onRecoverSpatialInput,
  onInput,
  onClaim,
  onContextMenu,
  clipboard,
}: {
  frame: DisplayedBrowserFrame;
  disabled: boolean;
  keepInputFocus?: boolean;
  holdable?: boolean;
  readSpatialHoldable?: () => boolean;
  inputPaused?: boolean;
  inputStatusId?: string;
  readSpatialEpoch: () => number | undefined;
  onRecoverSpatialInput?: () => void;
  onInput: BrowserInputSink;
  onClaim?: () => void;
  onContextMenu?: (request: ShellContextMenuRequest) => boolean;
  clipboard: BrowserClipboardBridge;
}) {
  const keys = useBrowserKeyContext();
  const blocked = disabled || inputPaused;
  const readOnly = inputPaused || (disabled && keepInputFocus);
  const spatialBlocked = blocked || !frame.spatial_input;
  const claim =
    (frame.display === "other_view" || frame.display === "claiming") &&
    onClaim &&
    !blocked
      ? onClaim
      : undefined;
  const claimedPress = useRef(false);
  const holder = useRef<HTMLDivElement>(null);
  const sink = useRef<HTMLTextAreaElement>(null);
  const composing = useRef(false);
  const committed = useRef<string>();
  const escaped = useRef(false);
  const plainPaste = useRef(false);
  const zoomDelta = useRef(0);
  const mounted = useRef(true);
  const focusSession = useRef(0);
  const holdableFrame =
    holdable && !inputPaused && frame.spatial_input && !claim;
  const holding = useCallback(
    () => holdableFrame && readSpatialHoldable?.() === true,
    [holdableFrame, readSpatialHoldable],
  );
  const live = useRef<LiveFrame>({
    frame,
    disabled,
    onInput,
    readSpatialEpoch,
    spatialBlocked,
    holding,
  });
  live.current = {
    frame,
    disabled,
    onInput,
    readSpatialEpoch,
    spatialBlocked,
    holding,
  };
  const geometry = frameGeometry(frame);
  const inputClosed = spatialBlocked && !holdableFrame;
  const [pointer] = useState(() => createPointerInput(live));
  const { batcher } = pointer;

  const clearDraft = () => {
    if (sink.current) sink.current.value = "";
    composing.current = false;
    committed.current = undefined;
  };
  useLayoutEffect(() => {
    if (blocked) clearDraft();
    if (disabled) focusSession.current += 1;
  }, [blocked, disabled]);
  useLayoutEffect(() => {
    batcher.discardStale();
  }, [
    batcher,
    inputClosed,
    geometry,
    frame.runtime_id,
    frame.tab_id,
    frame.url,
  ]);

  useLayoutEffect(() => {
    const element = holder.current;
    if (!element) return;
    const image = frame.image;
    image.className = styles.frame;
    image.alt = "Browser page";
    image.draggable = false;
    element.replaceChildren(image);
  }, [frame]);

  useEffect(() => {
    mounted.current = true;
    const release = () => {
      pointer.letGo();
      escaped.current = false;
      plainPaste.current = false;
      zoomDelta.current = 0;
    };
    const hidden = () => {
      if (document.visibilityState === "hidden") release();
    };
    window.addEventListener("blur", release);
    document.addEventListener("visibilitychange", hidden);
    return () => {
      mounted.current = false;
      window.removeEventListener("blur", release);
      document.removeEventListener("visibilitychange", hidden);
      pointer.dispose();
    };
  }, [pointer]);

  const { bus } = keys;
  useLayoutEffect(() => {
    const element = holder.current;
    const wheel = (event: WheelEvent) => {
      if (event.ctrlKey) event.preventDefault();
      if (claim) {
        event.preventDefault();
        claim();
        return;
      }
      if (!holding() && (spatialBlocked || readSpatialEpoch() === undefined)) {
        if (!blocked && !event.ctrlKey && !event.metaKey)
          onRecoverSpatialInput?.();
        return;
      }
      const point = framePosition(
        frame,
        frame.image.getBoundingClientRect(),
        event.clientX,
        event.clientY,
      );
      if (!point) return;
      if (event.ctrlKey) {
        const step =
          event.deltaMode === 0
            ? (Math.sign(zoomDelta.current) === Math.sign(event.deltaY)
                ? zoomDelta.current
                : 0) + event.deltaY
            : Math.sign(event.deltaY) * ZOOM_WHEEL_STEP_PX;
        if (Math.abs(step) < ZOOM_WHEEL_STEP_PX) {
          zoomDelta.current = step;
          return;
        }
        zoomDelta.current = 0;
        batcher.flush();
        bus?.dispatch(step < 0 ? "zoomIn" : "zoomOut");
        return;
      }
      event.preventDefault();
      batcher.flush();
      const scale =
        event.deltaMode === 1
          ? WHEEL_LINE_PX
          : event.deltaMode === 2
            ? frame.viewport.height
            : 1;
      const delta = (value: number) =>
        Math.min(MAX_WHEEL_DELTA, Math.max(-MAX_WHEEL_DELTA, value * scale));
      const modifiers = eventModifiers(event);
      void onInput({
        runtime_id: frame.runtime_id,
        tab_id: frame.tab_id,
        spatial_revision: frame.spatial_revision,
        kind: "wheel",
        ...point,
        dx: delta(event.deltaX),
        dy: delta(event.deltaY),
        ...(modifiers.length > 0 ? { modifiers } : {}),
      });
    };
    element?.addEventListener("wheel", wheel, { passive: false });
    return () => element?.removeEventListener("wheel", wheel);
  }, [
    spatialBlocked,
    holding,
    blocked,
    frame,
    onInput,
    onRecoverSpatialInput,
    readSpatialEpoch,
    claim,
    batcher,
    bus,
  ]);

  const fence = { runtime_id: frame.runtime_id, tab_id: frame.tab_id };
  const send = (request: BrowserInput) => {
    batcher.flush();
    return onInput(request);
  };

  const mouseDown = (event: ReactMouseEvent<HTMLDivElement>) => {
    if (claimedPress.current) {
      claimedPress.current = false;
      return;
    }
    const button = MOUSE_BUTTONS[event.button];
    if (!button || button === "right") return;
    if (!pointer.down(event.nativeEvent, button)) return;
    event.preventDefault();
    if (!disabled) sink.current?.focus({ preventScroll: true });
  };

  const contextMenu = (event: ReactMouseEvent<HTMLDivElement>) => {
    event.preventDefault();
    if (claim) return;
    const point = pointer.position(event.clientX, event.clientY);
    if (!point) return;
    if (!disabled) sink.current?.focus({ preventScroll: true });
    batcher.flush();
    const modifiers = eventModifiers(event);
    if (
      onContextMenu?.({
        ...point,
        clientX: event.clientX,
        clientY: event.clientY,
        modifiers,
        source: "pointer",
        ...(frame.spatial_revision
          ? { spatial_revision: frame.spatial_revision }
          : {}),
      })
    )
      return;
    const t = eventTime(event);
    const press = nextPointerPress();
    for (const phase of ["down", "up"] as const)
      batcher.push({
        phase,
        ...point,
        button: "right",
        buttons: phase === "down" ? pointerButtonBit("right") : 0,
        click_count: 1,
        t,
        modifiers,
        press,
      });
  };

  const keyboardContextMenu = () => {
    if (!onContextMenu || claim) return false;
    const bounds = frame.image.getBoundingClientRect();
    return onContextMenu({
      x: frame.viewport.width / 2,
      y: frame.viewport.height / 2,
      clientX: bounds.left + bounds.width / 2,
      clientY: bounds.top + bounds.height / 2,
      modifiers: [],
      source: "keyboard",
      ...(frame.spatial_revision
        ? { spatial_revision: frame.spatial_revision }
        : {}),
    });
  };

  const sendText = (text: string) => {
    if (claim) claim();
    else if (!blocked && text) void send({ ...fence, kind: "text", text });
  };
  const sendKey = (
    event: globalThis.KeyboardEvent,
    commands?: ProjectBrowserEditCommand[],
  ) => {
    if (inputPaused) return;
    if (claim) {
      claim();
      return;
    }
    const request = keyInput(event, commands ? { commands } : {});
    if (request) void send({ ...fence, ...request });
  };

  /** The shell acts on a page-first key only while the page, its document and the focus (never blurred since) are still where it was pressed. */
  const pageFirst = (
    native: globalThis.KeyboardEvent,
    action: BrowserKeyAction,
  ) => {
    const key = copyKey(native);
    const replay = action !== "workspace" || !native.repeat;
    const request = keyInput(native, { report_default_prevented: true });
    if (inputPaused || claim !== undefined || !request) {
      if (replay) runBrowserKeyAction(bus, action, key);
      return;
    }
    const origin = frameDocument(frame);
    const session = focusSession.current;
    void Promise.resolve(send({ ...fence, ...request })).then((outcome) => {
      const current = live.current;
      if (
        !replay ||
        !pageDeclined(outcome) ||
        !mounted.current ||
        current.disabled ||
        frameDocument(current.frame) !== origin ||
        focusSession.current !== session ||
        document.activeElement !== sink.current
      )
        return;
      runBrowserKeyAction(bus, action, key);
    });
  };

  const keyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    const native = event.nativeEvent;
    if (disabled || native.isComposing || composing.current) return;
    committed.current = undefined;
    const afterEscape = escaped.current;
    escaped.current = event.key === "Escape";
    plainPaste.current = false;
    const decision = routeBrowserKey(native, {
      platform: keys.platform,
      host: keys.host,
      focus: "page",
      afterEscape,
    });
    if (decision.route === "host") return;
    if (decision.route === "page") {
      if (decision.delivery === "text" || decision.delivery === "none") return;
      if (
        decision.delivery === "clipboard" &&
        (decision.clipboard === "paste" ||
          decision.clipboard === "pastePlainText")
      ) {
        plainPaste.current = decision.clipboard === "pastePlainText";
        event.stopPropagation();
        return;
      }
    }
    event.preventDefault();
    event.stopPropagation();
    batcher.flush();
    if (decision.route === "shell") {
      const { command } = decision;
      if (command === null) return;
      const handled =
        command === "contextMenu"
          ? keyboardContextMenu()
          : runBrowserKeyAction(bus, command, native);
      if (!handled) sendKey(native);
      return;
    }
    if (decision.route === "page_first") {
      if (decision.action === null) sendKey(native);
      else pageFirst(native, decision.action);
      return;
    }
    if (decision.delivery === "clipboard") {
      const action = decision.clipboard;
      if (blocked || (action !== "copy" && action !== "cut")) return;
      if (claim) claim();
      else clipboard.copy(action);
      return;
    }
    if (decision.delivery === "key") sendKey(native, decision.commands);
  };

  return (
    <>
      <div
        className={styles.frameHolder}
        ref={holder}
        onPointerEnter={onRecoverSpatialInput}
        onPointerDown={() => {
          if (!claim) {
            if (
              !blocked &&
              (spatialBlocked || readSpatialEpoch() === undefined)
            )
              onRecoverSpatialInput?.();
            return;
          }
          claimedPress.current = true;
          claim();
        }}
        onPointerUp={() => {
          claimedPress.current = false;
        }}
        onPointerCancel={() => {
          claimedPress.current = false;
        }}
        onMouseDown={mouseDown}
        onMouseMove={(event) => {
          if (!claim) pointer.hover(event.nativeEvent);
        }}
        onAuxClick={(event) => event.preventDefault()}
        onContextMenu={contextMenu}
      />
      <textarea
        data-browser-page-input
        ref={sink}
        aria-label="Browser page input"
        aria-describedby={inputStatusId}
        aria-disabled={readOnly || undefined}
        className={styles.inputSink}
        disabled={disabled && !keepInputFocus}
        readOnly={readOnly}
        tabIndex={disabled && keepInputFocus ? -1 : undefined}
        rows={1}
        autoCapitalize="off"
        autoComplete="off"
        spellCheck={false}
        onFocus={onRecoverSpatialInput}
        onBlur={() => {
          focusSession.current += 1;
          clearDraft();
        }}
        onKeyDown={keyDown}
        onContextMenu={(event) => event.preventDefault()}
        onCompositionStart={() => {
          if (blocked) return;
          composing.current = true;
          committed.current = undefined;
        }}
        onCompositionEnd={(event) => {
          if (!composing.current) return;
          composing.current = false;
          committed.current = event.data;
          event.currentTarget.value = "";
          sendText(event.data);
        }}
        onInput={(event) => {
          const native = event.nativeEvent as InputEvent;
          if (composing.current || native.isComposing) return;
          const value = event.currentTarget.value;
          event.currentTarget.value = "";
          const duplicate =
            (native.inputType === "insertFromComposition" ||
              native.inputType === "insertCompositionText") &&
            value === committed.current;
          committed.current = undefined;
          if (!duplicate) sendText(value);
        }}
        onPaste={(event) => {
          event.preventDefault();
          event.stopPropagation();
          clearDraft();
          const plain = plainPaste.current;
          plainPaste.current = false;
          if (blocked) return;
          if (claim) {
            claim();
            return;
          }
          const text = event.clipboardData.getData("text/plain");
          const html = plain ? "" : event.clipboardData.getData("text/html");
          if (!text && !html) return;
          batcher.flush();
          void clipboard.paste({ text, ...(html ? { html } : {}) });
        }}
      />
    </>
  );
}
