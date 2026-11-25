import { useBusProjection } from "./eventBus/store";
import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";

import type { RootState } from "../../app/store";
import { buildApiUrlFromState } from "./apiUrl";

export type SkillsAutoTrigger = "index_only" | "inject_full" | "off";

export interface SkillsSettingsResponse {
  auto_trigger: SkillsAutoTrigger;
}

export const skillsSettingsApi = createApi({
  reducerPath: "skillsSettingsApi",
  baseQuery: fetchBaseQuery({
    prepareHeaders: (headers, { getState }) => {
      const token = (getState() as RootState).config.apiKey;
      if (token) headers.set("Authorization", `Bearer ${token}`);
      return headers;
    },
  }),
  endpoints: (builder) => ({
    saveSkillsSettings: builder.mutation<
      SkillsSettingsResponse,
      SkillsSettingsResponse
    >({
      queryFn: async (settings, api, _options, baseQuery) => {
        const state = api.getState() as RootState;
        const result = await baseQuery({
          url: buildApiUrlFromState(state, "/v1/skills/settings"),
          method: "POST",
          body: settings,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as SkillsSettingsResponse };
      },
    }),
  }),
});

export const { useSaveSkillsSettingsMutation } = skillsSettingsApi;

export function useGetSkillsSettingsQuery(
  _arg?: undefined,
  options?: { skip?: boolean },
) {
  return useBusProjection<SkillsSettingsResponse>(
    options?.skip ? undefined : { topic: "settings.skills" },
  );
}
