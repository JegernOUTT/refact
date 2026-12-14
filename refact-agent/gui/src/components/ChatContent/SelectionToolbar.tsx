import React, {
  useContext,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { Check, Copy, Quote } from "lucide-react";
import { useThreadId } from "../../features/Chat/Thread";
import { ChatQuoteContext } from "../ChatForm/ChatQuoteContext";
import { Portal } from "../Portal";
import { Icon, IconButton, Tooltip } from "../ui";
import { copyPlainText } from "../../utils/copyPlainText";
import styles from "./SelectionToolbar.module.css";

function selectionIn(root: HTMLElement | null) {
  const selection = window.getSelection();
  if (
    !root ||
    !selection ||
    selection.isCollapsed ||
    selection.rangeCount !== 1
  )
    return null;
  const range = selection.getRangeAt(0);
  const scrollerOf = (node: Node) => {
    const el = node instanceof Element ? node : node.parentElement;
    if (
      !el ||
      !root.contains(el) ||
      el.closest("input, textarea, select, [contenteditable]")
    )
      return null;
    return el.closest("[data-virtuoso-scroller]");
  };
  const scroller = scrollerOf(range.startContainer);
  if (
    !scroller ||
    !root.contains(scroller) ||
    scroller !== scrollerOf(range.endContainer)
  )
    return null;
  const text = selection.toString();
  if (!text.trim()) return null;
  const rect = range.getBoundingClientRect();
  if (!rect.width && !rect.height) return null;
  return { range, text, scroller, rect };
}

type Snapshot = NonNullable<ReturnType<typeof selectionIn>> & {
  status: "ready" | "copying" | "failed" | "copied";
};
const gap = 8;

export const SelectionToolbar: React.FC<{
  root: React.RefObject<HTMLDivElement>;
}> = ({ root }) => {
  const chatId = useThreadId();
  const target = useContext(ChatQuoteContext);
  const floating = useRef<HTMLDivElement>(null);
  const [active, setActive] = useState<Snapshot | null>(null);
  const write = useRef<symbol>();
  const status = active?.status;
  useLayoutEffect(() => {
    if (status !== "copying") write.current = undefined;
  }, [status]);
  const copied = status === "copied";

  useEffect(() => {
    const element = root.current;
    if (!element) return;
    let dragging = false;
    const refresh = () => {
      if (dragging) return;
      const next = selectionIn(element);
      if (next) {
        setActive((previous) =>
          previous?.range === next.range && previous.text === next.text
            ? previous
            : { ...next, status: "ready" },
        );
      } else {
        // Clearing the successful selection also emits selectionchange.
        const cleared = window.getSelection()?.isCollapsed;
        setActive((previous) =>
          cleared && previous?.status === "copied" ? previous : null,
        );
      }
    };
    const end = () => {
      document.removeEventListener("pointerup", end, true);
      document.removeEventListener("pointercancel", end, true);
      dragging = false;
      refresh();
    };
    const start = (event: PointerEvent) => {
      if (event.pointerType !== "mouse" || event.button !== 0) return;
      dragging = true;
      document.addEventListener("pointerup", end, true);
      document.addEventListener("pointercancel", end, true);
    };
    element.addEventListener("pointerdown", start, true);
    document.addEventListener("selectionchange", refresh);
    return () => {
      element.removeEventListener("pointerdown", start, true);
      document.removeEventListener("selectionchange", refresh);
      document.removeEventListener("pointerup", end, true);
      document.removeEventListener("pointercancel", end, true);
    };
  }, [root]);

  useLayoutEffect(() => {
    const node = floating.current;
    if (!active || !node) return;
    const position = () => {
      const rect = copied ? active.rect : active.range.getBoundingClientRect();
      const box = active.scroller.getBoundingClientRect();
      const minY = Math.max(0, box.top) + gap;
      const maxY =
        Math.min(window.innerHeight, box.bottom) - node.offsetHeight - gap;
      if (
        !box.width ||
        !box.height ||
        rect.bottom < box.top ||
        rect.top > box.bottom
      ) {
        setActive(null);
        return;
      }
      const above = rect.top - node.offsetHeight - gap;
      const top = above >= minY ? above : rect.bottom + gap;
      const left = rect.left + (rect.width - node.offsetWidth) / 2;
      const minX = Math.max(0, box.left) + gap;
      const maxX =
        Math.min(window.innerWidth, box.right) - node.offsetWidth - gap;
      node.style.top = `${Math.max(minY, Math.min(top, maxY))}px`;
      node.style.left = `${Math.max(minX, Math.min(left, maxX))}px`;
    };
    position();
    const observer = new ResizeObserver(position);
    observer.observe(active.scroller);
    window.addEventListener("resize", position);
    active.scroller.addEventListener("scroll", position, true);
    return () => {
      observer.disconnect();
      window.removeEventListener("resize", position);
      active.scroller.removeEventListener("scroll", position, true);
    };
  }, [active, copied]);

  useEffect(() => {
    if (!active) return;
    if (copied) {
      const timer = setTimeout(() => setActive(null), 1200);
      return () => clearTimeout(timer);
    }
    const dismissOutside = (event: Event) => {
      if (
        event.target instanceof Node &&
        !floating.current?.contains(event.target)
      )
        setActive(null);
    };
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") setActive(null);
      if (
        event.key === "Tab" &&
        !event.shiftKey &&
        !event.defaultPrevented &&
        !floating.current?.contains(document.activeElement)
      ) {
        event.preventDefault();
        floating.current?.querySelector("button")?.focus();
      }
    };
    document.addEventListener("keydown", onKey);
    document.addEventListener("pointerdown", dismissOutside, true);
    document.addEventListener("focusin", dismissOutside);
    return () => {
      document.removeEventListener("keydown", onKey);
      document.removeEventListener("pointerdown", dismissOutside, true);
      document.removeEventListener("focusin", dismissOutside);
    };
  }, [active, copied]);

  if (!active) return null;
  const isCurrent = () => {
    const current = selectionIn(root.current);
    return (
      !!floating.current &&
      current?.range === active.range &&
      current.text === active.text
    );
  };
  const onCopy = async () => {
    if (write.current !== undefined || !isCurrent()) return;
    const token = Symbol();
    write.current = token;
    const current = () => write.current === token && isCurrent();
    setActive({ ...active, status: "copying" });
    const ok = await copyPlainText(active.text, current);
    if (!current()) return;
    setActive({
      ...active,
      rect: active.range.getBoundingClientRect(),
      status: ok ? "copied" : "failed",
    });
    if (ok) window.getSelection()?.removeAllRanges();
  };
  const onQuote = () => {
    if (
      target?.chatId !== chatId ||
      !isCurrent() ||
      !target.insert(active.text)
    )
      return;
    window.getSelection()?.removeAllRanges();
    setActive(null);
  };

  return (
    <Portal>
      <div
        ref={floating}
        className={`${styles.floating} rf-enter-scale`}
        onPointerDown={(event) => event.preventDefault()}
      >
        {!copied && (
          <div
            data-selection-toolbar=""
            role="group"
            aria-label="Text selection"
            className={styles.actions}
          >
            <Tooltip content="Copy" delayDuration={150}>
              <IconButton
                aria-label="Copy"
                icon={Copy}
                loading={status === "copying"}
                onClick={() => void onCopy()}
                size="sm"
              />
            </Tooltip>
            <span className={styles.divider} />
            <Tooltip content="Quote in this chat" delayDuration={150}>
              <IconButton
                aria-label="Quote"
                icon={Quote}
                disabled={status === "copying" || target?.chatId !== chatId}
                onClick={onQuote}
                size="sm"
              />
            </Tooltip>
            {status === "failed" && (
              <span role="alert">
                Copy failed. Try{" "}
                {navigator.platform.includes("Mac") ? "⌘C" : "Ctrl+C"}.
              </span>
            )}
          </div>
        )}
        <span role="status" className={styles.confirmation}>
          {copied && (
            <span className="rf-enter-rise">
              <Icon icon={Check} size="sm" tone="success" />
              Copied
            </span>
          )}
        </span>
      </div>
    </Portal>
  );
};
