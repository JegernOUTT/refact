import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";
import { useMemo } from "react";

import type { RootState } from "../../app/store";
import { useAppSelector } from "../../hooks/useAppSelector";
import type { EngineApiConfig } from "./apiUrl";
import { useBusProjection } from "./eventBus/store";

const DEFAULT_DAEMON_PORT = 8488;

export type EngineUpdatePreview = {
  daemon_version: string;
  approval: string | null;
  blocked: string | null;
  candidate:
    | {
        source: "release";
        version: string;
        prerelease: boolean;
        host_target: string;
        platforms: { target: string; available: boolean }[];
      }
    | {
        source: "local";
        build: { version: string; source_sha: string; target: string };
        sha256: string;
      };
};

type EngineUpdateResult = { installed: boolean; engine: { version: string } };

export type EngineRow = {
  id: string;
  kind: "managed" | "attached";
  label: string;
  project_id: string | null;
  root: string | null;
  state: string;
  instance_id: string | null;
  http_port: number | null;
  observe_only: boolean;
  log_stream: boolean;
  logs_unavailable_reason: string | null;
  observed_at_ms: number | null;
  error: string | null;
};
export type EnginesSnapshot = {
  schema_version: 1;
  engines: EngineRow[];
};
export type LiveChat = {
  id: string;
  title: string;
  mode: string;
  session_state: string;
  paused: boolean;
  project_root: string | null;
  updated_at_ms: number;
  kind: "chat" | "subagent" | "buddy" | "internal";
};
export type LiveChatsSnapshot = {
  schema_version: 1;
  engines: {
    engine_id: string;
    status: "available" | "stopped" | "unavailable" | "unsupported";
    coverage: "loaded_sessions";
    observed_at_ms: number | null;
    error: string | null;
    chats: LiveChat[];
  }[];
};

type DaemonIdentity = {
  pid: number;
  version: string;
  executable_sha256?: string | null;
  port: number;
  started_at_ms: number;
};

export type DaemonStatus = DaemonIdentity & {
  uptime_secs: number;
  workers: number;
  cron_pending: Record<string, number>;
};

export type DaemonWorker = {
  project_id: string;
  slug: string;
  root: string;
  root_exists?: boolean;
  pinned: boolean;
  last_active_ms: number | null;
  state: string;
  pid: number | null;
  rss_bytes?: number | null;
  cpu_percent?: number | null;
  uptime_secs?: number | null;
  http_port: number | null;
  lsp_port: number | null;
  lsp_clients: number;
  busy_chats: number;
  exec_running: number;
  live_proxy_streams: number;
  cron_next_fire_ms: number | null;
  idle_deadline_ms: number | null;
  last_status_report_ms: number | null;
  last_error: string | null;
};

export type DaemonWorkersAccess = "visible" | "auth_hidden";

export type DaemonSettingsAccess = "visible" | "auth_hidden";

export type DaemonSettings = {
  bind: string;
  lan_enabled: boolean;
  mdns_enabled: boolean;
  auth_enabled: boolean;
  username: string | null;
  has_username: boolean;
  has_password: boolean;
  hostname_local: string;
  urls: DaemonUrls;
};

export type DaemonUrls = {
  https?: string;
  loopback: string;
  mdns: string;
};

export type DaemonSettingsResponse =
  | { settings: DaemonSettings; access: "visible" }
  | { settings: null; access: "auth_hidden" };

export type DaemonSettingsUpdate = {
  lan_enabled: boolean;
  mdns_enabled: boolean;
  auth_enabled: boolean;
  username?: string;
  password?: string;
};

export type DaemonRelease = {
  version: string;
  published_at: string | null;
  prerelease: boolean;
  url: string | null;
};

export type DaemonUpdateCheck = {
  current_version: string;
  latest_version: string | null;
  update_available: boolean;
  releases: DaemonRelease[];
  checked_at_ms: number;
};

export type DaemonUpdatePhase =
  | "idle"
  | "checking"
  | "downloading"
  | "restarting"
  | "failed";

export type DaemonUpdateStatus = {
  phase: DaemonUpdatePhase;
  detail: string | null;
  target_version: string | null;
  started_at_ms: number | null;
  finished_at_ms: number | null;
};

export type DaemonInfo = {
  status: DaemonStatus;
  workers: DaemonWorker[];
  workersAccess: DaemonWorkersAccess;
};

export type DaemonEvent = {
  seq: string;
  ts_ms: number;
  kind: string;
  project_id: string | null;
  payload: unknown;
};

export type DaemonProjectOpenRequest = {
  root: string;
  client_kind?: string;
};

export type DaemonProjectWorker = {
  project_id: string;
  pid: number | null;
  http_port: number;
  lsp_port: number;
  state: string | { failed: { reason: string } };
  last_error?: string;
};

export type DaemonProjectOpenResponse = {
  project_id: string;
  slug: string;
  root: string;
  pinned: boolean;
  worker: DaemonProjectWorker | null;
  cron_pending: number | null;
};

export type DaemonCronStatus = {
  enabled: boolean;
  jobs: number;
  next_wake_ms: number | null;
};

export type DaemonFolderEntry = {
  name: string;
  has_git: boolean;
};

export type DaemonFolderBrowseResponse = {
  path: string;
  parent: string | null;
  dirs: DaemonFolderEntry[];
  can_open: boolean;
  truncated: boolean;
};

function validPort(port: number | undefined): port is number {
  return (
    port !== undefined && Number.isInteger(port) && port > 0 && port <= 65535
  );
}

export function resolveDaemonBaseUrl(config: EngineApiConfig): string {
  if (
    (config.host === "ide" ||
      config.host === "vscode" ||
      config.host === "jetbrains") &&
    validPort(config.daemonPort)
  ) {
    return `http://127.0.0.1:${config.daemonPort}`;
  }
  if (
    config.host === "web" &&
    config.engineServed === true &&
    typeof window !== "undefined"
  ) {
    return window.location.origin;
  }

  const rawLspUrl = config.lspUrl?.trim();
  if (rawLspUrl) {
    try {
      const base =
        typeof window !== "undefined" ? window.location.origin : undefined;
      const url = base ? new URL(rawLspUrl, base) : new URL(rawLspUrl);
      if (url.protocol === "http:" || url.protocol === "https:") {
        return url.origin;
      }
    } catch {
      return `http://127.0.0.1:${
        validPort(config.lspPort) ? config.lspPort : DEFAULT_DAEMON_PORT
      }`;
    }
  }

  const port = validPort(config.lspPort) ? config.lspPort : DEFAULT_DAEMON_PORT;
  return `http://127.0.0.1:${port}`;
}

export function resolveDaemonLogsUrl(
  config: EngineApiConfig,
  projectId: string | null,
  tail: number,
): string {
  const params = new URLSearchParams({ tail: String(tail) });
  if (projectId) params.set("project_id", projectId);
  return `${resolveDaemonBaseUrl(config)}/daemon/v1/logs?${params.toString()}`;
}

export function projectApiUrl(
  daemonBase: string,
  projectId: string,
  path: string,
): string {
  const base = daemonBase.replace(/\/+$/, "");
  const suffix = path.startsWith("/") ? path : `/${path}`;
  return `${base}/p/${encodeURIComponent(projectId)}/v1${suffix}`;
}

export function selectConnectedDaemonInstance(state: RootState) {
  const { config, eventBus } = state;
  const { identity } = eventBus;
  return config.host === "web" &&
    config.surface === "dashboard" &&
    eventBus.status === "connected" &&
    identity?.kind === "daemon" &&
    identity.project_id === undefined
    ? identity.instance_id
    : undefined;
}

function daemonInstanceChanged() {
  return {
    error: {
      status: "CUSTOM_ERROR" as const,
      error: "The daemon connection changed.",
      data: { error: "The daemon connection changed. Try again." },
    },
  };
}

export const daemonApi = createApi({
  reducerPath: "daemon",
  baseQuery: fetchBaseQuery({ timeout: 15_000 }),
  endpoints: (builder) => ({
    attachEngine: builder.mutation<
      EngineRow,
      { host: "127.0.0.1" | "::1"; port: number; label?: string }
    >({
      queryFn: async (body, api, _opts, baseQuery) => {
        const { config } = api.getState() as { config: EngineApiConfig };
        const result = await baseQuery({
          url: `${resolveDaemonBaseUrl(config)}/daemon/v1/engines/attach`,
          method: "POST",
          body,
        });
        return result.error
          ? { error: result.error }
          : { data: result.data as EngineRow };
      },
    }),
    detachEngine: builder.mutation<{ detached: boolean }, string>({
      queryFn: async (id, api, _opts, baseQuery) => {
        const { config } = api.getState() as { config: EngineApiConfig };
        const result = await baseQuery({
          url: `${resolveDaemonBaseUrl(
            config,
          )}/daemon/v1/engines/${encodeURIComponent(id)}`,
          method: "DELETE",
        });
        return result.error
          ? { error: result.error }
          : { data: result.data as { detached: boolean } };
      },
    }),

    openProject: builder.mutation<
      DaemonProjectOpenResponse,
      DaemonProjectOpenRequest
    >({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as { config: EngineApiConfig };
        const result = await baseQuery({
          url: `${resolveDaemonBaseUrl(state.config)}/daemon/v1/projects/open`,
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as DaemonProjectOpenResponse };
      },
    }),
    forgetProject: builder.mutation<unknown, string>({
      queryFn: async (projectId, api, _opts, baseQuery) => {
        const state = api.getState() as { config: EngineApiConfig };
        const result = await baseQuery({
          url: `${resolveDaemonBaseUrl(
            state.config,
          )}/daemon/v1/projects/${encodeURIComponent(projectId)}`,
          method: "DELETE",
        });
        if (result.error) return { error: result.error };
        return { data: result.data };
      },
    }),
    pinProject: builder.mutation<
      unknown,
      { projectId: string; pinned: boolean }
    >({
      queryFn: async ({ projectId, pinned }, api, _opts, baseQuery) => {
        const state = api.getState() as { config: EngineApiConfig };
        const result = await baseQuery({
          url: `${resolveDaemonBaseUrl(
            state.config,
          )}/daemon/v1/projects/${encodeURIComponent(projectId)}/pin`,
          method: "POST",
          body: { pinned },
        });
        if (result.error) return { error: result.error };
        return { data: result.data };
      },
    }),
    restartProject: builder.mutation<DaemonProjectWorker, string>({
      queryFn: async (projectId, api, _opts, baseQuery) => {
        const state = api.getState() as { config: EngineApiConfig };
        const result = await baseQuery({
          url: `${resolveDaemonBaseUrl(
            state.config,
          )}/daemon/v1/projects/${encodeURIComponent(projectId)}/restart`,
          method: "POST",
        });
        if (result.error) return { error: result.error };
        return { data: result.data as DaemonProjectWorker };
      },
    }),
    stopProject: builder.mutation<unknown, string>({
      queryFn: async (projectId, api, _opts, baseQuery) => {
        const state = api.getState() as { config: EngineApiConfig };
        const result = await baseQuery({
          url: `${resolveDaemonBaseUrl(
            state.config,
          )}/daemon/v1/projects/${encodeURIComponent(projectId)}/stop`,
          method: "POST",
        });
        if (result.error) return { error: result.error };
        return { data: result.data };
      },
    }),
    browseFolders: builder.mutation<
      DaemonFolderBrowseResponse,
      { path?: string }
    >({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as { config: EngineApiConfig };
        const result = await baseQuery({
          url: `${resolveDaemonBaseUrl(state.config)}/daemon/v1/fs/browse`,
          method: "POST",
          body,
        });
        if (result.error) return { error: result.error };
        return { data: result.data as DaemonFolderBrowseResponse };
      },
    }),
    updateDaemonSettings: builder.mutation<
      { success: boolean; restarting: boolean },
      DaemonSettingsUpdate
    >({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as { config: EngineApiConfig };
        const root = resolveDaemonBaseUrl(state.config);
        const result = await baseQuery({
          url: `${root}/daemon/v1/settings`,
          method: "POST",
          body,
        });

        if (result.error) return { error: result.error };

        return {
          data: result.data as { success: boolean; restarting: boolean },
        };
      },
    }),
    restartDaemon: builder.mutation<
      { success: boolean; restarting: boolean },
      { instance: string }
    >({
      queryFn: async ({ instance }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        if (selectConnectedDaemonInstance(state) !== instance)
          return daemonInstanceChanged();
        const root = resolveDaemonBaseUrl(state.config);
        const result = await baseQuery({
          url: `${root}/daemon/v1/restart`,
          method: "POST",
        });

        if (result.error) return { error: result.error };

        return {
          data: result.data as { success: boolean; restarting: boolean },
        };
      },
    }),
    shutdownDaemon: builder.mutation<unknown, { reason: string }>({
      queryFn: async (body, api, _opts, baseQuery) => {
        const state = api.getState() as { config: EngineApiConfig };
        const root = resolveDaemonBaseUrl(state.config);
        const result = await baseQuery({
          url: `${root}/daemon/v1/shutdown`,
          method: "POST",
          body,
        });

        if (result.error) return { error: result.error };

        return { data: result.data };
      },
    }),
    checkDaemonUpdate: builder.query<DaemonUpdateCheck, { instance: string }>({
      queryFn: async ({ instance }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        if (selectConnectedDaemonInstance(state) !== instance)
          return daemonInstanceChanged();
        const root = resolveDaemonBaseUrl(state.config);
        const result = await baseQuery({
          url: `${root}/daemon/v1/update/check?refresh=true`,
        });

        if (result.error) return { error: result.error };

        return { data: result.data as DaemonUpdateCheck };
      },
    }),
    prepareEngineUpdate: builder.mutation<
      EngineUpdatePreview,
      { instance: string; source: string }
    >({
      queryFn: async ({ instance, source }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        if (selectConnectedDaemonInstance(state) !== instance)
          return daemonInstanceChanged();
        const result = await baseQuery({
          url: `${resolveDaemonBaseUrl(
            state.config,
          )}/daemon/v1/update/engine/prepare`,
          method: "POST",
          body: { source },
          timeout: 130_000,
        });
        return result.error
          ? { error: result.error }
          : { data: result.data as EngineUpdatePreview };
      },
    }),
    confirmEngineUpdate: builder.mutation<
      EngineUpdateResult,
      { instance: string; approval: string }
    >({
      queryFn: async ({ instance, approval }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        if (selectConnectedDaemonInstance(state) !== instance)
          return daemonInstanceChanged();
        const result = await baseQuery({
          url: `${resolveDaemonBaseUrl(
            state.config,
          )}/daemon/v1/update/engine/confirm`,
          method: "POST",
          body: { approval },
          timeout: 180_000,
        });
        return result.error
          ? { error: result.error }
          : { data: result.data as EngineUpdateResult };
      },
    }),
    installDaemonUpdate: builder.mutation<
      { started: boolean; target_version: string | null },
      { instance: string; version?: string }
    >({
      queryFn: async ({ instance, version }, api, _opts, baseQuery) => {
        const state = api.getState() as RootState;
        if (selectConnectedDaemonInstance(state) !== instance)
          return daemonInstanceChanged();
        const root = resolveDaemonBaseUrl(state.config);
        const result = await baseQuery({
          url: `${root}/daemon/v1/update/install`,
          method: "POST",
          body: version ? { version } : {},
        });

        if (result.error) return { error: result.error };

        return {
          data: result.data as {
            started: boolean;
            target_version: string | null;
          },
        };
      },
    }),
  }),
});

export const {
  useAttachEngineMutation,
  useDetachEngineMutation,
  useBrowseFoldersMutation,
  useForgetProjectMutation,
  usePrepareEngineUpdateMutation,
  useConfirmEngineUpdateMutation,
  useInstallDaemonUpdateMutation,
  useLazyCheckDaemonUpdateQuery,
  useOpenProjectMutation,
  usePinProjectMutation,
  useRestartDaemonMutation,
  useRestartProjectMutation,
  useShutdownDaemonMutation,
  useStopProjectMutation,
  useUpdateDaemonSettingsMutation,
} = daemonApi;

export function useDaemonUpdateOffer() {
  const instance = useAppSelector(selectConnectedDaemonInstance);
  const [check, state] = useLazyCheckDaemonUpdateQuery();
  const current =
    instance !== undefined && state.originalArgs?.instance === instance;
  return {
    instance,
    offer: current ? state.currentData : undefined,
    error: current ? state.error : undefined,
    isChecking: current && state.isFetching,
    check: () => {
      if (instance) void check({ instance });
    },
  };
}

type ConsoleProjection = {
  schema_version: 1;
  engines: EngineRow[];
  observations: LiveChatsSnapshot["engines"];
};

function useConsoleProjection() {
  return useBusProjection<ConsoleProjection>({ topic: "daemon.live_chats" });
}

export function useGetEnginesQuery() {
  const query = useConsoleProjection();
  return {
    ...query,
    data: query.data && {
      schema_version: query.data.schema_version,
      engines: query.data.engines,
    },
  };
}

export function useGetLiveChatsQuery(_arg?: undefined) {
  const query = useConsoleProjection();
  return {
    ...query,
    data: query.data && {
      schema_version: query.data.schema_version,
      engines: query.data.observations,
    },
  };
}

type WorkerProjection = Omit<DaemonWorker, "state"> & {
  state: DaemonProjectWorker["state"];
};

export function useListProjectsQuery(_arg?: undefined) {
  const query = useBusProjection<WorkerProjection[]>({
    topic: "daemon.workers",
  });
  const data = useMemo(
    () =>
      query.data?.map(
        (row): DaemonWorker => ({
          ...row,
          state: typeof row.state === "string" ? row.state : "failed",
          last_error:
            typeof row.state === "string"
              ? row.last_error
              : row.state.failed.reason,
        }),
      ),
    [query.data],
  );
  return { ...query, data };
}

export function useGetDaemonIdentityQuery() {
  return useBusProjection<DaemonIdentity>({ topic: "daemon.identity" });
}

export function useGetDaemonInfoQuery() {
  const identity = useGetDaemonIdentityQuery();
  const workers = useListProjectsQuery();
  const authHidden = workers.error?.code === "unauthorized";
  const error = identity.error ?? (authHidden ? undefined : workers.error);
  const data: DaemonInfo | undefined =
    identity.data && (workers.data !== undefined || authHidden)
      ? {
          status: {
            ...identity.data,
            uptime_secs: Math.max(
              0,
              Math.floor((Date.now() - identity.data.started_at_ms) / 1000),
            ),
            workers:
              workers.data?.filter((row) => row.state !== "stopped").length ??
              0,
            cron_pending: Object.fromEntries(
              (workers.data ?? []).flatMap((row) =>
                row.cron_next_fire_ms == null
                  ? []
                  : [
                      [
                        row.slug,
                        Math.max(0, row.cron_next_fire_ms - Date.now()),
                      ],
                    ],
              ),
            ),
          },
          workers: workers.data ?? [],
          workersAccess: authHidden ? "auth_hidden" : "visible",
        }
      : undefined;
  return {
    data,
    error,
    isLoading: identity.isLoading || workers.isLoading,
    isFetching: identity.isFetching || workers.isFetching,
    isSuccess: data !== undefined,
    isError: error !== undefined,
    refetch: () => {
      identity.refetch();
      workers.refetch();
    },
  };
}

export function useGetDaemonSettingsQuery(_arg?: undefined) {
  const query = useBusProjection<DaemonSettings>({ topic: "daemon.settings" });
  const authHidden = query.error?.code === "unauthorized";
  const data = useMemo<DaemonSettingsResponse | undefined>(
    () =>
      authHidden
        ? { settings: null, access: "auth_hidden" }
        : query.data
          ? { settings: query.data, access: "visible" }
          : undefined,
    [authHidden, query.data],
  );
  return {
    ...query,
    data,
    error: authHidden ? undefined : query.error,
    isError: !authHidden && query.isError,
    isSuccess: data !== undefined,
  };
}

export function useGetDaemonUpdateStatusQuery() {
  return useBusProjection<DaemonUpdateStatus>({ topic: "daemon.update" });
}

export function useGetDaemonSchedulerStatusQuery() {
  return useBusProjection<DaemonCronStatus>({ topic: "daemon.scheduler" });
}

export type DaemonLogSnapshot = {
  lines: string[];
  retention_boundary: boolean;
};

export function useDaemonLogProjection(
  projectId: string | null,
  enabled: boolean,
) {
  return useBusProjection<DaemonLogSnapshot>(
    !enabled
      ? undefined
      : projectId
        ? { topic: "project.logs", project_id: projectId }
        : { topic: "daemon.logs" },
  );
}
