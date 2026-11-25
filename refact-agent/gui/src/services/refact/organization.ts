import { useCallback, useEffect, useMemo } from "react";
import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";
import type { RootState } from "../../app/store";
import { buildApiUrlFromState } from "./apiUrl";
import { useAppDispatch, useAppSelector } from "../../hooks";
import { topicKeyId } from "./eventBus/protocol";
import {
  requestBusTopicReset,
  subscribeToBus,
  useBusProjection,
} from "./eventBus/store";
import { encodeVariant } from "./eventBus/variant";

export type OrganizationItem = { kind: "chat" | "task"; id: string };
export type Taxon = { id: string; name: string; archived: boolean };
export type Assignment = {
  item: OrganizationItem;
  topic_id: string | null;
  tag_ids: string[];
  topic_locked: boolean;
  tags_locked: boolean;
};
export type Taxonomy = {
  revision: number;
  items: Taxon[];
  next_cursor: string | null;
};
export type Assignments = {
  revision: number;
  assignments: Assignment[];
  truncated: boolean;
};
export type OrganizationOperation =
  | ({ op: "assign_item" } & Assignment)
  | { op: "create_topic" | "create_tag"; name: string };
export const organizationItemKey = (item: OrganizationItem) =>
  `${item.kind}:${item.id}`;

export const organizationApi = createApi({
  reducerPath: "organizationApi",
  baseQuery: fetchBaseQuery({
    prepareHeaders: (headers, { getState }) => {
      const token = (getState() as RootState).config.apiKey;
      if (token) headers.set("Authorization", `Bearer ${token}`);
      return headers;
    },
  }),
  endpoints: (builder) => ({
    applyOrganization: builder.mutation<
      { revision: number; results: { op_index: number; id?: string }[] },
      {
        scope: string;
        expected_revision: number;
        request_id: string;
        operations: OrganizationOperation[];
      }
    >({
      queryFn: async ({ scope: _scope, ...body }, api, _options, baseQuery) => {
        const result = await baseQuery({
          url: buildApiUrlFromState(
            api.getState() as RootState,
            "/v1/organization/apply",
          ),
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return {
          data: result.data as {
            revision: number;
            results: { op_index: number; id?: string }[];
          },
        };
      },
    }),
  }),
});
export const { useApplyOrganizationMutation } = organizationApi;

const topic = "workspace.organization";
const ignoreFrame = () => undefined;

function organizationProjection(state: RootState, variant: string) {
  const projectId = state.eventBus.identity?.project_id;
  if (!projectId) return undefined;
  return state.eventBus.byKey[
    topicKeyId({
      topic,
      scope: { kind: "project", project_id: projectId, variant },
    })
  ];
}

function useOrganizationInterests(variants: string[]) {
  const dispatch = useAppDispatch();
  const signature = JSON.stringify(variants);
  const interests = useMemo(
    () =>
      (JSON.parse(signature) as string[]).map((variant) => ({
        topic,
        variant,
      })),
    [signature],
  );
  useEffect(() => {
    const release = interests.map((key) =>
      dispatch(subscribeToBus(key, ignoreFrame)),
    );
    return () => release.forEach((unsubscribe) => unsubscribe());
  }, [dispatch, interests]);
  return useCallback(() => {
    for (const interest of interests) dispatch(requestBusTopicReset(interest));
  }, [dispatch, interests]);
}

type TaxonomyKind = "topics" | "tags";

function taxonomyPages(state: RootState, kind: TaxonomyKind) {
  const variants: string[] = [];
  const pages: Taxonomy[] = [];
  let cursor: string | undefined;
  let isFetching = false;
  do {
    const variant = encodeVariant("org-taxonomy", { kind, cursor });
    if (!variant || variants.includes(variant))
      return { variants, isFetching, isError: true };
    variants.push(variant);
    const projection = organizationProjection(state, variant);
    if (projection?.error) return { variants, isFetching, isError: true };
    if (!projection?.frame)
      return { variants, isFetching: true, isError: false };
    const page = projection.frame.payload as Partial<Taxonomy> | null;
    if (
      !page ||
      !Array.isArray(page.items) ||
      !Number.isSafeInteger(page.revision) ||
      (page.next_cursor !== null && typeof page.next_cursor !== "string")
    )
      return { variants, isFetching, isError: true };
    if (pages.length && pages[0].revision !== page.revision)
      return { variants, isFetching: true, isError: false };
    pages.push(page as Taxonomy);
    cursor = page.next_cursor ?? undefined;
    isFetching ||= Boolean(projection.refreshing);
  } while (cursor);
  return {
    variants,
    pages,
    isFetching,
    isError: false,
  };
}

export function useOrganizationTaxonomyQuery({
  kind,
}: {
  scope: string;
  kind: TaxonomyKind;
}) {
  const select = useMemo(() => {
    let previousState: RootState["eventBus"] | undefined;
    let result: ReturnType<typeof taxonomyPages>;
    return (state: RootState) => {
      if (state.eventBus !== previousState) {
        previousState = state.eventBus;
        result = taxonomyPages(state, kind);
      }
      return result;
    };
  }, [kind]);
  const { variants, pages, isFetching, isError } = useAppSelector(select);
  const globalError = useAppSelector((state) => state.eventBus.error);
  const refetch = useOrganizationInterests(variants);
  const currentData = useMemo<Taxonomy | undefined>(
    () =>
      !globalError && pages?.length
        ? {
            revision: pages[0].revision,
            items: pages.flatMap((page) => page.items),
            next_cursor: null,
          }
        : undefined,
    [globalError, pages],
  );
  return {
    currentData,
    isFetching: !globalError && isFetching,
    isError: Boolean(globalError) || isError,
    refetch,
  };
}

export const ORGANIZATION_ASSIGNMENTS_VARIANT = "org-assignments";
const assignmentsInterest = {
  topic,
  variant: ORGANIZATION_ASSIGNMENTS_VARIANT,
};

export function useOrganizationItemsQuery() {
  const projection = useBusProjection<unknown>(assignmentsInterest);
  const page = projection.data as Partial<Assignments> | null | undefined;
  const invalid =
    page !== undefined &&
    (!page ||
      !Number.isSafeInteger(page.revision) ||
      !Array.isArray(page.assignments) ||
      typeof page.truncated !== "boolean");
  const currentData =
    !projection.isError && !invalid
      ? (page as Assignments | undefined)
      : undefined;
  return {
    ...projection,
    data: currentData,
    currentData,
    isSuccess: currentData !== undefined,
    isError: projection.isError || invalid,
  };
}
