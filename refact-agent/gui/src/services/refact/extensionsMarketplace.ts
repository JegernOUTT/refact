import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";
import type { RootState } from "../../app/store";
import { extensionsApi } from "./extensions";
import { buildApiUrlFromState, type QueryParams } from "./apiUrl";

export type SkillCatalogHit = {
  source_id: string;
  external_id: string;
  name: string;
  description: string | null;
  version: string | null;
  resolution: unknown;
  catalog_id?: string;
};

export type SkillCatalogResults = {
  providers: {
    id: string;
    label: string;
    state: "enabled" | "disabled" | "setup-required" | "unsupported";
    reason: string | null;
    diagnostics: { code: string; retry_after_seconds?: number }[];
  }[];
  groups: { primary: SkillCatalogHit; alternatives: SkillCatalogHit[] }[];
};

export type StageMarketplaceSkillRequest = {
  source_id: string;
  item_id: string;
  scope: "local" | "global";
  overwrite: boolean;
  params: Record<string, string>;
};

export type SkillUpdateRequest = {
  skill_id: string;
  scope: "local" | "global";
};
export type SkillUpdateResult =
  | {
      status:
        | "no_tracked_source"
        | "current"
        | "pinned"
        | "cancelled"
        | "updated";
    }
  | { status: "upstream_unavailable"; message: string }
  | ({ status: "update_available" } & StageMarketplaceSkillResponse);

export type SkillReviewApproval = { stage_id: string; digest: string };

export type TemporarySkill = {
  snapshot_id: string;
  name: string;
  revision: string;
  digest: string;
  source?: string;
  saved: boolean;
  has_tools: boolean;
  tools_authorized: boolean;
};

export type TemporaryStageRequest = {
  source: string;
  allow_network?: boolean;
  git_ref?: string;
  path?: string;
  candidate_id?: string;
};

type SkillInspection = {
  source_label?: string;
  version?: string | null;
  next_offset?: number | null;
  results: {
    candidate_id: string;
    name: string;
    description: string;
    revision: string;
    path: string;
    installed: boolean;
    installed_scopes: string[];
  }[];
};

function temporaryPath(chatId: string, action?: string) {
  return `/v1/skills/temporary/${encodeURIComponent(chatId)}${
    action ? `/${action}` : ""
  }`;
}

type PrerequisiteCheck = {
  kind:
    | "platform_any_of"
    | "binary"
    | "binary_any_of"
    | "runtime"
    | "environment";
  status: "met" | "missing" | "unknown";
  names: { name: string; observation: "present" | "absent" | "unknown" }[];
};

type SkillReviewFile = {
  path: string;
  executable: boolean;
  preview?: { text: string; truncated: boolean };
};

export type StageMarketplaceSkillResponse = {
  stage_id: string;
  review: {
    name: string;
    origin: string;
    installed_revision?: {
      commit?: string;
      version?: string;
      source_digest?: string;
      bundle_digest?: string;
    };
    destination?: { scope: "local" | "global"; path: string };
    inline_hooks: string[];
    invocation?: {
      route: "inline" | "fork";
      agent: string | null;
      background: boolean;
      model: string | null;
      effort: string | null;
      allowed_tools: string[];
      denied_tools: string[];
    };
    compatibility_declared: boolean;
    provenance: { source: string; revision?: string };
    digest: string;
    prerequisites: { checks: PrerequisiteCheck[] };
    inventory: {
      scripts: SkillReviewFile[];
      hooks: SkillReviewFile[];
      manifests: SkillReviewFile[];
      tools: { id: string; entrypoint: string; entrypoint_present: boolean }[];
    };
    change:
      | { kind: "install" }
      | {
          kind: "update";
          destructive: boolean;
          addedFiles: string[];
          changedFiles: string[];
          removedFiles: string[];
        };
    audit?: { label: string; issuer: string };
  };
};

export type MarketplaceKind = "skill" | "command" | "subagent";

export type MarketplaceItemParam = {
  name: string;
  label: string;
  default?: string;
  required: boolean;
};

export type MarketplaceSourceKind =
  | "builtin_embedded"
  | "builtin_github"
  | "user_github";

export type MarketplaceParserMode = "manifest" | "scan" | "overlay";

export type ExtensionMarketplaceSource = {
  id: string;
  label: string;
  description: string;
  enabled: boolean;
  builtin: boolean;
  removable: boolean;
  source_kind: MarketplaceSourceKind;
  repo_url?: string;
  supported_kinds: MarketplaceKind[];
  parser_mode: MarketplaceParserMode;
  last_sync_at?: string;
  error?: string;
  item_count?: number;
};

export type ExtensionMarketplaceItem = {
  id: string;
  name: string;
  description: string;
  tags: string[];
  publisher: string;
  homepage?: string;
  kind: MarketplaceKind;
  source_id: string;
  source_label: string;
  path: string;
  installed_scopes: string[];
  body_preview?: string;
  params?: MarketplaceItemParam[];
};

export type ExtensionMarketplaceResponse = {
  items: ExtensionMarketplaceItem[];
  sources: ExtensionMarketplaceSource[];
};

export type ExtensionMarketplaceInstallResponse = {
  installed: boolean;
  scope: "local" | "global";
  file_path: string;
  item_id: string;
  name: string;
};

function extensionsMarketplaceUrl(
  state: RootState,
  path: string,
  query?: QueryParams,
): string {
  return buildApiUrlFromState(state, path, query);
}

export const extensionsMarketplaceApi = createApi({
  reducerPath: "extensionsMarketplaceApi",
  tagTypes: [
    "ExtensionMarketplaceSources",
    "SkillsMarketplace",
    "TemporarySkills",
    "CommandsMarketplace",
    "SubagentsMarketplace",
  ],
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
    getTemporarySkills: builder.query<TemporarySkill[], string>({
      queryFn: async (chatId, api, _opts, baseQuery) => {
        const result = await baseQuery(
          extensionsMarketplaceUrl(
            api.getState() as RootState,
            temporaryPath(chatId),
          ),
        );
        if (result.error) return { error: result.error };
        return { data: result.data as TemporarySkill[] };
      },
      providesTags: (_result, _error, id) => [{ type: "TemporarySkills", id }],
    }),
    inspectSkillSource: builder.mutation<
      SkillInspection,
      TemporaryStageRequest & { chat_id: string; offset?: number }
    >({
      queryFn: async (body, api, _opts, baseQuery) => {
        const result = await baseQuery({
          url: extensionsMarketplaceUrl(
            api.getState() as RootState,
            "/v1/skills/marketplace/inspect",
          ),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as SkillInspection };
      },
    }),
    reviewTemporarySkill: builder.mutation<
      StageMarketplaceSkillResponse,
      {
        chatId: string;
        request: TemporaryStageRequest | SkillReviewApproval;
      }
    >({
      queryFn: async ({ chatId, request }, api, _opts, baseQuery) => {
        const path = temporaryPath(
          chatId,
          "source" in request ? "stage" : "stage-save",
        );
        const result = await baseQuery({
          url: extensionsMarketplaceUrl(api.getState() as RootState, path),
          method: "POST",
          body: request,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as StageMarketplaceSkillResponse };
      },
    }),
    approveTemporarySkill: builder.mutation<
      TemporarySkill,
      {
        chatId: string;
        action: "enable" | "save" | "tools";
        request: SkillReviewApproval;
      }
    >({
      queryFn: async ({ chatId, action, request }, api, _opts, baseQuery) => {
        const result = await baseQuery({
          url: extensionsMarketplaceUrl(
            api.getState() as RootState,
            temporaryPath(chatId, action),
          ),
          method: "POST",
          body: request,
        });
        if (result.error) return { error: result.error };
        if (action === "save")
          api.dispatch(extensionsApi.util.invalidateTags(["ExtRegistry"]));
        return { data: result.data as TemporarySkill };
      },
      invalidatesTags: (_result, _error, { chatId, action }) => [
        { type: "TemporarySkills", id: chatId },
        ...(action === "save" ? ["SkillsMarketplace" as const] : []),
      ],
    }),
    getExtensionMarketplaceSources: builder.query<
      { sources: ExtensionMarketplaceSource[] },
      undefined
    >({
      queryFn: async (_arg, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: extensionsMarketplaceUrl(state, "/v1/ext/marketplace/sources"),
        });
        if (result.error) return { error: result.error };
        return {
          data: result.data as { sources: ExtensionMarketplaceSource[] },
        };
      },
      providesTags: ["ExtensionMarketplaceSources"],
    }),

    saveExtensionMarketplaceSource: builder.mutation<
      { ok: boolean; source: ExtensionMarketplaceSource },
      { url: string; enabled: boolean }
    >({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: extensionsMarketplaceUrl(state, "/v1/ext/marketplace/sources"),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return {
          data: result.data as {
            ok: boolean;
            source: ExtensionMarketplaceSource;
          },
        };
      },
      invalidatesTags: [
        "ExtensionMarketplaceSources",
        "SkillsMarketplace",
        "CommandsMarketplace",
        "SubagentsMarketplace",
      ],
    }),

    deleteExtensionMarketplaceSource: builder.mutation<
      { ok: boolean },
      { id: string }
    >({
      queryFn: async ({ id }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: extensionsMarketplaceUrl(
            state,
            `/v1/ext/marketplace/sources/${encodeURIComponent(id)}`,
          ),
          method: "DELETE",
        });
        if (result.error) return { error: result.error };
        return { data: result.data as { ok: boolean } };
      },
      invalidatesTags: [
        "ExtensionMarketplaceSources",
        "SkillsMarketplace",
        "CommandsMarketplace",
        "SubagentsMarketplace",
      ],
    }),

    configureExtensionMarketplaceSource: builder.mutation<
      { ok: boolean },
      { id: string; enabled?: boolean }
    >({
      queryFn: async ({ id, ...body }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: extensionsMarketplaceUrl(
            state,
            `/v1/ext/marketplace/sources/${encodeURIComponent(id)}/configure`,
          ),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as { ok: boolean } };
      },
      invalidatesTags: [
        "ExtensionMarketplaceSources",
        "SkillsMarketplace",
        "CommandsMarketplace",
        "SubagentsMarketplace",
      ],
    }),

    getSubagentsMarketplace: builder.query<
      ExtensionMarketplaceResponse,
      { source?: string; q?: string } | undefined
    >({
      queryFn: async (params, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: extensionsMarketplaceUrl(state, "/v1/subagents/marketplace", {
            source: params?.source,
            q: params?.q,
          }),
        });
        if (result.error) return { error: result.error };
        return { data: result.data as ExtensionMarketplaceResponse };
      },
      providesTags: ["SubagentsMarketplace"],
    }),

    getSkillCatalogs: builder.query<SkillCatalogResults, { q?: string }>({
      keepUnusedDataFor: 0,
      queryFn: async (params, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: extensionsMarketplaceUrl(
            state,
            "/v1/skills/marketplace/catalogs",
            {
              q: params.q,
            },
          ),
        });
        if (result.error) return { error: result.error };
        return { data: result.data as SkillCatalogResults };
      },
    }),

    getSkillsMarketplace: builder.query<
      ExtensionMarketplaceResponse,
      { source?: string; q?: string } | undefined
    >({
      queryFn: async (params, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: extensionsMarketplaceUrl(state, "/v1/skills/marketplace", {
            source: params?.source,
            q: params?.q,
          }),
        });
        if (result.error) return { error: result.error };
        return { data: result.data as ExtensionMarketplaceResponse };
      },
      providesTags: ["SkillsMarketplace"],
    }),

    getCommandsMarketplace: builder.query<
      ExtensionMarketplaceResponse,
      { source?: string; q?: string } | undefined
    >({
      queryFn: async (params, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: extensionsMarketplaceUrl(state, "/v1/commands/marketplace", {
            source: params?.source,
            q: params?.q,
          }),
        });
        if (result.error) return { error: result.error };
        return { data: result.data as ExtensionMarketplaceResponse };
      },
      providesTags: ["CommandsMarketplace"],
    }),

    refreshExtensionMarketplaceSource: builder.mutation<
      { ok: boolean },
      { id: string }
    >({
      queryFn: async ({ id }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: extensionsMarketplaceUrl(
            state,
            `/v1/ext/marketplace/sources/${encodeURIComponent(id)}/refresh`,
          ),
          method: "POST",
          body: {},
        });
        if (result.error) return { error: result.error };
        return { data: result.data as { ok: boolean } };
      },
      invalidatesTags: [
        "ExtensionMarketplaceSources",
        "SkillsMarketplace",
        "CommandsMarketplace",
        "SubagentsMarketplace",
      ],
    }),

    stageSkillUpdate: builder.mutation<SkillUpdateResult, SkillUpdateRequest>({
      queryFn: async (body, api, _opts, baseQuery) => {
        const result = await baseQuery({
          url: extensionsMarketplaceUrl(
            api.getState() as RootState,
            "/v1/skills/update/stage",
          ),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as SkillUpdateResult };
      },
    }),

    decideSkillUpdate: builder.mutation<
      SkillUpdateResult,
      SkillReviewApproval & { confirmed: boolean }
    >({
      queryFn: async (body, api, _opts, baseQuery) => {
        const result = await baseQuery({
          url: extensionsMarketplaceUrl(
            api.getState() as RootState,
            "/v1/skills/update/decide",
          ),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        const data = result.data as SkillUpdateResult;
        if (data.status === "updated")
          api.dispatch(extensionsApi.util.invalidateTags(["ExtRegistry"]));
        return { data };
      },
      invalidatesTags: (result) =>
        result?.status === "updated" ? ["SkillsMarketplace"] : [],
    }),

    stageMarketplaceSkill: builder.mutation<
      StageMarketplaceSkillResponse,
      StageMarketplaceSkillRequest
    >({
      queryFn: async (body, api, _opts, baseQuery) => {
        const result = await baseQuery({
          url: extensionsMarketplaceUrl(
            api.getState() as RootState,
            "/v1/skills/marketplace/stage",
          ),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as StageMarketplaceSkillResponse };
      },
    }),

    installMarketplaceSkill: builder.mutation<
      ExtensionMarketplaceInstallResponse,
      SkillReviewApproval
    >({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: extensionsMarketplaceUrl(
            state,
            "/v1/skills/marketplace/install",
          ),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as ExtensionMarketplaceInstallResponse };
      },
      invalidatesTags: ["SkillsMarketplace"],
      async onQueryStarted(_arg, { dispatch, queryFulfilled }) {
        await queryFulfilled;
        dispatch(extensionsApi.util.invalidateTags(["ExtRegistry"]));
      },
    }),

    installMarketplaceCommand: builder.mutation<
      ExtensionMarketplaceInstallResponse,
      {
        source_id: string;
        item_id: string;
        scope: "local" | "global";
        overwrite?: boolean;
        params?: Record<string, string>;
      }
    >({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: extensionsMarketplaceUrl(
            state,
            "/v1/commands/marketplace/install",
          ),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as ExtensionMarketplaceInstallResponse };
      },
      invalidatesTags: ["CommandsMarketplace"],
      async onQueryStarted(_arg, { dispatch, queryFulfilled }) {
        await queryFulfilled;
        dispatch(extensionsApi.util.invalidateTags(["ExtRegistry"]));
      },
    }),

    installMarketplaceSubagent: builder.mutation<
      ExtensionMarketplaceInstallResponse,
      {
        source_id: string;
        item_id: string;
        scope: "local" | "global";
        overwrite?: boolean;
        params?: Record<string, string>;
      }
    >({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: extensionsMarketplaceUrl(
            state,
            "/v1/subagents/marketplace/install",
          ),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as ExtensionMarketplaceInstallResponse };
      },
      invalidatesTags: ["SubagentsMarketplace", "ExtensionMarketplaceSources"],
    }),
  }),
});

export const {
  useGetExtensionMarketplaceSourcesQuery,
  useSaveExtensionMarketplaceSourceMutation,
  useDeleteExtensionMarketplaceSourceMutation,
  useConfigureExtensionMarketplaceSourceMutation,
  useRefreshExtensionMarketplaceSourceMutation,
  useLazyGetSkillCatalogsQuery,
  useGetSkillsMarketplaceQuery,
  useGetTemporarySkillsQuery,
  useInspectSkillSourceMutation,
  useReviewTemporarySkillMutation,
  useApproveTemporarySkillMutation,
  useGetCommandsMarketplaceQuery,
  useGetSubagentsMarketplaceQuery,
  useStageMarketplaceSkillMutation,
  useStageSkillUpdateMutation,
  useDecideSkillUpdateMutation,
  useInstallMarketplaceSkillMutation,
  useInstallMarketplaceCommandMutation,
  useInstallMarketplaceSubagentMutation,
} = extensionsMarketplaceApi;
