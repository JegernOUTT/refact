import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";
import type { AppDispatch, RootState } from "../../app/store";
import { resolveProjectRoot } from "../../features/Chat/currentProject";
import { buildApiUrlFromState, getEngineEndpointIdentity } from "./apiUrl";

export type TaskMemoryKind =
  | "decision"
  | "spec"
  | "finding"
  | "gotcha"
  | "risk"
  | "handoff"
  | "progress"
  | "postmortem"
  | "brief"
  | "freeform";

export type TaskMemoryStatus = "active" | "archived" | "superseded";

export interface TaskMemoryEntry {
  filename: string;
  created_at: string;
  created_at_known: boolean;
  title: string;
  content: string;
  tags: string[];
  kind: TaskMemoryKind;
  namespace: string;
  pinned: boolean;
  status: TaskMemoryStatus;
  role?: string | null;
  agent_id?: string | null;
  card_id?: string | null;
  supersedes?: string | null;
}

export interface TaskMemoryWarning {
  filename: string;
  error: string;
}

export interface TaskMemoriesResponse {
  task_id: string;
  since: string;
  new_count: number;
  memories: TaskMemoryEntry[];
  warnings: TaskMemoryWarning[];
}

export interface TaskMemoriesQuery {
  taskId: string;
  since?: string;
  kind?: string;
  namespace?: string;
  search?: string;
}

export interface TaskMemoryFacetsResponse {
  task_id: string;
  namespaces: string[];
  tags: string[];
  kinds: string[];
  total_count: number;
  pinned_count: number;
}

export function isTaskMemoryEntry(value: unknown): value is TaskMemoryEntry {
  if (typeof value !== "object" || value === null) return false;
  const v = value as Record<string, unknown>;
  return (
    typeof v.filename === "string" &&
    typeof v.created_at === "string" &&
    typeof v.title === "string" &&
    typeof v.content === "string" &&
    Array.isArray(v.tags) &&
    v.tags.every((t) => typeof t === "string") &&
    typeof v.kind === "string" &&
    typeof v.namespace === "string" &&
    typeof v.pinned === "boolean"
  );
}

export function isTaskMemoriesResponse(
  value: unknown,
): value is TaskMemoriesResponse {
  if (typeof value !== "object" || value === null) return false;
  const v = value as Record<string, unknown>;
  return (
    typeof v.task_id === "string" &&
    typeof v.since === "string" &&
    typeof v.new_count === "number" &&
    Array.isArray(v.memories) &&
    Array.isArray(v.warnings)
  );
}

export function isTaskMemoryFacetsResponse(
  value: unknown,
): value is TaskMemoryFacetsResponse {
  if (typeof value !== "object" || value === null) return false;
  const v = value as Record<string, unknown>;
  return (
    typeof v.task_id === "string" &&
    Array.isArray(v.namespaces) &&
    Array.isArray(v.tags) &&
    Array.isArray(v.kinds) &&
    typeof v.total_count === "number" &&
    typeof v.pinned_count === "number"
  );
}

export interface PinTaskMemoryRequest {
  taskId: string;
  filename: string;
  pinned: boolean;
}

export interface PinTaskMemoryResponse {
  ok: boolean;
  filename: string;
  pinned: boolean;
  changed: boolean;
}

export interface ArchiveTaskMemoryRequest {
  taskId: string;
  filename: string;
}

export interface ArchiveTaskMemoryResponse {
  ok: boolean;
  filename: string;
  archived_filename: string;
}

export interface TriageTaskMemoriesRequest {
  taskId: string;
  cursor?: string;
}

export interface TriageTaskMemoriesResponse {
  ok: boolean;
  cursor: string;
}

function buildTaskMemoriesUrl(
  state: RootState,
  query: TaskMemoriesQuery,
): string {
  const params = new URLSearchParams();
  if (query.since) params.set("since", query.since);
  if (query.kind && query.kind !== "all") params.set("kind", query.kind);
  if (query.namespace && query.namespace !== "all") {
    params.set("namespace", query.namespace);
  }
  if (query.search) params.set("search", query.search);
  const taskId = encodeURIComponent(query.taskId);
  return buildApiUrlFromState(state, `/v1/task/${taskId}/memories`, params);
}

export const taskMemoriesApi = createApi({
  reducerPath: "taskMemoriesApi",
  baseQuery: fetchBaseQuery({
    prepareHeaders: (headers, { getState }) => {
      const token = (getState() as RootState).config.apiKey;
      if (token) {
        headers.set("Authorization", `Bearer ${token}`);
      }
      return headers;
    },
  }),
  refetchOnFocus: false,
  refetchOnReconnect: false,
  endpoints: (builder) => ({
    listTaskMemories: builder.query<TaskMemoriesResponse, TaskMemoriesQuery>({
      queryFn: async (args, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildTaskMemoriesUrl(state, args),
        });
        if (result.error) return { error: result.error };
        if (!isTaskMemoriesResponse(result.data)) {
          return {
            error: {
              status: "CUSTOM_ERROR" as const,
              error: `Invalid TaskMemoriesResponse shape: ${JSON.stringify(
                result.data,
              ).slice(0, 200)}`,
            },
          };
        }
        return { data: result.data };
      },
    }),

    getTaskMemoryFacets: builder.query<
      TaskMemoryFacetsResponse,
      { taskId: string }
    >({
      queryFn: async ({ taskId }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(
            state,
            `/v1/task/${encodeURIComponent(taskId)}/memories/facets`,
          ),
        });
        if (result.error) return { error: result.error };
        if (!isTaskMemoryFacetsResponse(result.data)) {
          return {
            error: {
              status: "CUSTOM_ERROR" as const,
              error: `Invalid TaskMemoryFacetsResponse shape: ${JSON.stringify(
                result.data,
              ).slice(0, 200)}`,
            },
          };
        }
        return { data: result.data };
      },
    }),

    pinTaskMemory: builder.mutation<
      PinTaskMemoryResponse,
      PinTaskMemoryRequest
    >({
      queryFn: async ({ taskId, filename, pinned }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(
            state,
            `/v1/task/${encodeURIComponent(
              taskId,
            )}/memories/${encodeURIComponent(filename)}/pin`,
          ),
          method: "POST",
          body: { pinned },
        });
        if (result.error) return { error: result.error };
        const data = result.data as PinTaskMemoryResponse | undefined;
        if (
          data?.ok !== true ||
          data.filename !== filename ||
          data.pinned !== pinned
        ) {
          return {
            error: {
              status: "CUSTOM_ERROR",
              error: "Pin response was not confirmed",
            },
          };
        }
        return { data };
      },
      onQueryStarted({ taskId, filename, pinned }, lifecycle): Promise<void> {
        const patch = (draft: TaskMemoriesResponse) => {
          const memory = draft.memories.find(
            (entry) => entry.filename === filename,
          );
          if (memory) memory.pinned = pinned;
        };
        return patchConfirmedTaskMemories(taskId, lifecycle, () => patch);
      },
    }),

    archiveTaskMemory: builder.mutation<
      ArchiveTaskMemoryResponse,
      ArchiveTaskMemoryRequest
    >({
      queryFn: async ({ taskId, filename }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(
            state,
            `/v1/task/${encodeURIComponent(
              taskId,
            )}/memories/${encodeURIComponent(filename)}/archive`,
          ),
          method: "POST",
        });
        if (result.error) return { error: result.error };
        const data = result.data as ArchiveTaskMemoryResponse | undefined;
        if (
          data?.ok !== true ||
          data.filename !== filename ||
          typeof data.archived_filename !== "string" ||
          !data.archived_filename
        ) {
          return {
            error: {
              status: "CUSTOM_ERROR",
              error: "Archive response was not confirmed",
            },
          };
        }
        return { data };
      },
      onQueryStarted({ taskId, filename }, lifecycle): Promise<void> {
        const patch = (draft: TaskMemoriesResponse) => {
          const index = draft.memories.findIndex(
            (entry) => entry.filename === filename,
          );
          if (index !== -1) draft.memories.splice(index, 1);
        };
        return patchConfirmedTaskMemories(taskId, lifecycle, () => patch);
      },
    }),

    triageTaskMemories: builder.mutation<
      TriageTaskMemoriesResponse,
      TriageTaskMemoriesRequest
    >({
      queryFn: async ({ taskId, cursor }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(
            state,
            `/v1/task/${encodeURIComponent(taskId)}/memories/triage-done`,
          ),
          method: "POST",
          body: { cursor },
        });
        if (result.error) return { error: result.error };
        const data = result.data as TriageTaskMemoriesResponse | undefined;
        if (data?.ok !== true || typeof data.cursor !== "string") {
          return {
            error: {
              status: "CUSTOM_ERROR",
              error: "Triage response was not confirmed",
            },
          };
        }
        return { data };
      },
      onQueryStarted({ taskId }, lifecycle): Promise<void> {
        const patchCursor =
          (since: string) => (draft: TaskMemoriesResponse) => {
            draft.since = since;
            draft.new_count = 0;
          };
        return patchConfirmedTaskMemories(
          taskId,
          lifecycle,
          (response) => patchCursor(response.cursor),
          (args) => args.since === undefined,
        );
      },
    }),
  }),
});

export const {
  useLazyListTaskMemoriesQuery,
  useLazyGetTaskMemoryFacetsQuery,
  usePinTaskMemoryMutation,
  useArchiveTaskMemoryMutation,
  useTriageTaskMemoriesMutation,
} = taskMemoriesApi;

type MemoryPatch = (draft: TaskMemoriesResponse) => void;

async function patchConfirmedTaskMemories<T>(
  taskId: string,
  {
    dispatch,
    getState,
    queryFulfilled,
  }: {
    dispatch: AppDispatch;
    getState: () => unknown;
    queryFulfilled: Promise<{ data: T }>;
  },
  confirmed: (response: T) => MemoryPatch,
  include = (_args: TaskMemoriesQuery) => true,
) {
  const scope = () => {
    const { config, current_project } = getState() as {
      config: RootState["config"];
      current_project?: RootState["current_project"];
    };
    return JSON.stringify([
      getEngineEndpointIdentity(config),
      config.apiKey,
      resolveProjectRoot(
        current_project?.projectRoot,
        current_project?.workspaceRoots,
      ),
    ]);
  };
  const originalScope = scope();
  try {
    const { data } = await queryFulfilled;
    if (scope() !== originalScope) return;
    const patch = confirmed(data);
    const args = taskMemoriesApi.util.selectCachedArgsForQuery(
      getState() as RootState,
      "listTaskMemories",
    );
    for (const query of args) {
      if (query.taskId === taskId && include(query)) {
        dispatch(
          taskMemoriesApi.util.updateQueryData(
            "listTaskMemories",
            query,
            patch,
          ),
        );
      }
    }
  } catch {
    return;
  }
}
