import { useMemo } from "react";
import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";
import type { FetchBaseQueryError } from "@reduxjs/toolkit/query";
import {
  isAutomationCatalog,
  isRevision,
  type AutomationCatalog,
  type AutomationDefinition,
} from "../../features/Scheduler/automationTypes";
import type { RootState } from "../../app/store";
import { isDetailMessage } from "./commands";
import { buildApiUrlFromState } from "./apiUrl";
import { useBusProjection } from "./eventBus/store";
import { encodeVariant } from "./eventBus/variant";
import { isRecord } from "../../utils/isRecord";

export type CronTriggerKind =
  | "cron"
  | "interval"
  | "once"
  | "manual"
  | "webhook";

export type CronRunRecord = {
  at_ms: number;
  status: string;
  error: string | null;
};

export type CronActionKind = "agent_turn" | "command";
export type CronActionTarget = "existing_chat" | "isolated";
export type CronDeliveryKind = "chat" | "webhook" | "notifier" | "none";

export type CreateCronDelivery =
  | { kind: "chat" }
  | { kind: "webhook"; url: string; token?: string }
  | { kind: "notifier"; integration_id: string; target?: string };

export type CreateCronTrigger = { kind: "webhook"; hook_id: string };

export type CronTaskDelivery =
  | { kind: "chat" }
  | { kind: "webhook"; url?: string; has_token?: boolean }
  | { kind: "notifier"; integration_id?: string; target?: string | null }
  | { kind: "none" };

export type CronTask = {
  id: string;
  cron: string;
  human_schedule: string;
  description: string;
  prompt: string;
  recurring: boolean;
  durable: boolean;
  next_fire_at_ms: number;
  fire_count: number;
  created_at_ms: number;
  enabled: boolean;
  paused: boolean;
  trigger?: CreateCronTrigger;
  trigger_kind: CronTriggerKind;
  tz: string | null;
  every_ms: number | null;
  at_ms: number | null;
  last_status: string | null;
  last_error: string | null;
  recent_runs: CronRunRecord[];
  action_kind: CronActionKind;
  delivery_kind: CronDeliveryKind;
  delivery?: CronTaskDelivery;
  hook_id?: string | null;
  chat_id: string | null;
  target: CronActionTarget;
  isolated: boolean;
};

type CronTaskWire = Omit<CronTask, "delivery_kind"> & {
  delivery_kind?: CronDeliveryKind;
};

function normalizeCronTask(task: CronTaskWire): CronTask {
  const triggerHookId =
    task.trigger?.kind === "webhook" ? task.trigger.hook_id : undefined;
  return {
    ...task,
    hook_id: task.hook_id ?? triggerHookId ?? null,
    delivery_kind: task.delivery?.kind ?? task.delivery_kind ?? "chat",
  };
}

export type CreateCronRequest = {
  cron?: string;
  every?: string;
  at?: string;
  tz?: string;
  trigger?: CreateCronTrigger;
  hook_id?: string;
  prompt?: string;
  isolated?: boolean;
  command?: string;
  command_argv?: string[];
  cwd?: string;
  timeout_secs?: number;
  delivery?: CreateCronDelivery;
  recurring?: boolean;
  durable: boolean;
  description: string;
  chat_id: string;
  mode?: string;
};

export type CreateCronResponse = {
  id: string;
  human_schedule: string;
  recurring: boolean;
  durable: boolean;
  action_kind: CronActionKind;
  delivery?: CronTaskDelivery;
  delivery_kind?: CronDeliveryKind;
};

export type UpdateCronRequest = {
  id: string;
  cron?: string;
  every?: string;
  at?: string;
  tz?: string;
  prompt?: string;
  description?: string;
  enabled?: boolean;
  run_now?: boolean;
};

export type UpdateCronResponse = {
  id: string;
  updated: boolean;
  human_schedule: string;
};

export type RunCronRequest = {
  id: string;
};

export type RunCronResponse = {
  id: string;
  triggered: boolean;
};

export type DeleteCronRequest = {
  id: string;
};

export type DeleteCronResponse = {
  removed: boolean;
};

export function schedulerErrorMessage(error: unknown): string {
  if (!error || typeof error !== "object") return "Scheduler request failed";
  const queryError = error as Partial<FetchBaseQueryError>;
  if (isDetailMessage(queryError.data)) return queryError.data.detail;
  if ("message" in error && typeof error.message === "string")
    return error.message;
  if ("error" in queryError && typeof queryError.error === "string") {
    return queryError.error;
  }
  return "Scheduler request failed";
}

export const schedulerApi = createApi({
  reducerPath: "schedulerApi",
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
    saveAutomation: builder.mutation<
      { catalog_revision: number },
      {
        id?: string;
        expected_catalog_revision: number;
        expected_revision?: number;
        definition: AutomationDefinition;
      }
    >({
      queryFn: async ({ id, ...body }, api, _opts, baseQuery) => {
        const result = await baseQuery({
          url: buildApiUrlFromState(
            api.getState() as RootState,
            `/v1/scheduler/automation${id ? `/${encodeURIComponent(id)}` : ""}`,
          ),
          method: id ? "PUT" : "POST",
          body,
        });
        if (result.error) return { error: result.error };
        if (!isRecord(result.data) || !isRevision(result.data.catalog_revision))
          return {
            error: {
              status: "CUSTOM_ERROR",
              error:
                "Unsupported Automation mutation response. Refresh before trying again.",
            },
          };
        return { data: { catalog_revision: result.data.catalog_revision } };
      },
    }),
    runWithReceipt: builder.mutation<
      { runId: string; outcome: Record<string, unknown> },
      {
        id: string;
        expected_catalog_revision: number;
        expected_revision: number;
      }
    >({
      queryFn: async ({ id, ...revisions }, api, _opts, baseQuery) => {
        const result = await baseQuery({
          url: buildApiUrlFromState(
            api.getState() as RootState,
            `/v1/scheduler/automation/${encodeURIComponent(id)}/control`,
          ),
          method: "POST",
          body: { ...revisions, operation: "run_with_receipt" },
        });
        if (result.error) return { error: result.error };
        const receipt = result.data;
        if (
          !isRecord(receipt) ||
          receipt.definition_id !== id ||
          receipt.revision !== revisions.expected_revision ||
          receipt.catalog_revision !== revisions.expected_catalog_revision ||
          typeof receipt.run_id !== "string" ||
          !receipt.run_id ||
          !isRecord(receipt.outcome)
        ) {
          return {
            error: {
              status: "CUSTOM_ERROR",
              error:
                "Missing or mismatched execution receipt. Check Automations before requesting another run.",
            },
          };
        }
        return { data: { runId: receipt.run_id, outcome: receipt.outcome } };
      },
    }),
    controlAutomation: builder.mutation<
      { catalog_revision: number },
      {
        id: string;
        expected_catalog_revision: number;
        expected_revision: number;
        operation: "enable" | "disable" | "run_now" | "revoke" | "delete";
      }
    >({
      queryFn: async (
        { id, operation, ...revisions },
        api,
        _opts,
        baseQuery,
      ) => {
        const result = await baseQuery({
          url: buildApiUrlFromState(
            api.getState() as RootState,
            `/v1/scheduler/automation/${encodeURIComponent(id)}${
              operation === "delete" ? "" : "/control"
            }`,
          ),
          method: operation === "delete" ? "DELETE" : "POST",
          body:
            operation === "delete" ? revisions : { ...revisions, operation },
        });
        if (result.error) return { error: result.error };
        if (!isRecord(result.data) || !isRevision(result.data.catalog_revision))
          return {
            error: {
              status: "CUSTOM_ERROR",
              error:
                "Unsupported Automation mutation response. Refresh before trying again.",
            },
          };
        return { data: { catalog_revision: result.data.catalog_revision } };
      },
    }),
    createCron: builder.mutation<CreateCronResponse, CreateCronRequest>({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(state, "/v1/scheduler/cron"),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as CreateCronResponse };
      },
    }),
    updateCron: builder.mutation<UpdateCronResponse, UpdateCronRequest>({
      queryFn: async ({ id, ...body }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(
            state,
            `/v1/scheduler/cron/${encodeURIComponent(id)}`,
          ),
          method: "PATCH",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as UpdateCronResponse };
      },
    }),
    runCron: builder.mutation<RunCronResponse, RunCronRequest>({
      queryFn: async ({ id }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(
            state,
            `/v1/scheduler/cron/${encodeURIComponent(id)}/run`,
          ),
          method: "POST",
        });
        if (result.error) return { error: result.error };
        return { data: result.data as RunCronResponse };
      },
    }),
    deleteCron: builder.mutation<DeleteCronResponse, DeleteCronRequest>({
      queryFn: async ({ id }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(
            state,
            `/v1/scheduler/cron/${encodeURIComponent(id)}`,
          ),
          method: "DELETE",
        });
        if (result.error) return { error: result.error };
        return { data: result.data as DeleteCronResponse };
      },
    }),
  }),
});

export const {
  useSaveAutomationMutation,
  useControlAutomationMutation,
  useRunWithReceiptMutation,
  useCreateCronMutation,
  useUpdateCronMutation,
  useRunCronMutation,
  useDeleteCronMutation,
} = schedulerApi;

export function useGetAutomationsQuery(args?: { id: string }) {
  const variant = args
    ? encodeVariant("definition", { id: args.id })
    : undefined;
  const projection = useBusProjection<AutomationCatalog>(
    args && !variant ? undefined : { topic: "scheduler.automation", variant },
  );
  if (projection.data === undefined || isAutomationCatalog(projection.data)) {
    return projection;
  }
  return {
    ...projection,
    data: undefined,
    isSuccess: false,
    isError: true,
    error: {
      message: "Unsupported Automation response. Refresh or update the engine.",
    },
  };
}

export function useGetCronTasksQuery(_args?: undefined) {
  const projection = useBusProjection<CronTaskWire[]>({
    topic: "scheduler.cron",
  });
  const data = useMemo(
    () => projection.data?.map(normalizeCronTask),
    [projection.data],
  );
  return { ...projection, data };
}
