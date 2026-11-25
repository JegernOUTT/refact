import { useEffect, useMemo } from "react";
import { useStore } from "react-redux";
import { isRecord } from "../utils/isRecord";
import {
  capsInterest,
  capsModelSnapshotReceived,
  readCapsSnapshot,
} from "../services/refact/caps";
import { readMetadataSection } from "../services/refact/clientState";
import { useBusProjection } from "../services/refact/eventBus/store";
import { projectionErrorMessage } from "../services/refact/ragStatus";
import { useGetPing } from "./useGetPing";
import { useAppDispatch } from "./useAppDispatch";

const published = new WeakMap<object, unknown>();

export const useGetCapsQuery = (_args?: undefined) => {
  const dispatch = useAppDispatch();
  const store = useStore();
  const { connection } = useGetPing();
  const query = useBusProjection<unknown>(capsInterest);
  const raw = readMetadataSection(query.data, "caps");
  const parsed = useMemo(() => readCapsSnapshot(raw), [raw]);
  const data = query.isError ? undefined : parsed;

  useEffect(() => {
    if (data === undefined) {
      published.delete(store);
    } else if (published.get(store) !== raw) {
      published.set(store, raw);
      dispatch(capsModelSnapshotReceived(data));
    }
  }, [data, dispatch, raw, store]);

  const invalid =
    query.data !== undefined && raw !== null && parsed === undefined;
  const error = query.isError
    ? projectionErrorMessage(query.error) ??
      "Model capabilities are unavailable."
    : invalid
      ? isRecord(raw) && raw.status === "unavailable"
        ? "Model capabilities could not be loaded."
        : "Invalid or missing model capabilities metadata."
      : undefined;
  const waiting =
    !query.isError &&
    (query.isLoading || (query.data !== undefined && raw === null));
  return {
    connection,
    data,
    isUninitialized: !waiting && !query.isFetching && !data && !error,
    isSuccess: data !== undefined && !query.isError,
    isLoading: waiting,
    isFetching: query.isFetching || waiting,
    isError: error !== undefined,
    error,
    isAuthError:
      isRecord(query.error) &&
      (query.error.status === 401 || query.error.status === 403),
    refetch: query.refetch,
  };
};
