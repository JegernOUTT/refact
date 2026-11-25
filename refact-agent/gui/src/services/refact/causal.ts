import { parseCausalPage } from "./causalTypes";
import { encodeVariant } from "./eventBus/variant";
import { useCoordinationProjection } from "./work";

export type CausalQuery = {
  endpoint: string;
  root: string;
  chatId?: string;
  limit?: number;
  cursor?: string;
};

export function useGetCausalTraceQuery(
  { root, chatId, limit, cursor }: CausalQuery,
  { skip = false } = {},
) {
  const variant = root
    ? encodeVariant("work-trace", { root, limit, cursor })
    : undefined;
  return useCoordinationProjection(
    !skip && variant
      ? { topic: "work.causal", chat_id: chatId, variant }
      : undefined,
    parseCausalPage,
    Boolean(root) && variant === undefined,
  );
}
