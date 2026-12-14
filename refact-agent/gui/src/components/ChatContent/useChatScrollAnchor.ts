import type React from "react";
import { createContext, useContext } from "react";

export type ScrollAnchorTrigger =
  | HTMLElement
  | React.SyntheticEvent
  | Event
  | null
  | undefined;

export interface PreserveScrollAnchorOptions {
  trigger?: ScrollAnchorTrigger;
  settleElement?: () => HTMLElement | null;
}

export type PreserveScrollAnchor = (
  mutate: () => void,
  options?: PreserveScrollAnchorOptions,
) => void;
export type PrepareScrollAnchor = (trigger?: ScrollAnchorTrigger) => void;

export interface ChatScrollAnchorValue {
  preserveScrollAnchor: PreserveScrollAnchor;
  prepareScrollAnchor: PrepareScrollAnchor;
}

export const ChatScrollAnchorContext = createContext<ChatScrollAnchorValue>({
  preserveScrollAnchor: (mutate) => mutate(),
  prepareScrollAnchor: () => undefined,
});

export function useChatScrollAnchor(): PreserveScrollAnchor {
  return useContext(ChatScrollAnchorContext).preserveScrollAnchor;
}

export function usePrepareChatScrollAnchor(): PrepareScrollAnchor {
  return useContext(ChatScrollAnchorContext).prepareScrollAnchor;
}

export interface ScrollAnchorSnapshot {
  element: HTMLElement;
  key: string | null;
  topOffset: number;
  fallback?: { key: string; topOffset: number } | null;
  nested?: { identity: string; topOffset: number };
  prose?: string;
}

const ANCHOR_SELECTOR = "[data-chat-scroll-anchor-item='true']";
const BOTTOM_TOLERANCE_PX = 24;
export const RESTORE_FRAME_COUNT = 18;
export const RESTORE_MAX_MS = 900;

function isNearBottom(scroller: HTMLElement): boolean {
  return (
    scroller.scrollTop + scroller.clientHeight >=
    scroller.scrollHeight - BOTTOM_TOLERANCE_PX
  );
}

export function resolveAnchorTrigger(
  trigger: ScrollAnchorTrigger,
): HTMLElement | null {
  if (!trigger) return null;
  if (trigger instanceof HTMLElement) return trigger;
  const target =
    "currentTarget" in trigger && trigger.currentTarget instanceof HTMLElement
      ? trigger.target instanceof HTMLElement
        ? trigger.target
        : trigger.currentTarget
      : trigger.target;
  return target instanceof HTMLElement ? target : null;
}

const NESTED_SELECTOR =
  "[data-member-key],[data-trajectory-tool],[data-nested-call-id]";

function nestedIdentity(element: HTMLElement) {
  const { nestedCallId, nestedCallSeq, trajectoryTool, memberKey } =
    element.dataset;
  return JSON.stringify([
    memberKey,
    trajectoryTool,
    nestedCallId,
    nestedCallSeq,
  ]);
}

const PROSE_BLOCKS =
  "[data-assistant-prose] > div, [data-user-message-text] > div";

function blockText(element: Element) {
  if (!element.matches("p,li,h1,h2,h3,h4,h5,h6,blockquote")) return;
  return element.textContent?.slice(0, 160);
}

export function captureTriggerAnchor(
  scroller: HTMLElement,
  trigger: HTMLElement,
): ScrollAnchorSnapshot | null {
  if (!scroller.contains(trigger)) return null;
  const scrollerRect = scroller.getBoundingClientRect();
  const rect = trigger.getBoundingClientRect();
  const item = trigger.closest<HTMLElement>(ANCHOR_SELECTOR);
  const visibilityRect = item ? item.getBoundingClientRect() : rect;
  if (
    visibilityRect.bottom <= scrollerRect.top ||
    visibilityRect.top >= scrollerRect.bottom
  ) {
    return null;
  }
  const key = item?.dataset.chatScrollAnchorKey ?? null;
  const nested = trigger.closest<HTMLElement>(NESTED_SELECTOR);
  return {
    element: trigger,
    key: null,
    topOffset: rect.top - scrollerRect.top,
    prose: trigger.parentElement?.matches(PROSE_BLOCKS)
      ? blockText(trigger)
      : undefined,
    nested: nested
      ? {
          identity: nestedIdentity(nested),
          topOffset: nested.getBoundingClientRect().top - scrollerRect.top,
        }
      : undefined,
    fallback:
      item && key
        ? {
            key,
            topOffset: item.getBoundingClientRect().top - scrollerRect.top,
          }
        : null,
  };
}

export function captureScrollAnchor(
  scroller: HTMLElement,
  trigger?: ScrollAnchorTrigger,
  includeBottom = false,
): ScrollAnchorSnapshot | null {
  const triggerElement = resolveAnchorTrigger(trigger);
  if (triggerElement) {
    const snapshot = captureTriggerAnchor(scroller, triggerElement);
    if (snapshot) return snapshot;
  }

  if (!includeBottom && isNearBottom(scroller)) return null;

  const scrollerRect = scroller.getBoundingClientRect();
  const anchorItems = scroller.querySelectorAll<HTMLElement>(ANCHOR_SELECTOR);

  let bestAnchor: ScrollAnchorSnapshot | null = null;
  // Prefer what the reader sees in the middle, not the tallest row near
  // the top. A small loading row between those two can expand by screens.
  const middle = (scrollerRect.top + scrollerRect.bottom) / 2;
  let bestDistance = Infinity;

  for (const element of anchorItems) {
    const rect = element.getBoundingClientRect();
    if (rect.bottom <= scrollerRect.top || rect.top >= scrollerRect.bottom) {
      continue;
    }

    const distance = Math.max(rect.top - middle, middle - rect.bottom, 0);
    if (rect.height <= 0 || distance >= bestDistance) continue;

    bestAnchor = {
      element,
      key: element.dataset.chatScrollAnchorKey ?? null,
      topOffset: rect.top - scrollerRect.top,
    };
    bestDistance = distance;
    if (distance === 0) break;
  }

  if (bestAnchor) {
    // A single expanded run may span many viewports. Its wrapper alone
    // cannot compensate for an earlier member loading within that run.
    let nested: HTMLElement | undefined;
    for (const node of bestAnchor.element.querySelectorAll<HTMLElement>(
      NESTED_SELECTOR,
    )) {
      const rect = node.getBoundingClientRect();
      if (rect.top >= scrollerRect.bottom) break;
      if (rect.height <= 0 || rect.bottom <= scrollerRect.top) continue;
      if (nested && !nested.contains(node)) {
        if (nested.getBoundingClientRect().top >= scrollerRect.top) break;
      }
      nested = node;
    }
    if (nested) return captureTriggerAnchor(scroller, nested) ?? bestAnchor;

    // A late image can move text inside a multi-screen reply without moving
    // the row itself. Locate a visible Markdown block without walking every
    // paragraph of a long answer on each scroll event.
    const blocks = bestAnchor.element.querySelector(PROSE_BLOCKS)?.children;
    if (blocks && blocks.length > 1) {
      let low = 0;
      let high = blocks.length - 1;
      while (low < high) {
        const index = (low + high) >>> 1;
        if (blocks[index].getBoundingClientRect().bottom < middle)
          low = index + 1;
        else high = index;
      }
      const block = blocks[low];
      const rect = block.getBoundingClientRect();
      if (
        block instanceof HTMLElement &&
        rect.top < scrollerRect.bottom &&
        rect.bottom > scrollerRect.top
      )
        return captureTriggerAnchor(scroller, block) ?? bestAnchor;
    }
  }
  return bestAnchor;
}

export function findItemByKey(
  scroller: HTMLElement,
  key: string,
): HTMLElement | null {
  const anchorItems = scroller.querySelectorAll<HTMLElement>(ANCHOR_SELECTOR);
  for (const element of anchorItems) {
    if (element.dataset.chatScrollAnchorKey === key) return element;
  }
  return null;
}

// React can reuse a paragraph node for a different line after a rewrite. Only
// follow a unique match in the changed blocks, never a pre-existing duplicate.
export function reconcileProseAnchor(
  snapshot: ScrollAnchorSnapshot,
  records: MutationRecord[],
) {
  const { element, prose } = snapshot;
  if (!prose || (element.isConnected && blockText(element) === prose))
    return false;
  const owner = element.closest(ANCHOR_SELECTOR);
  const key = snapshot.fallback?.key;
  const candidates = new Set<HTMLElement>();
  const check = (node: Node) => {
    const block = node instanceof HTMLElement ? node : node.parentElement;
    if (
      !block ||
      !block.parentElement?.matches(PROSE_BLOCKS) ||
      blockText(block) !== prose
    )
      return;
    const row = block.closest<HTMLElement>(ANCHOR_SELECTOR);
    if (
      row &&
      (owner ? row === owner : row.dataset.chatScrollAnchorKey === key)
    )
      candidates.add(block);
  };
  for (const record of records) {
    check(record.target);
    for (const node of record.addedNodes) check(node);
  }
  const [match] = candidates;
  if (candidates.size === 1) snapshot.element = match;
  else snapshot.prose = blockText(element);
  return true;
}

function findAnchorTarget(
  scroller: HTMLElement,
  snapshot: ScrollAnchorSnapshot,
): { element: HTMLElement; topOffset: number } | null {
  const key = snapshot.key ?? snapshot.fallback?.key;
  const { element, nested } = snapshot;
  const owner = element.closest<HTMLElement>(ANCHOR_SELECTOR);
  const member = nested ? element.closest<HTMLElement>(NESTED_SELECTOR) : null;
  const retained =
    scroller.contains(element) &&
    (!key || owner?.dataset.chatScrollAnchorKey === key);
  if (
    retained &&
    (!nested || (member && nestedIdentity(member) === nested.identity))
  ) {
    return { element, topOffset: snapshot.topOffset };
  }
  if (key) {
    const row = findItemByKey(scroller, key);
    if (!row) return null;
    if (nested) {
      for (const node of row.querySelectorAll<HTMLElement>(NESTED_SELECTOR)) {
        if (nestedIdentity(node) === nested.identity) {
          return { element: node, topOffset: nested.topOffset };
        }
      }
    }
    return {
      element: row,
      topOffset: snapshot.fallback?.topOffset ?? snapshot.topOffset,
    };
  }
  return null;
}

export function restoreScrollAnchor(
  scroller: HTMLElement,
  snapshot: ScrollAnchorSnapshot,
  userScroll = 0,
): boolean {
  const target = findAnchorTarget(scroller, snapshot);
  if (!target) return false;

  const scrollerRect = scroller.getBoundingClientRect();
  const rect = target.element.getBoundingClientRect();
  const delta = rect.top - scrollerRect.top - target.topOffset + userScroll;

  if (Math.abs(delta) < 0.5) return true;

  scroller.scrollTop += delta;
  return true;
}

export interface ScheduleScrollAnchorOptions {
  settleElement?: () => HTMLElement | null;
  maxMs?: number;
  onDone?: () => void;
}

export function scheduleScrollAnchorRestore(
  scroller: HTMLElement,
  snapshot: ScrollAnchorSnapshot,
  onRestoreFrame?: () => void,
  options: ScheduleScrollAnchorOptions = {},
): () => void {
  const { settleElement, maxMs = RESTORE_MAX_MS, onDone } = options;
  let frame = 0;
  let animationFrame = 0;
  let finished = false;
  let settled = !settleElement;

  const restore = () => {
    restoreScrollAnchor(scroller, snapshot);
    onRestoreFrame?.();
  };

  const finish = () => {
    if (finished) return;
    finished = true;
    window.cancelAnimationFrame(animationFrame);
    window.clearTimeout(timeout);
    scroller.removeEventListener("transitionend", handleTransitionEnd);
    onDone?.();
  };

  const handleTransitionEnd = (event: Event) => {
    const element = settleElement?.();
    if (!element || event.target !== element) return;
    restore();
    settled = true;
    if (frame >= RESTORE_FRAME_COUNT) finish();
  };

  const restoreFrame = () => {
    if (finished) return;
    restore();
    frame += 1;
    if (frame >= RESTORE_FRAME_COUNT && settled) {
      finish();
      return;
    }
    animationFrame = window.requestAnimationFrame(restoreFrame);
  };

  const timeout = window.setTimeout(() => {
    if (finished) return;
    restore();
    finish();
  }, maxMs);

  if (settleElement) {
    scroller.addEventListener("transitionend", handleTransitionEnd);
  }
  animationFrame = window.requestAnimationFrame(restoreFrame);

  return finish;
}
