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
import {
  groupToolRuns,
  joinToolRuns,
  type DisplayItemToolRun,
  type TranscriptDisplayItem,
} from "./toolRunGroups";

const useAppStore = useStore.withTypes<AppStore>();
const HISTORY_INDEX_ORIGIN = 1_000_000;
const WHOLE_HISTORY_ROW_LIMIT = 256;
const WHOLE_HISTORY_BYTE_LIMIT = 1024 * 1024;
const PREFETCH_ROWS = 12;
const RETAIN_ROWS = 36;
const RETURN_WINDOW_BYTES = 24 * 1024 * 1024;
const RETURN_WINDOW_ROWS = 384;
const RESERVE_ROWS = 1536;
const RESERVE_BYTES = 32 * 1024 * 1024;
const HISTORY_RETRY_DELAY_MS = 500;
const PINNED_RECENT_ROWS = 32;
const COMPACT_PREFETCH_PAGES = 8;
const COMPACT_PAGE_DELAY_MS = 200;
const MAX_RESTORE_PAGES = 8;
const MAX_RETURN_PAGES = 64;
const SAVED_WINDOWS = 8;
const SAVED_ROWS = 8192;

export type ArchivedChatRow = {
  type: "archived";
  key: string;
  height: number;
  messageOffset: number;
  item?: TranscriptDisplayItem;
  results?: ResultIndex;
};

type PageRow = ArchivedChatRow & { absoluteIndex: number; work?: boolean };

type Page = {
  start: number;
  before: number;
  rows: PageRow[];
  traceRows: PageRow[];
  bytes: number;
  held?: ReadonlySet<string>;
  status: "loaded" | "evicted" | "stale";
};

type HistoryWindow = {
  scope: string;
  revision?: string;
  pages: Page[];
  reserve: ReadonlyMap<number, Page>;
  failed: ReadonlySet<number>;
  conflict: boolean;
  fill?: { before: number; trace: boolean };
  atStart?: boolean;
  fetchingOlder?: number;
};

const layouts = new WeakMap<AppStore, Map<string, Page[]>>();

function measuredRows(rows: PageRow[], heights: ReadonlyMap<string, number>) {
  return rows.map((row) => ({
    ...row,
    height: heights.get(row.key) ?? row.height,
  }));
}

function releasePage(
  page: Page,
  heights: ReadonlyMap<string, number>,
  status: "evicted" | "stale",
): Page {
  if (page.status !== "loaded")
    return page.status === status ? page : { ...page, status };
  const release = (rows: PageRow[]) =>
    rows.map(({ type, key, height, messageOffset, absoluteIndex, work }) => ({
      type,
      work,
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

/** The layout this chat was last left with, up to `before`. */
function earlierLayout(
  store: AppStore,
  sessionKey: string | undefined,
  before: number,
) {
  const saved = layouts.get(store) ?? new Map<string, Page[]>();
  for (const [key, pages] of Array.from(saved).reverse()) {
    const [session] = JSON.parse(key) as [string];
    const older = pages.filter((page) => page.before <= before);
    if (session === sessionKey && older.length > 0) return older;
  }
  return undefined;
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

type Transport = { start: number; revision: string; messages: ChatMessages };

function isPage(value: unknown): value is Transport {
  return (
    isChatHistoryCursor(value) &&
    "messages" in value &&
    Array.isArray(value.messages)
  );
}

/** Drops the rows before `floor`, unless that parts a tool call from its result. */
function trimPage(page: Transport, floor: number): Transport {
  const extra = floor - page.start;
  if (extra <= 0) return page;
  const first = page.messages[extra];
  return "tool_call_id" in first && first.tool_call_id
    ? page
    : { ...page, start: floor, messages: page.messages.slice(extra) };
}

function intersects(page: ListRange, range: ListRange, padding: number) {
  return (
    page.startIndex <= range.endIndex + padding &&
    page.endIndex >= range.startIndex - padding
  );
}

function projectPages(
  pages: Page[],
  trace: boolean,
  firstRun?: DisplayItemToolRun,
) {
  const rows: PageRow[] = [];
  const projected = new Map<Page, ListRange>();
  let first = HISTORY_INDEX_ORIGIN;
  let bytes = 0;
  let joined: DisplayItemToolRun | undefined;
  let work = !trace && firstRun !== undefined;
  let fragments: {
    run: DisplayItemToolRun;
    offset: number;
    results: ResultIndex;
  }[] = [];
  const flush = () => {
    if (!fragments.length) return;
    const newest = rows.at(-1);
    if (newest?.item?.type === "tool_run") {
      rows[rows.length - 1] = {
        ...newest,
        item: joinToolRuns(newest.item, fragments.reverse()),
      };
    } else if (!newest && firstRun)
      joined = joinToolRuns(firstRun, fragments.reverse());
    fragments = [];
  };
  // Project backwards: a shared boundary belongs to both pages, but keeps
  // the virtual index and disclosure key of the newer fragment.
  for (let i = pages.length - 1; i >= 0; i--) {
    const page = pages[i];
    const items = trace ? page.traceRows : page.rows;
    const edge = first;
    const shared = work && items.at(-1)?.work === true;
    for (let j = items.length - 1; j >= 0; j--) {
      const row = items[j];
      if (work && row.work) {
        if (row.item?.type === "tool_run" && row.results)
          fragments.push({
            run: row.item,
            results: row.results,
            offset: row.messageOffset - (rows.at(-1)?.messageOffset ?? 0),
          });
      } else {
        flush();
        rows.push(row);
        first--;
      }
      work = row.work === true;
    }
    bytes += page.bytes;
    projected.set(page, {
      startIndex: first,
      endIndex: shared || !items.length ? edge : edge - 1,
    });
  }
  flush();
  return { first, bytes, projected, rows: rows.reverse(), joined };
}

export function useChatHistoryWindow(
  chatId: string,
  recentMessages: ChatMessages,
  estimateHeight: (item: TranscriptDisplayItem) => number,
  trace = false,
  following = false,
  firstRun?: DisplayItemToolRun,
  restoreIndex?: number,
  sessionKey?: string,
  held?: ReadonlySet<string>,
  returning = false,
  leaving = false,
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
  const scope = JSON.stringify([chatId, connection, start, sessionKey]);
  const layoutKey =
    sessionKey && revision && JSON.stringify([sessionKey, start, revision]);
  const [position, setRange] = useState<
    ListRange & { trace: boolean; scope: string }
  >();
  const measuredHeights = useRef(new Map<string, number>());
  const initialWindow = (): HistoryWindow => ({
    scope,
    revision,
    pages: layoutKey ? layouts.get(store)?.get(layoutKey) ?? [] : [],
    reserve: new Map(),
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
  const lastPages = useRef(pages);
  useEffect(() => {
    lastPages.current = pages;
  }, [pages]);
  useEffect(() => {
    if (!layoutKey) return;
    const heights = measuredHeights.current;
    return () => {
      const pages = lastPages.current;
      if (!pages.length) return;
      const saved = layouts.get(store) ?? new Map<string, Page[]>();
      const prior = saved.get(layoutKey);
      if (prior && prior[0].start < pages[0].start) return;
      const snapshot: Page[] = [];
      let count = 0;
      let remaining = RETURN_WINDOW_BYTES;
      for (let i = pages.length - 1; i >= 0; i--) {
        const page = pages[i];
        count += page.traceRows.length + page.rows.length;
        if (count > SAVED_ROWS) break;
        if (page.status === "loaded" && page.bytes <= remaining) {
          snapshot.push({
            ...page,
            rows: measuredRows(page.rows, heights),
            traceRows: measuredRows(page.traceRows, heights),
          });
          remaining -= page.bytes;
        } else
          snapshot.push(
            releasePage(
              page,
              heights,
              page.status === "stale" ? "stale" : "evicted",
            ),
          );
      }
      if (!snapshot.length) return;
      saved.delete(layoutKey);
      let slots = SAVED_WINDOWS - 1;
      for (const [key, window] of Array.from(saved).reverse()) {
        const bytes = window.reduce(
          (sum, p) => sum + (p.status === "loaded" ? p.bytes : 0),
          0,
        );
        if (bytes > remaining || !slots) saved.delete(key);
        else {
          remaining -= bytes;
          slots--;
        }
      }
      saved.set(layoutKey, snapshot.reverse());
      layouts.set(store, saved);
    };
  }, [layoutKey, store]);
  const before = pages.at(0)?.start ?? start;
  const projection = useMemo(
    () => projectPages(pages, trace, firstRun),
    [pages, trace, firstRun],
  );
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
    if (following) {
      setWindow((old) =>
        old.scope !== scope ||
        old.revision !== revision ||
        (old.fill?.before === before && old.fill.trace === trace)
          ? old
          : { ...old, fill: { before, trace } },
      );
      return;
    }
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
  }, [firstItemIndex, before, trace, scope, following, revision]);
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
  // Bring back the whole visible range together, before any placeholder can paint.
  if (range && window.reserve.size) {
    const restored = new Map(window.reserve);
    const ready = pages.map((page) => {
      const cached = restored.get(page.before);
      const bounds = projection.projected.get(page);
      if (
        !cached ||
        page.status !== "evicted" ||
        !bounds ||
        !intersects(bounds, range, RETAIN_ROWS)
      )
        return page;
      restored.delete(page.before);
      const recover = (rows: PageRow[], layout: PageRow[]) =>
        rows.map((row, i) =>
          row.height === layout[i].height
            ? row
            : { ...row, height: layout[i].height },
        );
      return {
        ...cached,
        rows: recover(cached.rows, page.rows),
        traceRows: recover(cached.traceRows, page.traceRows),
      };
    });
    if (restored.size !== window.reserve.size)
      setWindow({ ...window, pages: ready, reserve: restored });
  }
  let reload: Page | undefined;
  let failedPage: number | undefined;
  for (const page of pages) {
    if (page.status === "loaded") continue;
    const bounds = projection.projected.get(page);
    const visible = range && bounds && intersects(bounds, range, 0);
    if (
      large &&
      page.before <= pinnedFrom &&
      !(range && bounds && intersects(bounds, range, PREFETCH_ROWS))
    )
      continue;
    if (window.failed.has(page.before)) {
      if (visible) failedPage = page.before;
      else failedPage ??= page.before;
    } else if (visible) {
      reload = page;
      break;
    } else reload ??= page;
  }
  const restoring =
    restoreIndex !== undefined && restoreIndex >= 0 && restoreIndex < start;
  const restorePage = restoring
    ? pages.find((p) => p.start <= restoreIndex && restoreIndex < p.before)
    : undefined;
  // The window has moved on since the reader was here. Load what it left
  // behind, then put the old layout back in front: however far up they were,
  // only the page being read is needed.
  const earlier =
    restoring && !restorePage
      ? earlierLayout(store, sessionKey, before)
      : undefined;
  const joint = earlier?.[earlier.length - 1].before;
  if (earlier && joint === before)
    setWindow({
      ...window,
      pages: [
        ...earlier.map((page) =>
          releasePage(page, measuredHeights.current, "stale"),
        ),
        ...pages,
      ],
    });
  const restoreBounds = restorePage && projection.projected.get(restorePage);
  const restoreOwner =
    restoreBounds && !trace && restorePage.rows.at(-1)?.work
      ? pages.find(
          (page) =>
            page.status !== "loaded" &&
            projection.projected.get(page)?.startIndex ===
              restoreBounds.endIndex,
        )
      : undefined;
  const restoreBefore =
    restoring && restorePage?.status !== "loaded"
      ? restorePage?.before ??
        (pages.length < (returning ? MAX_RETURN_PAGES : MAX_RESTORE_PAGES)
          ? before
          : undefined)
      : restoreOwner?.before;
  const loadingRestore =
    restoreBefore !== undefined &&
    !window.failed.has(restoreBefore) &&
    !window.conflict &&
    revision !== undefined;
  const nearStart = following
    ? window.fill?.trace === trace && window.fill.before === before
    : range !== undefined && range.startIndex <= firstItemIndex + PREFETCH_ROWS;
  const compact =
    !trace &&
    large &&
    before <= pinnedFrom &&
    pages.length >= COMPACT_PREFETCH_PAGES &&
    projection.projected.get(pages[COMPACT_PREFETCH_PAGES - 1])?.startIndex ===
      firstItemIndex;
  const onHistoryEdge = useCallback(
    (atStart: boolean) => {
      setWindow((old) =>
        old.scope === scope && old.atStart !== atStart
          ? { ...old, atStart }
          : old,
      );
    },
    [scope],
  );
  const loadOlder =
    before > 0 &&
    (!large ||
      before > pinnedFrom ||
      (nearStart && (!compact || window.atStart === true)));
  // Where to return to is known a commit after the window has moved.
  const waiting = window.conflict || leaving;
  const target = waiting
    ? undefined
    : loadingRestore
      ? restoreBefore
      : reload?.before ??
        ((loadOlder || window.fetchingOlder === before) &&
        !window.failed.has(before)
          ? before
          : undefined);
  const replacement = pages.find((page) => page.before === target);
  const floor =
    replacement?.status === "evicted" ? replacement.start : joint ?? 0;
  const pace = compact && target === before && !loadingRestore;

  useEffect(() => {
    if (!large || !range) return;
    setWindow((old) => {
      if (old.scope !== scope || old.revision !== revision) return old;
      let remaining = RETURN_WINDOW_BYTES;
      let rows = SAVED_ROWS;
      const reserve = new Map(old.reserve);
      const next = old.pages.map((page) => {
        const bounds = projection.projected.get(page);
        if (bounds && !intersects(bounds, range, RESERVE_ROWS))
          reserve.delete(page.before);
        if (
          page === restorePage ||
          page.status !== "loaded" ||
          page.before > pinnedFrom ||
          !bounds ||
          intersects(bounds, range, RETAIN_ROWS)
        )
          return page;
        // Count source messages too: a single collapsed row can span many pages.
        if (
          intersects(bounds, range, RETURN_WINDOW_ROWS) &&
          page.bytes <= remaining &&
          page.traceRows.length <= rows
        ) {
          rows -= page.traceRows.length;
          remaining -= page.bytes;
          return page;
        }
        if (intersects(bounds, range, RESERVE_ROWS))
          reserve.set(page.before, page);
        return releasePage(page, measuredHeights.current, "evicted");
      });
      let bytes = RESERVE_BYTES;
      let messages = SAVED_ROWS;
      for (const [key, page] of Array.from(reserve).reverse()) {
        if (page.bytes > bytes || page.traceRows.length > messages)
          reserve.delete(key);
        else {
          bytes -= page.bytes;
          messages -= page.traceRows.length;
        }
      }
      return reserve.size !== old.reserve.size ||
        next.some((page, index) => page !== old.pages[index])
        ? { ...old, pages: next, reserve }
        : old;
    });
  }, [large, projection, pinnedFrom, range, scope, revision, restorePage]);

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
          ? {
              ...old,
              fetchingOlder: undefined,
              failed: new Set(old.failed).add(target),
              conflict,
            }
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
        if (!replacement && !loadingRestore && canRetry) {
          setWindow((old) =>
            old.scope === scope && old.revision === revision
              ? { ...old, fetchingOlder: target }
              : old,
          );
        }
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
        // 409: the chat moved to another revision; 404: its session was closed.
        if (response.status === 409 || response.status === 404) {
          fail(true);
          store.dispatch(requestSseRefresh({ chatId }));
          return;
        }
        if (!response.ok)
          throw new Error(`History request failed (${response.status})`);
        const body: unknown = await response.json();
        if (!current()) return;
        if (
          !isPage(body) ||
          body.revision !== revision ||
          body.start >= target ||
          body.start + body.messages.length !== target
        ) {
          throw new Error("Invalid history page");
        }
        const page = trimPage(body, floor);
        const messages = page.messages.map(normalizeMessage);
        const unfolded = replacement?.held ?? held;
        const items = groupToolRuns(
          buildDisplayItems(messages, false).map((item) =>
            messages[item.messageIndex]?.message_id
              ? item
              : {
                  ...item,
                  key: `history:${page.start + item.messageIndex}:${item.key}`,
                },
          ),
          [],
          start,
          { archived: true, held: unfolded },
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
              work: item.type === "tool_run",
              item,
              results,
            };
          });
        const rows = project(items, "", replacement?.rows);
        const traceRows = project(
          buildDisplayItems(messages, false, true),
          "trace:",
          replacement?.traceRows,
        );
        if (replacement?.status === "evicted") {
          const changed = (old: PageRow[], fresh: PageRow[]) =>
            old.length !== fresh.length ||
            old.some((row, i) => row.key !== fresh[i].key);
          if (
            replacement.start !== page.start ||
            changed(replacement.rows, rows) ||
            changed(replacement.traceRows, traceRows)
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
            fetchingOlder: undefined,
            pages: installPage(
              old.pages,
              {
                start: page.start,
                before: target,
                rows,
                traceRows,
                bytes,
                held: unfolded,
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
    if (pace)
      retryTimer = globalThis.setTimeout(() => {
        if (current()) void load(true);
      }, COMPACT_PAGE_DELAY_MS);
    else void load(true);
    return () => {
      controller.abort();
      globalThis.clearTimeout(retryTimer);
    };
  }, [
    chatId,
    estimateHeight,
    floor,
    held,
    loadingRestore,
    pace,
    replacement,
    revision,
    scope,
    start,
    store,
    target,
  ]);

  const retryBefore =
    restoreBefore !== undefined && window.failed.has(restoreBefore)
      ? restoreBefore
      : failedPage ?? (window.failed.has(before) ? before : undefined);
  const retryHistory = () => {
    setWindow((old) => {
      if (
        old.scope !== scope ||
        old.revision !== revision ||
        old.conflict ||
        retryBefore === undefined ||
        !old.failed.has(retryBefore)
      )
        return old;
      const failed = new Set(old.failed);
      failed.delete(retryBefore);
      return {
        ...old,
        failed,
        fetchingOlder: retryBefore === before ? before : old.fetchingOlder,
      };
    });
  };

  return {
    retryHistory:
      !window.conflict && target === undefined && retryBefore !== undefined
        ? retryHistory
        : undefined,
    loadingRestore,
    onHistoryEdge,
    loadingOlder:
      target === before && !loadingRestore && window.atStart === true,
    archivedRows: projection.rows,
    joined: projection.joined,
    partial: before > 0 || pages.some((page) => page.status !== "loaded"),
    hasUnloadedOlder: before > 0,
    firstItemIndex,
    onRangeChanged,
    onStartReached,
    onItemMeasured,
  };
}
