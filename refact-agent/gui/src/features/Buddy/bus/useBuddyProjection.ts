import { useMemo } from "react";
import type { BusError } from "../../../services/refact/eventBus/client";
import { useBusProjection } from "../../../services/refact/eventBus/store";
import {
  BuddyPayloadError,
  parseBuddySnapshotEnvelope,
  type BuddySnapshotEnvelope,
  type BuddyTopic,
} from "./envelope";

export type BuddyProjection<T> = {
  currentData: BuddySnapshotEnvelope<T> | undefined;
  isLoading: boolean;
  isFetching: boolean;
  isSuccess: boolean;
  isError: boolean;
  error: Error | BusError | undefined;
  refetch: () => void;
};

type Parsed<T> = { value?: BuddySnapshotEnvelope<T>; failure?: Error };

export function useBuddyProjection<T>(
  topic: BuddyTopic,
  parseBody: (body: Record<string, unknown>) => T,
  skip = false,
): BuddyProjection<T> {
  const projection = useBusProjection<unknown>(skip ? undefined : { topic });
  const parsed = useMemo<Parsed<T>>(() => {
    if (projection.data === undefined) return {};
    try {
      return { value: parseBuddySnapshotEnvelope(projection.data, parseBody) };
    } catch (error) {
      return {
        failure:
          error instanceof Error
            ? error
            : new BuddyPayloadError("Invalid Buddy payload"),
      };
    }
  }, [projection.data, parseBody]);
  const error = parsed.failure ?? projection.error;
  return {
    currentData: parsed.value,
    isLoading: projection.isLoading,
    isFetching: projection.isFetching,
    isSuccess: parsed.value !== undefined,
    isError: error !== undefined,
    error,
    refetch: projection.refetch,
  };
}
