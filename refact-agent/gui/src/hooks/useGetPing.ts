import { useEffect } from "react";
import { useStore } from "react-redux";

import type { RootState } from "../app/store";
import { selectBackendStatus, setBackendStatus } from "../features/Connection";
import { selectConfig } from "../features/Config/configSlice";
import { useAccountNavigation } from "../features/Users/AccountNavigation";
import { hasUsableEngineEndpoint } from "../services/refact/apiUrl";
import {
  useBusConnection,
  useBusProjection,
} from "../services/refact/eventBus/store";
import type { WorkerHealth } from "../services/refact/ping";
import { useAppDispatch } from "./useAppDispatch";
import { useAppSelector } from "./useAppSelector";

const workerHealth = { topic: "worker.health" };

export const useGetPing = () => {
  const dispatch = useAppDispatch();
  const store = useStore<RootState>();
  const config = useAppSelector(selectConfig);
  const enabled = hasUsableEngineEndpoint(config);
  const { isMember } = useAccountNavigation(config.host);
  const query = useBusProjection<WorkerHealth>(
    enabled && !isMember ? workerHealth : undefined,
  );
  const connection = useBusConnection();
  const status =
    connection.status === "failed" ||
    (connection.status === "reconnecting" && connection.error !== undefined) ||
    query.isError ||
    query.data?.state === "offline" ||
    query.data?.state === "draining"
      ? "offline"
      : enabled &&
          connection.status === "connected" &&
          (isMember || query.data?.state === "ready")
        ? "online"
        : "unknown";
  const error = !enabled
    ? "Backend port is not available"
    : status === "offline"
      ? "Backend connection is unavailable"
      : undefined;

  useEffect(() => {
    if (selectBackendStatus(store.getState()) !== status) {
      dispatch(setBackendStatus({ status, error }));
    }
  }, [dispatch, error, status, store]);

  return {
    ...query,
    connection,
    data: status === "online" ? query.data : undefined,
  };
};
