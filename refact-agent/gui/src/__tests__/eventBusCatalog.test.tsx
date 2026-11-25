import type { act as DomAct } from "react-dom/test-utils";
import { act as rtlAct } from "@testing-library/react";
import { cleanup, renderHook } from "@testing-library/react";
import { setupListeners } from "@reduxjs/toolkit/query";
import { http, HttpResponse } from "msw";
import { type PropsWithChildren } from "react";
import { Provider } from "react-redux";
import { afterEach, expect, it, vi } from "vitest";
import { catalogEventBus } from "../__fixtures__/catalogEventBus";
import { setUpStore } from "../app/store";
import { useGetCapsQuery } from "../hooks/useGetCapsQuery";
import { useGetPing } from "../hooks/useGetPing";
import { useGetPromptsQuery } from "../hooks/useGetPromptsQuery";
import { useGetConfiguredProvidersQuery } from "../hooks/useProvidersQuery";
import { useSkillsStatus } from "../hooks/useSkillsStatus";
import { useGetChatModesQuery } from "../services/refact/chatModes";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import { useProviderUsage } from "../services/refact/providerUsage";
import { type ProviderQuotaSnapshot } from "../services/refact/providers";
import { useIndexingStatus } from "../services/refact/ragStatus";
import { server } from "../utils/mockServer";

const act = rtlAct as typeof DomAct;

const quota: ProviderQuotaSnapshot = {
  provider_name: "fixture",
  base_provider: "fixture",
  source: "account",
  available: true,
  fetched_at: "2026-07-07T10:00:00Z",
  stale: false,
  windows: [],
  facts: [],
};

const stops: (() => void)[] = [];
afterEach(() => {
  for (const stop of stops.splice(0)) stop();
  cleanup();
  vi.useRealTimers();
});

it("shares projections without issuing idle, focus, reconnect or visibility requests", async () => {
  vi.useFakeTimers({
    toFake: [
      "setTimeout",
      "clearTimeout",
      "setInterval",
      "clearInterval",
      "Date",
    ],
  });
  const bus = catalogEventBus({
    "provider.quota": { quotas: [quota], truncated: false },
  });
  const passive: string[] = [];
  const refresh: unknown[] = [];
  server.use(
    ...[
      "ping",
      "caps",
      "chat-modes",
      "client-state/subscribe",
      "customization",
      "providers",
      "providers/quotas",
      "providers/fixture/quota",
      "chats/chat-fixture/skills-status",
    ].map((path) =>
      http.get(`*/v1/${path}`, () => {
        passive.push(path);
        return HttpResponse.json({});
      }),
    ),
    http.post("*/v1/providers/quotas/refresh", async ({ request }) => {
      refresh.push(await request.json());
      expect(request.headers.get("Authorization")).toBe("Bearer test");
      return HttpResponse.json({ accepted: true }, { status: 202 });
    }),
  );
  const store = setUpStore({
    config: {
      host: "web",
      lspUrl: "http://127.0.0.1:8313",
      lspPort: 8313,
      apiKey: "test",
      themeProps: {},
    },
  });
  stops.push(setupListeners(store.dispatch));
  stops.push(() => {
    store.dispatch(stopEventBus());
  });
  const wrapper = ({ children }: PropsWithChildren) => (
    <Provider store={store}>{children}</Provider>
  );
  const { result } = renderHook(
    () => ({
      caps: useGetCapsQuery(),
      health: useGetPing(),
      modes: useGetChatModesQuery(),
      customization: useGetPromptsQuery(),
      providers: useGetConfiguredProvidersQuery(),
      indexing: useIndexingStatus(),
      skills: useSkillsStatus("chat-fixture"),
      usage: useProviderUsage("fixture"),
    }),
    { wrapper },
  );
  act(() => {
    store.dispatch(startEventBus());
  });
  await vi.waitFor(() =>
    expect(result.current.usage.data?.quota).toEqual(quota),
  );
  expect(result.current.caps.data?.caps_version).toBe(1);
  expect(result.current.modes.data).toEqual({ modes: [] });
  expect(result.current.customization.data).toEqual({});
  expect(result.current.providers.data?.providers[0].status).toBe("active");
  expect(result.current.indexing.status).toBe("ready");
  expect(result.current.skills.activeSkill).toBe("rust");
  expect(store.getState().connection.backendStatus).toBe("online");
  expect(bus.opens).toHaveLength(1);
  expect(bus.controls).toHaveLength(1);
  expect(bus.controls[0].replace?.map(({ topic }) => topic).sort()).toEqual([
    "catalog.caps",
    "catalog.customization",
    "catalog.modes",
    "chat.skills",
    "provider.catalog",
    "provider.quota",
    "worker.health",
    "workspace.indexing",
  ]);

  for (let i = 0; i < 21; ++i) {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(15_000);
      bus.heartbeat();
    });
  }
  await act(async () => {
    window.dispatchEvent(new Event("focus"));
    window.dispatchEvent(new Event("online"));
    document.dispatchEvent(new Event("visibilitychange"));
    await vi.advanceTimersByTimeAsync(50);
  });
  expect(bus.opens).toHaveLength(1);
  expect(bus.controls).toHaveLength(1);
  expect(passive).toEqual([]);
  expect(refresh).toEqual([]);

  act(() => {
    result.current.usage.onRefresh?.();
    result.current.usage.onRefresh?.();
  });
  await vi.waitFor(() =>
    expect(refresh).toEqual([{ provider_name: "fixture" }]),
  );
  expect(result.current.usage.data?.quota).toEqual(quota);
  await act(async () => {
    await Promise.resolve();
    bus.update("provider.quota", {
      quotas: [{ ...quota, stale: true }],
      truncated: false,
    });
    bus.update("chat.skills", {
      skills_available: 2,
      skills_included: [],
      skills_enabled: true,
      active_skill: null,
    });
    bus.update("worker.health", { state: "offline", instance_id: null });
  });
  await vi.waitFor(() =>
    expect(store.getState().connection.backendStatus).toBe("offline"),
  );
  expect(result.current.usage.data?.quota.stale).toBe(true);
  expect(result.current.skills).toMatchObject({
    status: "ready",
    activeSkill: null,
    skillsAvailable: 2,
  });
  expect(result.current.health.data).toBeUndefined();
  expect(bus.opens).toHaveLength(1);
  expect(bus.controls).toHaveLength(1);
  expect(passive).toEqual([]);
});
