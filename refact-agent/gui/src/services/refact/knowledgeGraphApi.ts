import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";
import { RootState } from "../../app/store";
import { buildApiUrlFromState } from "./apiUrl";
import { useBusProjection } from "./eventBus/store";
import { encodeVariant } from "./eventBus/variant";
import { isRecord } from "../../utils/isRecord";
import type {
  KnowledgeGraphResponse,
  RelinkMemoriesResponse,
  SuccessResponse,
} from "./types";

export const knowledgeGraphApi = createApi({
  reducerPath: "knowledgeGraphApi",
  baseQuery: fetchBaseQuery({
    prepareHeaders: (headers, { getState }) => {
      const token = (getState() as RootState).config.apiKey;
      if (token) {
        headers.set("Authorization", `Bearer ${token}`);
      }
      return headers;
    },
  }),
  endpoints: (builder) => ({
    readMemory: builder.mutation<{ content: string }, { file_path: string }>({
      async queryFn(arg, api, _extraOptions, baseQuery) {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(state, "/v1/knowledge/read-memory"),
          method: "POST",
          body: arg,
        });
        if (result.error) return { error: result.error };
        if (!isRecord(result.data) || typeof result.data.content !== "string") {
          return {
            error: { status: "CUSTOM_ERROR", error: "Invalid memory response" },
          };
        }
        return { data: { content: result.data.content } };
      },
    }),
    updateMemory: builder.mutation<
      SuccessResponse,
      {
        file_path: string;
        title?: string;
        content: string;
        tags: string[];
        kind: string;
        filenames: string[];
      }
    >({
      async queryFn(arg, api, _extraOptions, baseQuery) {
        const state = api.getState() as RootState;
        const url = buildApiUrlFromState(state, "/v1/knowledge/update-memory");

        const response = await baseQuery({
          url,
          method: "POST",
          body: arg,
        });

        if (response.error) {
          return { error: response.error };
        }

        return { data: response.data as SuccessResponse };
      },
    }),

    deleteMemory: builder.mutation<
      SuccessResponse,
      {
        file_path: string;
        archive?: boolean;
      }
    >({
      async queryFn(arg, api, _extraOptions, baseQuery) {
        const state = api.getState() as RootState;
        const url = buildApiUrlFromState(state, "/v1/knowledge/delete-memory");

        const response = await baseQuery({
          url,
          method: "POST",
          body: arg,
        });

        if (response.error) {
          return { error: response.error };
        }

        return { data: response.data as SuccessResponse };
      },
    }),

    relinkMemories: builder.mutation<RelinkMemoriesResponse, undefined>({
      async queryFn(_arg, api, _extraOptions, baseQuery) {
        const state = api.getState() as RootState;
        const url = buildApiUrlFromState(
          state,
          "/v1/knowledge/relink-memories",
        );

        const response = await baseQuery({ url, method: "POST" });

        if (response.error) {
          return { error: response.error };
        }

        return { data: response.data as RelinkMemoriesResponse };
      },
    }),
  }),
});

export const {
  useUpdateMemoryMutation,
  useDeleteMemoryMutation,
  useRelinkMemoriesMutation,
} = knowledgeGraphApi;

export function useGetKnowledgeGraphQuery() {
  const variant = encodeVariant("knowledge-graph", {});
  return useBusProjection<KnowledgeGraphResponse>(
    variant ? { topic: "codeintel.status", variant } : undefined,
  );
}
