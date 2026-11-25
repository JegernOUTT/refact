import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";
import { buildApiUrl, buildApiUrlFromState } from "./apiUrl";
import {
  normalizeConnection,
  type EngineApiConnection,
  type PortOrConnection,
} from "./chatCommands";
import type {
  BuddySnapshot,
  BuddySettings,
  BuddyConversationMeta,
  BuddyCareRequest,
  BuddyCareResponse,
  BuddyQuestAcceptResponse,
  BuddyPersonalityRerollResponse,
  BuddyDraft,
  BuddyOpportunityAcceptResponse,
  BuddyReceipt,
} from "../../features/Buddy/types";
import {
  beginBuddySettingsRequest,
  failBuddySettingsRequest,
  finishBuddySettingsRequest,
  selectBuddySettings,
  type BuddySettingsResponse,
  type BuddySettingsPatchKey,
  type BuddySliceState,
} from "../../features/Buddy/buddySlice";

type BuddyApiState = {
  config: EngineApiConnection & {
    apiKey: string | null;
    lspPort: number;
  };
};

type BuddySettingsUpdateRequest = Partial<BuddySettings> & {
  clear_personality_prompt?: boolean;
  palette_index?: number;
};

const BUDDY_SETTINGS_PATCH_KEYS = [
  "enabled",
  "auto_diagnostics",
  "auto_issue_creation",
  "personality_prompt",
  "autonomous_chats_enabled",
  "proactive_enabled",
  "message_observation_enabled",
  "chat_reactions_enabled",
  "housekeeping_enabled",
  "organization_enabled",
  "humor_enabled",
  "humor_level",
  "autonomy_level",
  "quiet_mode",
  "daily_digest_hour",
  "quiet_hours_mode",
  "quiet_hours_start",
  "quiet_hours_end",
  "muted_intents",
  "muted_chat_ids",
  "daily_llm_token_budget",
  "observers",
  "clear_personality_prompt",
  "palette_index",
] as const satisfies readonly (keyof BuddySettingsUpdateRequest)[];
let buddySettingsRequestSeq = 0;

function getBuddySettingsPatchKeys(
  settings: BuddySettingsUpdateRequest,
): BuddySettingsPatchKey[] {
  const keys: BuddySettingsPatchKey[] = [];
  for (const key of BUDDY_SETTINGS_PATCH_KEYS) {
    if (key === "clear_personality_prompt") continue;
    if (Object.prototype.hasOwnProperty.call(settings, key)) {
      keys.push(key);
    }
  }
  if (
    Object.prototype.hasOwnProperty.call(settings, "clear_personality_prompt")
  ) {
    keys.push("personality_prompt");
  }
  return keys;
}

function getBuddySettingsRollbackPatch(
  settings: BuddySettings,
  keys: BuddySettingsPatchKey[],
): BuddySettingsUpdateRequest {
  const patch: BuddySettingsUpdateRequest = {};
  if (keys.includes("enabled")) patch.enabled = settings.enabled;
  if (keys.includes("auto_diagnostics")) {
    patch.auto_diagnostics = settings.auto_diagnostics;
  }
  if (keys.includes("auto_issue_creation")) {
    patch.auto_issue_creation = settings.auto_issue_creation;
  }
  if (keys.includes("personality_prompt")) {
    patch.personality_prompt = settings.personality_prompt;
  }
  if (keys.includes("autonomous_chats_enabled")) {
    patch.autonomous_chats_enabled = settings.autonomous_chats_enabled;
  }
  if (keys.includes("proactive_enabled")) {
    patch.proactive_enabled = settings.proactive_enabled;
  }
  if (keys.includes("message_observation_enabled")) {
    patch.message_observation_enabled = settings.message_observation_enabled;
  }
  if (keys.includes("chat_reactions_enabled")) {
    patch.chat_reactions_enabled = settings.chat_reactions_enabled;
  }
  if (keys.includes("housekeeping_enabled")) {
    patch.housekeeping_enabled = settings.housekeeping_enabled;
  }
  if (keys.includes("organization_enabled")) {
    patch.organization_enabled = settings.organization_enabled ?? true;
  }
  if (keys.includes("humor_enabled"))
    patch.humor_enabled = settings.humor_enabled;
  if (keys.includes("humor_level")) patch.humor_level = settings.humor_level;
  if (keys.includes("autonomy_level")) {
    patch.autonomy_level = settings.autonomy_level;
  }
  if (keys.includes("quiet_mode")) patch.quiet_mode = settings.quiet_mode;
  if (keys.includes("daily_digest_hour")) {
    patch.daily_digest_hour = settings.daily_digest_hour;
  }
  if (keys.includes("quiet_hours_mode")) {
    patch.quiet_hours_mode = settings.quiet_hours_mode;
  }
  if (keys.includes("quiet_hours_start")) {
    patch.quiet_hours_start = settings.quiet_hours_start;
  }
  if (keys.includes("quiet_hours_end")) {
    patch.quiet_hours_end = settings.quiet_hours_end;
  }
  if (keys.includes("muted_intents")) {
    patch.muted_intents = settings.muted_intents
      ? [...settings.muted_intents]
      : undefined;
  }
  if (keys.includes("muted_chat_ids")) {
    patch.muted_chat_ids = settings.muted_chat_ids
      ? [...settings.muted_chat_ids]
      : undefined;
  }
  if (keys.includes("daily_llm_token_budget")) {
    patch.daily_llm_token_budget = settings.daily_llm_token_budget;
  }
  if (keys.includes("observers")) patch.observers = { ...settings.observers };
  return patch;
}

export type BuddyConversationCreateRequest = {
  title?: string;
};

export type BuddyErrorReport = {
  error: string;
  source_file?: string;
  tool_name?: string;
  chat_id?: string;
  diagnostic_id?: string;
  collected_at?: string;
};

export type BuddyInvestigationContextRequest = BuddyErrorReport;

export interface CreateDraftRequest {
  title: string;
  yaml_or_json: string;
  explanation: string;
}

export interface FrontendErrorReport {
  error: string;
  source_file?: string;
  tool_name?: string;
  chat_id?: string;
}

export type UserActionPayload =
  | { type: "file_opened"; path: string; ts: string }
  | {
      type: "snippet_selected";
      path: string;
      lines: [number, number];
      ts: string;
    }
  | { type: "tool_approved"; tool_name: string; chat_id: string; ts: string }
  | { type: "tool_rejected"; tool_name: string; chat_id: string; ts: string }
  | {
      type: "command_run";
      command_preview: string;
      chat_id: string;
      ts: string;
    }
  | {
      type: "workspace_changed";
      folders_added: string[];
      folders_removed: string[];
      ts: string;
    }
  | {
      type: "commit_made";
      sha: string;
      message_first_line: string;
      files: number;
      ts: string;
    }
  | { type: "task_failed"; task_id: string; reason_short: string; ts: string }
  | {
      type: "chat_started";
      chat_id: string;
      first_user_text_preview: string;
      ts: string;
    };

export interface BuddyOpportunityDismissResponse {
  snapshot: BuddySnapshot;
}

export interface BuddyInvestigationContextResponse {
  logs: string;
  internal_context: string;
  repo_owner: string;
  repo_name: string;
}

function makeHeaders(apiKey: string | undefined, includeJson = true): Headers {
  const headers = new Headers();
  if (includeJson) {
    headers.set("Content-Type", "application/json");
  }
  if (apiKey) {
    headers.set("Authorization", `Bearer ${apiKey}`);
  }
  return headers;
}

function buddyUrl(
  connection: PortOrConnection,
  path: string,
  query?: Record<string, string | number | boolean | null | undefined>,
): string {
  return buildApiUrl(normalizeConnection(connection), path, query);
}

function buddyUrlFromState(
  state: BuddyApiState,
  path: string,
  query?: Record<string, string | number | boolean | null | undefined>,
): string {
  return buildApiUrlFromState(state, path, query);
}

async function parseBuddyResponse<T>(response: Response): Promise<T> {
  if (!response.ok) {
    const text = await response.text();
    throw new Error(`${response.status} ${response.statusText}: ${text}`);
  }
  return (await response.json()) as T;
}

const FRONTEND_SOURCE_PATTERNS: [RegExp, string][] = [
  [/Bearer\s+[^\s"'`]+/gi, "Bearer [REDACTED]"],
  [/sk-[A-Za-z0-9]{20,}/g, "[REDACTED_SK_TOKEN]"],
  [/\bghp_[A-Za-z0-9]{10,}\b/g, "[REDACTED_GH_TOKEN]"],
  [/\bglpat-[A-Za-z0-9_-]{10,}\b/g, "[REDACTED_GL_TOKEN]"],
  [
    /\b(api[_-]?key|token|secret|password)\s*[:=]\s*[^\s,;]+/gi,
    "$1=[REDACTED]",
  ],
  [/(https?:\/\/[^\s?#]+)\?[^\s)\]]+/gi, "$1?[REDACTED]"],
  [/file:\/\/[^\s)\]]+/gi, "file://[REDACTED_PATH]"],
  [/[A-Za-z]:\\[^\s)\]]+/g, "[REDACTED_PATH]"],
  [/\/(?:Users|home)\/[^\s)]+/g, "[REDACTED_PATH]"],
];

function redactFrontendSource(value: string | undefined): string | undefined {
  if (!value) return undefined;
  const redacted = FRONTEND_SOURCE_PATTERNS.reduce(
    (current, [pattern, replacement]) => current.replace(pattern, replacement),
    value,
  ).trim();
  return redacted || undefined;
}

export async function createBuddyConversationRequest(
  connection: PortOrConnection,
  apiKey: string | undefined,
  body?: BuddyConversationCreateRequest,
): Promise<BuddyConversationMeta> {
  const response = await fetch(
    buddyUrl(connection, "/v1/buddy/conversations"),
    {
      method: "POST",
      headers: makeHeaders(apiKey, !!body),
      body: body ? JSON.stringify(body) : undefined,
    },
  );
  return parseBuddyResponse<BuddyConversationMeta>(response);
}

export async function postBuddyErrorRequest(
  connection: PortOrConnection,
  apiKey: string | undefined,
  body: BuddyErrorReport,
): Promise<void> {
  const response = await fetch(
    buddyUrl(connection, "/v1/buddy/diagnostics/collect"),
    {
      method: "POST",
      headers: makeHeaders(apiKey),
      body: JSON.stringify(body),
    },
  );
  await parseBuddyResponse(response);
}

export async function fetchBuddyInvestigationContextRequest(
  connection: PortOrConnection,
  apiKey: string | undefined,
  body: BuddyInvestigationContextRequest,
): Promise<BuddyInvestigationContextResponse> {
  const response = await fetch(
    buddyUrl(connection, "/v1/buddy/investigation-context"),
    {
      method: "POST",
      headers: makeHeaders(apiKey),
      body: JSON.stringify(body),
    },
  );
  return parseBuddyResponse<BuddyInvestigationContextResponse>(response);
}

export const buddyApi = createApi({
  reducerPath: "buddyApi",
  tagTypes: ["BuddyDrafts"],
  baseQuery: fetchBaseQuery({
    prepareHeaders: (headers, { getState }) => {
      const token = (getState() as BuddyApiState).config.apiKey;
      if (token) {
        headers.set("Authorization", `Bearer ${token}`);
      }
      return headers;
    },
  }),
  endpoints: (builder) => ({
    updateBuddySettings: builder.mutation<
      BuddySettingsResponse,
      BuddySettingsUpdateRequest
    >({
      queryFn: async (settings, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(state, "/v1/buddy/settings"),
          method: "POST",
          body: settings,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as BuddySettingsResponse };
      },
      async onQueryStarted(arg, { dispatch, getState, queryFulfilled }) {
        const previousSettings = selectBuddySettings(
          getState() as unknown as { buddy: BuddySliceState },
        );
        const patchKeys = getBuddySettingsPatchKeys(arg);
        const requestSeq = buddySettingsRequestSeq + 1;
        buddySettingsRequestSeq = requestSeq;
        dispatch(
          beginBuddySettingsRequest({
            requestSeq,
            keys: patchKeys,
            patch: arg,
          }),
        );
        try {
          const { data } = await queryFulfilled;
          dispatch(finishBuddySettingsRequest({ requestSeq, settings: data }));
        } catch {
          dispatch(
            failBuddySettingsRequest({
              requestSeq,
              rollbackPatch: previousSettings
                ? getBuddySettingsRollbackPatch(previousSettings, patchKeys)
                : null,
            }),
          );
        }
      },
    }),
    careBuddy: builder.mutation<BuddyCareResponse, BuddyCareRequest>({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(state, "/v1/buddy/care"),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as BuddyCareResponse };
      },
    }),
    acceptBuddyQuest: builder.mutation<BuddyQuestAcceptResponse, string>({
      queryFn: async (suggestionId, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(state, "/v1/buddy/quest/accept"),
          method: "POST",
          body: { suggestion_id: suggestionId },
        });
        if (result.error) return { error: result.error };
        return { data: result.data as BuddyQuestAcceptResponse };
      },
    }),
    rerollBuddyPersonality: builder.mutation<
      BuddyPersonalityRerollResponse,
      undefined
    >({
      queryFn: async (_body, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(state, "/v1/buddy/personality/reroll"),
          method: "POST",
        });
        if (result.error) return { error: result.error };
        return { data: result.data as BuddyPersonalityRerollResponse };
      },
    }),
    createBuddyConversation: builder.mutation<
      BuddyConversationMeta,
      BuddyConversationCreateRequest | undefined
    >({
      queryFn: async (args, api) => {
        const state = api.getState() as BuddyApiState;
        const apiKey: string | undefined = state.config.apiKey ?? undefined;
        try {
          return {
            data: await createBuddyConversationRequest(
              state.config,
              apiKey,
              args,
            ),
          };
        } catch (error) {
          return {
            error: {
              status: "FETCH_ERROR",
              error: error instanceof Error ? error.message : String(error),
            },
          };
        }
      },
    }),
    createSetupConversation: builder.mutation<
      {
        chat_id: string;
        title: string;
        kind: string;
        flow: string;
        badge: string;
        created_at: string;
      },
      { flow: string; title?: string }
    >({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(state, "/v1/buddy/conversations/setup"),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return {
          data: result.data as {
            chat_id: string;
            title: string;
            kind: string;
            flow: string;
            badge: string;
            created_at: string;
          },
        };
      },
    }),
    dismissBuddySuggestion: builder.mutation<{ dismissed: boolean }, string>({
      queryFn: async (id, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(
            state,
            `/v1/buddy/suggestions/${encodeURIComponent(id)}/dismiss`,
          ),
          method: "POST",
        });
        if (result.error) return { error: result.error };
        return { data: { dismissed: true } };
      },
    }),
    dismissBuddyRuntimeEvent: builder.mutation<{ dismissed: boolean }, string>({
      queryFn: async (id, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(
            state,
            `/v1/buddy/runtime/${encodeURIComponent(id)}/dismiss`,
          ),
          method: "POST",
        });
        if (result.error) return { error: result.error };
        const data = result.data as { dismissed?: boolean } | undefined;
        return { data: { dismissed: data?.dismissed ?? true } };
      },
    }),
    reportError: builder.mutation<null, BuddyErrorReport>({
      queryFn: async (body, api) => {
        const state = api.getState() as BuddyApiState;
        const apiKey: string | undefined = state.config.apiKey ?? undefined;
        try {
          await postBuddyErrorRequest(state.config, apiKey, body);
          return { data: null };
        } catch (error) {
          return {
            error: {
              status: "FETCH_ERROR",
              error: error instanceof Error ? error.message : String(error),
            },
          };
        }
      },
    }),
    acceptOpportunity: builder.mutation<
      BuddyOpportunityAcceptResponse,
      { id: string; action_index: number }
    >({
      queryFn: async ({ id, action_index }, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(
            state,
            `/v1/buddy/opportunities/${encodeURIComponent(id)}/accept`,
          ),
          method: "POST",
          body: { action_index },
        });
        if (result.error) return { error: result.error };
        return { data: result.data as BuddyOpportunityAcceptResponse };
      },
    }),
    dismissOpportunity: builder.mutation<
      BuddyOpportunityDismissResponse,
      string | { id: string; never?: boolean }
    >({
      queryFn: async (arg, api, _opts, baseQuery) => {
        const { id, never } =
          typeof arg === "string" ? { id: arg, never: false } : arg;
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(
            state,
            `/v1/buddy/opportunities/${encodeURIComponent(id)}/dismiss`,
          ),
          method: "POST",
          body: { never: never === true },
        });
        if (result.error) return { error: result.error };
        return { data: result.data as BuddyOpportunityDismissResponse };
      },
    }),
    createSkillDraft: builder.mutation<BuddyDraft, CreateDraftRequest>({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(state, "/v1/buddy/drafts/skill"),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as BuddyDraft };
      },
      invalidatesTags: ["BuddyDrafts"],
    }),
    createCommandDraft: builder.mutation<BuddyDraft, CreateDraftRequest>({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(state, "/v1/buddy/drafts/command"),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as BuddyDraft };
      },
      invalidatesTags: ["BuddyDrafts"],
    }),
    createSubagentDraft: builder.mutation<BuddyDraft, CreateDraftRequest>({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(state, "/v1/buddy/drafts/subagent"),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as BuddyDraft };
      },
      invalidatesTags: ["BuddyDrafts"],
    }),
    createModeDraft: builder.mutation<BuddyDraft, CreateDraftRequest>({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(state, "/v1/buddy/drafts/mode"),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as BuddyDraft };
      },
      invalidatesTags: ["BuddyDrafts"],
    }),
    createAgentsMdDraft: builder.mutation<BuddyDraft, CreateDraftRequest>({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(state, "/v1/buddy/drafts/agents_md"),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as BuddyDraft };
      },
      invalidatesTags: ["BuddyDrafts"],
    }),
    createDefaultsDraft: builder.mutation<BuddyDraft, CreateDraftRequest>({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(state, "/v1/buddy/drafts/defaults"),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as BuddyDraft };
      },
      invalidatesTags: ["BuddyDrafts"],
    }),
    createHookDraft: builder.mutation<BuddyDraft, CreateDraftRequest>({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(state, "/v1/buddy/drafts/hook"),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as BuddyDraft };
      },
      invalidatesTags: ["BuddyDrafts"],
    }),
    createPulseReportDraft: builder.mutation<BuddyDraft, CreateDraftRequest>({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(state, "/v1/buddy/drafts/pulse_report"),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as BuddyDraft };
      },
      invalidatesTags: ["BuddyDrafts"],
    }),
    getDraft: builder.query<BuddyDraft, string>({
      queryFn: async (id, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery(
          buddyUrlFromState(
            state,
            `/v1/buddy/drafts/${encodeURIComponent(id)}`,
          ),
        );
        if (result.error) return { error: result.error };
        return { data: result.data as BuddyDraft };
      },
      providesTags: ["BuddyDrafts"],
    }),
    deleteDraft: builder.mutation<undefined, string>({
      queryFn: async (id, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(
            state,
            `/v1/buddy/drafts/${encodeURIComponent(id)}`,
          ),
          method: "DELETE",
        });
        if (result.error) return { error: result.error };
        return { data: undefined };
      },
      invalidatesTags: ["BuddyDrafts"],
    }),
    postUserAction: builder.mutation<undefined, UserActionPayload>({
      queryFn: async (action, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(state, "/v1/buddy/user_action"),
          method: "POST",
          body: action,
        });
        if (result.error) return { error: result.error };
        return { data: undefined };
      },
    }),
    reportFrontendError: builder.mutation<null, FrontendErrorReport>({
      queryFn: async (body, api) => {
        const state = api.getState() as BuddyApiState;
        const apiKey: string | undefined = state.config.apiKey ?? undefined;
        try {
          const headers = new Headers({ "Content-Type": "application/json" });
          if (apiKey) headers.set("Authorization", `Bearer ${apiKey}`);
          const response = await fetch(
            buddyUrlFromState(state, "/v1/buddy/frontend-error"),
            {
              method: "POST",
              headers,
              body: JSON.stringify({
                message: body.error,
                stack: "",
                url:
                  redactFrontendSource(body.source_file) ??
                  "frontend/report_frontend_error",
                kind: redactFrontendSource(body.tool_name) ?? "frontend",
                chat_id: body.chat_id,
              }),
            },
          );
          await parseBuddyResponse<unknown>(response);
          return { data: null };
        } catch (error) {
          return {
            error: {
              status: "FETCH_ERROR",
              error: error instanceof Error ? error.message : String(error),
            },
          };
        }
      },
    }),
    undoBuddyAction: builder.mutation<
      { receipt: BuddyReceipt },
      { receipt_id: string }
    >({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(state, "/v1/buddy/actions/undo"),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as { receipt: BuddyReceipt } };
      },
    }),
    unmuteBuddyRule: builder.mutation<
      { changed: boolean; snapshot: BuddySnapshot },
      { rule_key: string }
    >({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as BuddyApiState;
        const result = await baseQuery({
          url: buddyUrlFromState(state, "/v1/buddy/rules/unmute"),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return {
          data: result.data as { changed: boolean; snapshot: BuddySnapshot },
        };
      },
    }),
  }),
});

export const {
  useUpdateBuddySettingsMutation,
  useCareBuddyMutation,
  useAcceptBuddyQuestMutation,
  useRerollBuddyPersonalityMutation,
  useCreateBuddyConversationMutation,
  useCreateSetupConversationMutation,
  useDismissBuddySuggestionMutation,
  useDismissBuddyRuntimeEventMutation,
  useReportErrorMutation,
  useAcceptOpportunityMutation,
  useDismissOpportunityMutation,
  useCreateSkillDraftMutation,
  useCreateCommandDraftMutation,
  useCreateSubagentDraftMutation,
  useCreateModeDraftMutation,
  useCreateAgentsMdDraftMutation,
  useCreateDefaultsDraftMutation,
  useCreateHookDraftMutation,
  useCreatePulseReportDraftMutation,
  useGetDraftQuery,
  useDeleteDraftMutation,
  usePostUserActionMutation,
  useReportFrontendErrorMutation,
  useUndoBuddyActionMutation,
  useUnmuteBuddyRuleMutation,
} = buddyApi;
