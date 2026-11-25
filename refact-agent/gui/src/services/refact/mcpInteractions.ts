import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";
import type { RootState } from "../../app/store";
import { buildApiUrlFromState } from "./apiUrl";
import { useBusProjection } from "./eventBus/store";
import { getIntegrationScope, STALE_INTEGRATION_SCOPE } from "./integrations";

export type MCPInteractionKind = "elicitation" | "sampling_approval";

export type MCPInteraction = {
  id: string;
  config_path: string;
  server_name: string;
  kind: MCPInteractionKind;
  created_at_ms: number;
  timeout_at_ms: number;
  // elicitation
  message?: string;
  requested_schema?: MCPElicitationSchema;
  url?: string;
  elicitation_id?: string;
  // sampling_approval
  message_count?: number;
  max_tokens?: number;
  preview?: string;
};

export type MCPElicitationSchemaProperty = {
  type?: string;
  title?: string;
  description?: string;
  enum?: string[];
  enumNames?: string[];
  default?: string | number | boolean;
  minimum?: number;
  maximum?: number;
  minLength?: number;
  maxLength?: number;
  format?: string;
};

export type MCPElicitationSchema = {
  type?: string;
  properties?: Record<string, MCPElicitationSchemaProperty>;
  required?: string[];
};

export type MCPInteractionAction = "accept" | "decline" | "cancel";

export type MCPInteractionRespondRequest = {
  id: string;
  action: MCPInteractionAction;
  content?: Record<string, unknown>;
};

export type MCPInteractionSummary = Pick<
  MCPInteraction,
  "id" | "kind" | "created_at_ms" | "timeout_at_ms"
>;

export function useMcpInteractions(enabled: boolean) {
  return useBusProjection<{ interactions: MCPInteractionSummary[] }>(
    enabled ? { topic: "mcp.interactions" } : undefined,
  );
}

const stale = () => ({
  error: { status: "CUSTOM_ERROR" as const, error: STALE_INTEGRATION_SCOPE },
});

export const mcpInteractionsApi = createApi({
  reducerPath: "mcpInteractionsApi",
  baseQuery: fetchBaseQuery({
    prepareHeaders: (headers, api) => {
      const getState = api.getState as () => RootState;
      const state = getState();
      const token = state.config.apiKey;
      if (token) {
        headers.set("Authorization", `Bearer ${token}`);
      }
      return headers;
    },
  }),
  endpoints: (builder) => ({
    getMcpInteractionDetail: builder.mutation<
      MCPInteraction,
      { id: string; scope: number }
    >({
      async queryFn({ id, scope }, api, _extraOptions, baseQuery) {
        const getState = api.getState as () => RootState;
        if (getIntegrationScope(getState) !== scope) return stale();
        const result = await baseQuery({
          url: buildApiUrlFromState(getState(), "/v1/mcp/interactions/detail"),
          method: "POST",
          body: { id },
        });
        if (getIntegrationScope(getState) !== scope) return stale();
        if (result.error) return { error: result.error };
        return { data: result.data as MCPInteraction };
      },
    }),
    respondMcpInteraction: builder.mutation<
      { success: boolean },
      MCPInteractionRespondRequest & { scope: number }
    >({
      async queryFn({ scope, ...arg }, api, _extraOptions, baseQuery) {
        if (getIntegrationScope(api.getState as () => RootState) !== scope)
          return stale();
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(state, "/v1/mcp/interactions/respond"),
          method: "POST",
          body: arg,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as { success: boolean } };
      },
    }),
  }),
});

export const {
  useGetMcpInteractionDetailMutation,
  useRespondMcpInteractionMutation,
} = mcpInteractionsApi;
