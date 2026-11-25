import type {
  StatsSummary,
  StatsEventsParams,
  StatsEventsResponse,
} from "../../features/StatsDashboard/types";
import { useBusProjection } from "./eventBus/store";
import { encodeVariant } from "./eventBus/variant";

function useStatsProjection<T>(kind: string, params: object) {
  const variant = encodeVariant(kind, params);
  return useBusProjection<T>(
    variant ? { topic: "metrics.overview", variant } : undefined,
  );
}

export function useGetStatsSummaryQuery(args: { from?: string; to?: string }) {
  return useStatsProjection<StatsSummary>("usage-summary", {
    from: args.from,
    to: args.to,
  });
}

export function useGetStatsEventsQuery(
  args: StatsEventsParams & { chat_id?: string; success?: boolean },
) {
  return useStatsProjection<StatsEventsResponse>("usage-events", {
    from: args.from,
    to: args.to,
    model: args.model,
    provider: args.provider,
    chat_id: args.chat_id,
    success: args.success,
    limit: args.limit,
    offset: args.offset,
  });
}
