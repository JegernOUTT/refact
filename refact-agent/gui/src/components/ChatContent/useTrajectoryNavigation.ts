import { useCallback, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
  assistantCalls,
  locate,
  locationOf,
  locateUpTo,
  members,
  rowItem,
  type Location,
  type TrajectoryRow,
} from "./trajectoryIndex";

const SCROLLER = '[data-virtuoso-scroller="true"]';
const ROW = "[data-chat-scroll-anchor-key]";
const MEMBER = "[data-member-key]";
const REVEAL_TIMEOUT = 5000;
const HISTORY_LIMIT = 24;

export type Position = {
  location?: Location;
  offset?: number;
  latest?: boolean;
  trace: boolean;
  collapsed?: boolean;
};
export function capture(
  root: HTMLElement | null,
  rows: TrajectoryRow[],
  trace: boolean,
): Position {
  const scroller = root?.querySelector<HTMLElement>(SCROLLER);
  if (!scroller?.clientHeight) return { trace };
  if (
    scroller.scrollHeight - scroller.clientHeight - scroller.scrollTop <= 1 &&
    (scroller.scrollTop > 0 || scroller.scrollHeight <= scroller.clientHeight)
  )
    return { trace, latest: true };
  const top = scroller.getBoundingClientRect().top;
  const visible = (element: HTMLElement) =>
    element.getBoundingClientRect().bottom > top;
  const wrapper = Array.from(scroller.querySelectorAll<HTMLElement>(ROW)).find(
    visible,
  );
  const row = rows.find(
    (item) => item.key === wrapper?.dataset.chatScrollAnchorKey,
  );
  if (!row || !wrapper) return { trace };
  const member = Array.from(wrapper.querySelectorAll<HTMLElement>(MEMBER)).find(
    visible,
  );
  const list = members(row);
  const item = member
    ? list.find((entry) => entry.key === member.dataset.memberKey)
    : list.at(0);
  if (!item) return { trace };
  return {
    trace,
    location: locationOf(row, item),
    collapsed: !member && rowItem(row)?.type === "tool_run",
    offset: (member ?? wrapper).getBoundingClientRect().top - top,
  };
}

function matchOffset(block: HTMLElement, query: string) {
  const text = block.textContent?.toLowerCase() ?? "";
  const needle = text.includes(query)
    ? query
    : query.split(/\s+/u).sort((a, b) => b.length - a.length)[0];
  let index = text.indexOf(needle);
  if (index < 0) return 0;
  const walker = document.createTreeWalker(block, NodeFilter.SHOW_TEXT);
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    const length = node.textContent?.length ?? 0;
    if (index >= length) {
      index -= length;
      continue;
    }
    const range = document.createRange();
    range.setStart(node, index);
    range.setEnd(node, Math.min(index + needle.length, length));
    const rect = range.getClientRects().item(0);
    if (!rect) break;
    const clip = block.closest("pre, [role='region']");
    if (clip && clip.scrollWidth > clip.clientWidth) {
      const box = clip.getBoundingClientRect();
      if (rect.left < box.left || rect.right > box.right)
        clip.scrollLeft += rect.left - box.left - clip.clientWidth / 4;
    }
    if (block.scrollHeight > block.clientHeight && block.matches("pre")) {
      block.scrollTop += rect.top - block.getBoundingClientRect().top;
    }
    return Math.min(
      0,
      block.getBoundingClientRect().top - range.getBoundingClientRect().top,
    );
  }
  return 0;
}

function reveal(row: HTMLElement, position: Position, key: string | undefined) {
  const scroller = row.closest<HTMLElement>(SCROLLER);
  if (!scroller) return;
  const target = position.location;
  let opened = false;
  let frame = 0;
  const stop = () => {
    observer.disconnect();
    window.cancelAnimationFrame(frame);
    window.clearTimeout(timer);
    controller.abort();
  };
  const find = () => {
    if (!row.isConnected) {
      stop();
      return;
    }
    const member = key
      ? Array.from(row.querySelectorAll<HTMLElement>(MEMBER)).find(
          (el) => el.dataset.memberKey === key,
        )
      : row;
    if (!member) return;
    const raw = member.querySelector<HTMLElement>("[data-trace-message]");
    if (position.trace && !raw) return;
    let element = target?.prose
      ? member.querySelector<HTMLElement>("[data-assistant-prose]") ?? member
      : member;
    if (target?.thought)
      element =
        member.querySelector<HTMLElement>(
          '[data-testid="reasoning-content"]',
        ) ?? member;
    if (raw) {
      if (position.offset === undefined) element = raw;
    } else if (target?.toolId) {
      const tool = Array.from(
        member.querySelectorAll<HTMLElement>("[data-trajectory-tool]"),
      ).find((el) => el.dataset.trajectoryTool === target.toolId);
      if (tool) element = tool;
      if (target.nested) {
        const nested = target.nested;
        const child = Array.from(
          element.querySelectorAll<HTMLElement>("[data-nested-call-id]"),
        ).find(
          (el) =>
            el.dataset.nestedCallId === nested.id &&
            el.dataset.nestedCallSeq === String(nested.seq),
        );
        if (!child) {
          const more = element.querySelector<HTMLButtonElement>(
            "[data-show-more-calls]",
          );
          if (more) more.click();
          else if (!opened && tool) {
            opened = true;
            tool
              .querySelector<HTMLButtonElement>(
                '[data-testid="transcript-toggle"][aria-expanded="false"]',
              )
              ?.click();
          }
          return;
        }
        element = child;
        child
          .querySelector<HTMLButtonElement>(
            ':scope > button[aria-expanded="false"]',
          )
          ?.click();
      }
    }
    let match: HTMLElement | undefined;
    if (raw && target?.query) match = raw;
    else if (target?.query && !target.toolId && !target.thought) {
      const more = member.querySelector<HTMLButtonElement>(
        '[data-message-preview][aria-expanded="false"]',
      );
      if (more) {
        if (!opened) {
          opened = true;
          more.click();
        }
        return;
      }
      const body = member.querySelector<HTMLElement>(
        "[data-user-message], [data-assistant-prose]",
      );
      if (
        body &&
        (body.getBoundingClientRect().height > scroller.clientHeight ||
          body.querySelector("pre,table"))
      ) {
        const terms = target.query.split(/\s+/u);
        const block = Array.from(
          body.querySelectorAll<HTMLElement>("p,h1,h2,h3,h4,h5,h6,li,pre,td"),
        ).find((node) => {
          const text = node.textContent?.toLowerCase();
          return text && terms.every((term) => text.includes(term));
        });
        if (block) {
          element = block;
          match = block;
        }
      }
    }
    if (!target?.nested && !target?.prose && position.offset === undefined) {
      element
        .querySelector<HTMLButtonElement>(
          '[data-testid="transcript-toggle"][aria-expanded="false"]',
        )
        ?.click();
    }
    observer.disconnect();
    const align = () => {
      if (!row.contains(element)) {
        stop();
        return;
      }
      // A scroll past the previous size can evict the very row being measured.
      const host = row.closest<HTMLElement>("[data-known-size]");
      let moving = false;
      for (
        let node: HTMLElement | null = element;
        node && node !== row;
        node = node.parentElement
      ) {
        if (
          node
            .getAnimations()
            .some(
              (animation) =>
                animation.playState === "running" &&
                "transitionProperty" in animation &&
                animation.transitionProperty === "transform",
            )
        ) {
          moving = true;
          break;
        }
      }
      if (
        moving ||
        (host && Number(host.dataset.knownSize) + 1 < host.offsetHeight)
      ) {
        frame = window.requestAnimationFrame(align);
        return;
      }
      stop();
      if (element !== row) {
        const offset =
          match && target?.query
            ? matchOffset(match, target.query)
            : position.offset ?? 0;
        element.dataset.trajectoryTarget = String(offset);
        scroller.scrollTop +=
          element.getBoundingClientRect().top -
          scroller.getBoundingClientRect().top -
          offset;
      }
      if (position.offset === undefined) {
        element.tabIndex = -1;
        element.focus({ preventScroll: true });
        element.dataset.trajectoryHighlight = "";
      }
    };
    frame = window.requestAnimationFrame(align);
  };
  const observer = new MutationObserver(find);
  const controller = new AbortController();
  const timer = window.setTimeout(stop, REVEAL_TIMEOUT);
  for (const event of ["wheel", "touchstart", "pointerdown", "keydown"])
    scroller.addEventListener(event, stop, { signal: controller.signal });
  observer.observe(row, {
    childList: true,
    subtree: true,
    attributeFilter: ["data-message-preview"],
  });
  find();
  return stop;
}

export function useTrajectoryNavigation(
  chatId: string,
  rows: TrajectoryRow[],
  trace: boolean,
  setTrace: (trace: boolean) => void,
  restore: Position | undefined,
  finishRestore: () => void,
  loading: boolean,
) {
  const root = useRef<HTMLDivElement>(null);
  const history = useRef<Position[]>([]);
  const [request, setRequest] = useState<{
    position: Position;
    nonce: number;
    chatId: string;
  }>();
  const sequence = useRef(0);
  const cancel = useRef<(() => void) | undefined>();
  useLayoutEffect(() => {
    history.current = [];
    setRequest(undefined);
    return () => cancel.current?.();
  }, [chatId]);
  const current = useCallback(
    () => capture(root.current, rows, trace),
    [rows, trace],
  );
  const go = useCallback(
    (position: Position, remember = true) => {
      cancel.current?.();
      root.current
        ?.querySelectorAll<HTMLElement>(
          "[data-trajectory-target],[data-trajectory-highlight]",
        )
        .forEach((el) => {
          delete el.dataset.trajectoryTarget;
          delete el.dataset.trajectoryHighlight;
        });
      if (remember) {
        const prev = current();
        if (prev.latest === true || prev.location !== undefined)
          history.current = [...history.current.slice(1 - HISTORY_LIMIT), prev];
      }
      setTrace(position.trace);
      setRequest({ chatId, position, nonce: ++sequence.current });
    },
    [current, setTrace, chatId],
  );
  const back = () => {
    const prev = history.current.pop();
    if (prev) go(prev, false);
  };
  const jumpTo = useCallback(
    (location: Location) => go({ location, trace }),
    [go, trace],
  );
  const switchView = (next: boolean) => {
    if (next === trace) return;
    if (!next) {
      const previous = history.current
        .map((position) => position.trace)
        .lastIndexOf(false);
      if (previous >= 0) {
        const [conversation] = history.current.splice(previous);
        go(conversation, false);
        return;
      }
    }
    const position = current();
    go({ ...position, trace: next, offset: position.location ? 0 : undefined });
  };
  const showInTrace = useCallback(
    (toolId: string) => {
      for (const row of rows) {
        const item = members(row).find(
          (entry) =>
            entry.type === "assistant" &&
            assistantCalls(entry).some((call) => call.id === toolId),
        );
        if (item) {
          go({ trace: true, location: { ...locationOf(row, item), toolId } });
          return;
        }
      }
    },
    [go, rows],
  );
  const destination = useMemo(() => {
    const active = request?.chatId === chatId ? request : undefined;
    const wanted = active?.position ?? restore;
    if (!wanted || (!active && loading)) return;
    const nonce = active?.nonce ?? 0;
    if (wanted.latest)
      return { jump: { index: rows.length - 1, nonce, latest: true } };
    const { location } = wanted;
    if (!location) return;
    const found = locate(rows, location);
    // The message being read can be gone, or no longer be on a loaded page. Go
    // on from where it was.
    const match =
      found ?? (active ? undefined : locateUpTo(rows, location.messageIndex));
    if (!match) return;
    const position = found ? wanted : { ...wanted, collapsed: true, offset: 0 };
    const row = rows[match.index];
    if (!active && !rowItem(row)) return;
    const key =
      (rowItem(row)?.type === "tool_run" ||
        (!rowItem(row) && location.grouped)) &&
      !position.collapsed
        ? match.key
        : undefined;
    const clear = active
      ? () =>
          setRequest((current) =>
            current?.nonce === nonce ? undefined : current,
          )
      : finishRestore;
    return {
      rowKey: row.key,
      key,
      jump: {
        index: match.index,
        nonce,
        restoring: !active,
        offset: key ? 0 : position.offset,
        onCancel: clear,
        onReady: (el: HTMLElement) => {
          cancel.current = reveal(el, position, key);
          clear();
          return cancel.current;
        },
      },
    };
  }, [chatId, request, rows, restore, finishRestore, loading]);
  useLayoutEffect(() => {
    if (restore && !loading && !destination) finishRestore();
  }, [restore, loading, destination, finishRestore]);
  return {
    root,
    current,
    trace,
    switchView,
    jumpTo,
    showInTrace,
    back: history.current.length ? back : undefined,
    latest: () => go({ trace, latest: true }),
    destination,
  };
}
export type TrajectoryNavigation = ReturnType<typeof useTrajectoryNavigation>;
