import { useMemo } from "react";
import { useBusProjection, type ProjectInterest } from "./eventBus/store";
import { encodeVariant } from "./eventBus/variant";
import { parseWorkPage, type WorkState } from "./workTypes";

export type WorkQuery = {
  endpoint: string;
  chatId?: string;
  states?: WorkState[];
  limit?: number;
  cursor?: string;
};

export function useCoordinationProjection<T>(
  interest: ProjectInterest | undefined,
  parse: (payload: unknown) => T | null,
  invalidScope = false,
) {
  const projection = useBusProjection<unknown>(interest);
  const decoded = useMemo(
    () => (projection.data === undefined ? undefined : parse(projection.data)),
    [parse, projection.data],
  );
  const code = projection.error?.code;
  const error = invalidScope
    ? { status: 400 }
    : code === "unauthorized" ||
        code === "revoked" ||
        code === "not_found" ||
        code === "invalid_scope" ||
        code === "unavailable"
      ? {
          data: {
            code:
              code === "revoked"
                ? "scope_denied"
                : code === "not_found"
                  ? "not_found_or_not_visible"
                  : code === "invalid_scope"
                    ? "invalid_argument"
                    : code,
          },
        }
      : projection.error ??
        (decoded === null ? { status: "CUSTOM_ERROR" } : undefined);
  const data = error ? undefined : decoded ?? undefined;
  return {
    ...projection,
    data,
    currentData: data,
    error,
    isError: error !== undefined,
    isSuccess: data !== undefined,
  };
}

export function useGetWorkQuery(
  { chatId, states, limit, cursor }: WorkQuery,
  { skip = false } = {},
) {
  const params = { states: states?.length ? states : undefined, limit, cursor };
  const keyed = Object.values(params).some((value) => value !== undefined);
  const variant = keyed ? encodeVariant("work-list", params) : undefined;
  const invalid = keyed && variant === undefined;
  return useCoordinationProjection(
    skip || invalid
      ? undefined
      : { topic: "work.overview", chat_id: chatId, variant },
    parseWorkPage,
    invalid,
  );
}
