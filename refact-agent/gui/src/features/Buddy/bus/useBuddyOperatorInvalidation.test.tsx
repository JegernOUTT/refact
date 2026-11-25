import { act } from "react-dom/test-utils";
import { setupListeners } from "@reduxjs/toolkit/query";
import { http, HttpResponse } from "msw";
import { afterEach, expect, it, vi } from "vitest";
import { setUpStore } from "../../../app/store";
import { render, screen, waitFor } from "../../../utils/test-utils";
import { server } from "../../../utils/mockServer";
import {
  buddyOperatorIdentity,
  useGetBuddyOperatorWorkQuery,
  useGetBuddyWorkReadStateQuery,
} from "../../../services/refact/buddyOperator";
import {
  BuddyHomeLatestReport,
  BuddyHomeSavedWork,
} from "../BuddyHomeOverview";
import { BuddyReportReadState } from "../BuddyReportReadState";
import type { ArtifactRevision, WorkItem } from "../operatorTypes";
import { BuddySupervision } from "../BuddySupervision";
import {
  buddyBusConfig,
  installBuddyBus,
  operatorFrame,
  startBuddyBus,
  stopBuddyBuses,
  supervisionFrame,
} from "../__tests__/buddyBusFixture";
import { useBuddyOperatorHome } from "./operatorStatus";
import { useBuddyOperatorInvalidation } from "./useBuddyOperatorInvalidation";

const project = { project_id: "project-test", canonical_root: "/fixture" };
const worker = { worker_id: "worker", engine_instance_id: "engine", epoch: 1 };
const features = {
  storage: true,
  actions: true,
  supervision: true,
  editorial: false,
  improvement: false,
};
const status = {
  schema_version: 1,
  mode: "enabled",
  project,
  worker,
  features,
};
const page = <T,>(data: T) => ({
  schema_version: 1,
  project,
  data,
  next_cursor: null,
});
const artifact: ArtifactRevision = {
  schema_version: 1,
  artifact_id: "artifact-a",
  revision: 1,
  project,
  source_run_ids: [],
  title: "Desk report",
  conclusion: "Saved",
  delta: "",
  body: "Saved content",
  uncertainty: null,
  proposed_action_ids: [],
  evidence: [],
  provenance: {
    source_run_ids: [],
    evidence_refs: [],
    contains_untrusted_source: false,
  },
};
const work = (
  title: string,
): { revision: number; change_seq: number; value: WorkItem } => ({
  revision: 1,
  change_seq: 1,
  value: {
    schema_version: 1,
    id: "a",
    project,
    subject: { resource_kind: "check", resource_id: "fixture", version: "1" },
    kind: "diagnosis",
    title,
    state: "needs_attention",
    native_sources: [],
    current_artifact_id: artifact.artifact_id,
    current_artifact_revision: artifact.revision,
    last_material_change_at: "2026-09-05T00:00:00Z",
  },
});

function frame(
  seq: number,
  extras: Record<string, unknown> = {},
  authority = status,
  revision = seq,
) {
  return operatorFrame(
    authority,
    {
      home: {
        needs_you: page([work(`Report ${seq}`)]),
        delivered: page([]),
      },
      home_failed: false,
      change_seq: seq,
      changes_floor: 0,
      recent_changes: [],
      ...extras,
    },
    revision,
  );
}

function Queries({ identity, ready }: { identity: string; ready: boolean }) {
  useBuddyOperatorInvalidation(ready);
  useGetBuddyWorkReadStateQuery({
    id: "a",
    project_id: project.project_id,
    canonical_root: project.canonical_root,
    endpoint_identity: identity,
  });
  useGetBuddyWorkReadStateQuery({
    id: "b",
    project_id: project.project_id,
    canonical_root: project.canonical_root,
    endpoint_identity: identity,
  });
  const { currentData } = useGetBuddyOperatorWorkQuery({
    endpoint_identity: identity,
    limit: 50,
  });
  const { home } = useBuddyOperatorHome();
  return (
    <>
      <output aria-label="Operator frame">
        {home?.needs_you.data[0]?.value.title}
      </output>
      <output aria-label="Desk list">
        {currentData?.data[0]?.value.title}
      </output>
    </>
  );
}

function mount(ready = true, surfaces = false) {
  const context = {
    schema_version: 1,
    project,
    worker,
    features,
    authenticated_owner: {
      source_kind: "external",
      source_id: "owner",
      source_version: "1",
    },
  };
  const bus = installBuddyBus([frame(1), supervisionFrame(context)]);
  const requests: string[] = [];
  let listTitle = "Initial Desk row";
  let read = false;
  server.use(
    http.get("*/v1/buddy/work/:id/read", ({ request, params }) => {
      requests.push(new URL(request.url).pathname);
      return HttpResponse.json(
        page(
          read && params.id === "a"
            ? {
                schema_version: 1,
                project,
                work_id: "a",
                artifact_id: artifact.artifact_id,
                last_read_revision: artifact.revision,
                read_at: "2026-09-05T00:00:00Z",
                snoozed_until: null,
                muted: false,
              }
            : null,
        ),
      );
    }),
    http.get("*/v1/buddy/work", ({ request }) => {
      requests.push(new URL(request.url).pathname);
      return HttpResponse.json(page([work(listTitle)]));
    }),
    http.all("*/v1/buddy/*", ({ request }) => {
      requests.push(new URL(request.url).pathname);
      return HttpResponse.json({}, { status: 404 });
    }),
  );
  const store = setUpStore({ config: buddyBusConfig });
  const identity = buddyOperatorIdentity(store.getState());
  const view = render(
    <>
      <Queries identity={identity} ready={ready} />
      {surfaces && (
        <>
          <BuddyHomeSavedWork
            mode="enabled"
            project={project}
            onOpen={() => undefined}
            onShowReports={() => undefined}
          />
          <BuddyHomeLatestReport
            mode="enabled"
            project={project}
            onOpen={() => undefined}
            onShowReports={() => undefined}
          />
          <BuddyReportReadState
            item={work("Desk report").value}
            artifact={artifact}
            endpointIdentity={identity}
          />
          <BuddySupervision />
        </>
      )}
    </>,
    { store },
  );
  act(() => startBuddyBus(store));
  return {
    bus,
    requests,
    store,
    markAsRead: () => {
      read = true;
    },
    setListTitle: (value: string) => {
      listTitle = value;
    },
    enable: () => view.rerender(<Queries identity={identity} ready />),
  };
}
const allQueries = [
  "/v1/buddy/work",
  "/v1/buddy/work/a/read",
  "/v1/buddy/work/b/read",
];
const scopedQueries = allQueries.slice(0, 2);
const aChange = (seq: number) => [{ work_id: "a", change_seq: seq }];

afterEach(() => {
  stopBuddyBuses();
  vi.useRealTimers();
});

it("takes a silent baseline, invalidates only affected ids and list, and ignores same-sequence snapshots", async () => {
  const { bus, requests } = mount();
  await waitFor(() =>
    expect(screen.getByLabelText("Operator frame")).toHaveTextContent(
      "Report 1",
    ),
  );
  expect(await screen.findByText("Initial Desk row")).toBeVisible();
  expect(requests.splice(0).sort()).toEqual(allQueries);
  act(() =>
    bus.push(
      frame(3, {
        recent_changes: [{ work_id: "a", change_seq: 2 }, ...aChange(3)],
      }),
    ),
  );
  await waitFor(() => expect(requests).toHaveLength(2));
  expect(requests.splice(0).sort()).toEqual(scopedQueries);
  const duplicate = frame(
    3,
    {
      home: {
        needs_you: page([work("Same sequence, new Home")]),
        delivered: page([]),
      },
      recent_changes: aChange(3),
    },
    status,
    4,
  );
  act(() => bus.push(duplicate));
  await waitFor(() =>
    expect(screen.getByLabelText("Operator frame")).toHaveTextContent(
      "Same sequence, new Home",
    ),
  );
  expect(requests).toEqual([]);
});

it.each([
  [
    "unattributed change",
    frame(2, { recent_changes: [{ work_id: null, change_seq: 2 }] }),
  ],
  [
    "journal window evicted",
    frame(5, { changes_floor: 4, recent_changes: aChange(5) }),
  ],
  [
    "worker identity changed",
    frame(1, {}, { ...status, worker: { ...worker, epoch: 2 } }, 2),
  ],
  [
    "bus epoch changed at the same scope and sequence",
    {
      ...frame(1),
      epoch: "epoch-reset",
    },
  ],
  ["sequence regressed", frame(0, {}, status, 2)],
] as const)("invalidates every lookup when %s", async (_reason, next) => {
  const { bus, requests } = mount();
  await waitFor(() =>
    expect(screen.getByLabelText("Operator frame")).toHaveTextContent(
      "Report 1",
    ),
  );
  expect(await screen.findByText("Initial Desk row")).toBeVisible();
  expect(requests.splice(0).sort()).toEqual(allQueries);
  act(() => bus.push(next));
  await waitFor(() => expect(requests).toHaveLength(3));
  expect(requests.sort()).toEqual(allQueries);
});

it("does not invalidate while the bridge is not ready", async () => {
  const { bus, requests, enable } = mount(false);
  await waitFor(() =>
    expect(screen.getByLabelText("Operator frame")).toHaveTextContent(
      "Report 1",
    ),
  );
  await screen.findByText("Initial Desk row");
  expect(requests.splice(0).sort()).toEqual(allQueries);
  act(() => bus.push(frame(2, { recent_changes: aChange(2) })));
  await waitFor(() =>
    expect(screen.getByLabelText("Operator frame")).toHaveTextContent(
      "Report 2",
    ),
  );
  expect(requests).toEqual([]);
  enable();
  act(() => bus.push(frame(3, { recent_changes: aChange(3) })));
  await waitFor(() => expect(requests).toHaveLength(2));
  expect(requests.sort()).toEqual(scopedQueries);
});

it("invalidates every lookup on a reconnect snapshot that missed the journal window", async () => {
  const { bus, requests } = mount();
  await waitFor(() =>
    expect(screen.getByLabelText("Operator frame")).toHaveTextContent(
      "Report 1",
    ),
  );
  await screen.findByText("Initial Desk row");
  expect(requests.splice(0).sort()).toEqual(allQueries);
  bus.close();
  await waitFor(() => expect(bus.requests).toHaveLength(2));
  await waitFor(() =>
    expect(
      bus.controls.some((control) => control.connection_id === "connection-2"),
    ).toBe(true),
  );
  act(() =>
    bus.push({
      ...frame(9, { changes_floor: 7, recent_changes: aChange(9) }),
      epoch: "epoch-reconnected",
    }),
  );
  await waitFor(() =>
    expect(screen.getByLabelText("Operator frame")).toHaveTextContent(
      "Report 9",
    ),
  );
  await waitFor(() => expect(requests).toHaveLength(3));
  expect(requests.sort()).toEqual(allQueries);
});

it("keeps Home, Desk lookups, and Supervision quiet for five minutes and updates only from the bus", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  const { bus, requests, store, setListTitle, markAsRead } = mount(true, true);
  const unsubscribe = setupListeners(store.dispatch);
  try {
    await vi.waitFor(() =>
      expect(screen.getByRole("button", { name: /Report 1/ })).toBeVisible(),
    );
    await vi.waitFor(() =>
      expect(
        screen.getByRole("button", { name: /work on its own/ }),
      ).toBeVisible(),
    );
    await vi.waitFor(() =>
      expect(screen.getByLabelText("Desk list")).toHaveTextContent(
        "Initial Desk row",
      ),
    );
    await vi.waitFor(() =>
      expect(
        screen.getByRole("button", { name: "Mark as read" }),
      ).toBeEnabled(),
    );
    expect(requests.splice(0).sort()).toEqual(allQueries);
    for (let frameNumber = 2; frameNumber <= 11; frameNumber++) {
      await act(async () => {
        await vi.advanceTimersByTimeAsync(30_000);
        bus.push(frame(1, {}, status, frameNumber));
      });
    }
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
      window.dispatchEvent(new Event("online"));
      document.dispatchEvent(new Event("visibility" + "change"));
      await vi.advanceTimersByTimeAsync(500);
    });
    expect(requests).toEqual([]);
    expect(bus.requests).toHaveLength(1);
    setListTitle("Updated Desk row");
    markAsRead();
    act(() => bus.push(frame(2, { recent_changes: aChange(2) }, status, 12)));
    await vi.waitFor(() =>
      expect(screen.getByRole("button", { name: /Report 2/ })).toBeVisible(),
    );
    await vi.waitFor(() =>
      expect(screen.getByLabelText("Desk list")).toHaveTextContent(
        "Updated Desk row",
      ),
    );
    await vi.waitFor(() =>
      expect(screen.getByText("This revision is marked read.")).toBeVisible(),
    );
    expect(requests.sort()).toEqual(scopedQueries);
    expect(bus.requests).toHaveLength(1);
  } finally {
    unsubscribe();
  }
});
