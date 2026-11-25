import { useEffect, useMemo } from "react";
import { shallowEqual } from "react-redux";
import { useAppDispatch, useAppSelector } from "../../../hooks";
import {
  topicKeyId,
  type Topic,
} from "../../../services/refact/eventBus/protocol";
import { subscribeToBus } from "../../../services/refact/eventBus/store";

const ignoreFrame = () => undefined;

export function useDaemonWorkerProjections<T>(
  topic: Topic,
  projectIds: readonly string[],
  variant?: string,
) {
  const dispatch = useAppDispatch();
  const projectKey = JSON.stringify([...new Set(projectIds)].sort());
  const ids = useMemo(() => JSON.parse(projectKey) as string[], [projectKey]);
  const keys = useMemo(
    () =>
      ids.map((project_id) => ({
        topic,
        scope: {
          kind: "project" as const,
          project_id,
          ...(variant !== undefined && { variant }),
        },
      })),
    [ids, topic, variant],
  );
  const projections = useAppSelector(
    (state) => keys.map((key) => state.eventBus.byKey[topicKeyId(key)]),
    shallowEqual,
  );
  const busError = useAppSelector((state) => state.eventBus.error);

  useEffect(() => {
    const cleanups = ids.map((project_id) =>
      dispatch(subscribeToBus({ topic, project_id, variant }, ignoreFrame)),
    );
    return () => cleanups.forEach((cleanup) => cleanup());
  }, [dispatch, ids, topic, variant]);

  return useMemo(
    () =>
      new Map(
        ids.map((id, index) => {
          const projection = projections[index];
          const data =
            projection?.frame?.type === "snapshot" && !projection.error
              ? (projection.frame.payload as T)
              : undefined;
          const error = projection?.error ?? busError;
          const isLoading = data === undefined && !projection?.ready && !error;
          return [id, { data, error, isLoading }];
        }),
      ),
    [busError, ids, projections],
  );
}
