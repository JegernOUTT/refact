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
const VIRTUOSO_MIN_OVERSCAN_ITEM_COUNT = { top: 4, bottom: 6 };
const IDLE_VIEWPORT_PADDING = { top: 400, bottom: 600 };
const STREAMING_VIEWPORT_PADDING = { top: 400, bottom: 800 };
const FIRST_PAINT_TIMEOUT_MS = 3000;
const FOLLOW_BUTTON_DISTANCE_THRESHOLD_PX = 200;
const PIN_TO_BOTTOM_TOLERANCE_PX = 20;

function transcriptFits(scroller: HTMLElement) {
  return (
    scroller.clientHeight > 0 && scroller.scrollHeight <= scroller.clientHeight
  );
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
  jump?: {
    index: number;
    nonce: number;
    latest?: boolean;
    offset?: number;
    onReady?: (row: HTMLElement) => undefined | (() => void);
    onCancel?: () => void;
  };
  firstItemIndex?: number;
  onRangeChanged?: (range: ListRange) => void;
  onStartReached?: () => void;
  onItemMeasured?: (key: string, height: number) => void;
  footer?: React.ReactNode;
  header?: React.ReactNode;
  onFollowingChange?: (following: boolean) => void;
  renderFollow?: (onFollow: () => void) => React.ReactNode;
  isStreaming?: boolean;
};

export function VirtualizedChatList<T extends { key: string }>({
  items,
  renderItem,
  estimateItemHeight,
  initialScrollIndex,
  jump,
  firstItemIndex = 0,
  onRangeChanged,
  onStartReached,
  onItemMeasured,
  footer,
  header,
  renderFollow,
  onFollowingChange,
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
  const [firstPaintDone, setFirstPaintDone] = useState(items.length === 0);
  const heightEstimateCacheRef = useRef(new Map<string, number>());
  const scrollIntent = useRef<"up" | "down" | "pointer">();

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
    (intent: "up" | "down" | "pointer") => {
      const scroller = scrollerRef.current;
      if (following.current && scroller && transcriptFits(scroller)) return;
      lastUserInputTsRef.current = performance.now();
      scrollIntent.current = intent;
      cancelRestore();
      explicitHold.current = false;
      if (intent === "up") setFollowing(false);
      if (!following.current && scroller) {
        readingAnchor.current = captureScrollAnchor(scroller, undefined, true);
      }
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
      (!explicitHold.current || readingAnchor.current) &&
      transcriptFits(scroller)
    )
      setFollowing(true);
    if (following.current) {
      scroller.scrollTop = scroller.scrollHeight;
    } else if (readingAnchor.current) {
      restoreScrollAnchor(scroller, readingAnchor.current);
    }
    lastScrollTopRef.current = scroller.scrollTop;
  }, [setFollowing]);

  useLayoutEffect(() => {
    if (!hasMeasuredHeight) return;
    const scroller = scrollerRef.current;
    if (!scroller) return;
    const observer = new ResizeObserver(maintainPosition);
    observer.observe(scroller);
    const list = scroller.querySelector("[data-chat-virtualized-rows]");
    if (list) observer.observe(list);
    return () => observer.disconnect();
  }, [hasMeasuredHeight, maintainPosition]);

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
      if (anchor && reconcileProseAnchor(anchor, records)) maintainPosition();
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
      maintainPosition();
      if (!jump.onReady) return;
      // A folded member may only exist after several asynchronous renders.
      const observer = new MutationObserver(() => {
        const target = row.querySelector<HTMLElement>(
          "[data-trajectory-target]",
        );
        if (!target) return;
        const anchor = captureTriggerAnchor(scroller, target);
        if (!anchor) return;
        observer.disconnect();
        cancelAnchorRestoreRef.current?.();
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
    const mounted = findItemByKey(scroller, item.key);
    if (!mounted || mounted.querySelector("[data-history-placeholder]")) {
      virtuosoRef.current?.scrollToIndex({
        index: jump.index,
        align: "start",
        offset: -offset,
        behavior: "auto",
      });
    }
  }, [
    cancelRestore,
    hasMeasuredHeight,
    items,
    jump,
    maintainPosition,
    setFollowing,
  ]);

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
          markUserInput(event.deltaY < 0 ? "up" : "down");
          // A delta can grow the reply between wheel and scroll. Recognize a
          // pixel gesture that reaches the current edge before it moves away.
          const scroller = event.currentTarget;
          if (
            !following.current &&
            event.deltaY > 0 &&
            event.deltaMode === 0 &&
            scroller.scrollTop + scroller.clientHeight + event.deltaY >=
              scroller.scrollHeight
          )
            setFollowing(true);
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
        if (!following.current && !explicitHold.current && delta !== 0) {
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
      return (
        <Flex
          ref={ref}
          direction="column"
          data-chat-virtualized-rows=""
          className={styles.content}
          p="2"
          gap="1"
          style={style}
          {...props}
        >
          {children}
        </Flex>
      );
    });
    return ListComponent;
  }, []);

  // Slot content changes without replacing the component types (and their state).
  const slots = useMemo(() => ({ header, footer }), [header, footer]);
  const components = useMemo(
    () => ({ Header, Scroller, List, Footer }),
    [Scroller, List],
  );

  const viewportPadding = isStreaming
    ? STREAMING_VIEWPORT_PADDING
    : IDLE_VIEWPORT_PADDING;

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
      if (rendered.length > 0) markFirstPaint();
      if (onItemMeasured) {
        for (const { data, size } of rendered) {
          if (data) onItemMeasured(data.key, size);
        }
      }
    },
    [markFirstPaint, onItemMeasured],
  );

  useLayoutEffect(() => {
    if (firstPaintDone) return;
    if (items.length === 0) {
      markFirstPaint();
      return;
    }
    const timeoutId = window.setTimeout(markFirstPaint, FIRST_PAINT_TIMEOUT_MS);
    return () => window.clearTimeout(timeoutId);
  }, [firstPaintDone, items.length, markFirstPaint]);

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
            firstItemIndex={firstItemIndex}
            rangeChanged={onRangeChanged}
            startReached={onStartReached}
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
                ? {
                    index: jump.index,
                    align: "start",
                    offset: -(jump.offset ?? 0),
                  }
                : initialScrollIndex !== undefined
                  ? { index: initialScrollIndex, align: "end" }
                  : undefined
            }
            atBottomThreshold={20}
            increaseViewportBy={viewportPadding}
            defaultItemHeight={DEFAULT_ITEM_HEIGHT}
            minOverscanItemCount={VIRTUOSO_MIN_OVERSCAN_ITEM_COUNT}
            skipAnimationFrameInResizeObserver={true}
          />
        )}
        {!firstPaintDone && <ChatLoading overlay />}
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
