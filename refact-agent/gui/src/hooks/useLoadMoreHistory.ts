import { useCallback, useEffect, useRef, useState } from "react";
import { useStore } from "react-redux";
import { useAppDispatch } from "./useAppDispatch";
import { useAppSelector } from "./useAppSelector";
import type { AppDispatch, RootState } from "../app/store";
import { useBusProjection } from "../services/refact/eventBus/store";
import {
  historyPageInterest,
  parseHistoryList,
} from "../services/refact/sidebarSubscription";
import { replaceSnapshotHistory } from "../features/History/historySlice";
import { getEngineEndpointIdentity } from "../services/refact/apiUrl";

type LoadMoreHistoryOptions = { dispatchOverride?: AppDispatch };
type Request = {
  cursor: string;
  generation: number;
  endpoint: string;
  apiKey: string | null | undefined;
};

function matchesRequest(
  state: {
    config: RootState["config"];
    history: Pick<RootState["history"], "pagination">;
  },
  request: Request,
): boolean {
  const { cursor, generation } = state.history.pagination;
  return (
    cursor === request.cursor &&
    generation === request.generation &&
    getEngineEndpointIdentity(state.config) === request.endpoint &&
    state.config.apiKey === request.apiKey
  );
}

export function useLoadMoreHistory(options: LoadMoreHistoryOptions = {}) {
  const appDispatch = useAppDispatch();
  const dispatch = options.dispatchOverride ?? appDispatch;
  const store = useStore<RootState>();
  const pagination = useAppSelector((state) => state.history.pagination);
  const config = useAppSelector((state) => state.config);
  const [request, setRequest] = useState<Request>();
  const [failure, setFailure] = useState<{ request: Request; error: string }>();
  const lastBoundary = useRef<Request | undefined>(undefined);
  const stateBoundary = { config, history: { pagination } };
  const active =
    request && matchesRequest(stateBoundary, request) ? request : undefined;
  const { data, isFetching, isError, isSuccess, refetch } = useBusProjection(
    active && historyPageInterest(active.cursor),
  );

  const loadMore = useCallback(() => {
    const state = store.getState();
    const { cursor, generation, hasMore } = state.history.pagination;
    if (
      !hasMore ||
      !cursor ||
      (lastBoundary.current && matchesRequest(state, lastBoundary.current))
    )
      return;
    const next = {
      cursor,
      generation,
      endpoint: getEngineEndpointIdentity(state.config),
      apiKey: state.config.apiKey,
    };
    lastBoundary.current = next;
    setFailure(undefined);
    setRequest(next);
  }, [store]);

  const retry = useCallback(() => {
    if (!active || failure?.request !== active) return;
    refetch();
    setFailure(undefined);
  }, [active, failure, refetch]);

  useEffect(() => {
    if (
      !active ||
      !matchesRequest(store.getState(), active) ||
      (!isSuccess && !isError)
    )
      return;
    if (isFetching) return;
    const page = isError ? undefined : parseHistoryList(data);
    if (
      !page ||
      (page.pagination.has_more &&
        page.pagination.next_cursor === active.cursor)
    ) {
      if (failure?.request !== active)
        setFailure({ request: active, error: "Failed to load more chats" });
      return;
    }
    setFailure(undefined);
    setRequest(undefined);
    dispatch(
      replaceSnapshotHistory({
        items: page.trajectories,
        append: true,
        pagination: {
          cursor: page.pagination.next_cursor,
          hasMore: page.pagination.has_more,
          totalCount: page.pagination.total_count,
        },
      }),
    );
  }, [active, failure, data, isError, isFetching, isSuccess, dispatch, store]);

  const error =
    failure && matchesRequest(stateBoundary, failure.request)
      ? failure.error
      : null;
  return {
    loadMore,
    retry,
    isLoading: active !== undefined && error === null,
    hasMore: pagination.hasMore,
    cursor: pagination.cursor,
    error,
  };
}
