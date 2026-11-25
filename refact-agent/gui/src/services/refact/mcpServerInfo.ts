import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";
import type { RootState } from "../../app/store";
import { buildApiUrlFromState } from "./apiUrl";
import { useBusProjection } from "./eventBus/store";
import {
  getIntegrationScope,
  STALE_INTEGRATION_SCOPE,
  useIntegrationCatalog,
} from "./integrations";

export type MCPToolAnnotations = {
  readOnlyHint?: boolean;
  destructiveHint?: boolean;
  idempotentHint?: boolean;
  openWorldHint?: boolean;
  title?: string;
};

export type MCPToolInfo = {
  name: string;
  description: string;
  input_schema: Record<string, unknown>;
  annotations?: MCPToolAnnotations;
  internal_name: string;
};

export type MCPResourceInfo = {
  uri: string;
  name: string;
  description?: string;
  mime_type?: string;
};

export type MCPPromptInfo = {
  name: string;
  description?: string;
};

export type MCPServerCapabilities = {
  tools: boolean;
  resources: boolean;
  prompts: boolean;
  sampling: boolean;
};

export type MCPProgressInfo = {
  token: string;
  progress: number;
  total?: number;
  message?: string;
  updated_at_ms: number;
};

export type MCPAuthStatus =
  | "not_applicable"
  | "authenticated"
  | "needs_login"
  | "needs_reauth"
  | "refreshing"
  | { error: string };

export type MCPServerInfo = {
  config_path: string;
  status: Record<string, unknown>;
  auth_status: MCPAuthStatus;
  server_name?: string;
  server_version?: string;
  protocol_version?: string;
  tools: MCPToolInfo[];
  resources: MCPResourceInfo[];
  prompts: MCPPromptInfo[];
  capabilities: MCPServerCapabilities;
  active_progress?: MCPProgressInfo[];
};

export type MCPServerSummary = {
  config_path: string;
  oauth_resource_id?: string;
  status: { status: string; attempt?: number };
  auth_status: string;
  tool_count: number;
  resource_count: number;
  prompt_count: number;
  details_revision: number;
  logs_revision: number;
  active_progress?: Omit<MCPProgressInfo, "message">[];
};

type MCPOAuthSummary = {
  auth_type: string;
  authenticated: boolean;
  expires_at: number;
  needs_login: boolean;
  oauth_available: boolean;
};

export function useMcpServerStatus(configPath: string) {
  const projection = useBusProjection<{ servers: MCPServerSummary[] }>(
    configPath ? { topic: "mcp.status" } : undefined,
  );
  return {
    summary: projection.data?.servers.find(
      (server) => server.config_path === configPath,
    ),
    isLoading: projection.isLoading,
  };
}

export function useMcpOauthStatus(configPath: string) {
  const { summary } = useMcpServerStatus(configPath);
  const publishedId = summary?.oauth_resource_id;
  const catalog = useIntegrationCatalog(Boolean(configPath) && !publishedId);
  const id =
    publishedId ??
    catalog.data?.integrations.find(
      (integration) => integration.integr_config_path === configPath,
    )?.oauth_resource_id;
  const projection = useBusProjection<MCPOAuthSummary>(
    id ? { topic: "mcp.oauth", resource_id: id } : undefined,
  );
  return {
    data: projection.data,
    isError: projection.isError || catalog.isError,
  };
}

const stale = () => ({
  error: { status: "CUSTOM_ERROR" as const, error: STALE_INTEGRATION_SCOPE },
});

export const mcpServerInfoApi = createApi({
  reducerPath: "mcpServerInfoApi",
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
    getMCPServerDetail: builder.mutation<
      MCPServerInfo,
      { configPath: string; scope: number }
    >({
      async queryFn({ configPath, scope }, api, _extraOptions, baseQuery) {
        const getState = api.getState as () => RootState;
        if (getIntegrationScope(getState) !== scope) return stale();
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(state, "/v1/mcp/server/detail"),
          method: "POST",
          body: { config_path: configPath },
        });
        if (getIntegrationScope(getState) !== scope) return stale();
        if (result.error) return { error: result.error };
        return { data: result.data as MCPServerInfo };
      },
    }),
    reconnectMCPServer: builder.mutation<
      { reconnect_triggered: boolean },
      { configPath: string; scope: number }
    >({
      async queryFn({ configPath, scope }, api, _extraOptions, baseQuery) {
        if (getIntegrationScope(api.getState as () => RootState) !== scope)
          return stale();
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(state, "/v1/mcp-server-reconnect"),
          method: "POST",
          body: { config_path: configPath },
        });
        if (result.error) return { error: result.error };
        return { data: result.data as { reconnect_triggered: boolean } };
      },
    }),
  }),
});

export const { useGetMCPServerDetailMutation, useReconnectMCPServerMutation } =
  mcpServerInfoApi;
