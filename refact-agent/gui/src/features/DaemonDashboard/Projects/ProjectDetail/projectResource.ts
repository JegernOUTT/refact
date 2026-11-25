import { useState, useEffect } from "react";
import {
  requestBusTopicReset,
  useBusProjection,
  useBusTopic,
  type ProjectInterest,
  type ProjectionFrame,
} from "../../../../services/refact/eventBus/store";
import { useAppDispatch } from "../../../../hooks";

export type ProjectResource<T> =
  | { state: "loading" }
  | { state: "error" }
  | { state: "ready"; data: T };

export function useProjectResource<T>(
  interest: ProjectInterest | undefined,
  parse: (data: unknown) => T | null,
): ProjectResource<T> {
  const projection = useBusProjection<unknown>(interest);
  if (projection.isLoading) return { state: "loading" };
  const data = !projection.error && parse(projection.data);
  return data === null || data === false
    ? { state: "error" }
    : { state: "ready", data };
}

export function useProjectList<T>(
  topic: "history.list" | "tasks.list",
  projectId: string,
  reduce: (
    current: ProjectResource<T[]>,
    frame: ProjectionFrame,
  ) => ProjectResource<T[]>,
): ProjectResource<T[]> {
  const [resource, setResource] = useState<ProjectResource<T[]>>({
    state: "loading",
  });
  const interest = { topic, project_id: projectId };
  const dispatch = useAppDispatch();
  const connection = useBusProjection(interest);
  useBusTopic(interest, (frame) =>
    setResource((current) => reduce(current, frame)),
  );
  useEffect(() => {
    if (
      !connection.isLoading &&
      !connection.error &&
      resource.state === "loading"
    ) {
      dispatch(requestBusTopicReset({ topic, project_id: projectId }));
    }
  }, [
    connection.error,
    connection.isLoading,
    dispatch,
    projectId,
    resource.state,
    topic,
  ]);
  return connection.error ? { state: "error" } : resource;
}

export function codeIntelData<T extends object>(data: unknown): T | null {
  if (!data || typeof data !== "object" || "detail" in data) return null;
  return data as T;
}
