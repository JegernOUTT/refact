import { useCallback, useMemo } from "react";
import {
  providersApi,
  providerCatalogInterest,
  readProviderCatalog,
  useGetDefaultsQuery as useProviderDefaultsProjection,
} from "../services/refact/providers";
import { useBusProjection } from "../services/refact/eventBus/store";
import { projectionErrorMessage } from "../services/refact/ragStatus";
import { isRecord } from "../utils/isRecord";
import { useAppSelector } from "./useAppSelector";
import { selectBackendStatus } from "../features/Connection";
import { selectConfig } from "../features/Config/configSlice";
import { useGetCapsQuery } from "./useGetCapsQuery";
import { hasReadyPluginBackend } from "../services/refact/apiUrl";

export type ProviderBootstrapStatus =
  | "workspace_required"
  | "workspace_busy"
  | "engine_start_failed"
  | "backend_connecting"
  | "backend_installing"
  | "backend_offline"
  | "provider_loading"
  | "provider_error"
  | "setup_required"
  | "ready";

type Readiness = {
  providers: {
    name: string;
    base_provider: string;
    enabled: boolean;
    has_credentials: boolean;
    status: "not_configured" | "configured" | "active";
  }[];
};

type OAuthState = {
  providers: { name: string; base_provider: string; configured: boolean }[];
};

function readReadiness(payload: unknown): Readiness | undefined {
  if (!isRecord(payload) || !Array.isArray(payload.providers)) return undefined;
  const providers: Readiness["providers"] = [];
  for (const entry of payload.providers as unknown[]) {
    if (!isRecord(entry)) return undefined;
    const { name, base_provider, enabled, has_credentials } = entry;
    const status = entry.status === "connected" ? "active" : entry.status;
    if (
      typeof name !== "string" ||
      typeof base_provider !== "string" ||
      typeof enabled !== "boolean" ||
      typeof has_credentials !== "boolean" ||
      (status !== "not_configured" &&
        status !== "configured" &&
        status !== "active")
    )
      return undefined;
    providers.push({ name, base_provider, enabled, has_credentials, status });
  }
  return { providers };
}

export function useProviderReadiness(enabled = true) {
  const query = useBusProjection<unknown>(
    enabled ? { topic: "provider.readiness" } : undefined,
  );
  const parsed = useMemo(() => readReadiness(query.data), [query.data]);
  const data = query.isError ? undefined : parsed;
  const invalid = query.data !== undefined && parsed === undefined;
  return {
    ...query,
    data,
    isSuccess: data !== undefined,
    isError: query.isError || invalid,
    error: invalid
      ? "Invalid provider readiness projection."
      : query.isError
        ? projectionErrorMessage(query.error) ??
          "Provider readiness is unavailable."
        : undefined,
    isAuthError:
      isRecord(query.error) &&
      (query.error.status === 401 || query.error.status === 403),
  };
}

export function useProviderOAuthState(providerName: string, enabled = true) {
  const query = useBusProjection<unknown>(
    enabled ? { topic: "provider.oauth" } : undefined,
  );
  if (
    query.isError ||
    !isRecord(query.data) ||
    !Array.isArray(query.data.providers)
  )
    return undefined;
  return (query.data.providers as unknown[]).find(
    (entry): entry is OAuthState["providers"][number] =>
      isRecord(entry) &&
      entry.name === providerName &&
      typeof entry.base_provider === "string" &&
      typeof entry.configured === "boolean",
  );
}

export function useGetConfiguredProvidersQuery(enabled = true) {
  const query = useBusProjection<unknown>(
    enabled ? providerCatalogInterest : undefined,
  );
  const data = useMemo(() => readProviderCatalog(query.data), [query.data]);
  const invalid = query.data !== undefined && data === undefined;

  return {
    ...query,
    data: query.isError ? undefined : data,
    isSuccess: data !== undefined && !query.isError,
    isError: query.isError || invalid,
    error: invalid
      ? "Invalid provider catalog projection."
      : query.isError
        ? projectionErrorMessage(query.error) ??
          "The provider catalog is unavailable."
        : undefined,
    isAuthError:
      isRecord(query.error) &&
      (query.error.status === 401 || query.error.status === 403),
  };
}

export function useProviderBootstrapState(includeProviders = true) {
  const backendStatus = useAppSelector(selectBackendStatus);
  const config = useAppSelector(selectConfig);
  const providersQuery = useGetConfiguredProvidersQuery(includeProviders);
  const capsQuery = useGetCapsQuery();
  const readinessQuery = useProviderReadiness(includeProviders);
  const hasAnyActiveProvider =
    readinessQuery.data?.providers.some(
      (provider) => provider.status === "active",
    ) ?? false;

  const providersLoading = !providersQuery.isSuccess && !providersQuery.isError;
  const readinessLoading = !readinessQuery.isSuccess && !readinessQuery.isError;
  const capsLoading = !capsQuery.isSuccess && !capsQuery.isError;

  const refetchProviders = providersQuery.refetch;
  const refetchReadiness = readinessQuery.refetch;
  const refetchCaps = capsQuery.refetch;
  const retry = useCallback(() => {
    refetchProviders();
    refetchReadiness();
    refetchCaps();
  }, [refetchProviders, refetchReadiness, refetchCaps]);
  const isRetrying =
    (providersQuery.isFetching && !providersQuery.isLoading) ||
    (readinessQuery.isFetching && !readinessQuery.isLoading) ||
    (capsQuery.isFetching && !capsQuery.isLoading);

  let status: ProviderBootstrapStatus = "provider_loading";
  if (
    config.connectionIssue?.code === "workspace_required" ||
    config.connectionIssue?.code === "workspace_busy" ||
    config.connectionIssue?.code === "engine_start_failed"
  ) {
    status = config.connectionIssue.code;
  } else if (!hasReadyPluginBackend(config)) {
    if (config.connectionStatus === "failed") {
      status = "backend_offline";
    } else if (config.connectionStatus === "installing") {
      status = "backend_installing";
    } else {
      status = "backend_connecting";
    }
  } else if (backendStatus === "unknown") {
    status = "backend_connecting";
  } else if (backendStatus === "offline") {
    status = "backend_offline";
  } else if (!includeProviders && capsQuery.connection.status !== "connected") {
    status = "backend_connecting";
  } else if (
    providersQuery.isError ||
    readinessQuery.isError ||
    capsQuery.isError
  ) {
    status = "provider_error";
  } else if (
    capsLoading ||
    (includeProviders && (providersLoading || readinessLoading))
  ) {
    status = "provider_loading";
  } else if (!includeProviders || hasAnyActiveProvider) {
    status = "ready";
  } else {
    status = "setup_required";
  }

  return {
    backendStatus,
    providersQuery: {
      ...providersQuery,
      isAuthError: providersQuery.isAuthError || readinessQuery.isAuthError,
      error: providersQuery.error ?? readinessQuery.error,
    },
    capsQuery,
    status,
    connectionIssue: config.connectionIssue,
    hasAnyActiveProvider,
    canAccessApp: status === "ready",
    canShowProviderSetup: status === "setup_required",
    retry,
    isRetrying,
  };
}

export function useGetProviderQuery({
  providerName,
}: {
  providerName: string;
}) {
  return providersApi.useGetProviderQuery({ providerName });
}

export function useGetProviderSchemaQuery({
  providerName,
}: {
  providerName: string;
}) {
  return providersApi.useGetProviderSchemaQuery({ providerName });
}

export function useGetProviderModelsQuery({
  providerName,
}: {
  providerName: string;
}) {
  return providersApi.useGetProviderModelsQuery({ providerName });
}

export function useUpdateProviderMutation() {
  return providersApi.useUpdateProviderMutation();
}

export function useDeleteProviderMutation() {
  return providersApi.useDeleteProviderMutation();
}

export function useGetDefaultsQuery() {
  return useProviderDefaultsProjection();
}

export function useUpdateDefaultsMutation() {
  return providersApi.useUpdateDefaultsMutation();
}
