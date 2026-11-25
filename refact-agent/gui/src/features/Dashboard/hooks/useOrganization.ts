import { createContext, useContext, useMemo } from "react";
import { useAppSelector } from "../../../hooks";
import { getEngineEndpointIdentity } from "../../../services/refact/apiUrl";
import {
  organizationItemKey,
  useOrganizationItemsQuery,
  useOrganizationTaxonomyQuery,
} from "../../../services/refact/organization";

export function useOrganizationData() {
  const scope = useAppSelector(
    (state) =>
      `${getEngineEndpointIdentity(state.config)}:${
        state.current_project.projectRoot ??
        state.current_project.workspaceRoots?.[0] ??
        state.current_project.name
      }`,
  );
  const topics = useOrganizationTaxonomyQuery({ scope, kind: "topics" });
  const tags = useOrganizationTaxonomyQuery({ scope, kind: "tags" });
  const assignments = useOrganizationItemsQuery();
  const retry = () => {
    topics.refetch();
    tags.refetch();
    assignments.refetch();
  };
  const assignmentData = assignments.currentData;
  const byKey = useMemo(
    () =>
      new Map(
        assignmentData?.assignments.map((assignment) => [
          organizationItemKey(assignment.item),
          assignment,
        ]),
      ),
    [assignmentData],
  );
  return {
    scope,
    topics,
    tags,
    assignments,
    byKey,
    error: topics.isError || tags.isError || assignments.isError,
    retry,
  };
}

export const OrganizationContext = createContext<ReturnType<
  typeof useOrganizationData
> | null>(null);
export function useOrganization() {
  const value = useContext(OrganizationContext);
  if (!value) throw new Error("Organization context missing");
  return value;
}
