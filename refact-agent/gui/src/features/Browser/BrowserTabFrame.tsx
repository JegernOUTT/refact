import { useLayoutEffect, useRef } from "react";
import type { KeyboardEvent, MouseEvent } from "react";
import type {
  ProjectBrowserInputFence,
  ProjectBrowserInputRequest,
  ProjectBrowserModifier,
} from "../../services/refact/browser";
import { framePosition } from "./projectBrowserFrame";
import type { DisplayedBrowserFrame } from "./useBrowserFrameStream";
import styles from "./ProjectBrowserTabSurface.module.css";

const MAX_TEXT_SCALARS = 8192;
const MAX_BODY_BYTES = 64 * 1024;
const utf8 = new TextEncoder();

function boundedPaste(fence: ProjectBrowserInputFence, text: string) {
  const scalars: string[] = [];
  for (const scalar of text) {
    const unit = scalar.charCodeAt(0);
    if (scalar.length === 1 && unit >= 0xd800 && unit <= 0xdfff) break;
    scalars.push(scalar);
    if (scalars.length === MAX_TEXT_SCALARS) break;
  }
  const fits = (value: string) =>
    utf8.encode(JSON.stringify({ ...fence, kind: "text", text: value }))
      .length <= MAX_BODY_BYTES;
  const prefix = scalars.join("");
  if (fits(prefix)) return prefix;
  let min = 0;
  let max = scalars.length;
  while (min < max) {
    const mid = Math.ceil((min + max) / 2);
    if (fits(scalars.slice(0, mid).join(""))) min = mid;
    else max = mid - 1;
  }
  return scalars.slice(0, min).join("");
}

const editingKeys = new Set([
  "Enter",
  "Backspace",
  "Delete",
  "ArrowLeft",
  "ArrowRight",
  "ArrowUp",
  "ArrowDown",
  "Home",
  "End",
  "PageUp",
  "PageDown",
  "Insert",
]);

export function BrowserTabFrame({
  frame,
  disabled,
  inputPaused = false,
  inputStatusId,
  readSpatialEpoch,
  onRecoverSpatialInput,
  onInput,
}: {
  frame: DisplayedBrowserFrame;
  disabled: boolean;
  inputPaused?: boolean;
  inputStatusId?: string;
  readSpatialEpoch: () => number | undefined;
  onRecoverSpatialInput?: () => void;
  onInput: (request: ProjectBrowserInputRequest) => void;
}) {
  const blocked = disabled || inputPaused;
  const spatialBlocked = blocked || !frame.spatial_input;
  const localEpoch = useRef(0);
  const press = useRef<{ local: number; receipt: number | undefined }>();
  const holder = useRef<HTMLDivElement>(null);
  const sink = useRef<HTMLTextAreaElement>(null);
  const composing = useRef(false);
  const committed = useRef<string>();
  const clearDraft = () => {
    if (sink.current) sink.current.value = "";
    composing.current = false;
    committed.current = undefined;
  };
  useLayoutEffect(() => {
    if (blocked) clearDraft();
  }, [blocked]);
  useLayoutEffect(() => {
    localEpoch.current += 1;
  }, [spatialBlocked, frame.runtime_id, frame.tab_id, frame.url]);

  useLayoutEffect(() => {
    const element = holder.current;
    if (!element) return;
    const image = frame.image;
    image.className = styles.frame;
    image.alt = "Browser page";
    image.draggable = false;
    element.replaceChildren(image);
  }, [frame]);

  useLayoutEffect(() => {
    const element = holder.current;
    const wheel = (event: WheelEvent) => {
      if (blocked || event.ctrlKey || event.metaKey) return;
      if (!frame.spatial_input || readSpatialEpoch() === undefined) {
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
      event.preventDefault();
      const scale =
        event.deltaMode === 1
          ? 16
          : event.deltaMode === 2
            ? frame.viewport.height
            : 1;
      const delta = (value: number) =>
        Math.min(10000, Math.max(-10000, value * scale));
      onInput({
        runtime_id: frame.runtime_id,
        tab_id: frame.tab_id,
        spatial_revision: frame.spatial_revision,
        kind: "wheel",
        ...point,
        dx: delta(event.deltaX),
        dy: delta(event.deltaY),
      });
    };
    element?.addEventListener("wheel", wheel, { passive: false });
    return () => element?.removeEventListener("wheel", wheel);
  }, [blocked, frame, onInput, onRecoverSpatialInput, readSpatialEpoch]);

  const fence = { runtime_id: frame.runtime_id, tab_id: frame.tab_id };
  const click = (event: MouseEvent<HTMLDivElement>) => {
    const started = press.current;
    press.current = undefined;
    const receipt = readSpatialEpoch();
    if (
      spatialBlocked ||
      receipt === undefined ||
      (started
        ? started.local !== localEpoch.current || started.receipt !== receipt
        : event.detail > 0)
    )
      return;
    const point = framePosition(
      frame,
      frame.image.getBoundingClientRect(),
      event.clientX,
      event.clientY,
    );
    if (!point || event.button > 2) return;
    event.preventDefault();
    sink.current?.focus({ preventScroll: true });
    const button =
      event.button === 0 ? "left" : event.button === 1 ? "middle" : "right";
    onInput({
      ...fence,
      spatial_revision: frame.spatial_revision,
      kind: "click",
      button,
      ...point,
    });
  };
  const sendText = (text: string) => {
    if (!blocked && text) onInput({ ...fence, kind: "text", text });
  };
  const keyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (disabled || event.nativeEvent.isComposing || composing.current) return;
    committed.current = undefined;
    if (event.key === "Escape") {
      event.currentTarget.blur();
      return;
    }
    if (inputPaused) return;
    const selectAll =
      (event.ctrlKey || event.metaKey) &&
      !event.altKey &&
      !event.shiftKey &&
      event.key.toLowerCase() === "a";
    if (!editingKeys.has(event.key) && !selectAll) return;
    // Modified Enter and Alt+arrows are app/browser commands, not text editing.
    if (
      event.altKey ||
      ((event.ctrlKey || event.metaKey) && event.key === "Enter")
    )
      return;
    event.preventDefault();
    event.stopPropagation();
    const modifiers: ProjectBrowserModifier[] = [];
    if (event.ctrlKey) modifiers.push("Ctrl");
    if (event.metaKey) modifiers.push("Meta");
    if (event.shiftKey) modifiers.push("Shift");
    onInput({ ...fence, kind: "key", key: event.key, modifiers });
  };

  return (
    <>
      <div
        className={styles.frameHolder}
        ref={holder}
        onPointerEnter={onRecoverSpatialInput}
        onPointerDown={() => {
          const receipt = spatialBlocked ? undefined : readSpatialEpoch();
          press.current = {
            local: localEpoch.current,
            receipt,
          };
          if (!blocked && receipt === undefined) onRecoverSpatialInput?.();
        }}
        onPointerCancel={() => {
          press.current = { local: localEpoch.current, receipt: undefined };
        }}
        onClick={click}
        onAuxClick={click}
        onContextMenu={(e) => e.preventDefault()}
      />
      <textarea
        data-browser-page-input
        ref={sink}
        aria-label="Browser page input"
        aria-describedby={inputStatusId}
        aria-disabled={inputPaused || undefined}
        className={styles.inputSink}
        disabled={disabled}
        readOnly={inputPaused}
        rows={1}
        autoCapitalize="off"
        autoComplete="off"
        spellCheck={false}
        onFocus={onRecoverSpatialInput}
        onBlur={clearDraft}
        onKeyDown={keyDown}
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
          if (blocked) return;
          sendText(
            boundedPaste(fence, event.clipboardData.getData("text/plain")),
          );
        }}
      />
    </>
  );
}
