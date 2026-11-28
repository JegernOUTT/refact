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
import { ScrollToBottomButton } from "../ScrollArea/ScrollToBottomButton";
import styles from "./ChatContent.module.css";
import { ChatLoading } from "./ChatLoading";
import {
  captureScrollAnchor,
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
  firstItemIndex?: number;
  onRangeChanged?: (range: ListRange) => void;
  onStartReached?: () => void;
  onItemMeasured?: (key: string, height: number) => void;
  footer?: React.ReactNode;
  header?: React.ReactNode;
  isStreaming?: boolean;
};

export function VirtualizedChatList<T extends { key: string }>({
  items,
  renderItem,
  estimateItemHeight,
  initialScrollIndex,
  firstItemIndex = 0,
  onRangeChanged,
  onStartReached,
  onItemMeasured,
  footer,
  header,
  isStreaming = false,
}: VirtualizedChatListProps<T>) {
  const virtuosoRef = useRef<VirtuosoHandle>(null);
  const [showFollowButton, setShowFollowButton] = useState(false);
  const autoFollowRef = useRef(true);
  const userScrolledUpRef = useRef(false);
  const lastScrollTopRef = useRef(0);
  const distanceFromBottomRef = useRef(0);
  const lastItemsSignatureRef = useRef<string | null>(null);
  const lastUserInputTsRef = useRef(0);
  const pointerDownRef = useRef(false);
  const suppressPassiveScrollUntilRef = useRef(0);
  const recentlyChangedOutputUntilRef = useRef(0);
  const wrapperRef = useRef<HTMLDivElement>(null);
  const scrollerRef = useRef<HTMLDivElement | null>(null);
  const pendingAnchorSnapshotRef = useRef<{
    snapshot: ScrollAnchorSnapshot | null;
    capturedAt: number;
  } | null>(null);
  const cancelAnchorRestoreRef = useRef<(() => void) | null>(null);
  const userToggleActiveRef = useRef(false);
  const preserveDepthRef = useRef(0);
  const [hasMeasuredHeight, setHasMeasuredHeight] = useState(false);
  const [firstPaintDone, setFirstPaintDone] = useState(items.length === 0);
  const heightEstimateCacheRef = useRef(new Map<string, number>());
  // Timestamp of the last active user input that should scroll downward.
  // Used to distinguish real user scroll-down from Virtuoso measurement
  // adjustments that passively change scrollTop.
  const lastActiveScrollDownTsRef = useRef(0);

  const markUserInput = useCallback(() => {
    lastUserInputTsRef.current = performance.now();
  }, []);

  useLayoutEffect(() => {
    const wrapper = wrapperRef.current;
    if (!wrapper) return;

    const updateMeasuredHeight = () => {
      setHasMeasuredHeight(
        wrapper.getBoundingClientRect().height >= MIN_MEASURED_LIST_HEIGHT,
      );
    };

    updateMeasuredHeight();
    const resizeObserver = new ResizeObserver(updateMeasuredHeight);
    resizeObserver.observe(wrapper);
    return () => resizeObserver.disconnect();
  }, []);

  useLayoutEffect(
    () => () => {
      cancelAnchorRestoreRef.current?.();
      cancelAnchorRestoreRef.current = null;
    },
    [],
  );

  const lastItemKey = items.length > 0 ? items[items.length - 1].key : "";
  const itemsSignature = `${items.length}:${lastItemKey}`;
  if (lastItemsSignatureRef.current !== itemsSignature) {
    lastItemsSignatureRef.current = itemsSignature;
    recentlyChangedOutputUntilRef.current =
      performance.now() + PASSIVE_SCROLL_GRACE_MS;
  }

  const handleAtBottomChange = useCallback((bottom: boolean) => {
    if (bottom && userScrolledUpRef.current) {
      // Reaching the bottom by any user-driven means (wheel, keyboard,
      // touch, scrollbar drag, ...) re-arms auto-follow by default. The
      // only excluded path is a suppressed passive Virtuoso correction
      // (anchor restore / measurement shift) that lands on the bottom
      // without any recent user intent.
      const now = performance.now();
      const recentUserIntent =
        pointerDownRef.current ||
        now - lastUserInputTsRef.current < SCROLL_INTENT_MS ||
        now - lastActiveScrollDownTsRef.current < SCROLL_INTENT_MS;
      const suppressedPassiveCorrection =
        now < suppressPassiveScrollUntilRef.current && !recentUserIntent;
      if (!suppressedPassiveCorrection) {
        autoFollowRef.current = true;
        userScrolledUpRef.current = false;
      }
    }
    setShowFollowButton(
      !bottom &&
        (userScrolledUpRef.current ||
          distanceFromBottomRef.current > FOLLOW_BUTTON_DISTANCE_THRESHOLD_PX),
    );
  }, []);

  const pinToBottomIfFollowing = useCallback(() => {
    if (userToggleActiveRef.current) return;
    if (!autoFollowRef.current || userScrolledUpRef.current) return;
    const scroller = scrollerRef.current;
    if (!scroller) return;
    if (distanceFromBottomRef.current > PIN_TO_BOTTOM_TOLERANCE_PX) return;
    suppressPassiveScrollUntilRef.current =
      performance.now() + PASSIVE_SCROLL_GRACE_MS;
    scroller.scrollTop = scroller.scrollHeight;
    lastScrollTopRef.current = scroller.scrollTop;
  }, []);

  // The scrollable tail includes the composer-clearance spacer, whose height
  // changes without a data change (dock growth, expand/collapse transitions,
  // window resize).
  // While follow is armed, re-pin to the true bottom so the glass panel
  // never covers the streaming tail; observing the scroller makes the pin
  // track CSS transitions frame-by-frame, keeping the text gliding in sync
  // with the panel.
  const handleTotalListHeightChanged = pinToBottomIfFollowing;

  useLayoutEffect(() => {
    if (!hasMeasuredHeight) return;
    const scroller = scrollerRef.current;
    if (!scroller) return;
    const observer = new ResizeObserver(pinToBottomIfFollowing);
    observer.observe(scroller);
    return () => observer.disconnect();
  }, [hasMeasuredHeight, pinToBottomIfFollowing]);

  const handleFollowClick = useCallback(() => {
    autoFollowRef.current = true;
    userScrolledUpRef.current = false;
    setShowFollowButton(false);
    if (items.length === 0) return;
    virtuosoRef.current?.scrollToIndex({
      index: items.length - 1,
      align: "end",
      behavior: "smooth",
    });
  }, [items.length]);

  const followOutput = useCallback(
    (isAtBottom: boolean) => {
      if (userToggleActiveRef.current) return false;
      if (userScrolledUpRef.current) return false;
      if (
        !isStreaming &&
        performance.now() > recentlyChangedOutputUntilRef.current
      ) {
        return false;
      }
      if (isAtBottom || autoFollowRef.current) {
        suppressPassiveScrollUntilRef.current =
          performance.now() + PASSIVE_SCROLL_GRACE_MS;
        return "auto";
      }
      return false;
    },
    [isStreaming],
  );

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
      preserveDepthRef.current += 1;
      try {
        mutate();
      } finally {
        preserveDepthRef.current -= 1;
      }

      if (!scroller || !snapshot) {
        userToggleActiveRef.current = false;
        return;
      }

      const isUserToggle = Boolean(options?.trigger);
      userToggleActiveRef.current = isUserToggle;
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
            if (isUserToggle) userToggleActiveRef.current = false;
          },
        },
      );
    },
    [],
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

        if (!wheelHandledByNestedScroller) {
          if (
            event.deltaY !== 0 &&
            !event.ctrlKey &&
            !event.shiftKey &&
            !event.defaultPrevented
          ) {
            cancelAnchorRestoreRef.current?.();
            cancelAnchorRestoreRef.current = null;
          }
          markUserInput();
          if (event.deltaY < 0) {
            autoFollowRef.current = false;
            userScrolledUpRef.current = true;
            setShowFollowButton(true);
          } else if (event.deltaY > 0) {
            lastActiveScrollDownTsRef.current = performance.now();
          }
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

        if (scrollsDown) {
          const now = performance.now();
          markUserInput();
          lastActiveScrollDownTsRef.current = now;
        } else if (scrollsUp) {
          markUserInput();
          autoFollowRef.current = false;
          userScrolledUpRef.current = true;
          setShowFollowButton(true);
        }

        onKeyDown?.(event);
      };

      const handleTouchStart: React.TouchEventHandler<HTMLDivElement> = (
        event,
      ) => {
        pointerDownRef.current = true;
        markUserInput();
        restProps.onTouchStart?.(event);
      };

      const handleTouchMove: React.TouchEventHandler<HTMLDivElement> = (
        event,
      ) => {
        markUserInput();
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
        pointerDownRef.current = true;
        markUserInput();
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
        const isSuppressedPassiveCorrection =
          now < suppressPassiveScrollUntilRef.current && !recentUserIntent;
        const isPassiveAdjustment =
          isSuppressedPassiveCorrection || !recentUserIntent;
        // Detect upward scroll as a safety net (keyboard, scrollbar drag,
        // touch, etc. — onWheel already covers mouse/trackpad). Use a +1px
        // tolerance to ignore sub-pixel Virtuoso measurement jitter.
        if (
          !isPassiveAdjustment &&
          nextScrollTop + 1 < lastScrollTopRef.current
        ) {
          autoFollowRef.current = false;
          userScrolledUpRef.current = true;
          setShowFollowButton(true);
          markUserInput();
        } else if (nextScrollTop > lastScrollTopRef.current + 1) {
          if (recentUserIntent) {
            lastActiveScrollDownTsRef.current = now;
          }
        }
        // NOTE: We intentionally do NOT infer "user scrolling down" from
        // scrollTop increases. Virtuoso's internal offset corrections during
        // item remeasurement can increase scrollTop without any user gesture,
        // and mistaking those for active scrolling would re-arm auto-follow
        // and cause visible scroll jumps while reading.
        setShowFollowButton(
          userScrolledUpRef.current ||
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
  }, [markUserInput]);

  const List = useMemo(() => {
    const ListComponent = React.forwardRef<
      HTMLDivElement,
      React.HTMLAttributes<HTMLDivElement>
    >(function VirtuosoList({ children, style, ...props }, ref) {
      return (
        <Flex
          ref={ref}
          direction="column"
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
        {hasMeasuredHeight && (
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
            totalListHeightChanged={handleTotalListHeightChanged}
            followOutput={followOutput}
            initialTopMostItemIndex={
              initialScrollIndex !== undefined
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
        {showFollowButton && (
          <ScrollToBottomButton onClick={handleFollowClick} />
        )}
      </Box>
    </ChatScrollAnchorContext.Provider>
  );
}

VirtualizedChatList.displayName = "VirtualizedChatList";
