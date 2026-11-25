import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";
import { useCallback, useRef } from "react";
import { useSelector } from "react-redux";
import type { RootState } from "../../app/store";
import { buildApiUrlFromState, hasUsableEngineEndpoint } from "./apiUrl";
import { isRecord } from "../../utils/isRecord";
import {
  isIndexingStatus,
  readMetadataSection,
  type IndexingFeed,
} from "./clientState";
import { useBusProjection } from "./eventBus/store";

const inactive = { status: "inactive" } as const;

export const ragStatusApi = createApi({
  reducerPath: "ragStatusApi",
  baseQuery: fetchBaseQuery({
    prepareHeaders: (headers, { getState }) => {
      const token = (getState() as RootState).config.apiKey;
      if (token) headers.set("Authorization", `Bearer ${token}`);
      return headers;
    },
  }),
  endpoints: (builder) => ({
    refreshIndexing: builder.mutation<undefined, undefined>({
      queryFn: async (_arg, api, _options, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(state, "/v1/indexing/refresh"),
          method: "POST",
          credentials: "same-origin",
          responseHandler: "text",
        });
        if (result.error) {
          return {
            error: {
              status: "CUSTOM_ERROR",
              error:
                result.error.status === 429
                  ? "Refresh is rate limited. Wait a moment and try again."
                  : "Could not refresh indexing status.",
            },
          };
        }
        return { data: undefined };
      },
    }),
  }),
});

export function projectionErrorMessage(error: unknown): string | undefined {
  if (typeof error === "string") return error;
  if (!isRecord(error)) return undefined;
  if (typeof error.message === "string") return error.message;
  if (typeof error.reason === "string") return error.reason;
  return undefined;
}

export function useIndexingStatus(projectId?: string): (
  | IndexingFeed
  | typeof inactive
) & {
  refetch?: () => void;
  isFetching?: boolean;
  refreshError?: string;
} {
  const query = useBusProjection<unknown>({
    topic: "workspace.indexing",
    project_id: projectId,
  });
  const canRefresh = useSelector(
    (state: RootState) =>
      state.config.surface !== "dashboard" &&
      hasUsableEngineEndpoint(state.config) &&
      (!projectId || state.eventBus.identity?.project_id === projectId),
  );
  const endpoint = useSelector((state: RootState) =>
    buildApiUrlFromState(state, "/v1/indexing/refresh"),
  );
  const refreshKey = JSON.stringify([endpoint, projectId ?? null]);
  const [refresh, refreshState] = ragStatusApi.useRefreshIndexingMutation({
    fixedCacheKey: refreshKey,
  });
  const pending = useRef<string>();
  const refetch = useCallback(() => {
    if (
      !canRefresh ||
      query.isLoading ||
      pending.current === refreshKey ||
      refreshState.isLoading
    )
      return;
    pending.current = refreshKey;
    void refresh(undefined).finally(() => {
      if (pending.current === refreshKey) pending.current = undefined;
    });
  }, [
    canRefresh,
    query.isLoading,
    refresh,
    refreshKey,
    refreshState.isLoading,
  ]);
  const error = refreshState.error;
  const refreshError = error
    ? "status" in error && error.status === "CUSTOM_ERROR"
      ? error.error
      : "Could not refresh indexing status."
    : undefined;
  const value = readMetadataSection(query.data, "indexing");
  const actions = {
    refetch: canRefresh ? refetch : undefined,
    isFetching: query.isLoading || refreshState.isLoading,
    refreshError,
  };
  if (!query.isError && isIndexingStatus(value))
    return { ...actions, status: "ready", data: value };
  if (query.isError || query.data !== undefined) {
    return {
      ...actions,
      status: "unavailable",
      reason: projectionErrorMessage(query.error),
    };
  }
  return query.isLoading || query.isFetching
    ? { ...actions, status: "connecting" }
    : inactive;
}
