import { encodeVariant } from "../../../services/refact/eventBus/variant";
import { useCoordinationProjection } from "../../../services/refact/work";
import { parseWorkWaitInspection } from "../../../services/refact/workTypes";
import type { WaitGraphState } from "./WorkRelations";

/** The `work-wait` inspection of `work.overview`: who waits on whom. */
export const workWaitVariant = encodeVariant("work-wait", {});

/** Subscribes only once `requested` is true; nothing is fetched before. */
export function useWorkWaitGraph(requested: boolean): WaitGraphState {
  const projection = useCoordinationProjection(
    requested && workWaitVariant
      ? { topic: "work.overview", variant: workWaitVariant }
      : undefined,
    parseWorkWaitInspection,
  );
  if (!requested) return { requested: false };
  return {
    requested: true,
    inspection: projection.data,
    error: projection.error,
    loading: projection.isLoading,
  };
}
