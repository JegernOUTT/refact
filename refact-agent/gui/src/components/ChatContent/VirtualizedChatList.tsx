/* eslint-disable react/prop-types */
import React, {
  useCallback,
  useRef,
  useState,
  useMemo,
  useLayoutEffect,
} from "react";
import {
  Virtuoso,
  VirtuosoHandle,
  type ListItem,
  type ListRange,
} from "react-virtuoso";
import { Flex, Container, Box } from "@radix-ui/themes";
import classNames from "classnames";
import { useReducedMotion } from "../../hooks/useReducedMotion";
import { ScrollToBottomButton } from "../ScrollArea/ScrollToBottomButton";
import styles from "./ChatContent.module.css";
import { ChatLoading } from "./ChatLoading";
import {
  captureScrollAnchor,
  captureTriggerAnchor,
  findItemByKey,
  reconcileProseAnchor,
  restoreScrollAnchor,
  ChatScrollAnchorContext,
  scheduleScrollAnchorRestore,
  type PrepareScrollAnchor,
  type PreserveScrollAnchor,
  type ScrollAnchorSnapshot,
} from "./useChatScrollAnchor";

const SCROLL_INTENT_MS = 500;
const PASSIVE_SCROLL_GRACE_MS = 250;
const ANCHOR_PREPARE_MAX_AGE_MS = 500;
const MIN_MEASURED_LIST_HEIGHT = 1;
const DEFAULT_ITEM_HEIGHT = 96;
const COMPACT_HISTORY_ITEM_HEIGHT = 48;
const VIRTUOSO_MIN_OVERSCAN_ITEM_COUNT = { top: 4, bottom: 6 };
const IDLE_VIEWPORT_PADDING = { top: 400, bottom: 600 };
const STREAMING_VIEWPORT_PADDING = { top: 400, bottom: 800 };
const FIRST_PAINT_TIMEOUT_MS = 3000;
const FOLLOW_BUTTON_DISTANCE_THRESHOLD_PX = 200;
const PIN_TO_BOTTOM_TOLERANCE_PX = 20;

function measureHeight(row: HTMLElement) {
  return Math.round(row.getBoundingClientRect().height);
}

function transcriptFits(scroller: HTMLElement) {
  return (
    scroller.clientHeight > 0 && scroller.scrollHeight <= scroller.clientHeight
  );
}

type PixelWheel = { pending: number; remaining: number };

function consumeWheelMotion(wheel: PixelWheel, moved: number) {
  if (wheel.pending * moved <= 0) return 0;
  const applied =
    Math.sign(moved) * Math.min(Math.abs(moved), Math.abs(wheel.pending));
  wheel.pending -= applied;
  return applied;
}

function canScrollInWheelDirection(
  element: HTMLElement,
  deltaY: number,
): boolean {
  if (deltaY < 0) return element.scrollTop > 0;
  if (deltaY > 0) {
    return element.scrollTop + element.clientHeight < element.scrollHeight - 1;
  }
  return false;
}

function isWheelHandledByNestedScroller(
  scroller: HTMLElement,
  target: EventTarget | null,
  deltaY: number,
): boolean {
  if (!(target instanceof HTMLElement)) return false;

  let current: HTMLElement | null = target;
  while (current && current !== scroller) {
    const style = window.getComputedStyle(current);
    const canScrollY =
      style.overflowY === "auto" ||
      style.overflowY === "scroll" ||
      style.overflowY === "overlay";
    if (canScrollY && canScrollInWheelDirection(current, deltaY)) {
      return true;
    }
    current = current.parentElement;
  }

  return false;
}

type ChatListSlots = { header?: React.ReactNode; footer?: React.ReactNode };

function Header({ context }: { context: ChatListSlots }) {
  return <>{context.header}</>;
}

function Footer({ context }: { context: ChatListSlots }) {
  return <>{context.footer}</>;
}

export type VirtualizedChatListProps<T extends { key: string }> = {
  items: T[];
  renderItem: (item: T) => React.ReactNode;
  estimateItemHeight?: (item: T) => number;
  initialScrollIndex?: number;
  hasOlderHistory?: boolean;
  alignToBottom?: boolean;
  jump?: {
    index: number;
    nonce: number;
    latest?: boolean;
    restoring?: boolean;
    offset?: number;
    onReady?: (row: HTMLElement) => undefined | (() => void);
    onCancel?: () => void;
  };
  firstItemIndex?: number;
  onRangeChanged?: (range: ListRange) => void;
  onStartReached?: () => void;
  onHistoryEdge?: (atStart: boolean) => void;
  onItemMeasured?: (key: string, height: number) => void;
  footer?: React.ReactNode;
  header?: React.ReactNode;
  onFollowingChange?: (following: boolean) => void;
  onLeave?: (wrapper: HTMLElement) => void;
  onUserInput?: () => void;
  renderFollow?: (onFollow: () => void) => React.ReactNode;
  isStreaming?: boolean;
};

export function VirtualizedChatList<T extends { key: string }>({
  items,
  renderItem,
  estimateItemHeight,
  initialScrollIndex,
  hasOlderHistory = false,
  alignToBottom = false,
  jump,
  firstItemIndex = 0,
  onRangeChanged,
  onStartReached,
  onHistoryEdge,
  onItemMeasured,
  footer,
  header,
  renderFollow,
  onFollowingChange,
  onLeave,
  onUserInput,
  isStreaming = false,
}: VirtualizedChatListProps<T>) {
  const virtuosoRef = useRef<VirtuosoHandle>(null);
  const [showFollowButton, setShowFollowButton] = useState(false);
  const following = useRef(true);
  const readingAnchor = useRef<ScrollAnchorSnapshot | null>(null);
  const explicitHold = useRef(false);
  const lastJump = useRef<number>();
  const jumpObserver = useRef<MutationObserver>();
  const waitingForRow = useRef(false);
  const cancelReveal = useRef<() => void>();
  const lastScrollTopRef = useRef(0);
  const distanceFromBottomRef = useRef(0);
  const lastUserInputTsRef = useRef(-Infinity);
  const pointerDownRef = useRef(false);
  const suppressPassiveScrollUntilRef = useRef(0);
  const wrapperRef = useRef<HTMLDivElement>(null);
  const scrollerRef = useRef<HTMLDivElement | null>(null);
  const pendingAnchorSnapshotRef = useRef<{
    snapshot: ScrollAnchorSnapshot | null;
    capturedAt: number;
  } | null>(null);
  const cancelAnchorRestoreRef = useRef<(() => void) | null>(null);

  const preserveDepthRef = useRef(0);
  const [visibility, setVisibility] = useState<
    "initial" | "hidden" | "visible"
  >("initial");
  const hasMeasuredHeight = visibility === "visible";
  const empty = items.length === 0;
  const [firstPaintDone, setFirstPaintDone] = useState(empty);
  const [paintExpired, setPaintExpired] = useState(false);
  // Resume live measurement before uncovering a still-unaligned bookmark.
  const showLoading =
    !empty && !paintExpired && (!firstPaintDone || jump?.restoring === true);
  const heightEstimateCacheRef = useRef(new Map<string, number>());
  const scrollIntent = useRef<"up" | "down" | "pointer">();
  const pixelWheel = useRef<PixelWheel>();
  const callbacks = useRef({ onLeave, onUserInput });
  useLayoutEffect(() => {
    callbacks.current = { onLeave, onUserInput };
  });
  useLayoutEffect(() => {
    const wrapper = wrapperRef.current;
    return () => {
      if (wrapper) callbacks.current.onLeave?.(wrapper);
    };
  }, []);

  const cancelRestore = useCallback(() => {
    cancelAnchorRestoreRef.current?.();
    cancelAnchorRestoreRef.current = null;
    pendingAnchorSnapshotRef.current = null;
    jumpObserver.current?.disconnect();
    jumpObserver.current = undefined;
    waitingForRow.current = false;
    cancelReveal.current?.();
    cancelReveal.current = undefined;
    readingAnchor.current = null;
    pixelWheel.current = undefined;
  }, []);

  const setFollowing = useCallback(
    (value: boolean) => {
      const changed = following.current !== value;
      following.current = value;
      if (changed) onFollowingChange?.(value);
      setShowFollowButton(!value);
      if (value) {
        lastUserInputTsRef.current = -Infinity;
        scrollIntent.current = pointerDownRef.current ? "pointer" : undefined;
        cancelRestore();
        explicitHold.current = false;
      }
    },
    [cancelRestore, onFollowingChange],
  );

  const markUserInput = useCallback(
    (intent: "up" | "down" | "pointer", pixels = 0) => {
      const scroller = scrollerRef.current;
      callbacks.current.onUserInput?.();
      if (!scroller || (following.current && transcriptFits(scroller))) return;
      const now = performance.now();
      const previous =
        !explicitHold.current &&
        intent === scrollIntent.current &&
        now - lastUserInputTsRef.current < SCROLL_INTENT_MS
          ? pixelWheel.current
          : undefined;
      const anchor = explicitHold.current ? null : readingAnchor.current;
      lastUserInputTsRef.current = now;
      scrollIntent.current = intent;
      cancelRestore();
      explicitHold.current = false;
      if (intent === "up") setFollowing(false);
      if (following.current) return;

      const top = scroller.scrollTop;
      const moved = top - lastScrollTopRef.current;
      if (pixels) {
        // Chromium's passive wheel can see either side of the native motion.
        // Count each notch once against the edge at the start of this burst,
        // even as streaming or late measurements move the edge away.
        const wheel = previous ?? {
          pending: 0,
          remaining:
            scroller.scrollHeight -
            scroller.clientHeight -
            Math.min(top, lastScrollTopRef.current),
        };
        wheel.remaining -= pixels;
        if (pixels > 0 && wheel.remaining <= 0) {
          setFollowing(true);
          return;
        }
        wheel.pending += pixels;
        consumeWheelMotion(wheel, moved);
        pixelWheel.current = wheel;
        lastScrollTopRef.current = top;
      }
      readingAnchor.current =
        anchor && !moved
          ? anchor
          : captureScrollAnchor(scroller, undefined, true);
    },
    [cancelRestore, setFollowing],
  );

  useLayoutEffect(() => {
    const wrapper = wrapperRef.current;
    if (!wrapper) return;

    const updateMeasuredHeight = () => {
      const visible =
        wrapper.getBoundingClientRect().height >= MIN_MEASURED_LIST_HEIGHT;
      setVisibility((previous) =>
        visible ? "visible" : previous === "initial" ? "initial" : "hidden",
      );
    };

    updateMeasuredHeight();
    const resizeObserver = new ResizeObserver(updateMeasuredHeight);
    resizeObserver.observe(wrapper);
    return () => resizeObserver.disconnect();
  }, []);

  useLayoutEffect(() => cancelRestore, [cancelRestore]);
  useLayoutEffect(() => {
    onFollowingChange?.(following.current);
  }, [onFollowingChange]);

  const handleAtBottomChange = useCallback(
    (bottom: boolean) => {
      if (!following.current && bottom && !explicitHold.current) {
        const now = performance.now();
        const recent = now - lastUserInputTsRef.current < SCROLL_INTENT_MS;
        if (
          pointerDownRef.current ||
          (recent && scrollIntent.current === "down") ||
          (!recent && now >= suppressPassiveScrollUntilRef.current)
        ) {
          setFollowing(true);
        }
      }
      setShowFollowButton(
        !following.current ||
          (!bottom &&
            distanceFromBottomRef.current >
              FOLLOW_BUTTON_DISTANCE_THRESHOLD_PX),
      );
    },
    [setFollowing],
  );

  // Virtuoso can compensate for prepends itself. Correct only the residual
  // displacement of the same DOM anchor, not the change in total height.
  const maintainPosition = useCallback(() => {
    const scroller = scrollerRef.current;
    if (!scroller?.getBoundingClientRect().height) return;
    suppressPassiveScrollUntilRef.current =
      performance.now() + PASSIVE_SCROLL_GRACE_MS;
    // Collapsing a long reply can remove the scroll range altogether. There
    // is no longer a reading position to protect, even after a manual hold.
    if (
      !following.current &&
      (!explicitHold.current ||
        (readingAnchor.current &&
          !jumpObserver.current &&
          !cancelAnchorRestoreRef.current)) &&
      transcriptFits(scroller)
    )
      setFollowing(true);
    if (following.current) {
      scroller.scrollTop = scroller.scrollHeight;
    } else if (readingAnchor.current) {
      // A resize can run after the compositor moved but before `scroll`.
      // Protect only outstanding wheel pixels, not Virtuoso's compensation.
      const wheel = pixelWheel.current;
      const applied =
        wheel?.pending &&
        !explicitHold.current &&
        performance.now() - lastUserInputTsRef.current < SCROLL_INTENT_MS
          ? consumeWheelMotion(
              wheel,
              scroller.scrollTop - lastScrollTopRef.current,
            )
          : 0;
      restoreScrollAnchor(scroller, readingAnchor.current, applied);
      if (applied)
        readingAnchor.current = captureScrollAnchor(scroller, undefined, true);
    }
    lastScrollTopRef.current = scroller.scrollTop;
  }, [setFollowing]);

  useLayoutEffect(() => {
    if (!hasMeasuredHeight) return;
    const scroller = scrollerRef.current;
    if (!scroller) return;
    const list = scroller.querySelector("[data-chat-virtualized-rows]");
    const reportEdge = () => {
      if (hasOlderHistory && firstPaintDone)
        onHistoryEdge?.(scroller.clientHeight > 0 && scroller.scrollTop <= 1);
    };
    const observer = new ResizeObserver(() => {
      maintainPosition();
      reportEdge();
      // Overscan can include the first row even when it is screens away.
      if (
        firstPaintDone &&
        hasOlderHistory &&
        following.current &&
        transcriptFits(scroller) &&
        (items.length === 0 ||
          list?.firstElementChild?.getAttribute("data-item-index") ===
            String(firstItemIndex))
      )
        onStartReached?.();
    });
    observer.observe(scroller);
    if (list) observer.observe(list);
    if (hasOlderHistory)
      scroller.addEventListener("scroll", reportEdge, { passive: true });
    return () => {
      observer.disconnect();
      scroller.removeEventListener("scroll", reportEdge);
    };
  }, [
    hasMeasuredHeight,
    maintainPosition,
    firstItemIndex,
    firstPaintDone,
    hasOlderHistory,
    items.length,
    onHistoryEdge,
    onStartReached,
  ]);

  useLayoutEffect(() => {
    if (!hasMeasuredHeight || !showFollowButton) return;
    const list = scrollerRef.current?.querySelector(
      "[data-chat-virtualized-rows]",
    );
    if (!list) return;
    // Equal and opposite changes above and below the reader don't resize the list.
    const observer = new ResizeObserver(() => {
      if (!following.current) maintainPosition();
    });
    const changes = new MutationObserver((records) => {
      const anchor = readingAnchor.current;
      if (
        anchor &&
        (reconcileProseAnchor(anchor, records) || explicitHold.current)
      )
        maintainPosition();
      for (const record of records) {
        if (record.target !== list) continue;
        for (const node of record.removedNodes)
          if (node instanceof Element) observer.unobserve(node);
        for (const node of record.addedNodes)
          if (node instanceof Element) observer.observe(node);
      }
    });
    for (const child of list.children) observer.observe(child);
    changes.observe(list, {
      childList: true,
      subtree: true,
      characterData: true,
    });
    return () => {
      changes.disconnect();
      observer.disconnect();
    };
  }, [hasMeasuredHeight, maintainPosition, showFollowButton]);

  const reducedMotion = useReducedMotion();
  const handleFollowClick = useCallback(() => {
    setFollowing(true);
    const scroller = scrollerRef.current;
    if (!scroller) return;
    // The live footer and composer clearance are below the last item.
    scroller.scrollTo({
      top: scroller.scrollHeight,
      behavior: reducedMotion ? "auto" : "smooth",
    });
  }, [reducedMotion, setFollowing]);

  useLayoutEffect(() => {
    const scroller = scrollerRef.current;
    if (!hasMeasuredHeight || !scroller) {
      if (waitingForRow.current) {
        jumpObserver.current?.disconnect();
        jumpObserver.current = undefined;
        lastJump.current = undefined;
        waitingForRow.current = false;
        cancelReveal.current = undefined;
      }
      return;
    }
    if (!jump || jump.nonce === lastJump.current) return;
    if (jump.latest) {
      lastJump.current = jump.nonce;
      setFollowing(true);
      maintainPosition();
      return;
    }
    if (
      !Number.isInteger(jump.index) ||
      jump.index < 0 ||
      jump.index >= items.length
    )
      return;
    const item = items[jump.index];
    lastJump.current = jump.nonce;
    cancelRestore();
    setFollowing(false);
    explicitHold.current = true;
    const offset = jump.offset ?? 0;
    const ready = (row: HTMLElement) => {
      waitingForRow.current = false;
      cancelReveal.current = undefined;
      jumpObserver.current?.disconnect();
      readingAnchor.current = {
        element: row,
        key: item.key,
        topOffset: offset,
      };
      if (!jump.onReady) {
        maintainPosition();
        return;
      }
      // A folded member may only exist after several asynchronous renders.
      const observer = new MutationObserver(() => {
        const target = row.querySelector<HTMLElement>(
          "[data-trajectory-target]",
        );
        if (!target) return;
        const anchor = captureTriggerAnchor(scroller, target);
        if (!anchor) return;
        observer.disconnect();
        jumpObserver.current = undefined;
        cancelAnchorRestoreRef.current?.();
        cancelAnchorRestoreRef.current = null;
        readingAnchor.current = {
          ...anchor,
          topOffset: Number(target.dataset.trajectoryTarget) || 0,
        };
        maintainPosition();
      });
      jumpObserver.current = observer;
      observer.observe(row, {
        subtree: true,
        attributeFilter: ["data-trajectory-target"],
      });
      maintainPosition();
      const cancel = jump.onReady(row);
      if (cancel) cancelReveal.current = cancel;
    };
    const tryReady = () => {
      const row = findItemByKey(scroller, item.key);
      if (!row || row.querySelector("[data-history-placeholder]")) return false;
      // Virtuoso initially hides mounted rows while it measures and positions
      // them. Focusing now would silently fail; scrolling may evict the row.
      const host = row.closest<HTMLElement>("[data-known-size]");
      if (
        window.getComputedStyle(row).visibility === "hidden" ||
        (host && Number(host.dataset.knownSize) + 1 < host.offsetHeight)
      )
        return false;
      ready(row);
      return true;
    };
    if (tryReady()) return;
    waitingForRow.current = true;
    cancelReveal.current = jump.onCancel;
    const observer = new MutationObserver(() => {
      tryReady();
    });
    jumpObserver.current = observer;
    observer.observe(scroller, {
      childList: true,
      subtree: true,
      attributeFilter: [
        "style",
        "data-known-size",
        "data-chat-scroll-anchor-key",
      ],
    });
  }, [
    cancelRestore,
    hasMeasuredHeight,
    items,
    jump,
    maintainPosition,
    setFollowing,
  ]);

  // Only seek if the initial window missed the target. An index seek would
  // retry the old position on every streaming resize, even after user input.
  const jumpIndex = jump?.index;
  const jumpKey = jumpIndex === undefined ? undefined : items[jumpIndex]?.key;
  useLayoutEffect(() => {
    const scroller = scrollerRef.current;
    if (
      !firstPaintDone ||
      !hasMeasuredHeight ||
      !waitingForRow.current ||
      !scroller ||
      jumpIndex === undefined ||
      jumpKey === undefined
    )
      return;
    const mounted = findItemByKey(scroller, jumpKey);
    if (!mounted || mounted.querySelector("[data-history-placeholder]")) {
      virtuosoRef.current?.scrollIntoView({
        index: jumpIndex,
        calculateViewLocation: ({ itemTop }) => {
          scroller.scrollTop = itemTop;
          return null;
        },
      });
    }
  }, [firstPaintDone, hasMeasuredHeight, jumpIndex, jumpKey, jump?.nonce]);

  // Keep a single owner of bottom pinning. Virtuoso's followOutput can
  // retry a queued last-index scroll after the user has moved into history.
  // ResizeObserver covers growth within a row; a new tail can replace one
  // of exactly the same height, including the final post-stream message.
  const lastItemKey = items.at(-1)?.key;
  useLayoutEffect(() => {
    if (following.current) maintainPosition();
  }, [lastItemKey, maintainPosition]);

  const computeItemKey = useCallback((_index: number, item: T) => item.key, []);

  const itemContent = useCallback(
    (_index: number, item: T) => (
      <Container
        className={styles.virtuosoItem}
        data-chat-scroll-anchor-item="true"
        data-chat-scroll-anchor-key={item.key}
        data-testid="chat-virtuoso-item"
      >
        {renderItem(item)}
      </Container>
    ),
    [renderItem],
  );

  const prepareScrollAnchor = useCallback<PrepareScrollAnchor>((trigger) => {
    const scroller = scrollerRef.current;
    pendingAnchorSnapshotRef.current = {
      snapshot: scroller ? captureScrollAnchor(scroller, trigger) : null,
      capturedAt: performance.now(),
    };
  }, []);

  const preserveScrollAnchor = useCallback<PreserveScrollAnchor>(
    (mutate, options) => {
      if (preserveDepthRef.current > 0) {
        mutate();
        return;
      }
      const scroller = scrollerRef.current;
      const pendingAnchor = pendingAnchorSnapshotRef.current;
      const pendingSnapshot =
        pendingAnchor &&
        performance.now() - pendingAnchor.capturedAt <=
          ANCHOR_PREPARE_MAX_AGE_MS
          ? pendingAnchor.snapshot
          : null;
      const snapshot =
        options?.trigger && scroller
          ? captureScrollAnchor(scroller, options.trigger) ?? pendingSnapshot
          : pendingSnapshot ??
            (scroller ? captureScrollAnchor(scroller) : null);

      pendingAnchorSnapshotRef.current = null;
      cancelAnchorRestoreRef.current?.();
      cancelAnchorRestoreRef.current = null;
      if (scroller && snapshot && options?.trigger) {
        setFollowing(false);
        explicitHold.current = true;
        readingAnchor.current = snapshot;
      }
      preserveDepthRef.current += 1;
      try {
        mutate();
      } finally {
        preserveDepthRef.current -= 1;
      }

      if (!scroller || !snapshot) return;
      suppressPassiveScrollUntilRef.current =
        performance.now() + PASSIVE_SCROLL_GRACE_MS;
      cancelAnchorRestoreRef.current = scheduleScrollAnchorRestore(
        scroller,
        snapshot,
        () => {
          lastScrollTopRef.current = scroller.scrollTop;
          suppressPassiveScrollUntilRef.current =
            performance.now() + PASSIVE_SCROLL_GRACE_MS;
        },
        {
          settleElement: options?.settleElement,
          onDone: () => {
            cancelAnchorRestoreRef.current = null;
            if (!jumpObserver.current && transcriptFits(scroller))
              setFollowing(true);
          },
        },
      );
    },
    [setFollowing],
  );

  const Scroller = useMemo(() => {
    const ScrollerComponent = React.forwardRef<
      HTMLDivElement,
      React.HTMLAttributes<HTMLDivElement>
    >(function VirtuosoScroller(props, ref) {
      const {
        children,
        style,
        className,
        onWheel,
        onScroll,
        onKeyDown,
        ...restProps
      } = props;
      const setScrollerNode = (node: HTMLDivElement | null) => {
        scrollerRef.current = node;
        if (typeof ref === "function") {
          ref(node);
        } else if (ref) {
          ref.current = node;
        }
      };

      const handleWheel: React.WheelEventHandler<HTMLDivElement> = (event) => {
        const wheelHandledByNestedScroller = isWheelHandledByNestedScroller(
          event.currentTarget,
          event.target,
          event.deltaY,
        );

        if (
          !wheelHandledByNestedScroller &&
          event.deltaY !== 0 &&
          !event.ctrlKey &&
          !event.shiftKey &&
          !event.defaultPrevented
        ) {
          markUserInput(
            event.deltaY < 0 ? "up" : "down",
            event.deltaMode === 0 ? event.deltaY : 0,
          );
        }
        onWheel?.(event);
      };

      const handleKeyDown: React.KeyboardEventHandler<HTMLDivElement> = (
        event,
      ) => {
        const scrollsDown =
          event.key === "End" ||
          event.key === "PageDown" ||
          event.key === "ArrowDown" ||
          (event.key === " " && !event.shiftKey);
        const scrollsUp =
          event.key === "Home" ||
          event.key === "PageUp" ||
          event.key === "ArrowUp" ||
          (event.key === " " && event.shiftKey);

        if (
          (scrollsUp || scrollsDown) &&
          !event.defaultPrevented &&
          !event.altKey &&
          !event.metaKey &&
          !event.ctrlKey &&
          !(
            event.target instanceof HTMLElement &&
            (event.target.closest(
              "input, textarea, select, [contenteditable='true']",
            ) !== null ||
              (event.key === " " &&
                event.target.closest("button, [role='button']")))
          ) &&
          !isWheelHandledByNestedScroller(
            event.currentTarget,
            event.target,
            scrollsUp ? -1 : 1,
          )
        ) {
          markUserInput(scrollsUp ? "up" : "down");
          // Native Home/End animate through the virtual window. Measuring or
          // evicting intermediate pages can interrupt that animation, leaving
          // the reader nowhere near the requested edge.
          if (
            event.target === event.currentTarget &&
            !event.shiftKey &&
            (event.key === "Home" || event.key === "End")
          ) {
            event.preventDefault();
            if (event.key === "End") setFollowing(true);
            event.currentTarget.scrollTop = scrollsUp
              ? 0
              : event.currentTarget.scrollHeight;
          }
        }
        onKeyDown?.(event);
      };

      const handleTouchStart: React.TouchEventHandler<HTMLDivElement> = (
        event,
      ) => {
        pointerDownRef.current = true;
        markUserInput("pointer");
        restProps.onTouchStart?.(event);
      };

      const handleTouchMove: React.TouchEventHandler<HTMLDivElement> = (
        event,
      ) => {
        markUserInput("pointer");
        restProps.onTouchMove?.(event);
      };

      const handleTouchEnd: React.TouchEventHandler<HTMLDivElement> = (
        event,
      ) => {
        pointerDownRef.current = false;
        restProps.onTouchEnd?.(event);
      };

      const handleTouchCancel: React.TouchEventHandler<HTMLDivElement> = (
        event,
      ) => {
        pointerDownRef.current = false;
        restProps.onTouchCancel?.(event);
      };

      const handlePointerDown: React.PointerEventHandler<HTMLDivElement> = (
        event,
      ) => {
        if (event.target === event.currentTarget) {
          pointerDownRef.current = true;
          markUserInput("pointer");
        }
        restProps.onPointerDown?.(event);
      };

      const handlePointerUp: React.PointerEventHandler<HTMLDivElement> = (
        event,
      ) => {
        pointerDownRef.current = false;
        restProps.onPointerUp?.(event);
      };

      const handlePointerCancel: React.PointerEventHandler<HTMLDivElement> = (
        event,
      ) => {
        pointerDownRef.current = false;
        restProps.onPointerCancel?.(event);
      };

      const handlePointerLeave: React.PointerEventHandler<HTMLDivElement> = (
        event,
      ) => {
        pointerDownRef.current = false;
        restProps.onPointerLeave?.(event);
      };

      const handleScroll: React.UIEventHandler<HTMLDivElement> = (event) => {
        const scroller = event.currentTarget;
        const nextScrollTop = scroller.scrollTop;
        const distanceFromBottom =
          scroller.scrollHeight - scroller.clientHeight - nextScrollTop;
        distanceFromBottomRef.current = distanceFromBottom;
        const now = performance.now();
        const recentUserIntent =
          pointerDownRef.current ||
          now - lastUserInputTsRef.current < SCROLL_INTENT_MS;
        const delta = nextScrollTop - lastScrollTopRef.current;
        if (recentUserIntent && !explicitHold.current && Math.abs(delta) > 1) {
          const pointer = scrollIntent.current === "pointer";
          if (delta < 0 && (pointer || scrollIntent.current === "up")) {
            setFollowing(false);
          } else if (
            delta > 0 &&
            (pointer || scrollIntent.current === "down") &&
            distanceFromBottom <= PIN_TO_BOTTOM_TOLERANCE_PX
          ) {
            setFollowing(true);
          }
        }
        // A large passive wheel may have moved beyond all mounted rows.
        // Capture after Virtuoso fills the window even if top is unchanged.
        if (
          !following.current &&
          !explicitHold.current &&
          (delta !== 0 || !readingAnchor.current)
        ) {
          if (pixelWheel.current) consumeWheelMotion(pixelWheel.current, delta);
          readingAnchor.current = captureScrollAnchor(
            scroller,
            undefined,
            true,
          );
        }
        setShowFollowButton(
          !following.current ||
            distanceFromBottom > FOLLOW_BUTTON_DISTANCE_THRESHOLD_PX,
        );
        lastScrollTopRef.current = nextScrollTop;
        onScroll?.(event);
      };

      return (
        <div
          ref={setScrollerNode}
          style={{
            ...style,
            overflowY: "auto",
            overflowX: "hidden",
            overflowAnchor: "none",
          }}
          data-testid="chat-virtuoso-scroller"
          className={classNames(styles.virtuosoScroller, className)}
          {...restProps}
          onWheel={handleWheel}
          onKeyDown={handleKeyDown}
          onTouchStart={handleTouchStart}
          onTouchMove={handleTouchMove}
          onTouchEnd={handleTouchEnd}
          onTouchCancel={handleTouchCancel}
          onPointerDown={handlePointerDown}
          onPointerUp={handlePointerUp}
          onPointerCancel={handlePointerCancel}
          onPointerLeave={handlePointerLeave}
          onScroll={handleScroll}
        >
          {children}
        </div>
      );
    });
    return ScrollerComponent;
  }, [markUserInput, setFollowing]);

  const List = useMemo(() => {
    const ListComponent = React.forwardRef<
      HTMLDivElement,
      React.HTMLAttributes<HTMLDivElement>
    >(function VirtuosoList({ children, style, ...props }, ref) {
      // Virtuoso offsets a prepend until its queued scroll. A pinned list
      // already accounts for it by aligning to the bottom.
      const pendingPrepend =
        typeof style?.marginTop === "number" && style.marginTop > 0;
      const hidden = style?.visibility === "hidden";
      const wasHidden = useRef(false);
      useLayoutEffect(() => {
        if (pendingPrepend && !following.current) {
          const list = scrollerRef.current?.querySelector<HTMLElement>(
            "[data-chat-virtualized-rows]",
          );
          if (!list) return;
          list.style.transform = `translateY(-${list.style.marginTop})`;
          const frame = requestAnimationFrame(() => {
            list.style.transform = "";
          });
          return () => {
            cancelAnimationFrame(frame);
            list.style.transform = "";
          };
        }
        if (!hidden && (following.current || explicitHold.current))
          maintainPosition();
        if (wasHidden.current && !hidden) setFirstPaintDone(true);
        wasHidden.current = hidden;
      }, [hidden, pendingPrepend, style?.paddingTop, style?.paddingBottom]);
      return (
        <Flex
          ref={ref}
          direction="column"
          data-chat-virtualized-rows=""
          className={styles.content}
          p="2"
          gap="1"
          style={
            pendingPrepend && following.current
              ? { ...style, marginTop: "auto" }
              : style
          }
          {...props}
        >
          {children}
        </Flex>
      );
    });
    return ListComponent;
  }, [maintainPosition]);

  // Slot content changes without replacing the component types (and their state).
  const slots = useMemo(() => ({ header, footer }), [header, footer]);
  const components = useMemo(
    () => ({ Header, Scroller, List, Footer }),
    [Scroller, List],
  );

  const viewportPadding = isStreaming
    ? STREAMING_VIEWPORT_PADDING
    : IDLE_VIEWPORT_PADDING;

  // Virtuoso retries its hidden initial seek on every size change. Measure
  // each mounted row once until it hands off to live scroll anchoring.
  const initialHeight = useMemo(() => {
    const heights = new WeakMap<HTMLElement, number>();
    return (row: HTMLElement) => {
      const known = heights.get(row);
      if (known !== undefined) return known;
      const height = measureHeight(row);
      heights.set(row, height);
      return height;
    };
  }, []);

  const heightEstimates = useMemo(() => {
    if (!estimateItemHeight) return undefined;
    const cache = heightEstimateCacheRef.current;
    return items.map((item) => {
      const cached = cache.get(item.key);
      if (cached !== undefined) return cached;
      const estimate = estimateItemHeight(item);
      cache.set(item.key, estimate);
      return estimate;
    });
  }, [items, estimateItemHeight]);

  const markFirstPaint = useCallback(() => {
    setFirstPaintDone(true);
  }, []);

  const handleItemsRendered = useCallback(
    (rendered: ListItem<T>[]) => {
      if (rendered.length > 0 && !firstPaintDone) {
        const list = scrollerRef.current?.querySelector<HTMLElement>(
          "[data-chat-virtualized-rows]",
        );
        if (list?.style.visibility !== "hidden") markFirstPaint();
      }
      if (onItemMeasured) {
        for (const { data, size } of rendered) {
          if (data) onItemMeasured(data.key, size);
        }
      }
    },
    [firstPaintDone, markFirstPaint, onItemMeasured],
  );

  useLayoutEffect(() => {
    if (empty) {
      markFirstPaint();
      return;
    }
    if (!showLoading) return;
    const timeoutId = window.setTimeout(() => {
      setPaintExpired(true);
      markFirstPaint();
    }, FIRST_PAINT_TIMEOUT_MS);
    return () => window.clearTimeout(timeoutId);
  }, [empty, showLoading, markFirstPaint]);

  const scrollAnchorValue = useMemo(
    () => ({ preserveScrollAnchor, prepareScrollAnchor }),
    [preserveScrollAnchor, prepareScrollAnchor],
  );

  return (
    <ChatScrollAnchorContext.Provider value={scrollAnchorValue}>
      <Box
        ref={wrapperRef}
        className={styles.virtualizedListWrapper}
        style={{
          flexGrow: 1,
          height: "100%",
          minWidth: 0,
          maxWidth: "100%",
          overflow: "hidden",
          position: "relative",
        }}
        data-following-scrollbar={
          isStreaming && !showFollowButton ? "true" : "false"
        }
        data-testid="chat-virtualized-list-wrapper"
      >
        {visibility !== "initial" && (
          <Virtuoso<T, ChatListSlots>
            ref={virtuosoRef}
            data={items}
            alignToBottom={alignToBottom}
            firstItemIndex={firstItemIndex}
            rangeChanged={onRangeChanged}
            startReached={hasOlderHistory ? undefined : onStartReached}
            computeItemKey={computeItemKey}
            itemContent={itemContent}
            components={components}
            context={slots}
            itemsRendered={
              firstPaintDone && !onItemMeasured
                ? undefined
                : handleItemsRendered
            }
            heightEstimates={heightEstimates}
            atBottomStateChange={handleAtBottomChange}
            totalListHeightChanged={maintainPosition}
            initialTopMostItemIndex={
              jump && !jump.latest && items[jump.index]
                ? { index: jump.index, align: "start" }
                : initialScrollIndex !== undefined
                  ? { index: initialScrollIndex, align: "end" }
                  : undefined
            }
            atBottomThreshold={20}
            increaseViewportBy={viewportPadding}
            defaultItemHeight={
              hasOlderHistory
                ? COMPACT_HISTORY_ITEM_HEIGHT
                : DEFAULT_ITEM_HEIGHT
            }
            itemSize={firstPaintDone ? measureHeight : initialHeight}
            minOverscanItemCount={VIRTUOSO_MIN_OVERSCAN_ITEM_COUNT}
            skipAnimationFrameInResizeObserver={true}
          />
        )}
        {showLoading && (
          <ChatLoading
            overlay
            onScrollIntent={
              jump?.restoring ? () => markUserInput("pointer") : undefined
            }
          />
        )}
        {showFollowButton &&
          (renderFollow ? (
            renderFollow(handleFollowClick)
          ) : (
            <ScrollToBottomButton onClick={handleFollowClick} />
          ))}
      </Box>
    </ChatScrollAnchorContext.Provider>
  );
}

VirtualizedChatList.displayName = "VirtualizedChatList";
