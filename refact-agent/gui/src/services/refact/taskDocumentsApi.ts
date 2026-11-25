import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";
import type { RootState } from "../../app/store";
import { buildApiUrlFromState } from "./apiUrl";
import { useBusProjection } from "./eventBus/store";
import { DOCUMENT_KINDS } from "./taskKinds";

export type TaskDocumentKind =
  | "plan"
  | "design"
  | "runbook"
  | "brief"
  | "postmortem"
  | "spec";

export interface TaskDocumentSummary {
  slug: string;
  name: string;
  kind: TaskDocumentKind;
  pinned: boolean;
  version: number;
  updated_at: string;
  created_at: string;
  author_role: string;
  relevant_cards: string[];
}

export interface TaskDocumentsSnapshot {
  task_id: string;
  documents: TaskDocumentSummary[];
}

export interface TaskDocumentDetail {
  slug: string;
  name: string;
  kind: TaskDocumentKind;
  pinned: boolean;
  version: number;
  content: string;
  created_at: string;
  updated_at: string;
  author_role: string;
  relevant_cards: string[];
}

export interface TaskDocumentHistoryEntry {
  version: number;
  updated_at: string;
  author_role: string;
  size_bytes: number;
}

export interface TaskDocumentHistoryResponse {
  task_id: string;
  slug: string;
  history: TaskDocumentHistoryEntry[];
}

export interface CreateTaskDocumentRequest {
  taskId: string;
  slug: string;
  name: string;
  kind: TaskDocumentKind;
  content: string;
  pinned?: boolean;
}

export interface UpdateTaskDocumentRequest {
  taskId: string;
  slug: string;
  content: string;
  pinned?: boolean;
  expectedVersion?: number;
}

export interface DeleteTaskDocumentRequest {
  taskId: string;
  slug: string;
}

export interface DeleteTaskDocumentResponse {
  ok: boolean;
}

export interface PinTaskDocumentRequest {
  taskId: string;
  slug: string;
  pinned: boolean;
}

export interface AppendTaskDocumentRequest {
  taskId: string;
  slug: string;
  section: string;
}

export function isTaskDocumentDetail(
  value: unknown,
): value is TaskDocumentDetail {
  if (typeof value !== "object" || value === null) return false;
  const v = value as Record<string, unknown>;
  return (
    typeof v.slug === "string" &&
    typeof v.name === "string" &&
    typeof v.kind === "string" &&
    typeof v.content === "string" &&
    typeof v.version === "number" &&
    typeof v.pinned === "boolean" &&
    typeof v.created_at === "string" &&
    typeof v.updated_at === "string"
  );
}

export function isTaskDocumentSummary(
  value: unknown,
): value is TaskDocumentSummary {
  if (typeof value !== "object" || value === null) return false;
  const v = value as Record<string, unknown>;
  return (
    typeof v.slug === "string" &&
    typeof v.name === "string" &&
    DOCUMENT_KINDS.some((kind) => kind === v.kind) &&
    typeof v.pinned === "boolean" &&
    typeof v.version === "number" &&
    Number.isSafeInteger(v.version) &&
    v.version > 0 &&
    typeof v.updated_at === "string" &&
    typeof v.created_at === "string" &&
    typeof v.author_role === "string" &&
    Array.isArray(v.relevant_cards) &&
    v.relevant_cards.every((card: unknown) => typeof card === "string")
  );
}

export function isTaskDocumentHistoryResponse(
  value: unknown,
): value is TaskDocumentHistoryResponse {
  if (typeof value !== "object" || value === null) return false;
  const v = value as Record<string, unknown>;
  return (
    typeof v.task_id === "string" &&
    typeof v.slug === "string" &&
    Array.isArray(v.history)
  );
}

export function useTaskDocuments(taskId: string) {
  const projection = useBusProjection<unknown>({
    topic: "task.documents",
    resource_id: taskId,
  });
  const raw = projection.data;
  const data: TaskDocumentsSnapshot | undefined =
    typeof raw === "object" &&
    raw !== null &&
    "task_id" in raw &&
    raw.task_id === taskId &&
    "documents" in raw &&
    Array.isArray(raw.documents) &&
    raw.documents.every(isTaskDocumentSummary)
      ? { task_id: taskId, documents: raw.documents }
      : undefined;
  return {
    ...projection,
    data,
    isError: projection.isError || (raw !== undefined && !data),
  };
}

export const taskDocumentsApi = createApi({
  reducerPath: "taskDocumentsApi",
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
    getTaskDocument: builder.query<
      TaskDocumentDetail,
      { taskId: string; slug: string; version?: number }
    >({
      queryFn: async ({ taskId, slug, version }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(
            state,
            `/v1/task/${encodeURIComponent(
              taskId,
            )}/documents/${encodeURIComponent(slug)}`,
            version !== undefined ? { version } : undefined,
          ),
        });
        if (result.error) return { error: result.error };
        if (!isTaskDocumentDetail(result.data) || result.data.slug !== slug) {
          return {
            error: {
              status: "CUSTOM_ERROR" as const,
              error: `Invalid TaskDocumentDetail shape: ${JSON.stringify(
                result.data,
              ).slice(0, 200)}`,
            },
          };
        }
        return { data: result.data };
      },
    }),

    createTaskDocument: builder.mutation<
      TaskDocumentDetail,
      CreateTaskDocumentRequest
    >({
      queryFn: async (
        { taskId, slug, name, kind, content, pinned },
        api,
        _opts,
        baseQuery,
      ) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(
            state,
            `/v1/task/${encodeURIComponent(taskId)}/documents`,
          ),
          method: "POST",
          body: { slug, name, kind, content, pinned },
        });
        if (result.error) return { error: result.error };
        return { data: result.data as TaskDocumentDetail };
      },
    }),

    updateTaskDocument: builder.mutation<
      TaskDocumentDetail,
      UpdateTaskDocumentRequest
    >({
      queryFn: async (
        { taskId, slug, content, pinned, expectedVersion },
        api,
        _opts,
        baseQuery,
      ) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(
            state,
            `/v1/task/${encodeURIComponent(
              taskId,
            )}/documents/${encodeURIComponent(slug)}`,
          ),
          method: "PUT",
          body: { content, pinned, expected_version: expectedVersion },
        });
        if (result.error) return { error: result.error };
        return { data: result.data as TaskDocumentDetail };
      },
    }),

    appendTaskDocument: builder.mutation<
      TaskDocumentDetail,
      AppendTaskDocumentRequest
    >({
      queryFn: async ({ taskId, slug, section }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(
            state,
            `/v1/task/${encodeURIComponent(
              taskId,
            )}/documents/${encodeURIComponent(slug)}/append`,
          ),
          method: "POST",
          body: { section },
        });
        if (result.error) return { error: result.error };
        return { data: result.data as TaskDocumentDetail };
      },
    }),

    deleteTaskDocument: builder.mutation<
      DeleteTaskDocumentResponse,
      DeleteTaskDocumentRequest
    >({
      queryFn: async ({ taskId, slug }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(
            state,
            `/v1/task/${encodeURIComponent(
              taskId,
            )}/documents/${encodeURIComponent(slug)}`,
          ),
          method: "DELETE",
        });
        if (result.error) return { error: result.error };
        return { data: { ok: true } };
      },
    }),

    pinTaskDocument: builder.mutation<
      TaskDocumentDetail,
      PinTaskDocumentRequest
    >({
      queryFn: async ({ taskId, slug, pinned }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(
            state,
            `/v1/task/${encodeURIComponent(
              taskId,
            )}/documents/${encodeURIComponent(slug)}/pin`,
          ),
          method: "POST",
          body: { pinned },
        });
        if (result.error) return { error: result.error };
        return { data: result.data as TaskDocumentDetail };
      },
    }),

    getTaskDocumentHistory: builder.query<
      TaskDocumentHistoryResponse,
      { taskId: string; slug: string }
    >({
      queryFn: async ({ taskId, slug }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(
            state,
            `/v1/task/${encodeURIComponent(
              taskId,
            )}/documents/${encodeURIComponent(slug)}/history`,
          ),
        });
        if (result.error) return { error: result.error };
        if (
          !isTaskDocumentHistoryResponse(result.data) ||
          result.data.task_id !== taskId ||
          result.data.slug !== slug
        ) {
          return {
            error: {
              status: "CUSTOM_ERROR" as const,
              error: `Invalid TaskDocumentHistoryResponse shape: ${JSON.stringify(
                result.data,
              ).slice(0, 200)}`,
            },
          };
        }
        return { data: result.data };
      },
    }),
  }),
});

export const {
  useCreateTaskDocumentMutation,
  useUpdateTaskDocumentMutation,
  useAppendTaskDocumentMutation,
  useDeleteTaskDocumentMutation,
  usePinTaskDocumentMutation,
} = taskDocumentsApi;
