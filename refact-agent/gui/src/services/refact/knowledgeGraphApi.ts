import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";
import { z } from "zod";
import { RootState } from "../../app/store";
import { buildApiUrlFromState } from "./apiUrl";
import { useBusProjection } from "./eventBus/store";
import { encodeVariant } from "./eventBus/variant";
import { isSuccess } from "./types";
import type {
  KnowledgeGraphNode,
  KnowledgeGraphResponse,
  RelinkMemoriesResponse,
  SuccessResponse,
} from "./types";

export type MemoryNode = KnowledgeGraphNode & { has_source?: boolean };
export type MemoryGraph = Omit<KnowledgeGraphResponse, "nodes"> & {
  nodes: MemoryNode[];
  superseded?: MemoryNode[];
};

const memoryDetails = z.object({
  content: z.string(),
  source_trajectory_id: z.string().nullish(),
  source_chat_id: z.string().nullish(),
  source_message_range: z.string().nullish(),
  superseded_by: z.string().nullish(),
  supersession_reason: z.string().nullish(),
  can_restore: z.boolean().optional(),
  can_undo_creation: z.boolean().optional(),
});

export type MemoryDetails = z.infer<typeof memoryDetails>;

function memoryMutationResult(data: unknown) {
  if (isSuccess(data)) return { data };
  return {
    error: { status: "CUSTOM_ERROR" as const, error: "Memory change failed" },
  };
}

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
    readMemory: builder.mutation<MemoryDetails, { file_path: string }>({
      async queryFn(arg, api, _extraOptions, baseQuery) {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(state, "/v1/knowledge/read-memory"),
          method: "POST",
          body: arg,
        });
        if (result.error) return { error: result.error };
        const parsed = memoryDetails.safeParse(result.data);
        if (!parsed.success) {
          return {
            error: { status: "CUSTOM_ERROR", error: "Invalid memory response" },
          };
        }
        return { data: parsed.data };
      },
    }),
    updateMemory: builder.mutation<
      SuccessResponse,
      | { file_path: string; status: "active"; auto_link: false }
      | {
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

        return memoryMutationResult(response.data);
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

        return memoryMutationResult(response.data);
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
  return useBusProjection<MemoryGraph>(
    variant ? { topic: "codeintel.status", variant } : undefined,
  );
}
