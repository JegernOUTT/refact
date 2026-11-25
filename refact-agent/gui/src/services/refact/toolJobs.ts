import type { RootState } from "../../app/store";
import { buddyApi } from "./buddy";
import {
  buildApiUrlFromState,
  getEngineEndpointIdentity,
  hasUsableEngineEndpoint,
} from "./apiUrl";
import { useBusProjection } from "./eventBus/store";

export type ToolJobStatus =
  | "accepted"
  | "running"
  | "cancel_requested"
  | "succeeded"
  | "failed"
  | "cancelled"
  | "unknown";
export type ToolJobReceipt = {
  job_id: string;
  chat_id: string;
  tool_call_id: string;
  tool_name: string;
  model: string;
  turn_id: string;
  status: ToolJobStatus;
  result_url?: string;
  cancel_url?: string;
  revision?: number;
  result_available?: boolean;
  terminal?: boolean;
};
type ToolJobSnapshot = Pick<
  ToolJobReceipt,
  | "job_id"
  | "chat_id"
  | "tool_call_id"
  | "tool_name"
  | "turn_id"
  | "model"
  | "status"
> & {
  revision: number;
};
export type ToolJobQuery = { chatId: string; jobId: string; endpoint: string };

const statuses: readonly string[] = [
  "accepted",
  "running",
  "cancel_requested",
  "succeeded",
  "failed",
  "cancelled",
  "unknown",
];
const record = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);
export function parseToolJobReceipt(value: unknown): ToolJobReceipt | null {
  if (!record(value)) return null;
  for (const key of [
    "job_id",
    "chat_id",
    "tool_name",
    "tool_call_id",
    "turn_id",
  ] as const) {
    if (typeof value[key] !== "string" || !value[key]) return null;
  }
  for (const key of ["result_url", "cancel_url"] as const) {
    if (
      value[key] !== undefined &&
      (typeof value[key] !== "string" || !value[key])
    )
      return null;
  }
  if (
    typeof value.model !== "string" ||
    (!value.model && value.tool_name !== "review_readiness")
  )
    return null;
  if (typeof value.status !== "string" || !statuses.includes(value.status))
    return null;
  if (
    (value.revision !== undefined &&
      (!Number.isSafeInteger(value.revision) ||
        (value.revision as number) < 0)) ||
    (value.result_available !== undefined &&
      typeof value.result_available !== "boolean") ||
    (value.terminal !== undefined && typeof value.terminal !== "boolean")
  )
    return null;
  return {
    ...(value.revision !== undefined
      ? { revision: value.revision as number }
      : {}),
    ...(value.result_available !== undefined
      ? { result_available: value.result_available as boolean }
      : {}),
    ...(value.terminal !== undefined
      ? { terminal: value.terminal as boolean }
      : {}),
    job_id: value.job_id as string,
    chat_id: value.chat_id as string,
    tool_call_id: value.tool_call_id as string,
    tool_name: value.tool_name as string,
    model: value.model,
    turn_id: value.turn_id as string,
    status: value.status as ToolJobStatus,
    ...(typeof value.result_url === "string" && {
      result_url: value.result_url,
    }),
    ...(typeof value.cancel_url === "string" && {
      cancel_url: value.cancel_url,
    }),
  };
}
export function parseToolJobSnapshot(
  value: unknown,
  receipt: ToolJobReceipt,
): ToolJobSnapshot | null {
  if (!record(value)) return null;
  if (
    value.job_id !== receipt.job_id ||
    value.chat_id !== receipt.chat_id ||
    value.tool_call_id !== receipt.tool_call_id ||
    value.tool_name !== receipt.tool_name ||
    value.turn_id !== receipt.turn_id ||
    value.model !== receipt.model ||
    typeof value.status !== "string" ||
    !statuses.includes(value.status) ||
    typeof value.revision !== "number" ||
    !Number.isSafeInteger(value.revision) ||
    value.revision < (receipt.revision ?? 0)
  )
    return null;
  return {
    job_id: receipt.job_id,
    chat_id: receipt.chat_id,
    tool_call_id: receipt.tool_call_id,
    tool_name: receipt.tool_name,
    turn_id: receipt.turn_id,
    model: receipt.model,
    status: value.status as ToolJobStatus,
    revision: value.revision,
  };
}
export function useToolJobStatus(receipt: ToolJobReceipt | undefined) {
  const { data, isError, isFetching } = useBusProjection<unknown>(
    receipt && {
      topic: "jobs.status",
      chat_id: receipt.chat_id,
      resource_id: receipt.job_id,
    },
  );
  const snapshot = receipt ? parseToolJobSnapshot(data, receipt) : null;
  return {
    status: snapshot?.status,
    isError: isError || (data !== undefined && snapshot === null),
    isFetching,
  };
}
export function isTerminalToolJob(status: ToolJobStatus): boolean {
  return (
    status === "succeeded" ||
    status === "failed" ||
    status === "cancelled" ||
    status === "unknown"
  );
}
const error = (message: string) => ({
  error: { status: "CUSTOM_ERROR" as const, error: message },
});
const current = (state: RootState, endpoint: string) =>
  hasUsableEngineEndpoint(state.config) &&
  getEngineEndpointIdentity(state.config) === endpoint;
const path = ({ chatId, jobId }: ToolJobQuery) =>
  `/v1/chats/${encodeURIComponent(chatId)}/tool-jobs/${encodeURIComponent(
    jobId,
  )}`;

export const toolJobsApi = buddyApi.injectEndpoints({
  endpoints: (builder) => ({
    cancelToolJob: builder.mutation<
      { job_id: string; status: ToolJobStatus },
      ToolJobQuery
    >({
      async queryFn(args, api, _options, baseQuery) {
        const state = api.getState() as RootState;
        if (!current(state, args.endpoint)) return error("Connection changed");
        const key = state.config.apiKey;
        const response = await baseQuery({
          url: buildApiUrlFromState(state, `${path(args)}/cancel`),
          method: "POST",
        });
        const after = api.getState() as RootState;
        if (!current(after, args.endpoint) || after.config.apiKey !== key)
          return error("Connection changed");
        if (response.error) return { error: response.error };
        const data: unknown = response.data;
        if (
          !record(data) ||
          data.job_id !== args.jobId ||
          typeof data.status !== "string" ||
          !statuses.includes(data.status)
        )
          return error("Invalid cancellation response");
        return {
          data: { job_id: args.jobId, status: data.status as ToolJobStatus },
        };
      },
    }),
  }),
});
export const { useCancelToolJobMutation } = toolJobsApi;
