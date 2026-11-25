import { act } from "react-dom/test-utils";
import type { PropsWithChildren } from "react";
import { Provider } from "react-redux";
import { renderHook, waitFor } from "@testing-library/react";
import { describe, expect, it, onTestFinished } from "vitest";
import { http, HttpResponse } from "msw";
import { setUpStore } from "../../app/store";
import { server } from "../../utils/mockServer";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import { encodeVariant } from "../../services/refact/eventBus/variant";
import {
  organizationApi,
  ORGANIZATION_ASSIGNMENTS_VARIANT,
  type OrganizationItem,
  useOrganizationItemsQuery,
  useOrganizationTaxonomyQuery,
} from "../../services/refact/organization";
import {
  defaultOrganizationProjection,
  emptyAssignment,
  organizationFixture,
} from "./organizationTestHandlers";

function OrganizationTestProvider({
  store,
  children,
}: PropsWithChildren<{ store: ReturnType<typeof setUpStore> }>) {
  return <Provider store={store}>{children}</Provider>;
}

function renderOnBus<T>(hook: () => T) {
  const store = setUpStore({
    config: { host: "web", engineServed: true, lspPort: 8001, themeProps: {} },
  });
  const view = renderHook(hook, {
    wrapper: ({ children }) => (
      <OrganizationTestProvider store={store}>
        {children}
      </OrganizationTestProvider>
    ),
  });
  store.dispatch(startEventBus());
  onTestFinished(() => {
    store.dispatch(stopEventBus());
  });
  return view;
}

describe("organization API snapshots", () => {
  it("follows taxonomy pages and clears old pages rather than merging revisions", async () => {
    const first = encodeVariant("org-taxonomy", { kind: "topics" });
    const next = encodeVariant("org-taxonomy", {
      kind: "topics",
      cursor: "next",
    });
    const taxon = (id: string) => ({ id, name: id, archived: false });
    const bus = organizationFixture((_kind, _variant, { cursor }) => ({
      revision: 1,
      items: [taxon(cursor ? "second" : "first")],
      next_cursor: cursor ? null : "next",
    }));
    const { result } = renderOnBus(() =>
      useOrganizationTaxonomyQuery({ scope: "project", kind: "topics" }),
    );
    await waitFor(() =>
      expect(result.current.currentData?.items.map((item) => item.id)).toEqual([
        "first",
        "second",
      ]),
    );
    expect(
      bus.controls.flatMap((control) => control.replace ?? []),
    ).toContainEqual(
      expect.objectContaining({
        scope: expect.objectContaining({ variant: next }) as unknown,
      }),
    );
    await act(async () => {
      bus.push({
        topic: "workspace.organization",
        variant: first,
        payload: { revision: 2, items: [taxon("new")], next_cursor: null },
      });
      await Promise.resolve();
    });
    expect(result.current.currentData?.items.map((item) => item.id)).toEqual([
      "new",
    ]);
    expect(result.current.currentData?.revision).toBe(2);
  });

  it("rejects a repeated taxonomy cursor instead of continuing indefinitely", async () => {
    const bus = organizationFixture(() => ({
      revision: 1,
      items: [],
      next_cursor: "again",
    }));
    const { result } = renderOnBus(() =>
      useOrganizationTaxonomyQuery({ scope: "project", kind: "tags" }),
    );
    await waitFor(() => expect(result.current.isError).toBe(true));
    expect(result.current.currentData).toBeUndefined();
    expect(
      new Set(
        bus.controls
          .flatMap((control) => control.replace ?? [])
          .map(({ scope }) =>
            scope.kind === "project" ? scope.variant : undefined,
          ),
      ).size,
    ).toBe(2);
  });

  it("distributes many authorized assignments through exactly one project interest", async () => {
    const items = Array.from(
      { length: 201 },
      (_, n): OrganizationItem => ({
        kind: n % 2 ? "chat" : "task",
        id: `item-${n}-🦔`,
      }),
    );
    const bus = organizationFixture((kind) =>
      kind === "items"
        ? {
            revision: 1,
            truncated: true,
            assignments: items.map(emptyAssignment),
          }
        : defaultOrganizationProjection(kind),
    );
    const { result } = renderOnBus(useOrganizationItemsQuery);
    await waitFor(() =>
      expect(result.current.currentData?.assignments).toHaveLength(
        items.length,
      ),
    );
    expect(result.current.currentData?.truncated).toBe(true);
    expect(bus.controls.flatMap((control) => control.replace ?? [])).toEqual([
      {
        topic: "workspace.organization",
        scope: {
          kind: "project",
          project_id: "project-test",
          variant: ORGANIZATION_ASSIGNMENTS_VARIANT,
        },
      },
    ]);
  });

  it("never retries or overwrites a revision conflict", async () => {
    let calls = 0;
    server.use(
      http.post("*/v1/organization/apply", () => {
        calls++;
        return new HttpResponse(null, { status: 409 });
      }),
    );
    const mutation = setUpStore().dispatch(
      organizationApi.endpoints.applyOrganization.initiate({
        scope: "project",
        expected_revision: 1,
        request_id: "manual-request",
        operations: [
          {
            op: "assign_item",
            item: { kind: "chat", id: "original-root" },
            topic_id: "topic",
            tag_ids: [],
            topic_locked: true,
            tags_locked: false,
          },
        ],
      }),
    );
    await expect(mutation.unwrap()).rejects.toMatchObject({ status: 409 });
    expect(calls).toBe(1);
  });
});
