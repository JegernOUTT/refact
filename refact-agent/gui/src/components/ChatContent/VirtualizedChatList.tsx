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
  findAnchorTarget,
  findItemByKey,
  movedWithinRow,
  moveScrollAnchor,
  rebaseScrollAnchor,
  reconcileProseAnchor,
  restoreScrollAnchor,
  ChatScrollAnchorContext,
  scheduleScrollAnchorRestore,
  type PrepareScrollAnchor,
  type PreserveScrollAnchor,
  type ScrollAnchorSnapshot,
  type ScrollAnchorTarget,
} from "./useChatScrollAnchor";

const SCROLL_INTENT_MS = 500;
const PASSIVE_SCROLL_GRACE_MS = 250;
const FRAME_LEFT_MS = 50;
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

type ModeledRow = { height: number; knownSize: string | undefined };

function modeledHeight(rows: WeakMap<Element, ModeledRow>, row: HTMLElement) {
  const measured = rows.get(row);
  // A render after Virtuoso's measurement carries its newer size.
  if (measured && measured.knownSize === row.dataset.knownSize)
    return measured.height;
  const known = Number(row.dataset.knownSize);
  return Number.isFinite(known) ? known : undefined;
}

function unmodeledHeight(rows: WeakMap<Element, ModeledRow>, row: Element) {
  if (!(row instanceof HTMLElement)) return 0;
  const modeled = modeledHeight(rows, row);
  if (modeled === undefined) return 0;
  // Virtuoso models whole pixels, but the row moved the reader exactly.
  const excess = row.getBoundingClientRect().height - modeled;
  return Math.abs(excess) > 0.5 ? excess : 0;
}

// Rows that mounted or resized since Virtuoso last measured them already move
// the reader, while Virtuoso still places them at the old height. Scrolling
// by that amount leaves Virtuoso's range: it renders an empty window and
// unmounts the rows before measuring them, so every remount repeats the jump.
function unmodeledShiftAbove(
  list: HTMLElement,
  anchor: ScrollAnchorSnapshot,
  target: ScrollAnchorTarget,
  rows: WeakMap<Element, ModeledRow>,
) {
  let row: Element | null = target.element;
  while (row && row.parentElement !== list) row = row.parentElement;
  if (!row) return 0;
  let shift = movedWithinRow(anchor, target);
  if (!unmodeledHeight(rows, row)) {
    // Virtuoso knows this change by now. A later one starts from here.
    rebaseScrollAnchor(anchor, target);
    shift = 0;
  }
  for (
    let above = row.previousElementSibling;
    above;
    above = above.previousElementSibling
  )
    shift += unmodeledHeight(rows, above);
  return shift;
}

type ScrollNotice = Event & {
  suppressFlushSync?: boolean;
  refactScrollNotice?: boolean;
};

const announced = new WeakSet<HTMLElement>();

// Virtuoso reads its offset only from scroll events, which arrive a frame after
// a scripted scroll. A range computed from the stale offset in between mounts
// rows screens away and compensates for them a second time.
function noticeScroll(scroller: HTMLElement) {
  const notice: ScrollNotice = new Event("scroll");
  notice.suppressFlushSync = true;
  notice.refactScrollNotice = true;
  scroller.dispatchEvent(notice);
}

function announceScroll(scroller: HTMLElement) {
  if (announced.has(scroller)) return;
  announced.add(scroller);
  queueMicrotask(() => {
    announced.delete(scroller);
    if (scroller.isConnected) noticeScroll(scroller);
  });
}

// Virtuoso's own compensation is not wheel motion.
function announceScrollBy(
  scroller: HTMLElement,
  onShift: (delta: number) => void,
) {
  const native = scroller.scrollBy.bind(scroller);
  let dropping = false;
  const scrollBy = (options?: ScrollToOptions | number, y = 0) => {
    // For rows dropped at the front it scrolls once by their offset, with no
    // behavior, and can then compensate for the same height again.
    if (dropping) return;
    if (
      typeof options === "object" &&
      !options.behavior &&
      (options.top ?? 0) < 0
    ) {
      dropping = true;
      queueMicrotask(() => {
        dropping = false;
      });
    }
    const before = scroller.scrollTop;
    if (typeof options === "number") native(options, y);
    else native(options);
    onShift(scroller.scrollTop - before);
    announceScroll(scroller);
  };
  scroller.scrollBy = scrollBy;
  return () => {
    if (scroller.scrollBy === scrollBy)
      delete (scroller as Partial<HTMLElement>).scrollBy;
  };
}

// A wheel or touch over an embedded frame scrolls the transcript, but only the
// frame gets the event.
function overEmbeddedFrame(scroller: HTMLElement) {
  if (scroller.querySelector("iframe:hover")) return true;
  if (!window.matchMedia("(hover: none)").matches) return false;
  const view = scroller.getBoundingClientRect();
  return Array.from(scroller.querySelectorAll("iframe")).some((frame) => {
    const { top, bottom } = frame.getBoundingClientRect();
    return bottom > view.top && top < view.bottom;
  });
}

// A page that gets shorter pulls the offset up to its new end, and the browser
// scrolls from there. Only the second part is the reader's.
function scrolledSince(scroller: HTMLElement, from: number) {
  const top = scroller.scrollTop;
  const end = scroller.scrollHeight - scroller.clientHeight;
  if (from <= end + 1) return top - from;
  return top >= end - 1 ? 0 : top - end;
}

function pulledToEnd(scroller: HTMLElement, from: number) {
  return scroller.scrollTop !== from && !scrolledSince(scroller, from);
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
  keepRestore?: boolean;
  onLeave?: (wrapper: HTMLElement) => void;
  onUserInput?: () => void;
  renderFollow?: (onFollow: () => void) => React.ReactNode;
  isStreaming?: boolean;
};

type ListContents<T extends { key: string }> = Pick<
  VirtualizedChatListProps<T>,
  "items" | "jump" | "alignToBottom"
> & { sourceIndex: number };

export function VirtualizedChatList<T extends { key: string }>({
  items: latestItems,
  renderItem,
  estimateItemHeight,
  initialScrollIndex,
  hasOlderHistory = false,
  alignToBottom: latestAlignment = false,
  jump: latestJump,
  firstItemIndex: firstSourceIndex = 0,
  onRangeChanged,
  onStartReached,
  onHistoryEdge,
  onItemMeasured,
  footer,
  header,
  renderFollow,
  onFollowingChange,
  keepRestore = false,
  onLeave,
  onUserInput,
  isStreaming = false,
}: VirtualizedChatListProps<T>) {
  const [prepended, setPrepended] = useState<ListContents<T>>();
  const { items, sourceIndex, jump, alignToBottom } = prepended ?? {
    items: latestItems,
    sourceIndex: firstSourceIndex,
    jump: latestJump,
    alignToBottom: latestAlignment,
  };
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
  const [modeledRows] = useState(() => new WeakMap<Element, ModeledRow>());
  const [placedAnchors] = useState(() => new WeakSet<ScrollAnchorSnapshot>());
  const heldShift = useRef<{ page: HTMLElement; shift: number }>();
  const keptAnchor = useRef<ScrollAnchorSnapshot>();
  const attachList = useRef<React.ForwardedRef<HTMLDivElement>>(null);
  const seeking = useRef(false);
  const leftFrameTsRef = useRef(-Infinity);
  const firstIndex = useRef(sourceIndex);
  const indexShift = useRef(0);
  // Virtuoso keeps heights by index. Leave the row being read at its own,
  // whatever changes above it.
  const firstItemIndex = useMemo(() => {
    const anchor = following.current ? null : readingAnchor.current;
    const key = anchor?.key ?? anchor?.fallback?.key;
    const index = key ? items.findIndex((item) => item.key === key) : -1;
    const row =
      key && index >= 0 && scrollerRef.current
        ? findItemByKey(scrollerRef.current, key)?.closest<HTMLElement>(
            "[data-item-index]",
          )
        : undefined;
    return row
      ? Number(row.dataset.itemIndex) - index
      : sourceIndex + indexShift.current;
  }, [items, sourceIndex]);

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
  const streaming = useRef(isStreaming);
  useLayoutEffect(() => {
    callbacks.current = { onLeave, onUserInput };
    streaming.current = isStreaming;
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

  const holdUnmodeledShift = useCallback(
    (scroller: HTMLElement) => {
      const list = scroller.querySelector<HTMLDivElement>(
        "[data-chat-virtualized-rows]",
      );
      const page = list?.parentElement;
      if (!page) return false;
      const held =
        heldShift.current?.page === page ? heldShift.current.shift : 0;
      const anchor = following.current ? null : readingAnchor.current;
      const target = anchor && findAnchorTarget(scroller, anchor);
      const shift = target
        ? unmodeledShiftAbove(list, anchor, target, modeledRows)
        : 0;
      if (shift === held) return false;
      // This can make the page longer again, and hide that it pulled the offset.
      lastScrollTopRef.current =
        scroller.scrollTop - scrolledSince(scroller, lastScrollTopRef.current);
      // Hold the reader visually until Virtuoso measures; then scroll. The page
      // moves as a whole, so that its end and its footer stay with the rows.
      page.style.translate = shift ? `0 ${-shift}px` : "";
      heldShift.current = { page, shift };
      // Virtuoso measures the rows once the list as a whole is resized, which
      // may never happen. It also does so when it is given the list again.
      const attach = attachList.current;
      if (shift && typeof attach === "function") {
        attach(null);
        attach(list);
      }
      return true;
    },
    [modeledRows],
  );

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
        if (scrollerRef.current) holdUnmodeledShift(scrollerRef.current);
      }
    },
    [cancelRestore, holdUnmodeledShift, onFollowingChange],
  );

  // The row in the middle can be the one being held. Keep the last anchor
  // until Virtuoso has measured it.
  const retakeAnchor = useCallback((scroller: HTMLElement) => {
    const anchor = heldShift.current?.shift ? readingAnchor.current : null;
    const target = anchor && findAnchorTarget(scroller, anchor);
    if (!target) {
      readingAnchor.current = captureScrollAnchor(scroller, undefined, true);
      return;
    }
    const { top } = target.element.getBoundingClientRect();
    readingAnchor.current = keptAnchor.current = moveScrollAnchor(
      anchor,
      target,
      top - scroller.getBoundingClientRect().top - target.topOffset,
    );
  }, []);

  // Content can resize between two frames. Place the reader by their own scroll
  // first, or the next anchor would take in the shift. Focus and find in page
  // scroll to a place instead, which already counts the shift.
  const takePosition = useCallback(
    (scroller: HTMLElement, byReader: boolean) => {
      const scrolled = scrolledSince(scroller, lastScrollTopRef.current);
      const last = byReader ? readingAnchor.current : null;
      const known = last && findAnchorTarget(scroller, last);
      const anchor = known
        ? last
        : captureScrollAnchor(scroller, undefined, true);
      readingAnchor.current = anchor;
      holdUnmodeledShift(scroller);
      // A write can stop a smooth scroll: leave out what only rounding explains.
      if (anchor && (known ?? !byReader))
        restoreScrollAnchor(scroller, anchor, known ? scrolled : 0, 2);
      if (byReader) retakeAnchor(scroller);
      lastScrollTopRef.current = scroller.scrollTop;
    },
    [holdUnmodeledShift, retakeAnchor],
  );

  // Virtuoso can compensate for prepends itself. Correct only the residual
  // displacement of the same DOM anchor, not the change in total height.
  const maintainPosition = useCallback(() => {
    const scroller = scrollerRef.current;
    if (!scroller?.getBoundingClientRect().height) return;
    suppressPassiveScrollUntilRef.current =
      performance.now() + PASSIVE_SCROLL_GRACE_MS;
    const scrolled = scrolledSince(scroller, lastScrollTopRef.current);
    holdUnmodeledShift(scroller);
    // Collapsing a long reply can remove the scroll range altogether. There
    // is no longer a reading position to protect, even after a manual hold.
    if (
      !following.current &&
      !heldShift.current?.shift &&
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
          ? consumeWheelMotion(wheel, scrolled)
          : 0;
      const placed = restoreScrollAnchor(
        scroller,
        readingAnchor.current,
        applied,
      );
      if (applied || (placed && readingAnchor.current === keptAnchor.current))
        retakeAnchor(scroller);
    }
    lastScrollTopRef.current = scroller.scrollTop;
  }, [holdUnmodeledShift, retakeAnchor, setFollowing]);

  const markUserInput = useCallback(
    (intent: "up" | "down" | "pointer", pixels = 0) => {
      const scroller = scrollerRef.current;
      callbacks.current.onUserInput?.();
      seeking.current = false;
      if (!scroller) return;
      // A shorter page can leave the reader at its end until the resize is
      // handled. Wheeling down from there would follow.
      if (!following.current && pulledToEnd(scroller, lastScrollTopRef.current))
        maintainPosition();
      if (following.current && transcriptFits(scroller)) return;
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
      const scrolled = scrolledSince(scroller, lastScrollTopRef.current);
      if (pixels) {
        // Chromium's passive wheel can see either side of the native motion.
        // A stream moves its edge away: count each notch once against the
        // edge at the start of this burst. An idle transcript only grows
        // from late measurements, which must not pull the reader down.
        const wheel = previous ?? {
          pending: 0,
          remaining:
            scroller.scrollHeight -
            scroller.clientHeight -
            Math.min(top, lastScrollTopRef.current),
        };
        wheel.remaining -= pixels;
        wheel.pending += pixels;
        consumeWheelMotion(wheel, scrolled);
        const edge = streaming.current
          ? wheel.remaining
          : scroller.scrollHeight - scroller.clientHeight - top - wheel.pending;
        if (pixels > 0 && edge <= 0) {
          setFollowing(true);
          return;
        }
        pixelWheel.current = wheel;
      }
      readingAnchor.current = anchor;
      if (!anchor || scrolled) takePosition(scroller, true);
    },
    [cancelRestore, maintainPosition, setFollowing, takePosition],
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

  // Nobody scrolls a hidden tab, but its layout can still shrink and clamp the
  // offset. Put the reader back before the first frame reports the clamp as a
  // scroll, which would make the clamped place the new anchor.
  useLayoutEffect(() => {
    const onVisibilityChange = () => {
      if (document.visibilityState !== "hidden") maintainPosition();
    };
    document.addEventListener("visibilitychange", onVisibilityChange);
    return () =>
      document.removeEventListener("visibilitychange", onVisibilityChange);
  }, [maintainPosition]);

  // Virtuoso takes two frames to place a prepend, and loses the reader if
  // another one comes in between. Show later contents once it is done.
  useLayoutEffect(() => {
    const prepends = firstItemIndex < firstIndex.current;
    const drops = firstItemIndex > firstIndex.current;
    firstIndex.current = firstItemIndex;
    indexShift.current = firstItemIndex - sourceIndex;
    // It scrolls by the rows dropped at the front, and renders right after.
    if (drops && scrollerRef.current) noticeScroll(scrollerRef.current);
    if (!prepends) return;
    setPrepended({ items, sourceIndex, jump, alignToBottom });
    let frame = requestAnimationFrame(() => {
      frame = requestAnimationFrame(() => {
        setPrepended(undefined);
      });
    });
    return () => {
      cancelAnimationFrame(frame);
    };
  }, [alignToBottom, firstItemIndex, items, jump, sourceIndex]);

  const sourceOffset = sourceIndex - firstItemIndex;
  const reported = useRef<ListRange>();
  const handleRangeChanged = useCallback(
    (range: ListRange) => {
      reported.current = range;
      onRangeChanged?.({
        startIndex: range.startIndex + sourceOffset,
        endIndex: range.endIndex + sourceOffset,
      });
    },
    [onRangeChanged, sourceOffset],
  );
  // Virtuoso does not repeat a range for a new listener, or one that is only
  // renumbered.
  useLayoutEffect(() => {
    if (reported.current) handleRangeChanged(reported.current);
  }, [handleRangeChanged]);

  // Virtuoso reports the height of new contents before they are on the page.
  const handleTotalHeight = useCallback(() => {
    if (firstIndex.current === firstItemIndex) maintainPosition();
  }, [firstItemIndex, maintainPosition]);

  // In those frames its sizes have already shifted, but mounted rows still
  // carry their old index. A row measured then would give its height to
  // another one, often far above the reader.
  const syncRows = useCallback(() => {
    const list = scrollerRef.current?.querySelector(
      "[data-chat-virtualized-rows]",
    );
    for (const row of list?.children ?? []) {
      if (!(row instanceof HTMLElement) || !row.dataset.itemIndex) continue;
      const index = String(Number(row.dataset.itemIndex) - firstIndex.current);
      if (row.dataset.index !== index) row.dataset.index = index;
      // An older measurement must not match again if this size comes back.
      if (modeledRows.get(row)?.knownSize !== row.dataset.knownSize)
        modeledRows.delete(row);
    }
  }, [modeledRows]);

  // Virtuoso can mount or evict rows around the reader in any commit.
  const syncHold = useCallback(() => {
    const scroller = scrollerRef.current;
    if (following.current || !scroller?.clientHeight) return;
    const anchor = readingAnchor.current;
    if (anchor && findAnchorTarget(scroller, anchor)) placedAnchors.add(anchor);
    // A far jump replaces every row, even one captured during that scroll.
    else if (!explicitHold.current && !(anchor && placedAnchors.has(anchor)))
      readingAnchor.current = captureScrollAnchor(scroller, undefined, true);
    // The page can be long enough again before anyone reports a resize.
    const pulled = pulledToEnd(scroller, lastScrollTopRef.current);
    if (holdUnmodeledShift(scroller) || pulled) maintainPosition();
  }, [holdUnmodeledShift, maintainPosition, placedAnchors]);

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
      // A late diagram above the reader must not be baked into the anchor
      // that the next scroll event captures before Virtuoso measures it.
      else if (records.some((record) => record.type === "childList"))
        syncHold();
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
  }, [hasMeasuredHeight, maintainPosition, showFollowButton, syncHold]);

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
          lastScrollTopRef.current = scroller.scrollTop;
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
            if (
              !jumpObserver.current &&
              !heldShift.current?.shift &&
              transcriptFits(scroller)
            )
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
      const releaseScrollBy = useRef<() => void>();
      // Rows commit before their scroller: a new callback per render would
      // detach scrollerRef for every row effect of that commit.
      const setScrollerNode = useCallback(
        (node: HTMLDivElement | null) => {
          releaseScrollBy.current?.();
          releaseScrollBy.current = node
            ? announceScrollBy(node, (shift) => {
                lastScrollTopRef.current += shift;
              })
            : undefined;
          scrollerRef.current = node;
          if (typeof ref === "function") {
            ref(node);
          } else if (ref) {
            ref.current = node;
          }
        },
        [ref],
      );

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
            const scroller = event.currentTarget;
            if (event.key === "End") setFollowing(true);
            else {
              readingAnchor.current = null;
              holdUnmodeledShift(scroller);
            }
            scroller.scrollTop = scrollsUp ? 0 : scroller.scrollHeight;
            lastScrollTopRef.current = scroller.scrollTop;
            // There is no scroll event if this is where the reader was.
            if (scrollsUp)
              readingAnchor.current = captureScrollAnchor(
                scroller,
                undefined,
                true,
              );
          }
        }
        onKeyDown?.(event);
      };

      const handleFocus: React.FocusEventHandler<HTMLDivElement> = (event) => {
        seeking.current = true;
        restProps.onFocus?.(event);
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

      // A scroll can move a frame away from the pointer. The browser reports
      // that before the scroll.
      const handleMouseOut: React.MouseEventHandler<HTMLDivElement> = (
        event,
      ) => {
        if (event.target instanceof HTMLIFrameElement)
          leftFrameTsRef.current = performance.now();
        restProps.onMouseOut?.(event);
      };

      const handleScroll: React.UIEventHandler<HTMLDivElement> = (event) => {
        // The native event for the same offset follows; only Virtuoso needs it now.
        if ((event.nativeEvent as ScrollNotice).refactScrollNotice) return;
        const scroller = event.currentTarget;
        const nextScrollTop = scroller.scrollTop;
        const distanceFromBottom =
          scroller.scrollHeight - scroller.clientHeight - nextScrollTop;
        distanceFromBottomRef.current = distanceFromBottom;
        const delta = scrolledSince(scroller, lastScrollTopRef.current);
        const wheel = pixelWheel.current;
        const wheeled = wheel ? consumeWheelMotion({ ...wheel }, delta) : 0;
        // The browser scrolls to what gets the focus, however recent the wheel.
        if (seeking.current && Math.abs(delta - wheeled) > 1)
          lastUserInputTsRef.current = -Infinity;
        const isRecent = () =>
          pointerDownRef.current ||
          performance.now() - lastUserInputTsRef.current < SCROLL_INTENT_MS;
        const explained =
          isRecent() &&
          (scrollIntent.current === "pointer" ||
            scrollIntent.current === (delta < 0 ? "up" : "down"));
        // The list records its own scrolls, so this one is the reader's.
        if (
          Math.abs(delta) > 1 &&
          !explained &&
          (delta > 0 || distanceFromBottom > 1) &&
          (overEmbeddedFrame(scroller) ||
            performance.now() - leftFrameTsRef.current < FRAME_LEFT_MS)
        )
          markUserInput(delta < 0 ? "up" : "down");
        const recentUserIntent = isRecent();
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
        if (following.current) lastScrollTopRef.current = nextScrollTop;
        else if (!delta && readingAnchor.current) maintainPosition();
        else if (explicitHold.current) lastScrollTopRef.current = nextScrollTop;
        else {
          // A large passive wheel may have moved beyond all mounted rows.
          // Capture after Virtuoso fills the window even if top is unchanged.
          if (pixelWheel.current) consumeWheelMotion(pixelWheel.current, delta);
          takePosition(scroller, recentUserIntent);
        }
        setShowFollowButton(
          !following.current ||
            distanceFromBottom > FOLLOW_BUTTON_DISTANCE_THRESHOLD_PX,
        );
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
          onFocus={handleFocus}
          onTouchStart={handleTouchStart}
          onTouchMove={handleTouchMove}
          onTouchEnd={handleTouchEnd}
          onTouchCancel={handleTouchCancel}
          onPointerDown={handlePointerDown}
          onPointerUp={handlePointerUp}
          onPointerCancel={handlePointerCancel}
          onPointerLeave={handlePointerLeave}
          onMouseOut={handleMouseOut}
          onScroll={handleScroll}
        >
          {children}
        </div>
      );
    });
    return ScrollerComponent;
  }, [
    holdUnmodeledShift,
    maintainPosition,
    markUserInput,
    setFollowing,
    takePosition,
  ]);

  const List = useMemo(() => {
    const ListComponent = React.forwardRef<
      HTMLDivElement,
      React.HTMLAttributes<HTMLDivElement>
    >(function VirtuosoList({ children, style, ...props }, ref) {
      // Virtuoso offsets a prepend until its queued scroll, in place of the
      // margin that keeps a short transcript at the bottom. Keep them both.
      const offset =
        typeof style?.marginTop === "number" ? Math.max(0, style.marginTop) : 0;
      // The offset goes a commit after the prepended rows are in place.
      const firstRow: unknown = Array.isArray(children) ? children[0] : null;
      const firstKey = React.isValidElement(firstRow) ? firstRow.key : null;
      const hidden = style?.visibility === "hidden";
      const wasHidden = useRef(false);
      useLayoutEffect(() => {
        attachList.current = ref;
      });
      useLayoutEffect(() => {
        if (offset && !following.current) {
          const scroller = scrollerRef.current;
          const list = scroller?.querySelector<HTMLElement>(
            "[data-chat-virtualized-rows]",
          );
          if (!scroller || !list) return;
          const { scrollHeight, clientHeight, scrollTop } = scroller;
          const moved = Math.min(
            offset,
            scrollHeight - clientHeight - scrollTop,
          );
          list.style.transform = `translateY(${-moved}px)`;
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
      }, [firstKey, hidden, offset, style?.paddingTop, style?.paddingBottom]);
      useLayoutEffect(syncRows);
      useLayoutEffect(syncHold);
      return (
        <Flex
          ref={ref}
          direction="column"
          data-chat-virtualized-rows=""
          className={styles.content}
          p="2"
          gap="1"
          style={
            offset
              ? {
                  ...style,
                  marginTop: "auto",
                  paddingTop: Number(style?.paddingTop ?? 0) + offset,
                }
              : style
          }
          {...props}
        >
          {children}
        </Flex>
      );
    });
    return ListComponent;
  }, [maintainPosition, syncHold, syncRows]);

  // Slot content changes without replacing the component types (and their state).
  const slots = useMemo(() => ({ header, footer }), [header, footer]);
  const components = useMemo(
    () => ({ Header, Scroller, List, Footer }),
    [Scroller, List],
  );

  const viewportPadding = isStreaming
    ? STREAMING_VIEWPORT_PADDING
    : IDLE_VIEWPORT_PADDING;

  const modelRow = useCallback(
    (row: HTMLElement, height: number) => {
      modeledRows.set(row, { height, knownSize: row.dataset.knownSize });
      return height;
    },
    [modeledRows],
  );
  const measureRow = useCallback(
    (row: HTMLElement) => {
      const height = modelRow(row, measureHeight(row));
      // After the last row Virtuoso reads its offset, and evicts the rows that
      // are far from it. Put the reader in place first.
      if (!row.nextElementSibling) maintainPosition();
      return height;
    },
    [maintainPosition, modelRow],
  );

  // Virtuoso retries its hidden initial seek on every size change. Measure
  // each mounted row once until it hands off to live scroll anchoring.
  const initialHeight = useMemo(() => {
    const heights = new WeakMap<HTMLElement, number>();
    return (row: HTMLElement) => {
      let height = heights.get(row);
      if (height === undefined) {
        height = measureHeight(row);
        heights.set(row, height);
      }
      return modelRow(row, height);
    };
  }, [modelRow]);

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
            rangeChanged={handleRangeChanged}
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
            totalListHeightChanged={handleTotalHeight}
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
            itemSize={firstPaintDone ? measureRow : initialHeight}
            minOverscanItemCount={VIRTUOSO_MIN_OVERSCAN_ITEM_COUNT}
            skipAnimationFrameInResizeObserver={true}
          />
        )}
        {showLoading && (
          <ChatLoading
            overlay
            onScrollIntent={
              jump?.restoring && !keepRestore
                ? () => markUserInput("pointer")
                : undefined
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
