import { useState } from "react";
import { integrationsApi } from "../../../services/refact/integrations";

export function useGetMCPLogs(
  integrationPath: string,
  scope: number | null,
  logsRevision?: number,
) {
  const [load, { data, isLoading, isError }] =
    integrationsApi.useGetMCPLogsByPathMutation();
  const [loadedRevision, setLoadedRevision] = useState<number>();
  const available = scope !== null && Boolean(integrationPath);
  const refresh = () => {
    if (!available) return;
    setLoadedRevision(logsRevision);
    void load({ configPath: integrationPath, scope });
  };
  return {
    logs: available ? data?.logs : undefined,
    isLoading,
    isError,
    available,
    stale: data !== undefined && loadedRevision !== logsRevision,
    refresh,
  };
}
