import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";

import type { RootState } from "../../app/store";
import { buildApiUrlFromState } from "./apiUrl";
import { useBusProjection } from "./eventBus/store";
import { encodeVariant } from "./eventBus/variant";
import type {
  BlastReport,
  CodeIntelCommunity,
  CodeIntelDeadCodeReport,
  CodeIntelDuplication,
  CodeIntelGitRisk,
  CodeIntelGraph,
  CodeIntelHealth,
  CodeIntelOverview,
  CodeIntelResponse,
  SecurityFinding,
} from "./types";

export type CodeIntelGraphQuery = { limit?: number } | undefined;
export type CodeIntelListQuery =
  | {
      path?: string;
      limit?: number;
    }
  | undefined;

export type PrBlastRequest = {
  changed_files: string[];
  max_depth?: number;
};

export type SecurityScanPathRequest = {
  path: string;
  lang?: string;
};

export type SecurityScanFilePathRequest = {
  file_path: string;
  lang?: string;
};

export type SecurityScanTextRequest = {
  lang: string;
  text: string;
  path?: string;
  file_path?: string;
};

export type SecurityScanRequest =
  | SecurityScanPathRequest
  | SecurityScanFilePathRequest
  | SecurityScanTextRequest;

export const codeIntelApi = createApi({
  reducerPath: "codeIntelApi",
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
    prBlast: builder.mutation<CodeIntelResponse<BlastReport>, PrBlastRequest>({
      queryFn: async (args, api, _extraOptions, baseQuery) => {
        const state = (api.getState as () => RootState)();
        const url = buildApiUrlFromState(state, "/v1/code-intel/pr-blast");
        const result = await baseQuery({
          url,
          method: "POST",
          body: args,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as CodeIntelResponse<BlastReport> };
      },
    }),
    securityScan: builder.mutation<
      CodeIntelResponse<SecurityFinding[]>,
      SecurityScanRequest
    >({
      queryFn: async (args, api, _extraOptions, baseQuery) => {
        const state = (api.getState as () => RootState)();
        const url = buildApiUrlFromState(state, "/v1/code-intel/security-scan");
        const result = await baseQuery({
          url,
          method: "POST",
          body: args,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as CodeIntelResponse<SecurityFinding[]> };
      },
    }),
  }),
});

export const { usePrBlastMutation, useSecurityScanMutation } = codeIntelApi;

function useCodeIntelProjection<T>(kind: string, params: object) {
  const variant = encodeVariant(kind, params);
  return useBusProjection<CodeIntelResponse<T>>(
    variant ? { topic: "codeintel.status", variant } : undefined,
  );
}

export function useGetCodeIntelOverviewQuery(_args?: undefined) {
  return useCodeIntelProjection<CodeIntelOverview>("overview", {});
}

export function useGetCodeIntelGraphQuery(args?: CodeIntelGraphQuery) {
  return useCodeIntelProjection<CodeIntelGraph>("graph", {
    limit: args?.limit,
  });
}

export function useGetCodeIntelCommunitiesQuery(_args?: undefined) {
  return useCodeIntelProjection<CodeIntelCommunity[]>("communities", {});
}

export function useGetCodeIntelDeadCodeQuery(
  args?: NonNullable<CodeIntelListQuery> & { min_confidence?: number },
) {
  return useCodeIntelProjection<CodeIntelDeadCodeReport>("dead-code", {
    path: args?.path,
    limit: args?.limit,
    min_confidence: args?.min_confidence,
  });
}

export function useGetCodeIntelHealthQuery(args?: CodeIntelListQuery) {
  return useCodeIntelProjection<CodeIntelHealth>("health", {
    path: args?.path,
    limit: args?.limit,
  });
}

export function useGetCodeIntelGitRiskQuery(args?: CodeIntelListQuery) {
  return useCodeIntelProjection<CodeIntelGitRisk>("git-risk", {
    path: args?.path,
    limit: args?.limit,
  });
}

export function useGetCodeIntelDuplicationQuery(args?: CodeIntelListQuery) {
  return useCodeIntelProjection<CodeIntelDuplication>("duplication", {
    path: args?.path,
    limit: args?.limit,
  });
}
