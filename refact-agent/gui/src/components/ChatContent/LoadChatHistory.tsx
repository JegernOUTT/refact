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
};

type Page = {
  before: number;
  firstItemIndex: number;
  rows: ArchivedChatRow[];
};

type HistoryWindow = {
  scope: string;
  before: number;
  firstItemIndex: number;
  pages: Page[];
  bytes: number;
  large: boolean;
};

function isPage(
  value: unknown,
): value is { start: number; revision: string; messages: ChatMessages } {
  return (
    isChatHistoryCursor(value) &&
    "messages" in value &&
    Array.isArray(value.messages)
  );
}

function intersects(page: Page, range: ListRange, padding: number) {
  return (
    page.firstItemIndex <= range.endIndex + padding &&
    page.firstItemIndex + page.rows.length > range.startIndex - padding
  );
}

export function useChatHistoryWindow(
  chatId: string,
  recentMessages: ChatMessages,
  estimateHeight: (item: TranscriptDisplayItem) => number,
) {
  const store = useAppStore();
  const cursor = useAppSelector((state) =>
    selectChatHistoryById(state, chatId),
  );
  const connection = useAppSelector((state) =>
    JSON.stringify([
      getEngineEndpointIdentity(state.config),
      selectApiKey(state),
      state.current_project.projectRoot,
      state.current_project.name,
      state.current_project.workspaceRoots,
    ]),
  );
  const start = cursor?.start ?? 0;
  const revision = cursor?.revision;
  const scope = JSON.stringify([chatId, connection, start, revision]);
  const initialWindow = useMemo<HistoryWindow>(
    () => ({
      scope,
      before: start,
      firstItemIndex: HISTORY_INDEX_ORIGIN,
      pages: [],
      bytes: 0,
      large: false,
    }),
    [scope, start],
  );
  const [window, setWindow] = useState(initialWindow);
  const currentWindow = window.scope === scope ? window : initialWindow;
  const { before, firstItemIndex, pages } = currentWindow;
  const [range, setRange] = useState<ListRange>();
  const blocked = useRef({ scope, pages: new Set<number>(), refreshed: false });
  const measuredHeights = useRef(new Map<string, number>());
  useEffect(() => {
    blocked.current = { scope, pages: new Set(), refreshed: false };
    measuredHeights.current.clear();
  }, [scope]);

  const onRangeChanged = useCallback((next: ListRange) => {
    setRange((prev) =>
      prev?.startIndex === next.startIndex && prev.endIndex === next.endIndex
        ? prev
        : next,
    );
  }, []);
  const onStartReached = useCallback(() => {
    setRange((prev) =>
      prev?.startIndex === firstItemIndex
        ? prev
        : { startIndex: firstItemIndex, endIndex: firstItemIndex },
    );
  }, [firstItemIndex]);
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
    currentWindow.large ||
    start + recentMessages.length > WHOLE_HISTORY_ROW_LIMIT ||
    currentWindow.bytes + tailBytes > WHOLE_HISTORY_BYTE_LIMIT;
  const pinnedFrom = Math.max(
    0,
    start + recentMessages.length - PINNED_RECENT_ROWS,
  );
  const hasFailed = (index: number) =>
    blocked.current.scope === scope && blocked.current.pages.has(index);
  const reload = pages.find(
    (page) =>
      page.rows.length > 0 &&
      !page.rows[0]?.item &&
      (page.before > pinnedFrom ||
        (range && intersects(page, range, PREFETCH_ROWS))) &&
      !hasFailed(page.before),
  );
  const loadOlder =
    before > 0 &&
    (!large ||
      before > pinnedFrom ||
      (range !== undefined &&
        range.startIndex <= firstItemIndex + PREFETCH_ROWS));
  const target =
    reload?.before ?? (loadOlder && !hasFailed(before) ? before : undefined);

  useEffect(() => {
    if (!large || !range) return;
    setWindow((old) => {
      if (old.scope !== scope) return old;
      const next = old.pages.map((page) => {
        if (
          !page.rows[0]?.item ||
          page.before > pinnedFrom ||
          intersects(page, range, RETAIN_ROWS)
        )
          return page;
        return {
          ...page,
          rows: page.rows.map(({ type, key, height, messageOffset }) => ({
            type,
            key,
            messageOffset,
            height: measuredHeights.current.get(key) ?? height,
          })),
        };
      });
      return next.some((page, index) => page !== old.pages[index])
        ? { ...old, pages: next }
        : old;
    });
  }, [large, pages, pinnedFrom, range, scope]);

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
          blocked.current.pages.add(target);
          if (!blocked.current.refreshed) {
            blocked.current.refreshed = true;
            store.dispatch(requestSseRefresh({ chatId }));
          }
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
        const items = groupToolRuns(buildDisplayItems(messages, false));
        const rows: ArchivedChatRow[] = items.map((item, index) => ({
          type: "archived",
          key: `history:${target}:${index}:${item.key}`,
          height: estimateHeight(item),
          messageOffset: page.start - start,
          item,
        }));
        const bytes = new TextEncoder().encode(
          JSON.stringify(page.messages),
        ).length;
        setWindow((old) => {
          if (!current()) return old;
          const state = old.scope === scope ? old : initialWindow;
          const existing = state.pages.find((entry) => entry.before === target);
          if (existing) {
            if (
              existing.rows.length !== rows.length ||
              existing.rows.some((row, index) => row.key !== rows[index]?.key)
            ) {
              blocked.current.pages.add(target);
              return state;
            }
            return {
              ...state,
              pages: state.pages.map((entry) =>
                entry === existing ? { ...entry, rows } : entry,
              ),
            };
          }
          if (state.before !== target) return state;
          const first = state.firstItemIndex - rows.length;
          return {
            ...state,
            before: page.start,
            firstItemIndex: first,
            pages: [
              { before: target, firstItemIndex: first, rows },
              ...state.pages,
            ],
            bytes: state.bytes + bytes,
            large:
              state.large || state.bytes + bytes > WHOLE_HISTORY_BYTE_LIMIT,
          };
        });
      } catch {
        if (!current()) return;
        if (canRetry && retryable) retry();
        else blocked.current.pages.add(target);
      }
    };
    void load(true);
    return () => {
      controller.abort();
      globalThis.clearTimeout(retryTimer);
    };
  }, [
    chatId,
    estimateHeight,
    initialWindow,
    revision,
    scope,
    start,
    store,
    target,
  ]);

  const archivedRows = useMemo(
    () => pages.flatMap((page) => page.rows),
    [pages],
  );
  return {
    archivedRows,
    firstItemIndex,
    onRangeChanged,
    onStartReached,
    onItemMeasured,
  };
}
