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
  slot?: {
    parent: HTMLElement;
    index: number;
    row?: number;
    bottom: number;
    redrawn?: boolean;
  };
}

export type ScrollAnchorTarget = { element: HTMLElement; topOffset: number };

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
const PROSE_BLOCK =
  "[data-assistant-prose] > div > *, [data-user-message-text] > div > *";

function tableRows(block: Element) {
  return Array.from(block.children)
    .find((child) => child.tagName === "TABLE")
    ?.querySelectorAll("tr");
}

function atHeight(elements: ArrayLike<Element>, y: number): Element {
  let low = 0;
  let high = elements.length - 1;
  while (low < high) {
    const index = (low + high) >>> 1;
    if (elements[index].getBoundingClientRect().bottom < y) low = index + 1;
    else high = index;
  }
  return elements[low];
}

const STEADY_BLOCK = "p,ul,ol,blockquote,h1,h2,h3,h4,h5,h6";

// Fenced source is redrawn as a diagram of another height when the reply
// finishes. Hold the nearest text on screen instead of such a block.
function steadyBlock(block: Element, view: DOMRect, middle: number) {
  if (block.matches(STEADY_BLOCK)) return block;
  let nearest = block;
  let best = Infinity;
  for (const side of [
    "previousElementSibling",
    "nextElementSibling",
  ] as const) {
    for (let next = block[side]; next; next = next[side]) {
      const { top, bottom } = next.getBoundingClientRect();
      if (bottom <= view.top || top >= view.bottom) break;
      if (!next.matches(STEADY_BLOCK)) continue;
      const distance = Math.max(top - middle, middle - bottom);
      if (distance < best) {
        nearest = next;
        best = distance;
      }
      break;
    }
  }
  return nearest;
}

// Where a Markdown block, or a row of its table, sits in the reply: React can
// replace the element itself when the reply finishes.
function proseSlot(
  element: HTMLElement,
  bottom: number,
): ScrollAnchorSnapshot["slot"] {
  const block = element.matches("tr")
    ? element.closest<HTMLElement>(PROSE_BLOCK)
    : element;
  const parent = block?.parentElement;
  if (!block || !parent?.matches(PROSE_BLOCKS)) return;
  const index = Array.from(parent.children).indexOf(block);
  if (block === element) return { parent, index, bottom };
  const row = Array.from(tableRows(block) ?? []).findIndex(
    (candidate) => candidate === element,
  );
  return row < 0 ? undefined : { parent, index, row, bottom };
}

function elementInSlot({
  parent,
  index,
  row,
}: NonNullable<ReturnType<typeof proseSlot>>) {
  const block = parent.children.item(index);
  return row === undefined || !block
    ? block
    : tableRows(block)?.item(row) ?? null;
}

// The drawing can end screens above a reader who was deep inside its source.
// Keep it under the middle of the view, where the source was.
function heldOffset(
  scroller: HTMLElement,
  { topOffset, slot }: ScrollAnchorSnapshot,
  block: HTMLElement,
) {
  const middle = scroller.clientHeight / 2;
  return slot?.redrawn && slot.bottom > middle
    ? Math.max(topOffset, middle - block.getBoundingClientRect().height)
    : topOffset;
}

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
    slot: proseSlot(trigger, rect.bottom - scrollerRect.top),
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
    if (blocks?.length) {
      let block = atHeight(blocks, middle);
      // Rows above can rewrap when a finished table gains its controls.
      const rows = tableRows(block);
      if (rows?.length) block = atHeight(rows, middle);
      else if (blocks.length > 1)
        block = steadyBlock(block, scrollerRect, middle);
      else return bestAnchor;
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

// The same anchor, that many pixels lower on the screen.
export function moveScrollAnchor(
  snapshot: ScrollAnchorSnapshot,
  target: ScrollAnchorTarget,
  pixels: number,
): ScrollAnchorSnapshot {
  const { topOffset, fallback, nested, slot } = snapshot;
  return {
    ...snapshot,
    topOffset: (slot?.redrawn ? target.topOffset : topOffset) + pixels,
    fallback: fallback && {
      ...fallback,
      topOffset: fallback.topOffset + pixels,
    },
    nested: nested && { ...nested, topOffset: nested.topOffset + pixels },
    slot: slot && { ...slot, bottom: slot.bottom + pixels, redrawn: false },
  };
}

// How far other contents of its row have moved the anchor within that row.
export function movedWithinRow(
  { fallback }: ScrollAnchorSnapshot,
  { element, topOffset }: ScrollAnchorTarget,
) {
  const row = element.closest(ANCHOR_SELECTOR);
  if (!fallback || !row) return 0;
  const inside =
    element.getBoundingClientRect().top - row.getBoundingClientRect().top;
  const moved = inside - (topOffset - fallback.topOffset);
  return Math.abs(moved) > 0.5 ? moved : 0;
}

// Takes the row and the step around the anchor from where they are now, for
// when the anchor itself is gone.
export function rebaseScrollAnchor(
  { fallback, nested }: ScrollAnchorSnapshot,
  { element, topOffset }: ScrollAnchorTarget,
) {
  const { top } = element.getBoundingClientRect();
  const row = element.closest(ANCHOR_SELECTOR);
  const member = element.closest<HTMLElement>(NESTED_SELECTOR);
  if (fallback && row)
    fallback.topOffset = topOffset + row.getBoundingClientRect().top - top;
  if (nested && member && nestedIdentity(member) === nested.identity)
    nested.topOffset = topOffset + member.getBoundingClientRect().top - top;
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

export function findAnchorTarget(
  scroller: HTMLElement,
  snapshot: ScrollAnchorSnapshot,
): ScrollAnchorTarget | null {
  const key = snapshot.key ?? snapshot.fallback?.key;
  const { element, nested, slot } = snapshot;
  const owner = element.closest<HTMLElement>(ANCHOR_SELECTOR);
  const member = nested ? element.closest<HTMLElement>(NESTED_SELECTOR) : null;
  const retained =
    scroller.contains(element) &&
    (!key || owner?.dataset.chatScrollAnchorKey === key);
  if (
    retained &&
    (!nested || (member && nestedIdentity(member) === nested.identity))
  ) {
    return { element, topOffset: heldOffset(scroller, snapshot, element) };
  }
  // A finished reply can redraw a block in place, e.g. a fence as a diagram.
  const redrawn = !retained && slot ? elementInSlot(slot) : null;
  if (
    slot &&
    redrawn instanceof HTMLElement &&
    scroller.contains(redrawn) &&
    (!key ||
      redrawn.closest<HTMLElement>(ANCHOR_SELECTOR)?.dataset
        .chatScrollAnchorKey === key)
  ) {
    snapshot.element = redrawn;
    slot.redrawn = true;
    return {
      element: redrawn,
      topOffset: heldOffset(scroller, snapshot, redrawn),
    };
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

// Whether the page is long enough to have the anchor in its place.
export function restoreScrollAnchor(
  scroller: HTMLElement,
  snapshot: ScrollAnchorSnapshot,
  userScroll = 0,
  tolerance = 0.5,
): boolean {
  const target = findAnchorTarget(scroller, snapshot);
  if (!target) return false;

  const from = scroller.scrollTop;
  let top =
    from +
    target.element.getBoundingClientRect().top -
    scroller.getBoundingClientRect().top -
    target.topOffset;
  // On a page too short for that place, the reader scrolled from its end.
  if (userScroll) {
    const end = scroller.scrollHeight - scroller.clientHeight;
    top = Math.min(Math.max(top, 0), end) + userScroll;
  }
  if (Math.abs(top - from) < tolerance) return true;
  scroller.scrollTop = top;
  return Math.abs(scroller.scrollTop - top) < 1;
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
