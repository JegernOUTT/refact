import { useCallback, useEffect, useMemo, useState } from "react";
import { useStore } from "react-redux";

import type { AppStore } from "../../app/store";
import { useAppSelector } from "../../hooks/useAppSelector";
import { hasUsableEngineEndpoint } from "./apiUrl";
import { isRecord } from "../../utils/isRecord";
import { useBusProjection } from "./eventBus/store";
import {
  getProviderUsageScope,
  providerCatalogInterest,
  selectProviderCatalog,
  isProviderQuotaListResponse,
  providersApi,
  type ProviderQuotaListResponse,
  type ProviderQuotaSnapshot,
} from "./providers";

const useAppStore = useStore.withTypes<AppStore>();

export function useProviderUsageScope(providerName: string | undefined) {
  const store: { getState: AppStore["getState"] } = useAppStore();
  return useAppSelector((state) => {
    if (!providerName) return undefined;
    const scope = getProviderUsageScope(store.getState, state, providerName);
    return hasUsableEngineEndpoint(state.config) ? scope : undefined;
  });
}

const quota = { topic: "provider.quota" };

export function useQuotaSnapshotStale(
  snapshot: Pick<ProviderQuotaSnapshot, "stale_after" | "stale"> | undefined,
) {
  const deadline = Date.parse(snapshot?.stale_after ?? "");
  const hasDeadline = Number.isFinite(deadline);
  const [, setExpiredDeadline] = useState<number>();
  const stale =
    snapshot?.stale === true || (hasDeadline && deadline <= Date.now());
  useEffect(() => {
    if (stale || !hasDeadline) return;
    const timer = setTimeout(
      () => setExpiredDeadline(deadline),
      Math.max(deadline - Date.now(), 0),
    );
    return () => clearTimeout(timer);
  }, [deadline, hasDeadline, stale]);
  return stale;
}

export function useQuotaExpiryClock(
  snapshots: readonly Pick<ProviderQuotaSnapshot, "stale_after" | "stale">[],
): number {
  const [tick, setTick] = useState(0);
  const now = Date.now();
  const next = snapshots.reduce((deadline, snapshot) => {
    const expires = Date.parse(snapshot.stale_after ?? "");
    return !snapshot.stale && expires > now
      ? Math.min(deadline, expires)
      : deadline;
  }, Infinity);
  useEffect(() => {
    if (!Number.isFinite(next)) return;
    const timer = setTimeout(
      () => setTick((value) => value + 1),
      Math.max(1, next - Date.now()),
    );
    return () => clearTimeout(timer);
  }, [next, tick]);
  return now;
}

export function useProviderQuotas(enabled = true) {
  const query = useBusProjection<ProviderQuotaListResponse>(
    enabled ? quota : undefined,
  );
  const parsed = useMemo(
    () => (isProviderQuotaListResponse(query.data) ? query.data : undefined),
    [query.data],
  );
  useBusProjection(enabled ? providerCatalogInterest : undefined);
  const catalog = useAppSelector(selectProviderCatalog);
  const data = useMemo(() => {
    if (query.isError || !parsed) return undefined;
    const providerRevisions = new Map(
      catalog?.providers.map((provider) => [provider.name, provider.revision]),
    );
    return {
      ...parsed,
      quotas: parsed.quotas.filter(
        (entry) =>
          (catalog === undefined ||
            providerRevisions.has(entry.provider_name)) &&
          providerRevisions.get(entry.provider_name) === entry.revision,
      ),
    };
  }, [query.isError, parsed, catalog]);
  return {
    ...query,
    data,
    isSuccess: data !== undefined,
    isError: query.isError || (query.data !== undefined && !data),
  };
}

type OpenRouterAccountObservation = {
  available: boolean;
  stale: boolean;
  source: string;
  revision?: number | null;
  base_provider: "openrouter";
  provider_name: string;
  observed_at: string | null;
  stale_after: string | null;
  windows?: { id: string; limit?: number | null; remaining?: number | null }[];
};

function isOpenRouterAccountObservation(
  value: unknown,
): value is OpenRouterAccountObservation {
  return (
    isRecord(value) &&
    value.base_provider === "openrouter" &&
    typeof value.provider_name === "string" &&
    typeof value.available === "boolean" &&
    typeof value.stale === "boolean" &&
    typeof value.source === "string" &&
    (typeof value.observed_at === "string" || value.observed_at === null) &&
    (typeof value.stale_after === "string" || value.stale_after === null) &&
    (value.windows === undefined ||
      (Array.isArray(value.windows) &&
        value.windows.every(
          (window: unknown) =>
            isRecord(window) &&
            typeof window.id === "string" &&
            (window.limit == null || typeof window.limit === "number") &&
            (window.remaining == null || typeof window.remaining === "number"),
        )))
  );
}

export function useOpenRouterAccount(providerName: string | undefined) {
  const scope = useProviderUsageScope(providerName);
  const query = useBusProjection<unknown>(
    providerName && scope && !scope.accessLost
      ? { topic: "provider.account" }
      : undefined,
  );
  useBusProjection(providerName ? providerCatalogInterest : undefined);
  const catalog = useAppSelector(selectProviderCatalog);
  const provider = catalog?.providers.find(
    (entry) => entry.name === providerName,
  );
  const data = query.data;
  const account =
    !query.isError && isRecord(data) && Array.isArray(data.providers)
      ? (data.providers as unknown[]).find(
          (entry): entry is OpenRouterAccountObservation =>
            isOpenRouterAccountObservation(entry) &&
            entry.provider_name === providerName &&
            (catalog === undefined || provider !== undefined) &&
            provider?.revision === entry.revision,
        )
      : undefined;
  const stale = useQuotaSnapshotStale(account);
  return account?.available &&
    account.source === "openrouter" &&
    Number.isFinite(Date.parse(account.observed_at ?? "")) &&
    Number.isFinite(Date.parse(account.stale_after ?? "")) &&
    !stale
    ? account
    : undefined;
}

const refreshFlights = new WeakMap<AppStore, Set<string>>();
export function useProviderQuotaRefresh(
  enabled: boolean,
  providerName?: string,
  scope?: number,
) {
  const store = useAppStore();
  const key = JSON.stringify([providerName, scope]);
  const [refresh, request] = providersApi.useRefreshProviderQuotaMutation({
    fixedCacheKey: key,
  });
  const onRefresh = useCallback(() => {
    if (!enabled) return;
    let active = refreshFlights.get(store);
    if (!active) refreshFlights.set(store, (active = new Set()));
    if (active.has(key)) return;
    active.add(key);
    void refresh({ providerName }).finally(() => active.delete(key));
  }, [enabled, key, providerName, refresh, store]);
  const status =
    isRecord(request.error) &&
    (request.error.status === "PARSING_ERROR"
      ? request.error.originalStatus
      : request.error.status);
  return {
    refreshError: enabled && request.isError,
    refreshDenied:
      enabled && (status === 401 || status === 403 || status === 404),
    isRefreshing: enabled && request.isLoading,
    onRefresh: enabled ? onRefresh : undefined,
  };
}

export function useProviderUsage(providerName: string | undefined) {
  const scope = useProviderUsageScope(providerName);
  const enabled = Boolean(providerName && scope && !scope.accessLost);
  const query = useProviderQuotas(enabled);
  const snapshot = query.data?.quotas.find(
    (entry) => entry.provider_name === providerName,
  );
  const refresh = useProviderQuotaRefresh(
    enabled,
    providerName,
    scope?.revision,
  );
  return {
    data:
      enabled && snapshot && !refresh.refreshDenied
        ? { quota: snapshot }
        : undefined,
    isError: query.isError || refresh.refreshError,
    isFetching: query.isFetching || refresh.isRefreshing,
    isLoading: query.isLoading,
    usageScope: scope?.revision,
    onRefresh: refresh.onRefresh,
  };
}
