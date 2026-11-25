import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";
import type { EngineApiConfig } from "./apiUrl";

type CustomizationApiState = { config: EngineApiConfig & { apiKey?: string } };
import { buildApiUrlFromState, hasUsableEngineEndpoint } from "./apiUrl";

export interface ConfigItem {
  id: string;
  kind: string;
  title: string;
  specific: boolean;
  scope: "global" | "local";
  global_revision: string | null;
  local_revision: string | null;
}

export interface ErrorItem {
  file_path: string;
  error: string;
}

export interface RegistryResponse {
  modes: ConfigItem[];
  subagents: ConfigItem[];
  toolbox_commands: ConfigItem[];
  code_lens: ConfigItem[];
  error_count: number;
  has_project_root: boolean;
  project_revision: string | null;
}

export interface ConfigDetailResponse {
  config: Record<string, unknown>;
  file_path: string;
  raw_yaml: string;
  scope: "global" | "local";
  revision: string;
  version: string;
}

export interface SaveConfigResponse {
  ok: boolean;
  file_path: string;
  scope: "global" | "local";
  errors: ErrorItem[];
}

export interface DeleteConfigResponse {
  ok: boolean;
  scope: "global" | "local";
  errors: ErrorItem[];
}

export type ConfigKind =
  | "modes"
  | "subagents"
  | "toolbox_commands"
  | "code_lens";

export const customizationApi = createApi({
  reducerPath: "customizationApi",

  baseQuery: fetchBaseQuery({
    baseUrl: "/",
    prepareHeaders: (headers, { getState }) => {
      const state = getState() as CustomizationApiState;
      const token = state.config.apiKey;
      if (token) {
        headers.set("Authorization", `Bearer ${token}`);
      }
      return headers;
    },
  }),
  endpoints: (builder) => ({
    getConfig: builder.query<
      ConfigDetailResponse,
      {
        kind: ConfigKind;
        id: string;
        editorId: string;
        scope: "global" | "local";
        revision?: string;
        project_revision?: string | null;
      }
    >({
      keepUnusedDataFor: 0,
      queryFn: async (
        { kind, id, scope, revision, project_revision },
        api,
        _opts,
        baseQuery,
      ) => {
        const state = api.getState() as CustomizationApiState;
        if (!hasUsableEngineEndpoint(state.config)) {
          return {
            error: { status: 500, data: "Missing engine endpoint in config" },
          };
        }
        const result = await baseQuery({
          url: buildApiUrlFromState(state, `/v1/customization/${kind}/${id}`, {
            scope,
            revision,
            project_revision,
          }),
        });
        if (result.error) {
          return {
            error: {
              status: result.error.status as number,
              data: String(result.error.data),
            },
          };
        }
        return { data: result.data as ConfigDetailResponse };
      },
    }),

    saveConfig: builder.mutation<
      SaveConfigResponse,
      {
        kind: ConfigKind;
        id: string;
        config: Record<string, unknown>;
        scope?: "global" | "local";
        draft_id?: string;
        expected_version?: string;
        destination: { revision: string | null };
        project_revision: string | null;
      }
    >({
      queryFn: async (
        {
          kind,
          id,
          config,
          scope,
          draft_id,
          expected_version,
          destination,
          project_revision,
        },
        api,
        _opts,
        baseQuery,
      ) => {
        const state = api.getState() as CustomizationApiState;
        if (!hasUsableEngineEndpoint(state.config)) {
          return {
            error: { status: 500, data: "Missing engine endpoint in config" },
          };
        }
        const result = await baseQuery({
          url: buildApiUrlFromState(state, `/v1/customization/${kind}/${id}`),
          method: "PUT",
          body: {
            config,
            scope,
            draft_id,
            expected_version,
            destination,
            project_revision,
          },
        });
        if (result.error) {
          return {
            error: {
              status: result.error.status as number,
              data: String(result.error.data),
            },
          };
        }
        return { data: result.data as SaveConfigResponse };
      },
    }),

    createConfig: builder.mutation<
      SaveConfigResponse,
      {
        kind: ConfigKind;
        id: string;
        config: Record<string, unknown>;
        scope?: "global" | "local";
        project_revision: string | null;
      }
    >({
      queryFn: async (
        { kind, id, config, scope, project_revision },
        api,
        _opts,
        baseQuery,
      ) => {
        const state = api.getState() as CustomizationApiState;
        if (!hasUsableEngineEndpoint(state.config)) {
          return {
            error: { status: 500, data: "Missing engine endpoint in config" },
          };
        }
        const result = await baseQuery({
          url: buildApiUrlFromState(state, `/v1/customization/${kind}`),
          method: "POST",
          body: { id, config, scope, project_revision },
        });
        if (result.error) {
          return {
            error: {
              status: result.error.status as number,
              data: String(result.error.data),
            },
          };
        }
        return { data: result.data as SaveConfigResponse };
      },
    }),

    deleteConfig: builder.mutation<
      DeleteConfigResponse,
      {
        kind: ConfigKind;
        id: string;
        scope: "global" | "local";
        revision: string;
        project_revision: string | null;
      }
    >({
      queryFn: async (
        { kind, id, scope, revision, project_revision },
        api,
        _opts,
        baseQuery,
      ) => {
        const state = api.getState() as CustomizationApiState;
        if (!hasUsableEngineEndpoint(state.config)) {
          return {
            error: { status: 500, data: "Missing engine endpoint in config" },
          };
        }
        const result = await baseQuery({
          url: buildApiUrlFromState(state, `/v1/customization/${kind}/${id}`, {
            scope,
            revision,
            project_revision,
          }),
          method: "DELETE",
        });
        if (result.error) {
          return {
            error: {
              status: result.error.status as number,
              data: String(result.error.data),
            },
          };
        }
        return { data: result.data as DeleteConfigResponse };
      },
    }),
  }),
});

export const {
  useGetConfigQuery,
  useSaveConfigMutation,
  useCreateConfigMutation,
  useDeleteConfigMutation,
} = customizationApi;
