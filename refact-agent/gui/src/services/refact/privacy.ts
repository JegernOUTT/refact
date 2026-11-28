import { useBusProjection } from "./eventBus/store";
import type { Dispatch } from "@reduxjs/toolkit";
import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";
import { RootState } from "../../app/store";
import { buildApiUrlFromState } from "./apiUrl";

export type PrivacyZone = {
  name: string;
  patterns: string[];
  send_to: string[];
};

export type ResolvedPrivacyZone = Omit<PrivacyZone, "patterns">;

export type PrivacyProviderToolAccess = {
  mcp: string[];
};

export type PrivacyToolAccess = {
  providers: Record<string, PrivacyProviderToolAccess | undefined>;
};

export type PrivacyMatchCounts = Record<string, number | undefined>;

export type PrivacyPolicy = {
  enabled?: boolean;
  blocked: string[];
  zones: PrivacyZone[];
  tool_access: PrivacyToolAccess;
};

export type PrivacyDestinationKind = "provider" | "mcp" | "subagent_model";

export type PrivacyDestination = {
  id: string;
  kind: PrivacyDestinationKind;
  display_name: string;
};

export type PrivacyPolicyResponse = {
  policy: PrivacyPolicy;
  filename_filter_enabled?: boolean;
  effective_filename_filter_enabled?: boolean;
  destinations: PrivacyDestination[];
  match_counts: PrivacyMatchCounts;
  discovery_deferred?: boolean;
  error: string | null;
  source_paths: string[];
  has_project_overrides: boolean;
};

export function filenameFilterEnabled(response: PrivacyPolicyResponse) {
  const { policy } = response;
  const explicit = response.filename_filter_enabled ?? policy.enabled;
  if (explicit !== undefined) return explicit;

  const hasPattern = (pattern: string) => pattern.trim().length > 0;
  return (
    policy.blocked.some(hasPattern) ||
    policy.zones.some((zone) =>
      zone.name === "normal"
        ? !zone.send_to.includes("*") ||
          zone.patterns.some(
            (pattern) =>
              hasPattern(pattern) && pattern !== "*" && pattern !== "**",
          )
        : zone.patterns.some(hasPattern),
    )
  );
}

export const privacyApi = createApi({
  reducerPath: "privacyApi",
  tagTypes: ["PRIVACY_POLICY"],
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
    updatePrivacyPolicy: builder.mutation<PrivacyPolicyResponse, PrivacyPolicy>(
      {
        invalidatesTags: ["PRIVACY_POLICY"],
        async queryFn(policy, api, extraOptions, baseQuery) {
          const state = api.getState() as RootState;
          const url = buildApiUrlFromState(state, "/v1/privacy/policy");
          const response = await baseQuery({
            url,
            method: "POST",
            body: policy,
            ...extraOptions,
          });
          if (response.error) return { error: response.error };
          return { data: response.data as PrivacyPolicyResponse };
        },
      },
    ),
  }),
});

export async function invalidatePrivacyPolicyAfter(
  queryFulfilled: Promise<unknown>,
  dispatch: Dispatch,
): Promise<void> {
  try {
    await queryFulfilled;
  } catch {
    return;
  }
  dispatch(privacyApi.util.invalidateTags(["PRIVACY_POLICY"]));
}

export const { useUpdatePrivacyPolicyMutation } = privacyApi;

export function useGetPrivacyPolicyQuery(
  _arg?: undefined,
  options?: { skip?: boolean },
) {
  return useBusProjection<PrivacyPolicyResponse>(
    options?.skip ? undefined : { topic: "settings.privacy-policy" },
  );
}
