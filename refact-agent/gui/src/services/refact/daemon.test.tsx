import { http, HttpResponse } from "msw";
import type { PropsWithChildren } from "react";
import { Provider } from "react-redux";
import { describe, expect, it } from "vitest";

import { daemonEventBus, daemonKey } from "../../__fixtures__/daemonEventBus";
import { setUpStore, type AppStore } from "../../app/store";
import { useDaemonEventsStream } from "../../hooks/useDaemonEventsStream";
import { server } from "../../utils/mockServer";
import { renderHook, waitFor } from "../../utils/test-utils";
import {
  daemonApi,
  projectApiUrl,
  resolveDaemonBaseUrl,
  useGetDaemonInfoQuery,
  useGetDaemonSchedulerStatusQuery,
  useGetEnginesQuery,
  useGetLiveChatsQuery,
} from "./daemon";

const identity = {
  pid: 123,
  version: "1.0.0",
  port: 8488,
  started_at_ms: 1_700_000_000_000,
};

const workers = [
  {
    project_id: "project-1",
    slug: "refact",
    root: "/work/refact",
    pinned: true,
    last_active_ms: 1_700_000_001_000,
    state: "running",
    pid: 456,
    http_port: 8001,
    lsp_port: 8002,
    lsp_clients: 2,
    busy_chats: 1,
    exec_running: 3,
    live_proxy_streams: 4,
    cron_next_fire_ms: 1_000,
    idle_deadline_ms: null,
    last_status_report_ms: 1_700_000_002_000,
    last_error: null,
  },
];

const BASE = "https://daemon.example.test";
const config = {
  host: "web" as const,
  surface: "dashboard" as const,
  lspPort: 8488,
  lspUrl: `${BASE}/p/project-1/v1/ping`,
  themeProps: {},
};
const identityKey = daemonKey("daemon.identity");
const workersKey = daemonKey("daemon.workers");

function provider(store: AppStore) {
  return function Wrapper({ children }: PropsWithChildren) {
    return <Provider store={store}>{children}</Provider>;
  };
}

function recordUnexpectedHttp() {
  const requests: string[] = [];
  server.use(
    http.all("*", ({ request }) => {
      requests.push(`${request.method} ${request.url}`);
      return new HttpResponse(null, { status: 410 });
    }),
  );
  return requests;
}

describe("daemonApi", () => {
  it.each(["vscode", "jetbrains", "ide"] as const)(
    "uses an independent loopback daemonPort for %s while the engine is not ready",
    async (host) => {
      const requested: { method: string; url: string; auth: string | null }[] =
        [];
      server.use(
        http.post(
          "http://127.0.0.1:9495/daemon/v1/fs/browse",
          ({ request }) => {
            requested.push({
              method: request.method,
              url: request.url,
              auth: request.headers.get("Authorization"),
            });
            return HttpResponse.json({
              path: "/work",
              parent: "/",
              dirs: [],
              can_open: true,
              truncated: false,
            });
          },
        ),
      );
      const store = setUpStore({
        config: {
          host,
          daemonPort: 9495,
          backendReady: false,
          connectionStatus: "failed",
          lspPort: 0,
          themeProps: {},
          apiKey: "model-secret",
        },
      });
      const result = await store
        .dispatch(daemonApi.endpoints.browseFolders.initiate({ path: "/work" }))
        .unwrap();
      expect(result.path).toBe("/work");
      expect(requested).toEqual([
        {
          method: "POST",
          url: "http://127.0.0.1:9495/daemon/v1/fs/browse",
          auth: null,
        },
      ]);
      expect(
        resolveDaemonBaseUrl({
          host,
          daemonPort: 9495,
          lspUrl: "https://unused.example/p/project",
        }),
      ).toBe("http://127.0.0.1:9495");
    },
  );

  it.each([0, -1, 65536, NaN, Infinity, 8488.5])(
    "rejects invalid daemon port %s",
    (daemonPort) => {
      expect(
        resolveDaemonBaseUrl({ host: "vscode", daemonPort, lspPort: 0 }),
      ).toBe("http://127.0.0.1:8488");
    },
  );

  it("does not change web URL resolution when daemonPort is supplied", () => {
    expect(
      resolveDaemonBaseUrl({
        host: "web",
        daemonPort: 9495,
        lspUrl: "https://daemon.example/p/project",
      }),
    ).toBe("https://daemon.example");
  });

  it("builds encoded project proxy API URLs", () => {
    expect(
      projectApiUrl(
        "https://daemon.example.test/",
        "project / one",
        "rag-status",
      ),
    ).toBe("https://daemon.example.test/p/project%20%2F%20one/v1/rag-status");
  });

  it("combines daemon-scoped identity and worker projections without sending the model apiKey", async () => {
    const unexpected = recordUnexpectedHttp();
    const bus = daemonEventBus();
    const store = setUpStore({ config: { ...config, apiKey: "model-secret" } });
    bus.snapshot(identityKey, identity);
    bus.snapshot(workersKey, [
      ...workers,
      {
        ...workers[0],
        project_id: "failed-project",
        state: { failed: { reason: "binary missing" } },
        cron_next_fire_ms: null,
      },
      {
        ...workers[0],
        project_id: "stopped-project",
        state: "stopped",
        cron_next_fire_ms: null,
      },
    ]);
    bus.start(store);

    const { result } = renderHook(useGetDaemonInfoQuery, {
      wrapper: provider(store),
    });
    await waitFor(() => expect(result.current.data?.workers).toHaveLength(3));
    expect(result.current.isError).toBe(false);
    expect(result.current.data?.workersAccess).toBe("visible");
    expect(result.current.data?.workers[1]).toMatchObject({
      project_id: "failed-project",
      state: "failed",
      last_error: "binary missing",
    });
    expect(result.current.data?.status).toMatchObject({
      ...identity,
      workers: 2,
      cron_pending: { refact: 0 },
    });
    expect(bus.opens).toHaveLength(1);
    expect(bus.has(identityKey)).toBe(true);
    expect(bus.has(workersKey)).toBe(true);
    expect(
      bus.requests.map((request) => ({
        method: request.method,
        path: new URL(request.url).pathname,
        auth: request.headers.get("Authorization"),
      })),
    ).toEqual([
      { method: "GET", path: "/daemon/v1/event-bus", auth: null },
      { method: "POST", path: "/daemon/v1/event-bus/control", auth: null },
    ]);
    expect(unexpected).toEqual([]);
  });

  it.each(["auth_hidden", "visible"] as const)(
    "distinguishes an empty registry from hidden workers (%s)",
    async (access) => {
      const bus = daemonEventBus();
      const store = setUpStore({ config });
      bus.snapshot(identityKey, identity);
      if (access === "auth_hidden") bus.deny(workersKey);
      else bus.snapshot(workersKey, []);
      bus.start(store);

      const { result } = renderHook(useGetDaemonInfoQuery, {
        wrapper: provider(store),
      });
      await waitFor(() =>
        expect(result.current.data?.workersAccess).toBe(access),
      );
      expect(result.current).toMatchObject({
        data: {
          status: { ...identity, workers: 0, cron_pending: {} },
          workers: [],
        },
        isError: false,
        isLoading: false,
      });
    },
  );

  it("surfaces unavailable workers instead of treating the registry as empty or auth-hidden", async () => {
    const bus = daemonEventBus();
    const store = setUpStore({ config });
    bus.snapshot(identityKey, identity);
    bus.unavailable(workersKey, { code: "unavailable" });
    bus.start(store);

    const { result } = renderHook(useGetDaemonInfoQuery, {
      wrapper: provider(store),
    });
    await waitFor(() => expect(result.current.error?.code).toBe("unavailable"));
    expect(result.current.data).toBeUndefined();
    expect(result.current.isError).toBe(true);
    expect(result.current.isLoading).toBe(false);
  });

  it("uses the lspUrl origin before loopback fallback", () => {
    expect(
      resolveDaemonBaseUrl({
        host: "vscode",
        lspPort: 8488,
        lspUrl: "http://127.0.0.1:8488/p/proj/v1/ping",
      }),
    ).toBe("http://127.0.0.1:8488");
  });

  it("uses same-origin relative lspUrl before loopback fallback", () => {
    expect(
      resolveDaemonBaseUrl({
        host: "web",
        lspPort: 8488,
        lspUrl: "/p/proj/v1/ping",
      }),
    ).toBe(window.location.origin);
  });

  it("uses same-origin when the daemon serves the GUI", () => {
    expect(
      resolveDaemonBaseUrl({
        host: "web",
        engineServed: true,
        lspPort: 8001,
      }),
    ).toBe(window.location.origin);
  });

  it("uses daemon default port when lspPort is not usable", () => {
    expect(resolveDaemonBaseUrl({ host: "vscode", lspPort: 0 })).toBe(
      "http://127.0.0.1:8488",
    );
  });

  it("uses the daemon control-plane endpoint shapes", async () => {
    const requested: { url: string; method: string; body: unknown }[] = [];
    const record = async (request: Request) => {
      const bodyText =
        request.method === "POST" ? await request.clone().text() : "";
      requested.push({
        url: request.url,
        method: request.method,
        body: bodyText ? (JSON.parse(bodyText) as unknown) : undefined,
      });
      return HttpResponse.json({ success: true });
    };
    server.use(
      http.post(
        "https://daemon.example.test/daemon/v1/projects/open",
        ({ request }) => record(request),
      ),
      http.delete(
        "https://daemon.example.test/daemon/v1/projects/:id",
        ({ request }) => record(request),
      ),
      http.post(
        "https://daemon.example.test/daemon/v1/projects/:id/pin",
        ({ request }) => record(request),
      ),
      http.post(
        "https://daemon.example.test/daemon/v1/projects/:id/restart",
        ({ request }) => record(request),
      ),
      http.post(
        "https://daemon.example.test/daemon/v1/projects/:id/stop",
        ({ request }) => record(request),
      ),
      http.post(
        "https://daemon.example.test/daemon/v1/fs/browse",
        ({ request }) => record(request),
      ),
    );
    const store = setUpStore({ config });

    await store.dispatch(
      daemonApi.endpoints.openProject.initiate({ root: "/work/refact" }),
    );
    await store.dispatch(
      daemonApi.endpoints.forgetProject.initiate("project / one"),
    );
    await store.dispatch(
      daemonApi.endpoints.pinProject.initiate({
        projectId: "project / one",
        pinned: true,
      }),
    );
    await store.dispatch(
      daemonApi.endpoints.restartProject.initiate("project / one"),
    );
    await store.dispatch(
      daemonApi.endpoints.stopProject.initiate("project / one"),
    );
    await store.dispatch(
      daemonApi.endpoints.browseFolders.initiate({ path: "/work" }),
    );

    expect(requested).toEqual([
      {
        url: "https://daemon.example.test/daemon/v1/projects/open",
        method: "POST",
        body: { root: "/work/refact" },
      },
      {
        url: "https://daemon.example.test/daemon/v1/projects/project%20%2F%20one",
        method: "DELETE",
        body: undefined,
      },
      {
        url: "https://daemon.example.test/daemon/v1/projects/project%20%2F%20one/pin",
        method: "POST",
        body: { pinned: true },
      },
      {
        url: "https://daemon.example.test/daemon/v1/projects/project%20%2F%20one/restart",
        method: "POST",
        body: undefined,
      },
      {
        url: "https://daemon.example.test/daemon/v1/projects/project%20%2F%20one/stop",
        method: "POST",
        body: undefined,
      },
      {
        url: "https://daemon.example.test/daemon/v1/fs/browse",
        method: "POST",
        body: { path: "/work" },
      },
    ]);
  });

  it("shares one daemon-scoped observation for no-wake console reads and preserves credential-free commands", async () => {
    const unexpected = recordUnexpectedHttp();
    const requests: {
      path: string;
      method: string;
      auth: string | null;
      body?: unknown;
    }[] = [];
    const engine = {
      id: "managed:one",
      kind: "managed",
      label: "Stopped project",
      project_id: "project-1",
      root: "/work/refact",
      state: "stopped",
      instance_id: null,
      http_port: null,
      observe_only: false,
      log_stream: false,
      logs_unavailable_reason: null,
      observed_at_ms: null,
      error: null,
    };
    const observation = {
      engine_id: engine.id,
      status: "stopped",
      coverage: "loaded_sessions",
      observed_at_ms: null,
      error: null,
      chats: [],
    };
    server.use(
      http.post(`${BASE}/daemon/v1/engines/attach`, async ({ request }) => {
        requests.push({
          path: new URL(request.url).pathname,
          method: request.method,
          auth: request.headers.get("Authorization"),
          body: await request.json(),
        });
        return HttpResponse.json({ id: "attached:one" });
      }),
      http.delete(`${BASE}/daemon/v1/engines/:id`, ({ request }) => {
        requests.push({
          path: new URL(request.url).pathname,
          method: request.method,
          auth: request.headers.get("Authorization"),
        });
        return HttpResponse.json({ detached: true });
      }),
    );
    const bus = daemonEventBus();
    const key = daemonKey("daemon.live_chats");
    const store = setUpStore({ config: { ...config, apiKey: "model-secret" } });
    bus.snapshot(key, {
      schema_version: 1,
      engines: [engine],
      observations: [observation],
    });
    bus.start(store);
    const { result } = renderHook(
      () => ({
        engines: useGetEnginesQuery(),
        liveChats: useGetLiveChatsQuery(),
      }),
      { wrapper: provider(store) },
    );
    await waitFor(() => {
      expect(result.current.engines.data).toEqual({
        schema_version: 1,
        engines: [engine],
      });
      expect(result.current.liveChats.data).toEqual({
        schema_version: 1,
        engines: [observation],
      });
    });
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(1);
    expect(bus.controls[0].replace).toEqual([key]);
    expect(requests).toEqual([]);

    await store
      .dispatch(
        daemonApi.endpoints.attachEngine.initiate({
          host: "::1",
          port: 9091,
          label: "IDE",
        }),
      )
      .unwrap();
    await store
      .dispatch(daemonApi.endpoints.detachEngine.initiate("attached:one"))
      .unwrap();
    expect(requests).toEqual([
      {
        path: "/daemon/v1/engines/attach",
        method: "POST",
        auth: null,
        body: { host: "::1", port: 9091, label: "IDE" },
      },
      {
        path: "/daemon/v1/engines/attached%3Aone",
        method: "DELETE",
        auth: null,
      },
    ]);
    expect(bus.controls).toHaveLength(1);
    expect(unexpected).toEqual([]);
  });

  it("reads daemon event and scheduler state from the same feed without HTTP backfill", async () => {
    const unexpected = recordUnexpectedHttp();
    const bus = daemonEventBus();
    const store = setUpStore({ config });
    const eventsKey = daemonKey("daemon.events");
    const schedulerKey = daemonKey("daemon.scheduler");
    const event = {
      seq: "9007199254740993",
      ts_ms: 10,
      kind: "ready",
      project_id: null,
      payload: {},
    };
    const cron = { enabled: true, jobs: 2, next_wake_ms: 3 };
    bus.snapshot(eventsKey, [event]);
    bus.snapshot(schedulerKey, cron);
    bus.start(store);
    const { result } = renderHook(
      () => ({
        events: useDaemonEventsStream().data,
        cron: useGetDaemonSchedulerStatusQuery().data,
      }),
      { wrapper: provider(store) },
    );

    await waitFor(() =>
      expect(result.current).toEqual({ events: [event], cron }),
    );
    expect(bus.opens).toHaveLength(1);
    expect(bus.has(eventsKey)).toBe(true);
    expect(bus.has(schedulerKey)).toBe(true);
    expect(unexpected).toEqual([]);
  });
});
