import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useStore } from "react-redux";
import type { ListRange } from "react-virtuoso";
import type { AppStore } from "../../app/store";
import { requestSseRefresh } from "../../features/Chat/Thread/actions";
import { normalizeMessage } from "../../features/Chat/Thread/reducer";
import { selectChatHistoryById } from "../../features/Chat/Thread/selectors";
import { sameSettingsConnection } from "../../features/Chat/Thread/versionedSettings";
import { selectApiKey } from "../../features/Config/configSlice";
import { useAppSelector } from "../../hooks/useAppSelector";
import {
  buildApiUrlFromState,
  getEngineEndpointIdentity,
} from "../../services/refact/apiUrl";
import { isChatHistoryCursor } from "../../services/refact/chatSubscription";
import type { ChatMessages } from "../../services/refact/types";
import { indexResults, type ResultIndex } from "./ArchivedResults";
import { buildDisplayItems } from "./ChatContentDisplayItems";
import { groupToolRuns, type TranscriptDisplayItem } from "./toolRunGroups";

const useAppStore = useStore.withTypes<AppStore>();
const HISTORY_INDEX_ORIGIN = 1_000_000;
const WHOLE_HISTORY_ROW_LIMIT = 256;
const WHOLE_HISTORY_BYTE_LIMIT = 1024 * 1024;
const PREFETCH_ROWS = 12;
const RETAIN_ROWS = 36;
const HISTORY_RETRY_DELAY_MS = 500;
const PINNED_RECENT_ROWS = 32;

export type ArchivedChatRow = {
  type: "archived";
  key: string;
  height: number;
  messageOffset: number;
  item?: TranscriptDisplayItem;
  results?: ResultIndex;
};

type PageRow = ArchivedChatRow & { absoluteIndex: number };

type Page = {
  start: number;
  before: number;
  rows: PageRow[];
  traceRows: PageRow[];
  bytes: number;
  status: "loaded" | "evicted" | "stale";
};

type HistoryWindow = {
  scope: string;
  revision?: string;
  pages: Page[];
  failed: ReadonlySet<number>;
  conflict: boolean;
};

function releasePage(
  page: Page,
  heights: ReadonlyMap<string, number>,
  status: "evicted" | "stale",
): Page {
  if (page.status !== "loaded")
    return page.status === status ? page : { ...page, status };
  const release = (rows: PageRow[]) =>
    rows.map(({ type, key, height, messageOffset, absoluteIndex }) => ({
      type,
      key,
      messageOffset,
      absoluteIndex,
      height: heights.get(key) ?? height,
    }));
  return {
    ...page,
    rows: release(page.rows),
    traceRows: release(page.traceRows),
    status,
  };
}

// The server can cut a new revision's page at a different message. Replace
// exactly [start, before), leaving any uncovered prefix reloadable in place.
function installPage(
  pages: Page[],
  page: Page,
  heights: ReadonlyMap<string, number>,
) {
  const last = pages.findIndex((p) => p.before === page.before);
  if (last < 0) return [page, ...pages];
  let first = last;
  while (first > 0 && pages[first - 1].before > page.start) first--;
  const older = pages.slice(0, first);
  if (pages[first].start < page.start) {
    const prefix = releasePage(pages[first], heights, "stale");
    // The new page may reuse positional keys from the old page (messages
    // without ids). Give its placeholder prefix a distinct key space.
    const uncovered = (rows: PageRow[], mode: string) =>
      rows
        .filter((row) => row.absoluteIndex < page.start)
        .map((row, index) => ({
          ...row,
          key: `history:${mode}${page.start}:gap:${index}`,
        }));
    older.push({
      ...prefix,
      before: page.start,
      rows: uncovered(prefix.rows, ""),
      traceRows: uncovered(prefix.traceRows, "trace:"),
      bytes: 0,
    });
  }
  return [...older, page, ...pages.slice(last + 1)];
}

function isPage(
  value: unknown,
): value is { start: number; revision: string; messages: ChatMessages } {
  return (
    isChatHistoryCursor(value) &&
    "messages" in value &&
    Array.isArray(value.messages)
  );
}

function intersects(page: ListRange, range: ListRange, padding: number) {
  return (
    page.startIndex <= range.endIndex + padding &&
    page.endIndex >= range.startIndex - padding
  );
}

export function useChatHistoryWindow(
  chatId: string,
  recentMessages: ChatMessages,
  estimateHeight: (item: TranscriptDisplayItem) => number,
  trace = false,
) {
  const store = useAppStore();
  const cursor = useAppSelector((state) =>
    selectChatHistoryById(state, chatId),
  );
  const connection = useAppSelector((state) =>
    JSON.stringify({
      endpoint: getEngineEndpointIdentity(state.config),
      apiKey: selectApiKey(state),
      workspace: state.config.currentWorkspaceName,
      projectRoot: state.current_project.projectRoot,
      name: state.current_project.name,
      roots: state.current_project.workspaceRoots,
    }),
  );
  const start = cursor?.start ?? 0;
  const revision = cursor?.revision;
  const scope = JSON.stringify([chatId, connection, start]);
  const [position, setRange] = useState<
    ListRange & { trace: boolean; scope: string }
  >();
  const measuredHeights = useRef(new Map<string, number>());
  const initialWindow = (): HistoryWindow => ({
    scope,
    revision,
    pages: [],
    failed: new Set(),
    conflict: false,
  });
  const [stored, setWindow] = useState(initialWindow);
  // Reset synchronously: even the first render of a revision must not expose
  // old messages or tool results. Virtuoso may not report an unchanged range.
  let window = stored;
  if (stored.scope !== scope || stored.revision !== revision) {
    window = initialWindow();
    if (stored.scope !== scope) setRange(undefined);
    else
      window.pages = stored.pages.map((page) =>
        releasePage(page, measuredHeights.current, "stale"),
      );
    setWindow(window);
  }
  useEffect(() => {
    measuredHeights.current.clear();
  }, [scope, revision]);
  const { pages } = window;
  const before = pages.at(0)?.start ?? start;
  const projection = useMemo(() => {
    let first = HISTORY_INDEX_ORIGIN;
    let bytes = 0;
    const projected = new Map<Page, ListRange>();
    for (let i = pages.length - 1; i >= 0; i--) {
      const page = pages[i];
      const rows = trace ? page.traceRows : page.rows;
      const endIndex = first - 1;
      first -= rows.length;
      bytes += page.bytes;
      projected.set(page, { startIndex: first, endIndex });
    }
    return {
      first,
      bytes,
      projected,
      rows: pages.flatMap((page) => (trace ? page.traceRows : page.rows)),
    };
  }, [pages, trace]);
  const firstItemIndex = projection.first;
  // A revision can hide or regroup rows. Don't chase an obsolete viewport
  // backwards through the archive while Virtuoso computes its new range.
  const range =
    position?.trace === trace &&
    position.scope === scope &&
    position.endIndex >= firstItemIndex
      ? position
      : undefined;

  const onRangeChanged = useCallback(
    (next: ListRange) => {
      setRange((prev) =>
        prev?.scope === scope &&
        prev.trace === trace &&
        prev.startIndex === next.startIndex &&
        prev.endIndex === next.endIndex
          ? prev
          : { ...next, trace, scope },
      );
    },
    [trace, scope],
  );
  const onStartReached = useCallback(() => {
    setRange((prev) =>
      prev?.scope === scope &&
      prev.trace === trace &&
      prev.startIndex === firstItemIndex
        ? prev
        : {
            startIndex: firstItemIndex,
            endIndex: firstItemIndex,
            trace,
            scope,
          },
    );
  }, [firstItemIndex, trace, scope]);
  const onItemMeasured = useCallback((key: string, height: number) => {
    if (key.startsWith("history:") && height > 0)
      measuredHeights.current.set(key, height);
  }, []);

  const tailBytes = useMemo(
    () =>
      start > 0 && start + recentMessages.length <= WHOLE_HISTORY_ROW_LIMIT
        ? new TextEncoder().encode(JSON.stringify(recentMessages)).length
        : 0,
    [recentMessages, start],
  );
  const large =
    start + recentMessages.length > WHOLE_HISTORY_ROW_LIMIT ||
    projection.bytes + tailBytes > WHOLE_HISTORY_BYTE_LIMIT;
  const pinnedFrom = Math.max(
    0,
    start + recentMessages.length - PINNED_RECENT_ROWS,
  );
  let reload: Page | undefined;
  for (const page of pages) {
    if (page.status === "loaded" || window.failed.has(page.before)) continue;
    const bounds = projection.projected.get(page);
    if (range && bounds && intersects(bounds, range, 0)) {
      reload = page;
      break;
    }
    if (
      !large ||
      page.before > pinnedFrom ||
      (range && bounds && intersects(bounds, range, PREFETCH_ROWS))
    )
      reload ??= page;
  }
  const loadOlder =
    before > 0 &&
    (!large ||
      before > pinnedFrom ||
      (range !== undefined &&
        range.startIndex <= firstItemIndex + PREFETCH_ROWS));
  const target = window.conflict
    ? undefined
    : reload?.before ??
      (loadOlder && !window.failed.has(before) ? before : undefined);

  useEffect(() => {
    if (!large || !range) return;
    setWindow((old) => {
      if (old.scope !== scope || old.revision !== revision) return old;
      const next = old.pages.map((page) => {
        const bounds = projection.projected.get(page);
        if (
          page.status !== "loaded" ||
          page.before > pinnedFrom ||
          !bounds ||
          intersects(bounds, range, RETAIN_ROWS)
        )
          return page;
        return releasePage(page, measuredHeights.current, "evicted");
      });
      return next.some((page, index) => page !== old.pages[index])
        ? { ...old, pages: next }
        : old;
    });
  }, [large, projection, pinnedFrom, range, scope, revision]);

  useEffect(() => {
    if (target === undefined || revision === undefined) return;
    const initialState = store.getState();
    const controller = new AbortController();
    let retryTimer: ReturnType<typeof globalThis.setTimeout> | undefined;
    const current = () => {
      const state = store.getState();
      const latest = selectChatHistoryById(state, chatId);
      return (
        !controller.signal.aborted &&
        sameSettingsConnection(initialState, state) &&
        latest?.start === start &&
        latest.revision === revision
      );
    };
    const fail = (conflict = false) => {
      setWindow((old) =>
        old.scope === scope && old.revision === revision
          ? { ...old, failed: new Set(old.failed).add(target), conflict }
          : old,
      );
    };
    const retry = () => {
      retryTimer = globalThis.setTimeout(() => {
        if (current()) void load(false);
      }, HISTORY_RETRY_DELAY_MS);
    };
    const load = async (canRetry: boolean) => {
      let retryable = true;
      try {
        const apiKey = selectApiKey(initialState);
        const response = await fetch(
          buildApiUrlFromState(
            initialState,
            `/v1/chats/${encodeURIComponent(chatId)}/history`,
            {
              before: target,
              revision,
            },
          ),
          {
            signal: controller.signal,
            headers: apiKey ? { Authorization: `Bearer ${apiKey}` } : undefined,
          },
        );
        if (!current()) return;
        retryable = response.status === 429 || response.status >= 500;
        if (response.status === 409) {
          fail(true);
          store.dispatch(requestSseRefresh({ chatId }));
          return;
        }
        if (!response.ok)
          throw new Error(`History request failed (${response.status})`);
        const page: unknown = await response.json();
        if (!current()) return;
        if (
          !isPage(page) ||
          page.revision !== revision ||
          page.start >= target ||
          page.start + page.messages.length !== target
        ) {
          throw new Error("Invalid history page");
        }
        const messages = page.messages.map(normalizeMessage);
        const items = groupToolRuns(
          buildDisplayItems(messages, false),
          [],
          start,
        );
        const results = indexResults(messages);
        const project = (
          items: TranscriptDisplayItem[],
          prefix: string,
          previous: PageRow[] | undefined,
        ): PageRow[] =>
          items.map((item, index) => {
            const key = `history:${prefix}${target}:${index}:${item.key}`;
            const prior = previous?.[index];
            const absoluteIndex = page.start + item.messageIndex;
            return {
              type: "archived",
              key,
              height:
                prior?.key === key && prior.absoluteIndex === absoluteIndex
                  ? prior.height
                  : estimateHeight(item),
              messageOffset: page.start - start,
              absoluteIndex,
              item,
              results,
            };
          });
        const rows = project(items, "", reload?.rows);
        const traceRows = project(
          buildDisplayItems(messages, false, true),
          "trace:",
          reload?.traceRows,
        );
        if (reload?.status === "evicted") {
          const changed = (old: PageRow[], fresh: PageRow[]) =>
            old.length !== fresh.length ||
            old.some((row, i) => row.key !== fresh[i].key);
          if (
            reload.start !== page.start ||
            changed(reload.rows, rows) ||
            changed(reload.traceRows, traceRows)
          )
            throw new Error("History page changed without a revision");
        }
        const bytes = new TextEncoder().encode(
          JSON.stringify(page.messages),
        ).length;
        setWindow((old) => {
          if (!current() || old.scope !== scope || old.revision !== revision)
            return old;
          return {
            ...old,
            pages: installPage(
              old.pages,
              {
                start: page.start,
                before: target,
                rows,
                traceRows,
                bytes,
                status: "loaded",
              },
              measuredHeights.current,
            ),
          };
        });
      } catch {
        if (!current()) return;
        if (canRetry && retryable) retry();
        else fail();
      }
    };
    void load(true);
    return () => {
      controller.abort();
      globalThis.clearTimeout(retryTimer);
    };
  }, [chatId, estimateHeight, reload, revision, scope, start, store, target]);

  return {
    archivedRows: projection.rows,
    partial: before > 0 || pages.some((page) => page.status !== "loaded"),
    firstItemIndex,
    onRangeChanged,
    onStartReached,
    onItemMeasured,
  };
}
