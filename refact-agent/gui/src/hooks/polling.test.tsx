import { ORGANIZATION_ASSIGNMENTS_VARIANT } from "../services/refact/organization";
import { act } from "react-dom/test-utils";
import React from "react";
import { Provider } from "react-redux";
import { renderHook } from "@testing-library/react";
import { expect, it, onTestFinished, vi } from "vitest";
import { setUpStore } from "../app/store";
import { useOrganizationData } from "../features/Dashboard/hooks/useOrganization";
import { useGetWorkQuery } from "../services/refact/work";
import { useGetCausalTraceQuery } from "../services/refact/causal";
import { useGetAttentionQueueQuery } from "../services/refact/attention";
import { useGetMetricsQuery } from "../services/refact/metrics";
import { coreBusFixture } from "../__tests__/coreBusFixture";
import { encodeVariant } from "../services/refact/eventBus/variant";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import { workFixture } from "../services/refact/workFixtures";
import { causalPageFixture } from "../services/refact/causalFixtures";
import { server } from "../utils/mockServer";

it("keeps all coordination subscriptions on one stream with no extra requests over five minutes", async () => {
  const item = { kind: "chat", id: "fixture-chat" };
  const variant = ORGANIZATION_ASSIGNMENTS_VARIANT;
  const bus = coreBusFixture([
    { topic: "work.overview", payload: workFixture },
    {
      topic: "work.causal",
      variant: encodeVariant("work-trace", { root: causalPageFixture.root }),
      payload: causalPageFixture,
    },
    {
      topic: "attention",
      payload: {
        waiting: [],
        settled: [],
        outstanding: 0,
        cap: 8,
        batch_window_ms: 1000,
        default_timeout_secs: 60,
        silent_defaults: 0,
        generated_at_ms: 2000,
      },
    },
    {
      topic: "metrics.overview",
      payload: {
        snapshot_id: "metrics",
        seq: 1,
        project: "project-test",
        entries: [],
        total: 0,
        returned: 0,
        series_total: 0,
        explanations_total: 0,
        truncated: false,
        generated_at_ms: 1000,
      },
    },
    ...(["topics", "tags"] as const).map((kind) => ({
      topic: "workspace.organization" as const,
      variant: encodeVariant("org-taxonomy", { kind }),
      payload: { revision: 1, items: [], next_cursor: null },
    })),
    {
      topic: "workspace.organization",
      variant,
      payload: {
        revision: 1,
        truncated: false,
        assignments: [
          {
            item,
            topic_id: "topic",
            tag_ids: [],
            topic_locked: false,
            tags_locked: false,
          },
        ],
      },
    },
  ]);
  server.use(...bus.handlers);
  const requests: string[] = [];
  const observe = ({ request }: { request: Request }) =>
    requests.push(new URL(request.url).pathname);
  server.events.on("request:start", observe);
  const store = setUpStore({
    config: { host: "web", engineServed: true, lspPort: 8001, themeProps: {} },
  });
  onTestFinished(() => {
    store.dispatch(stopEventBus());
    bus.close();
    server.events.removeListener("request:start", observe);
    vi.useRealTimers();
  });
  const wrapper = ({ children }: { children: React.ReactNode }) => (
    <Provider store={store}>{children}</Provider>
  );
  vi.useFakeTimers({
    toFake: [
      "setTimeout",
      "clearTimeout",
      "setInterval",
      "clearInterval",
      "Date",
    ],
  });
  const hook = renderHook(
    () => ({
      work: useGetWorkQuery({ endpoint: "fixture" }),
      causal: useGetCausalTraceQuery({
        endpoint: "fixture",
        root: causalPageFixture.root,
      }),
      attention: useGetAttentionQueueQuery({ endpoint: "fixture" }),
      metrics: useGetMetricsQuery({ endpoint: "fixture" }),
      organization: useOrganizationData(),
    }),
    { wrapper },
  );
  await act(async () => {
    store.dispatch(startEventBus());
    await vi.waitFor(() =>
      expect(
        bus.controls.flatMap((control) => control.replace ?? []),
      ).toHaveLength(7),
    );
    await vi.advanceTimersByTimeAsync(20);
  });
  const expectLoaded = () => {
    expect(hook.result.current.work.data).toEqual(workFixture);
    expect(hook.result.current.causal.data).toEqual(causalPageFixture);
    expect(hook.result.current.attention.data?.outstanding).toBe(0);
    expect(hook.result.current.metrics.data?.total).toBe(0);
    expect(
      hook.result.current.organization.byKey.get("chat:fixture-chat")?.topic_id,
    ).toBe("topic");
  };
  expectLoaded();
  const connected = requests.length;
  for (let n = 0; n < 21; n++) {
    await act(async () => {
      bus.heartbeat();
      window.dispatchEvent(new Event("focus"));
      document.dispatchEvent(new Event("visibilitychange"));
      await vi.advanceTimersByTimeAsync(15_000);
    });
  }
  expectLoaded();
  expect(requests).toHaveLength(connected);
  expect(bus.requests).toHaveLength(1);
  expect(
    requests.every(
      (path) => path === "/v1/event-bus" || path === "/v1/event-bus/control",
    ),
  ).toBe(true);
  await act(async () => {
    bus.topicError("workspace.organization", "revoked", variant);
    await Promise.resolve();
  });
  expect(hook.result.current.organization.error).toBe(true);
  expect(hook.result.current.organization.byKey.size).toBe(0);
  expect(
    hook.result.current.organization.assignments.currentData,
  ).toBeUndefined();
});
