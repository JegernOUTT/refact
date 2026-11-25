import { useBusProjection } from "./eventBus/store";
import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";

import type { RootState } from "../../app/store";
import { buildApiUrlFromState } from "./apiUrl";

export type IndexingSettingsScope = "global" | "project";

export interface IndexingSettingsConfig {
  blocklist: string[];
  additional_indexing_dirs: string[];
}

export interface IndexingSettingsResponse {
  scope: IndexingSettingsScope;
  path: string;
  config: IndexingSettingsConfig;
  project_available: boolean;
}

export interface SaveIndexingSettingsRequest {
  scope: IndexingSettingsScope;
  config: IndexingSettingsConfig;
}

export const indexingSettingsApi = createApi({
  reducerPath: "indexingSettingsApi",
  baseQuery: fetchBaseQuery({
    prepareHeaders: (headers, { getState }) => {
      const token = (getState() as RootState).config.apiKey;
      if (token) headers.set("Authorization", `Bearer ${token}`);
      return headers;
    },
  }),
  endpoints: (builder) => ({
    saveIndexingSettings: builder.mutation<
      IndexingSettingsResponse,
      SaveIndexingSettingsRequest
    >({
      queryFn: async ({ scope, config }, api, _options, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(state, "/v1/indexing-settings", {
            scope,
          }),
          method: "POST",
          body: config,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as IndexingSettingsResponse };
      },
    }),
  }),
});

export const { useSaveIndexingSettingsMutation } = indexingSettingsApi;

export function useGetIndexingSettingsQuery(scope: IndexingSettingsScope) {
  const query = useBusProjection<
    Partial<Record<IndexingSettingsScope, IndexingSettingsResponse | null>>
  >({ topic: "settings.indexing" });
  const data = query.data?.[scope] ?? undefined;
  const error =
    query.error ??
    (query.isSuccess && !data
      ? { message: "Settings for this scope are unavailable" }
      : undefined);
  return {
    ...query,
    data,
    currentData: data,
    error,
    isSuccess: data !== undefined,
    isError: error !== undefined,
  };
}
