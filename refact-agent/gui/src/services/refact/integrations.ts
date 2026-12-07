import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";
import { RootState } from "../../app/store";
import { isLspChatMessage, LspChatMessage } from "./chat";
import {
  INTEGRATION_DELETE_URL,
  INTEGRATION_GET_URL,
  INTEGRATION_MCP_LOGS_PATH,
  INTEGRATION_SAVE_URL,
} from "./consts";
import { isDetailMessage } from "./commands";
import {
  canSubmitOAuthCallback,
  OAUTH_SECURE_TRANSPORT_MESSAGE,
} from "./oauthTransport";
import {
  buildApiUrlFromState,
  getEngineEndpointIdentity,
  hasUsableEngineEndpoint,
} from "./apiUrl";
import { invalidatePrivacyPolicyAfter } from "./privacy";
import { selectBusProjection, useBusProjection } from "./eventBus/store";
import type { ProjectConfigEntry } from "./mcpMarketplace";

type GetIntegrationState = () => RootState;
const integrationScopes = new WeakMap<
  GetIntegrationState,
  {
    config: RootState["config"];
    project: RootState["current_project"];
    identity: RootState["eventBus"]["identity"];
    source: string;
    generation: number;
    usable: boolean;
  }
>();

export function getIntegrationScope(getState: GetIntegrationState) {
  const {
    config,
    current_project: project,
    eventBus: { identity },
  } = getState();
  const previous = integrationScopes.get(getState);
  if (
    previous?.config === config &&
    previous.project === project &&
    previous.identity === identity
  ) {
    return previous.usable ? previous.generation : null;
  }

  const source = JSON.stringify([
    getEngineEndpointIdentity(config),
    identity,
    config.host,
    config.currentWorkspaceName,
    project.projectRoot,
    project.workspaceRoots,
    project.name,
  ]);
  const generation =
    previous?.source === source &&
    (previous.config.apiKey ?? "") === (config.apiKey ?? "")
      ? previous.generation
      : (previous?.generation ?? 0) + 1;
  const usable = hasUsableEngineEndpoint(config);
  integrationScopes.set(getState, {
    config,
    project,
    identity,
    source,
    generation,
    usable,
  });

  return usable ? generation : null;
}

type ScopedIntegrationPath = { configPath: string; scope: number };

export const STALE_INTEGRATION_SCOPE = "Integration attachment changed";
const staleIntegrationScope = () => ({
  error: { status: "CUSTOM_ERROR" as const, error: STALE_INTEGRATION_SCOPE },
});

// TODO: Cache invalidation logic.
export const integrationsApi = createApi({
  reducerPath: "integrationsApi",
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
    getMCPLogsByPath: builder.mutation<MCPLogsResponse, ScopedIntegrationPath>({
      async queryFn(
        { configPath, scope },
        { getState },
        extraOptions,
        baseQuery,
      ) {
        const getIntegrationState = getState as GetIntegrationState;
        if (getIntegrationScope(getIntegrationState) !== scope)
          return staleIntegrationScope();
        const state = getIntegrationState();
        const url = buildApiUrlFromState(state, INTEGRATION_MCP_LOGS_PATH);
        const response = await baseQuery({
          url,
          method: "POST",
          body: {
            config_path: configPath,
          },
          ...extraOptions,
        });

        if (getIntegrationScope(getIntegrationState) !== scope)
          return staleIntegrationScope();

        if (response.error) {
          return { error: response.error };
        }

        if (isDetailMessage(response.data)) {
          return {
            error: {
              status: "CUSTOM_ERROR",
              error: response.data.detail,
              data: response.data,
            },
          };
        }

        if (!isMCPLogsResponse(response.data)) {
          return {
            error: {
              status: "CUSTOM_ERROR",
              error: "Failed to get MCP logs for integration: " + configPath,
              data: response.data,
            },
          };
        }

        return {
          data: response.data,
        };
      },
    }),

    getIntegrationByPath: builder.query<
      Integration,
      string | ScopedIntegrationPath
    >({
      keepUnusedDataFor: 0,
      async queryFn(
        arg,
        { getState },
        extraOptions,
        baseQuery,
      ): Promise<
        | { data: Integration }
        | { error: import("@reduxjs/toolkit/query").FetchBaseQueryError }
      > {
        const path = typeof arg === "string" ? arg : arg.configPath;
        const getIntegrationState = getState as GetIntegrationState;
        const isCurrent = () =>
          typeof arg === "string" ||
          getIntegrationScope(getIntegrationState) === arg.scope;
        if (!isCurrent()) return staleIntegrationScope();
        const state = getIntegrationState();
        const catalog = selectBusProjection<IntegrationCatalog>(state, {
          topic: "integrations.catalog",
        });
        const url = buildApiUrlFromState(state, INTEGRATION_GET_URL);
        const response = await baseQuery({
          url,
          method: "POST",
          body: {
            integr_config_path: path,
          },
          ...extraOptions,
        });

        if (!isCurrent()) return staleIntegrationScope();

        if (response.error) {
          return { error: response.error };
        }

        if (!isIntegration(response.data)) {
          return {
            error: {
              status: "CUSTOM_ERROR",
              error: "Failed to parse integration response for: " + path,
              data: response.data,
            },
          };
        }

        const detail = response.data;
        return {
          data: {
            ...detail,
            catalog_revision:
              catalog?.integrations.find(
                (row) =>
                  row.integr_config_path === path ||
                  row.integr_config_path === detail.integr_config_path,
              )?.revision ?? null,
          },
        };
      },
    }),

    saveIntegration: builder.mutation<
      unknown,
      { filePath: string; values: Integration["integr_values"] }
    >({
      async onQueryStarted(_arg, { dispatch, queryFulfilled }) {
        await invalidatePrivacyPolicyAfter(queryFulfilled, dispatch);
      },
      async queryFn(arg, api, extraOptions, baseQuery) {
        const state = api.getState() as RootState;
        const url = buildApiUrlFromState(state, INTEGRATION_SAVE_URL);
        const response = await baseQuery({
          ...extraOptions,
          url,
          method: "POST",
          body: {
            integr_config_path: arg.filePath,
            integr_values: arg.values,
          },
        });

        return response;
      },
    }),
    deleteIntegration: builder.query<unknown, string>({
      async onQueryStarted(_arg, { dispatch, queryFulfilled }) {
        await invalidatePrivacyPolicyAfter(queryFulfilled, dispatch);
      },
      async queryFn(arg, api, extraOptions, baseQuery) {
        const state = api.getState() as RootState;
        const url = buildApiUrlFromState(state, INTEGRATION_DELETE_URL, {
          integration_path: arg,
        });

        const response = await baseQuery({
          ...extraOptions,
          url,
          method: "DELETE",
        });

        if (response.error) {
          return { error: response.error };
        }

        if (isDetailMessage(response.data)) {
          return {
            error: {
              status: "CUSTOM_ERROR",
              error: `Failed to delete integration by path: ${arg}. Details: ${response.data.detail}`,
              data: response.data,
            },
          };
        }

        return {
          data: response.data,
        };
      },
    }),

    mcpOauthStart: builder.mutation<
      MCPOAuthStartResponse,
      { config_path: string; scopes?: string[] }
    >({
      async queryFn(arg, api, extraOptions, baseQuery) {
        const state = api.getState() as RootState;
        const url = buildApiUrlFromState(state, "/v1/mcp/oauth/start");
        const response = await baseQuery({
          ...extraOptions,
          url,
          method: "POST",
          body: arg,
        });
        if (response.error) return { error: response.error };
        return { data: response.data as MCPOAuthStartResponse };
      },
    }),

    mcpOauthExchange: builder.mutation<
      { success: boolean },
      { session_id: string } & (
        | { code: string; callback_url?: never }
        | { callback_url: string; code?: never }
      )
    >({
      async queryFn(arg, api, extraOptions, baseQuery) {
        const state = api.getState() as RootState;
        const url = buildApiUrlFromState(state, "/v1/mcp/oauth/exchange");
        if (!canSubmitOAuthCallback(url)) {
          return {
            error: {
              status: "CUSTOM_ERROR",
              error: OAUTH_SECURE_TRANSPORT_MESSAGE,
            },
          };
        }
        const response = await baseQuery({
          ...extraOptions,
          url,
          method: "POST",
          body: arg,
          redirect: "error",
        });
        if (response.error) return { error: response.error };
        return { data: response.data as { success: boolean } };
      },
    }),

    mcpOauthLogout: builder.mutation<
      { success: boolean },
      { config_path: string }
    >({
      async queryFn(arg, api, extraOptions, baseQuery) {
        const state = api.getState() as RootState;
        const url = buildApiUrlFromState(state, "/v1/mcp/oauth/logout");
        const response = await baseQuery({
          ...extraOptions,
          url,
          method: "POST",
          body: arg,
        });
        if (response.error) return { error: response.error };
        return { data: response.data as { success: boolean } };
      },
    }),

    mcpOauthCancel: builder.mutation<
      { cancelled: boolean },
      { session_id: string }
    >({
      async queryFn(arg, api, extraOptions, baseQuery) {
        const state = api.getState() as RootState;
        const url = buildApiUrlFromState(state, "/v1/mcp/oauth/cancel");
        const response = await baseQuery({
          ...extraOptions,
          url,
          method: "POST",
          body: arg,
        });
        if (response.error) return { error: response.error };
        return { data: response.data as { cancelled: boolean } };
      },
    }),
  }),
});

export type IntegrationPrimitive = string | number | boolean | null;
export function isPrimitive(json: unknown): json is IntegrationPrimitive {
  return (
    typeof json === "string" ||
    typeof json === "number" ||
    typeof json === "boolean" ||
    json === null
  );
}

export type ToolConfirmation = {
  ask_user: string[];
  deny: string[];
};

export type SchemaToolConfirmation = {
  ask_user_default: string[];
  deny_default: string[];
  not_applicable?: boolean;
};

export type MCPArgs = string[];
export type MCPEnvs = Record<string, string>;
export type IntegrationFieldValue =
  | IntegrationPrimitive
  | Record<string, boolean>
  | Record<string, unknown>
  | MCPEnvs
  | MCPArgs
  | ToolParameterEntity[]
  | ToolConfirmation;

export type Integration = {
  catalog_revision?: string | null;
  project_path: string;
  integr_name: string;
  integr_config_path: string;
  integr_schema: IntegrationSchema;
  integr_values: Record<string, IntegrationFieldValue> | null;
  error_log: YamlError[];
};

function isIntegration(json: unknown): json is Integration {
  if (!json) {
    return false;
  }
  if (typeof json !== "object") {
    return false;
  }

  if (!("project_path" in json)) {
    return false;
  }
  if (typeof json.project_path !== "string") {
    return false;
  }

  if (!("integr_name" in json)) {
    return false;
  }
  if (typeof json.integr_name !== "string") {
    return false;
  }

  if (!("integr_config_path" in json)) {
    return false;
  }
  if (typeof json.integr_config_path !== "string") {
    return false;
  }

  if (!("integr_schema" in json)) {
    return false;
  }
  if (!isIntegrationSchema(json.integr_schema)) {
    return false;
  }

  if (!("integr_values" in json)) {
    return false;
  }
  if (json.integr_values !== null && typeof json.integr_values !== "object") {
    return false;
  }
  const integrValues = json.integr_values as Record<string, unknown> | null;

  function isValidNestedObject(value: unknown): boolean {
    if (isPrimitive(value)) {
      return true;
    }
    // eslint-disable-next-line @typescript-eslint/no-unnecessary-condition
    if (typeof value === "object" && value !== null) {
      return Object.values(value).every(isValidNestedObject);
    }
    return false;
  }

  if (integrValues && !Object.values(integrValues).every(isValidNestedObject)) {
    return false;
  }

  if (!("error_log" in json)) {
    return false;
  }
  if (!json.error_log) {
    return false;
  }
  if (!(typeof json.error_log === "object")) {
    return false;
  }
  if (!Array.isArray(json.error_log)) {
    return false;
  }
  if (!json.error_log.every(isYamlError)) {
    return false;
  }

  return true;
}

type MCPLogsResponse = {
  logs: string[];
};

function isMCPLogsResponse(data: unknown): data is MCPLogsResponse {
  if (!data || typeof data !== "object") return false;
  if (!("logs" in data)) return false;
  if (!Array.isArray(data.logs)) return false;
  return data.logs.every((l) => typeof l === "string");
}

type IntegrationSchema = {
  description?: string;
  fields: Record<string, IntegrationField<NonNullable<IntegrationPrimitive>>>;
  available: Record<string, boolean>;
  confirmation: SchemaToolConfirmation;
  smartlinks?: SmartLink[];
};

function isIntegrationSchema(json: unknown): json is IntegrationSchema {
  if (!json) {
    return false;
  }
  if (typeof json !== "object") {
    return false;
  }

  if ("description" in json && typeof json.description !== "string") {
    return false;
  }

  if (!("fields" in json)) {
    return false;
  }
  if (!json.fields) {
    return false;
  }
  if (!(typeof json.fields === "object")) {
    return false;
  }
  if (!Object.values(json.fields).every(isIntegrationField)) {
    return false;
  }
  if (!("confirmation" in json)) return false;
  if (!json.confirmation) return false;
  if (!(typeof json.confirmation === "object")) return false;
  if (!("available" in json)) {
    return false;
  }
  if (!json.available) {
    return false;
  }
  if (!(typeof json.available === "object")) {
    return false;
  }
  if (!Object.values(json.available).every((d) => typeof d === "boolean")) {
    return false;
  }
  if ("smartlinks" in json) {
    if (!json.smartlinks) {
      return false;
    }
    if (!Array.isArray(json.smartlinks)) {
      return false;
    }
    if (!json.smartlinks.every(isSmartLink)) {
      return false;
    }
  }
  return true;
}

export type IntegrationField<T extends IntegrationPrimitive> = {
  f_type: T;
  f_desc?: string;
  f_placeholder?: T; // should match f_type
  f_default?: T | Record<string, IntegrationPrimitive>;
  f_label?: string;
  f_extra?: boolean | Record<string, unknown>; // rather the field is hidden by default or not; can be object like {"password": true}
  smartlinks?: SmartLink[];
};

// TODO: check generic type?
function isIntegrationField<T extends IntegrationPrimitive>(
  json: unknown,
): json is IntegrationField<T> {
  if (!json) {
    return false;
  }
  if (typeof json !== "object") {
    return false;
  }
  if (!("f_type" in json)) {
    return false;
  }
  if (!isPrimitive(json.f_type)) {
    return false;
  }
  if ("f_desc" in json && typeof json.f_desc !== "string") {
    return false;
  }
  if ("f_label" in json && typeof json.f_label !== "string") {
    return false;
  }

  if (
    "f_extra" in json &&
    typeof json.f_extra !== "boolean" &&
    typeof json.f_extra !== "object"
  ) {
    return false;
  }
  if ("f_placeholder" in json && !isPrimitive(json.f_placeholder)) {
    return false;
  }
  if (
    "f_default" in json &&
    json.f_default !== undefined &&
    !(
      isPrimitive(json.f_default) ||
      (typeof json.f_default === "object" &&
        Object.values(json.f_default).every(isPrimitive))
    )
  ) {
    return false;
  }
  if ("smartlinks" in json && !Array.isArray(json.smartlinks)) {
    return false;
  }
  return true;
}

export type SmartLink = {
  sl_label: string;
  sl_chat?: LspChatMessage[];
  sl_goto?: string;
  sl_enable_only_with_tool?: boolean;
};

function isSmartLink(json: unknown): json is SmartLink {
  if (!json) return false;
  if (typeof json !== "object") return false;
  if (!("sl_label" in json)) return false;
  if (typeof json.sl_label !== "string") return false;
  if (!("sl_chat" in json)) return false;
  if (
    "sl_enable_only_with_tool" in json &&
    typeof json.sl_enable_only_with_tool !== "boolean"
  )
    return false;
  if (!Array.isArray(json.sl_chat)) return false;
  if (!json.sl_chat.every(isLspChatMessage)) return false;
  return true;
}

export type IntegrationWithIconRecord = {
  project_path: string;
  integr_name: string;
  icon_path: string;
  integr_config_path: string;
  integr_config_exists: boolean;
  on_your_laptop: boolean;
  when_isolated: boolean;
  // unparsed: unknown;
  wasOpenedThroughChat?: boolean;
  revision?: string;
  oauth_resource_id?: string;
};

export type IntegrationWithIconRecordAndAddress = IntegrationWithIconRecord & {
  shouldIntermediatePageShowUp?: boolean;
  commandName?: string;
};

export type NotConfiguredIntegrationWithIconRecord = {
  project_path: string[];
  integr_name: string;
  icon_path: string;
  integr_config_path: string[];
  integr_config_exists: false;
  on_your_laptop: boolean;
  when_isolated: boolean;
  commandName?: string;
  wasOpenedThroughChat?: boolean;
  revision?: string; // to manage buttons, we need to address rather intermediate page was opened through chat or not
  // unparsed: unknown;
};

export type GroupedIntegrationWithIconRecord = {
  project_path: string[];
  integr_name: string;
  integr_config_path: string[];
  integr_config_exists: boolean;
  on_your_laptop: boolean;
  when_isolated: boolean;
  // unparsed: unknown;
};

export function areIntegrationsNotConfigured(
  json: GroupedIntegrationWithIconRecord,
): json is NotConfiguredIntegrationWithIconRecord {
  return !json.integr_config_exists;
}

export function isNotConfiguredIntegrationWithIconRecord(
  json: unknown,
): json is NotConfiguredIntegrationWithIconRecord {
  if (!json) return false;
  if (typeof json !== "object") return false;
  if (!("project_path" in json)) return false;
  if (!Array.isArray(json.project_path)) return false;
  if (!json.project_path.every((item) => typeof item === "string"))
    return false;
  if (!("integr_name" in json)) return false;
  if (typeof json.integr_name !== "string") return false;
  if (!("integr_config_path" in json)) return false;
  if (!Array.isArray(json.integr_config_path)) return false;
  if (!json.integr_config_path.every((item) => typeof item === "string"))
    return false;
  if (!("integr_config_exists" in json)) return false;
  if (json.integr_config_exists !== false) return false;
  if (!("on_your_laptop" in json)) return false;
  if (typeof json.on_your_laptop !== "boolean") return false;
  if (!("when_isolated" in json)) return false;
  if (typeof json.when_isolated !== "boolean") return false;
  return true;
}

function isInterIntegrationWithIconRecord(
  json: unknown,
): json is IntegrationWithIconRecord {
  if (!json) return false;
  if (typeof json !== "object") return false;
  if (!("project_path" in json)) return false;
  if (typeof json.project_path !== "string") return false;
  if (!("integr_name" in json)) return false;
  if (typeof json.integr_name !== "string") return false;
  if (!("icon_path" in json)) return false;
  if (typeof json.icon_path !== "string") return false;
  if (!("integr_config_path" in json)) return false;
  if (typeof json.integr_config_path !== "string") return false;
  if (!("integr_config_exists" in json)) return false;
  if (typeof json.integr_config_exists !== "boolean") return false;
  if (!("on_your_laptop" in json)) return false;
  if (typeof json.on_your_laptop !== "boolean") return false;
  if (!("when_isolated" in json)) return false;
  if (typeof json.when_isolated !== "boolean") return false;
  return true;
}

type YamlError = {
  integr_config_path: string;
  error_line: number; // starts with 1, zero if invalid
  error_msg: string;
};

function isYamlError(json: unknown): json is YamlError {
  if (!json) {
    return false;
  }
  if (typeof json !== "object") {
    return false;
  }
  if (!("integr_config_path" in json)) {
    return false;
  }
  if (typeof json.integr_config_path !== "string") {
    return false;
  }
  if (!("error_line" in json)) {
    return false;
  }
  if (typeof json.error_line !== "number") {
    return false;
  }
  if (!("error_msg" in json)) {
    return false;
  }
  if (typeof json.error_msg !== "string") {
    return false;
  }
  return true;
}

export type IntegrationWithIconResponse = {
  integrations: IntegrationWithIconRecord[];
  error_log?: YamlError[];
};

export type IntegrationCatalog = IntegrationWithIconResponse & {
  project_configs: ProjectConfigEntry[];
  truncated: boolean;
};

export function useIntegrationCatalog(enabled = true) {
  return useBusProjection<IntegrationCatalog>(
    enabled ? { topic: "integrations.catalog" } : undefined,
  );
}

export function isIntegrationWithIconResponse(
  json: unknown,
): json is IntegrationWithIconResponse {
  if (!json) return false;
  if (typeof json !== "object") return false;
  if (!("integrations" in json)) return false;
  if (!Array.isArray(json.integrations)) return false;
  if (!json.integrations.every(isInterIntegrationWithIconRecord)) return false;
  if (!("error_log" in json)) return false;
  if (!Array.isArray(json.error_log)) return false;
  if (!json.error_log.every(isYamlError)) return false;
  return true;
}

export type ToolParameterEntity = {
  name: string;
  description: string;
  type?: string;
};

export function areToolParameters(
  json: unknown,
): json is ToolParameterEntity[] {
  if (!Array.isArray(json)) return false;
  if (json.length === 0) return true;
  return json.every(
    (value) =>
      typeof value === "object" &&
      value !== null &&
      "name" in value &&
      "type" in value &&
      "description" in value,
  );
}

export function areToolConfirmation(json: unknown): json is ToolConfirmation {
  if (typeof json !== "object" || json === null) return false;

  const obj = json as Record<string, unknown>;

  if (
    !Array.isArray(obj.ask_user) ||
    !obj.ask_user.every((v) => typeof v === "string")
  ) {
    return false;
  }

  if (
    !Array.isArray(obj.deny) ||
    !obj.deny.every((v) => typeof v === "string")
  ) {
    return false;
  }

  return true;
}
export type MCPOAuthStartResponse = {
  session_id: string;
  authorize_url: string;
};

export type MCPOAuthStatusResponse = {
  auth_type: string;
  authenticated: boolean;
  expires_at: number;
  scopes: string[];
  needs_login: boolean;
  oauth_available: boolean;
  suggested_scopes: string[];
};
