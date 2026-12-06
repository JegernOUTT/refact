import { useMemo } from "react";
import type { DaemonWorker } from "../../../services/refact/daemon";
import type {
  ProviderDefaults,
  ProviderListItem,
  ProviderListResponse,
  ProviderQuotaListResponse,
} from "../../../services/refact/providers";
import { useDaemonWorkerProjections } from "../Scheduler/useDaemonWorkerProjections";
import { isReadyWorker } from "../Projects/projectRagStatus";
import { useQuotaExpiryClock } from "../../../services/refact/providerUsage";
import { quotaObservedIsStale } from "../../../utils/providerQuota";
import {
  checkFailedFinding,
  collectProviderModels,
  quotaFinding,
  staleDefaultModelFindings,
  type ConfiguredProject,
  type DoctorFinding,
} from "./clientChecks";

type ProviderReadiness = {
  providers: {
    name: string;
    status: ProviderListItem["status"] | "connected";
  }[];
};
export function useDoctorObservations(workers: DaemonWorker[]) {
  const readyWorkers = useMemo(() => workers.filter(isReadyWorker), [workers]);
  const ids = readyWorkers.map((worker) => worker.project_id);
  const catalog = useDaemonWorkerProjections<ProviderListResponse>(
    "provider.catalog",
    ids,
  );
  const readiness = useDaemonWorkerProjections<ProviderReadiness>(
    "provider.readiness",
    ids,
  );
  const defaults = useDaemonWorkerProjections<ProviderDefaults>(
    "settings.defaults",
    ids,
  );
  const models = useDaemonWorkerProjections<Record<string, unknown>>(
    "catalog.models",
    ids,
  );
  const quota = useDaemonWorkerProjections<ProviderQuotaListResponse>(
    "provider.quota",
    ids,
  );

  const now = useQuotaExpiryClock(
    [...quota.values()].flatMap((entry) => entry.data?.quotas ?? []),
  );
  return useMemo(() => {
    const projections = [catalog, readiness, defaults, models, quota];
    const loading = projections.some((entries) =>
      [...entries.values()].some(({ isLoading }) => isLoading),
    );
    const findings: DoctorFinding[] = [];
    const projects: ConfiguredProject[] = [];
    for (const worker of readyWorkers) {
      const projectId = worker.project_id;
      const project = { projectId, projectSlug: worker.slug };
      const catalogEntry = catalog.get(projectId);
      const readinessEntry = readiness.get(projectId);
      if (
        catalogEntry?.isLoading === true ||
        readinessEntry?.isLoading === true
      )
        continue;
      const providers = catalogEntry?.data?.providers;
      const providerReadiness = readinessEntry?.data?.providers;
      if (!Array.isArray(providers) || !Array.isArray(providerReadiness)) {
        findings.push(checkFailedFinding(project, "provider list"));
        continue;
      }
      const configuredNames = new Set(
        providerReadiness
          .filter(
            ({ status }) =>
              status === "configured" ||
              status === "active" ||
              status === "connected",
          )
          .map(({ name }) => name),
      );
      const configured = providers.filter((provider) =>
        configuredNames.has(provider.name),
      );
      projects.push({ project, configured });

      const defaultEntry = defaults.get(projectId);
      const modelEntry = models.get(projectId);
      if (!defaultEntry?.isLoading && !modelEntry?.isLoading) {
        const defaultData = defaultEntry?.data;
        const modelData = modelEntry?.data;
        if (
          !defaultData ||
          !modelData ||
          configured.some(
            ({ name }) =>
              !Object.prototype.hasOwnProperty.call(modelData, name),
          )
        ) {
          findings.push(checkFailedFinding(project, "default models"));
        } else {
          const available = configured.flatMap(({ name }) =>
            collectProviderModels(name, modelData[name]),
          );
          findings.push(
            ...staleDefaultModelFindings(project, defaultData, available),
          );
        }
      }
      const observedQuotas = quota.get(projectId)?.data?.quotas ?? [];
      for (const provider of configured) {
        const observation = observedQuotas.find(
          (entry) =>
            entry.provider_name === provider.name &&
            entry.base_provider === provider.base_provider &&
            entry.available &&
            !quotaObservedIsStale(entry, now),
        );
        for (const meter of observation?.windows ?? []) {
          const finding = quotaFinding(
            project,
            provider.name,
            { data: { remaining: meter.remaining ?? undefined } },
            meter,
          );
          if (finding) findings.push(finding);
        }
      }
    }
    return { loading, findings, projects };
  }, [catalog, defaults, models, now, quota, readiness, readyWorkers]);
}
