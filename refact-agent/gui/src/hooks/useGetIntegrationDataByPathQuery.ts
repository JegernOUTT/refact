import { skipToken } from "@reduxjs/toolkit/query";
import { useStore } from "react-redux";
import type { RootState } from "../app/store";
import {
  getIntegrationScope,
  integrationsApi,
  useIntegrationCatalog,
} from "../services/refact/integrations";
import { selectBackendStatus } from "../features/Connection";
import { addToCacheOnMiss } from "../features/Integrations/integrationsSlice";
import { useAppDispatch } from "./useAppDispatch";
import { useAppSelector } from "./useAppSelector";
import { useEffect } from "react";

export function useIntegrationScope(enabled = true) {
  const store: { getState: () => RootState } = useStore<RootState>();
  const { getState } = store;
  return useAppSelector(() => (enabled ? getIntegrationScope(getState) : null));
}

export const useGetIntegrationDataByPathQuery = (
  integrationPath: string,
  scopeToAttachment = false,
) => {
  const connected = useAppSelector(selectBackendStatus) === "online";
  const catalog = useIntegrationCatalog(scopeToAttachment);
  const dispatch = useAppDispatch();
  const scope = useIntegrationScope(scopeToAttachment);

  const args = !scopeToAttachment
    ? integrationPath
    : scope === null || !integrationPath
      ? skipToken
      : { configPath: integrationPath, scope };
  const integration = integrationsApi.useGetIntegrationByPathQuery(args, {
    skip: !integrationPath || (!scopeToAttachment && !connected),
  });
  const resolved = scopeToAttachment
    ? integration.currentData
    : integration.data;

  useEffect(() => {
    if (resolved) {
      dispatch(addToCacheOnMiss(resolved));
    }
  }, [dispatch, resolved]);

  const current = catalog.data?.integrations.find(
    (row) =>
      row.integr_config_path === integrationPath ||
      row.integr_config_path === resolved?.integr_config_path,
  );
  const revision = current?.revision ?? null;
  const isStale = Boolean(
    scopeToAttachment &&
      resolved &&
      catalog.data &&
      resolved.catalog_revision !== undefined &&
      revision !== resolved.catalog_revision,
  );

  return { integration, scope, isStale };
};
