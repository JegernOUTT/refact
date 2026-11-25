import { parseAttentionQueue } from "./attentionTypes";
import { useCoordinationProjection } from "./work";

export type AttentionQuery = { endpoint: string };

export function useGetAttentionQueueQuery(_query: AttentionQuery) {
  return useCoordinationProjection({ topic: "attention" }, parseAttentionQueue);
}
