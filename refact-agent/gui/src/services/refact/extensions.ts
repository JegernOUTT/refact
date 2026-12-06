import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";
import type { RootState } from "../../app/store";
import type {
  SkillAuthorComparisonInput,
  SkillAuthorFixtureReport,
} from "../../features/Extensions/components/skillAuthorFixtureTypes";
import { lspQueryFn } from "./queryHelpers";
import type { SkillLoadDiagnostic } from "../../features/Extensions/components/SkillLoadDiagnosticsPanel";

type SkillLoadDiagnosticQuery = { chatId: string; name: string };
type SkillLoadDiagnosticReport = {
  diagnostics: readonly SkillLoadDiagnostic[];
  truncated: boolean;
};

export interface SkillRegistryItem {
  name: string;
  description: string;
  source: string;
  source_label: string;
  scope: "global" | "local" | "plugin" | "builtin";
  kind?: "capability" | "workflow" | "installed" | "compatibility";
  user_invocable?: boolean;
  model_invocable?: boolean;
  read_only: boolean;
  file_path: string;
}

export interface CommandRegistryItem {
  name: string;
  description: string;
  source: string;
  source_label: string;
  scope: "global" | "local" | "plugin";
  read_only: boolean;
  file_path: string;
}

export interface HookRegistryItem {
  event: string;
  command: string;
  source: string;
  source_label: string;
  scope: "global" | "local" | "plugin";
  read_only: boolean;
}

export interface ExtRegistryResponse {
  skills: SkillRegistryItem[];
  slash_commands: CommandRegistryItem[];
  hooks: HookRegistryItem[];
  has_project_root: boolean;
}

export type InstalledSkillReceipt = {
  requested: {
    kind: string;
    repository?: string;
    url?: string;
    owner?: string;
    repo?: string;
    source_id?: string;
    item_id?: string;
    canonical_reference?: string;
    path?: string;
    slug?: string;
  };
  resolved: {
    commit?: string;
    version?: string;
    source_digest?: string;
    bundle_digest?: string;
  };
  tree_digest: string;
  installed_at_ms: number;
  updated_at_ms: number;
};

export interface SkillDetail {
  name: string;
  description: string;
  user_invocable: boolean;
  allowed_tools: string[];
  model: string | null;
  context: string | null;
  agent: string | null;
  argument_hint: string;
  body: string;
  raw_content: string;
  source: string;
  file_path: string;
  read_only?: boolean;
  source_label?: string;
  scope?: "local" | "global" | "plugin" | "builtin";
  installation?: InstalledSkillReceipt | null;
}

export interface CommandDetail {
  name: string;
  description: string;
  argument_hint: string;
  allowed_tools: string[];
  model: string | null;
  body: string;
  raw_content: string;
  source: string;
  file_path: string;
}

export interface HooksDetail {
  hooks: HookEntry[];
  raw_yaml: string;
  file_path: string;
}

export interface HookEntry {
  event: string;
  command: string;
  matcher?: string;
  timeout?: number;
}

export type SkillAuthorDraft =
  | { kind: "raw"; content: string }
  | { kind: "form"; base_content: string; fields: Record<string, unknown> }
  | { kind: "shipped" };

export type SkillAuthorRunRequest = SkillAuthorComparisonInput & {
  draft: SkillAuthorDraft;
  draft_id?: string;
  live?: { model: string; max_output_tokens: number };
};

type SkillAuthorRunResponse =
  | { report: SkillAuthorFixtureReport }
  | { detail: string };

export const extensionsApi = createApi({
  reducerPath: "extensionsApi",
  tagTypes: ["ExtRegistry", "Skill", "Command", "Hooks"],
  baseQuery: fetchBaseQuery({
    baseUrl: "/",
    prepareHeaders: (headers, { getState }) => {
      const state = getState() as RootState;
      const token = state.config.apiKey;
      if (token) {
        headers.set("Authorization", `Bearer ${token}`);
      }
      return headers;
    },
  }),
  endpoints: (builder) => ({
    getExtRegistry: builder.query<ExtRegistryResponse, undefined>({
      queryFn: lspQueryFn<undefined, ExtRegistryResponse>(
        () => "/v1/ext/registry",
      ),
      providesTags: ["ExtRegistry"],
    }),

    getSkillLoadDiagnostics: builder.query<
      SkillLoadDiagnosticReport,
      SkillLoadDiagnosticQuery
    >({
      queryFn: lspQueryFn<SkillLoadDiagnosticQuery, SkillLoadDiagnosticReport>(
        ({ chatId, name }) =>
          `/v1/chats/${encodeURIComponent(
            chatId,
          )}/skill-diagnostics?${new URLSearchParams({ name }).toString()}`,
      ),
    }),

    getSkill: builder.query<SkillDetail, { name: string; scope?: string }>({
      queryFn: lspQueryFn<{ name: string; scope?: string }, SkillDetail>(
        ({ name, scope }) =>
          `/v1/ext/skills/${name}${scope ? `?scope=${scope}` : ""}`,
      ),
      providesTags: (_result, _error, { name }) => [
        { type: "Skill", id: name },
      ],
    }),

    evaluateSkill: builder.mutation<
      SkillAuthorRunResponse,
      { name: string; body: SkillAuthorRunRequest }
    >({
      queryFn: lspQueryFn<
        { name: string; body: SkillAuthorRunRequest },
        SkillAuthorRunResponse
      >(({ name, body }) => ({
        url: `/v1/ext/skills/${encodeURIComponent(name)}/evaluate`,
        method: "POST",
        body,
        responseHandler: async (response) => {
          if (
            !response.headers.get("content-type")?.includes("application/json")
          ) {
            return response.text();
          }
          const payload = (await response.json()) as SkillAuthorRunResponse;
          return !response.ok && "detail" in payload ? payload.detail : payload;
        },
      })),
    }),

    validateSkill: builder.mutation<
      { warnings: string[] },
      { name: string; body: Record<string, unknown> }
    >({
      queryFn: lspQueryFn<
        { name: string; body: Record<string, unknown> },
        { warnings: string[] }
      >(({ name, body }) => ({
        url: `/v1/ext/skills/${encodeURIComponent(name)}`,
        method: "PUT",
        body: { ...body, validate_only: true },
      })),
    }),

    saveSkill: builder.mutation<
      undefined,
      { name: string; scope?: string; body: Record<string, unknown> }
    >({
      queryFn: lspQueryFn<
        { name: string; scope?: string; body: Record<string, unknown> },
        undefined
      >(({ name, scope, body }) => ({
        url: `/v1/ext/skills/${name}${scope ? `?scope=${scope}` : ""}`,
        method: "PUT",
        body,
      })),
      invalidatesTags: (_result, _error, { name }) => [
        "ExtRegistry",
        { type: "Skill" as const, id: name },
      ],
    }),

    createSkill: builder.mutation<
      undefined,
      { name: string; scope: string; description: string; body: string }
    >({
      queryFn: lspQueryFn<
        { name: string; scope: string; description: string; body: string },
        undefined
      >((body) => ({ url: "/v1/ext/skills", method: "POST", body }), {
        preserveError: true,
      }),
      invalidatesTags: ["ExtRegistry"],
    }),

    deleteSkill: builder.mutation<undefined, { name: string; scope?: string }>({
      queryFn: lspQueryFn<{ name: string; scope?: string }, undefined>(
        ({ name, scope }) => ({
          url: `/v1/ext/skills/${name}${scope ? `?scope=${scope}` : ""}`,
          method: "DELETE",
        }),
      ),
      invalidatesTags: ["ExtRegistry"],
    }),

    getCommand: builder.query<CommandDetail, { name: string; scope?: string }>({
      queryFn: lspQueryFn<{ name: string; scope?: string }, CommandDetail>(
        ({ name, scope }) =>
          `/v1/ext/commands/${name}${scope ? `?scope=${scope}` : ""}`,
      ),
      providesTags: (_result, _error, { name }) => [
        { type: "Command", id: name },
      ],
    }),

    saveCommand: builder.mutation<
      undefined,
      { name: string; scope?: string; body: Record<string, unknown> }
    >({
      queryFn: lspQueryFn<
        { name: string; scope?: string; body: Record<string, unknown> },
        undefined
      >(({ name, scope, body }) => ({
        url: `/v1/ext/commands/${name}${scope ? `?scope=${scope}` : ""}`,
        method: "PUT",
        body,
      })),
      invalidatesTags: (_result, _error, { name }) => [
        "ExtRegistry",
        { type: "Command" as const, id: name },
      ],
    }),

    createCommand: builder.mutation<undefined, Record<string, unknown>>({
      queryFn: lspQueryFn<Record<string, unknown>, undefined>(
        (body) => ({ url: "/v1/ext/commands", method: "POST", body }),
        { preserveError: true },
      ),
      invalidatesTags: ["ExtRegistry"],
    }),

    deleteCommand: builder.mutation<
      undefined,
      { name: string; scope?: string }
    >({
      queryFn: lspQueryFn<{ name: string; scope?: string }, undefined>(
        ({ name, scope }) => ({
          url: `/v1/ext/commands/${name}${scope ? `?scope=${scope}` : ""}`,
          method: "DELETE",
        }),
      ),
      invalidatesTags: ["ExtRegistry"],
    }),

    getHooks: builder.query<HooksDetail, { scope?: string }>({
      queryFn: lspQueryFn<{ scope?: string }, HooksDetail>(
        ({ scope }) => `/v1/ext/hooks${scope ? `?scope=${scope}` : ""}`,
      ),
      providesTags: ["Hooks"],
    }),

    saveHooks: builder.mutation<
      undefined,
      { scope?: string; body: Record<string, unknown> }
    >({
      queryFn: lspQueryFn<
        { scope?: string; body: Record<string, unknown> },
        undefined
      >(({ scope, body }) => ({
        url: `/v1/ext/hooks${scope ? `?scope=${scope}` : ""}`,
        method: "PUT",
        body,
      })),
      invalidatesTags: ["Hooks", "ExtRegistry"],
    }),
  }),
});

export const {
  useGetExtRegistryQuery,
  useGetSkillQuery,
  useEvaluateSkillMutation,
  useGetSkillLoadDiagnosticsQuery,
  useSaveSkillMutation,
  useValidateSkillMutation,
  useCreateSkillMutation,
  useDeleteSkillMutation,
  useGetCommandQuery,
  useSaveCommandMutation,
  useCreateCommandMutation,
  useDeleteCommandMutation,
  useGetHooksQuery,
  useSaveHooksMutation,
} = extensionsApi;
