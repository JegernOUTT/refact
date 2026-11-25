import { parseMetricsPage } from "./metricsTypes";
import { useCoordinationProjection } from "./work";

export type MetricsQuery = { endpoint: string };

export function useGetMetricsQuery(_query: MetricsQuery) {
  return useCoordinationProjection(
    { topic: "metrics.overview" },
    parseMetricsPage,
  );
}
