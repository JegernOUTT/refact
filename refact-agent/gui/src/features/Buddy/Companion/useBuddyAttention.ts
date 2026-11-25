import {
  hasUsableEngineEndpoint,
  type EngineApiConfig,
} from "../../../services/refact/apiUrl";
import type { AttentionRow } from "../../../services/refact/buddyCompanion";
import { useBuddyNativeAttention } from "../bus/native";

export type BuddyAttention = { rows: AttentionRow[]; count: number };

const empty: AttentionRow[] = [];

export function useBuddyAttention(
  config: EngineApiConfig & { apiKey?: string | null },
  namespace: string,
): BuddyAttention {
  const projection = useBuddyNativeAttention(
    !hasUsableEngineEndpoint(config) || namespace.length === 0,
  );
  const rows =
    projection.isError || projection.isFetching
      ? empty
      : projection.currentData?.body.rows ?? empty;
  return { rows, count: rows.length };
}
