import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";
import { setUpStore } from "../../app/store";
import { server } from "../../utils/mockServer";
import {
  browserApi,
  isProjectBrowserCapturePending,
  isProjectBrowserInputRefused,
  isProjectBrowserStaleFrame,
  isProjectBrowserTabBusy,
  normalizeProjectBrowserStatus,
  projectBrowserResizeAck,
  type ProjectBrowserInputRequest,
} from "./browser";

const tab = {
  tab_id: "tab-a",
  url: "https://example.test/",
  title: "Example",
  active: true,
  name: null,
  opened_by_chat: null,
  last_chat: null,
  last_used_ms: null,
};
const status = {
  project_id: "project",
  running: true,
  connected: true,
  runtime_id: "runtime",
  active_tab: "tab-a",
};

describe("project browser status v2 fields", () => {
  it("keeps the per-tab tool viewport override of a busy status", () => {
    const normalized = normalizeProjectBrowserStatus({
      ...status,
      busy: true,
      tabs: [
        { ...tab, tool_viewport_override: true },
        { ...tab, tab_id: "tab-b", tool_viewport_override: false },
      ],
    });
    expect(normalized?.busy).toBe(true);
    expect(normalized?.tabs.map((item) => item.tool_viewport_override)).toEqual(
      [true, false],
    );
  });

  it("leaves both fields absent for a fresh legacy answer and ignores malformed values", () => {
    const legacy = normalizeProjectBrowserStatus({ ...status, tabs: [tab] });
    expect(legacy).not.toHaveProperty("snapshot_age_ms");
    expect(legacy?.tabs[0]).not.toHaveProperty("tool_viewport_override");
    const malformed = normalizeProjectBrowserStatus({
      ...status,
      snapshot_age_ms: -1,
      tabs: [{ ...tab, tool_viewport_override: "yes" }],
    });
    expect(malformed).not.toHaveProperty("snapshot_age_ms");
    expect(malformed?.tabs[0]).not.toHaveProperty("tool_viewport_override");
  });
});

describe("project browser error codes", () => {
  const conflict = (data: unknown) => ({ status: 409, data });

  it("recognizes stale frames and busy tabs by code only", () => {
    expect(
      isProjectBrowserStaleFrame(
        conflict({ detail: "anything", code: "stale_frame" }),
      ),
    ).toBe(true);
    expect(
      isProjectBrowserStaleFrame(
        conflict({ detail: "stale browser frame; the input was not sent" }),
      ),
    ).toBe(false);
    expect(
      isProjectBrowserStaleFrame({
        status: 422,
        data: { code: "stale_frame" },
      }),
    ).toBe(false);
    expect(isProjectBrowserTabBusy(conflict({ code: "tab_busy" }))).toBe(true);
    expect(
      isProjectBrowserTabBusy(
        conflict({ detail: "this tab is busy with navigation" }),
      ),
    ).toBe(false);
  });

  it("recognizes a pending capture by its code only and keeps an unresolved capture apart", () => {
    expect(
      isProjectBrowserCapturePending(
        conflict({ detail: "anything", code: "capture_pending" }),
      ),
    ).toBe(true);
    expect(
      isProjectBrowserCapturePending(
        conflict({
          detail: "the browser view is being captured; the input was not sent",
        }),
      ),
    ).toBe(false);
    expect(
      isProjectBrowserCapturePending(
        conflict({ detail: "anything", code: "capture_unresolved" }),
      ),
    ).toBe(false);
    expect(
      isProjectBrowserCapturePending({
        status: 422,
        data: { code: "capture_pending" },
      }),
    ).toBe(false);
  });
});

describe("project browser zoom fields", () => {
  it("reads applied zoom from status and the resize answer", () => {
    const normalized = normalizeProjectBrowserStatus({
      ...status,
      tabs: [{ ...tab, zoom: 1.5 }],
    });
    expect(normalized?.tabs[0]).toHaveProperty("zoom", 1.5);
    expect(
      projectBrowserResizeAck({ applied: true, zoom: 1.5 }),
    ).toHaveProperty("zoom", 1.5);
    expect(
      projectBrowserResizeAck({
        applied: false,
        reason: "tool_viewport_override_active",
        zoom: 1,
      }),
    ).toHaveProperty("zoom", 1);
  });

  it.each([0, 6, Number.NaN, Infinity, "1", null])(
    "rejects malformed applied zoom %s",
    (zoom) => {
      expect(projectBrowserResizeAck({ applied: true, zoom })).toBeNull();
    },
  );
});

describe("project browser resize answers", () => {
  it.each([
    [
      { applied: true, reason: null },
      { applied: true, toolOverride: false, paneOwnedElsewhere: false },
    ],
    [
      { applied: false, reason: "tool_viewport_override_active" },
      { applied: false, toolOverride: true, paneOwnedElsewhere: false },
    ],
  ] as const)("maps %j", (answer, expected) => {
    expect(projectBrowserResizeAck(answer)).toEqual(expected);
  });

  it("reports nothing about the tool override when another viewer owns the pane", () => {
    const ack = projectBrowserResizeAck({
      applied: false,
      reason: "pane_owned_by_another_viewer",
    });
    expect(ack).toMatchObject({ applied: false, paneOwnedElsewhere: true });
    expect(ack?.toolOverride).toBeUndefined();
  });

  it("rejects an answer without an applied flag", () => {
    expect(projectBrowserResizeAck({ reason: "no_active_tab" })).toBeNull();
  });

  it.each([
    [{ applied: true, reason: null, owner_epoch: 4 }, 4],
    [
      {
        applied: false,
        reason: "pane_owned_by_another_viewer",
        owner_epoch: 0,
      },
      0,
    ],
    [
      {
        applied: false,
        reason: "tool_viewport_override_active",
        owner_epoch: 9,
      },
      9,
    ],
  ] as const)("keeps the owner epoch of %j", (answer, epoch) => {
    expect(projectBrowserResizeAck(answer)?.ownerEpoch).toBe(epoch);
  });

  it("leaves the owner epoch absent for a legacy answer", () => {
    expect(projectBrowserResizeAck({ applied: true })).not.toHaveProperty(
      "ownerEpoch",
    );
  });

  it.each([
    ["negative", -1],
    ["fractional", 1.5],
    ["a string", "3"],
    ["null", null],
    ["not a number", Number.NaN],
  ])("rejects an answer whose owner epoch is %s", (_name, epoch) => {
    expect(
      projectBrowserResizeAck({ applied: true, owner_epoch: epoch }),
    ).toBeNull();
  });
});

describe("project browser input v2", () => {
  const health = {
    state: "ready",
    reason: null,
    pending_events: 0,
    oldest_pending_ms: null,
    revision: 3,
    connection_epoch: 1,
    last_error: null,
  };
  const fence = { runtime_id: "runtime", tab_id: "tab-a" };

  async function send(
    request: ProjectBrowserInputRequest,
    answer: Record<string, unknown> = {},
  ) {
    const bodies: unknown[] = [];
    server.use(
      http.post("*/v1/browser/project/input", async ({ request: posted }) => {
        bodies.push(await posted.json());
        return HttpResponse.json(
          {
            ok: true,
            input_delivery: "sent",
            ...fence,
            input: health,
            ...answer,
          },
          { status: 202 },
        );
      }),
    );
    const store = setUpStore();
    const receipt = await store
      .dispatch(browserApi.endpoints.projectBrowserInput.initiate(request))
      .unwrap();
    return { bodies, receipt };
  }

  it("posts pointer batches and key v2 fields as given", async () => {
    const pointer: ProjectBrowserInputRequest = {
      ...fence,
      kind: "pointer",
      spatial_revision: "7",
      modifiers: ["Shift"],
      events: [
        {
          phase: "down",
          x: 10,
          y: 20,
          button: "left",
          buttons: 1,
          click_count: 2,
          t: 5,
        },
        {
          phase: "up",
          x: 10,
          y: 20,
          button: "left",
          buttons: 0,
          click_count: 2,
          t: 9,
        },
      ],
    };
    const key: ProjectBrowserInputRequest = {
      ...fence,
      kind: "key",
      key: "a",
      code: "KeyA",
      location: 0,
      auto_repeat: true,
      modifiers: ["Meta"],
      commands: ["selectAll"],
    };
    expect((await send(pointer)).bodies).toEqual([pointer]);
    expect((await send(key)).bodies).toEqual([key]);
  });

  it.each([true, false, null])(
    "reports default_prevented %s for a key that asked for it",
    async (prevented) => {
      const { receipt } = await send(
        {
          ...fence,
          kind: "key",
          key: "f",
          modifiers: ["Ctrl"],
          report_default_prevented: true,
        },
        { default_prevented: prevented },
      );
      expect(receipt).toEqual({
        kind: "sent",
        input: health,
        default_prevented: prevented,
      });
    },
  );

  it("ignores a prevented report the key did not ask for or that is malformed", async () => {
    const unasked = await send(
      { ...fence, kind: "key", key: "f", modifiers: ["Ctrl"] },
      { default_prevented: true },
    );
    expect(unasked.receipt).toEqual({ kind: "sent", input: health });
    const malformed = await send(
      {
        ...fence,
        kind: "key",
        key: "f",
        modifiers: ["Ctrl"],
        report_default_prevented: true,
      },
      { default_prevented: "yes" },
    );
    expect(malformed.receipt).toEqual({ kind: "sent", input: health });
  });
});

describe("project browser input outcomes", () => {
  const health = {
    state: "ready",
    reason: null,
    pending_events: 0,
    oldest_pending_ms: null,
    revision: 3,
    connection_epoch: 1,
    last_error: null,
  };
  const fence = { runtime_id: "runtime", tab_id: "tab-a" };

  it("reports the pointer releases the engine dropped", async () => {
    server.use(
      http.post("*/v1/browser/project/input", () =>
        HttpResponse.json(
          {
            ok: true,
            input_delivery: "sent",
            ...fence,
            input: health,
            dropped_pointer_events: 2,
          },
          { status: 202 },
        ),
      ),
    );
    const store = setUpStore();
    const receipt = await store
      .dispatch(
        browserApi.endpoints.projectBrowserInput.initiate({
          ...fence,
          kind: "pointer",
          modifiers: [],
          events: [
            {
              phase: "up",
              x: 1,
              y: 2,
              button: "left",
              buttons: 0,
              click_count: 1,
              t: 0,
            },
          ],
        }),
      )
      .unwrap();
    expect(receipt).toEqual({
      kind: "sent",
      input: health,
      dropped_pointer_events: 2,
    });
  });

  it.each([
    [{ status: 409, data: { code: "stale_frame" } }, true],
    [{ status: 409, data: { code: "capture_pending" } }, true],
    [{ status: 409, data: { code: "capture_unresolved" } }, true],
    [{ status: 409, data: { code: "tab_busy", holder: "agent" } }, true],
    [{ status: 409, data: { code: "page_not_responding" } }, true],
    [{ status: 410, data: { detail: "gone" } }, false],
    [
      {
        status: 410,
        data: {
          code: "tab_gone",
          detail: "stale tab_id: no such tab; the input was not sent",
        },
      },
      false,
    ],
    [
      {
        status: 410,
        data: {
          code: "tab_gone",
          detail: "stale tab_id: no such tab; the input was sent",
        },
      },
      false,
    ],
    [{ status: 422, data: { detail: "bad" } }, true],
    [{ status: 503, data: { code: "engine_shutting_down" } }, true],
    [
      { status: 409, data: { detail: "the input may have been applied" } },
      false,
    ],
    [{ status: 502, data: { detail: "partly applied" } }, false],
    [{ status: "FETCH_ERROR", error: "TypeError: Failed to fetch" }, false],
    [{ status: "TIMEOUT_ERROR", error: "timed out" }, false],
  ] as const)("classifies %j as refused: %s", (error, refused) => {
    expect(isProjectBrowserInputRefused(error)).toBe(refused);
  });
});
