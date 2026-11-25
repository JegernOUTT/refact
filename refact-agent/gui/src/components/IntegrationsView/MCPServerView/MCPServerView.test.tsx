import { createHash } from "node:crypto";
import { setUpStore, type AppStore } from "../../../app/store";
import {
  topicKeyId,
  type Topic,
} from "../../../services/refact/eventBus/protocol";
import {
  busProjectionReceived,
  eventBusSlice,
} from "../../../services/refact/eventBus/store";
import { act as testingAct } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import type { act as reactAct } from "react-dom/test-utils";
import { expect, test, vi } from "vitest";
import { updateConfig } from "../../../features/Config/configSlice";
import {
  connectionSlice,
  setBackendStatus,
} from "../../../features/Connection";
import type { Integration } from "../../../services/refact/integrations";
import type { MCPServerSummary } from "../../../services/refact/mcpServerInfo";
import { server } from "../../../utils/mockServer";
import { fireEvent, render, screen, waitFor } from "../../../utils/test-utils";
import { IntegrationForm } from "../IntegrationForm/IntegrationForm";
import { MCPServerView } from "./MCPServerView";

const act = testingAct as typeof reactAct;
const ENGINE = "http://mcp.test";
const NEXT_ENGINE = "http://next-mcp.test";
const FIRST = "/settings/mcp_first.yaml";
const SECOND = "/settings/mcp_second.yaml";
const CANONICAL_SECOND = "/canonical/settings/mcp_second.yaml";
const preloadedState = {
  connection: connectionSlice.reducer(
    undefined,
    setBackendStatus({ status: "online" }),
  ),
  config: {
    host: "vscode" as const,
    lspPort: 1,
    lspUrl: ENGINE,
    apiKey: "test-key",
    themeProps: {},
  },
};

function deferred() {
  let release: () => void = () => undefined;
  const promise = new Promise<void>((resolve) => {
    release = resolve;
  });
  return { promise, release };
}

function serverInfo(path: string | null, name: string) {
  return HttpResponse.json({
    config_path: path,
    server_name: name,
    status: { status: "connected" },
    auth_status: "not_applicable",
    tools: [],
    resources: [],
    prompts: [],
    capabilities: {
      tools: true,
      resources: true,
      prompts: true,
      sampling: false,
    },
  });
}

function summary(
  config_path: string,
  overrides: Partial<MCPServerSummary> = {},
): MCPServerSummary {
  return {
    config_path,
    status: { status: "connected" },
    auth_status: "not_applicable",
    tool_count: 2,
    resource_count: 1,
    prompt_count: 1,
    details_revision: 1,
    logs_revision: 1,
    ...overrides,
  };
}

function publish(
  store: AppStore,
  topic: Topic,
  payload: unknown,
  resource_id?: string,
) {
  const scope = {
    kind: "project" as const,
    project_id: "mcp-fixture",
    ...(resource_id && { resource_id }),
  };
  act(() => {
    store.dispatch(
      eventBusSlice.actions.helloReceived({
        kind: "worker",
        project_id: scope.project_id,
        instance_id: "mcp-worker",
      }),
    );
    store.dispatch(
      busProjectionReceived({
        id: topicKeyId({ topic, scope }),
        projection: {
          ready: true,
          frame: {
            v: 1,
            topic,
            scope,
            epoch: "mcp-fixture",
            seq: "1",
            subscription_revision: 1,
            type: "snapshot",
            payload,
          },
        },
      }),
    );
  });
}

function publishServers(store: AppStore, ...servers: MCPServerSummary[]) {
  publish(store, "mcp.status", { servers });
}

function button(name: string) {
  return screen.getByRole("button", { name });
}

async function openLogs() {
  fireEvent.click(button("Logs"));
  fireEvent.click(button("Load logs"));
  await screen.findByText("No MCP logs yet.");
}

function form(integrationPath: string) {
  return (
    <IntegrationForm
      integrationPath={integrationPath}
      isApplying={false}
      isDisabled={false}
      isDeletingIntegration={false}
      handleSubmit={vi.fn()}
      handleDeleteIntegration={vi.fn()}
      onSchema={vi.fn()}
      onValues={vi.fn()}
      handleUpdateFormField={vi.fn()}
      formValues={{}}
    />
  );
}

function integration(path: string, name: string): Integration {
  return {
    project_path: "",
    integr_name: name,
    integr_config_path: path,
    integr_schema: {
      fields: {},
      available: { on_your_laptop: true, when_isolated: true },
      confirmation: { ask_user_default: [], deny_default: [] },
    },
    integr_values: {},
    error_log: [],
  };
}

test("diagnostics follow the selected form and post the authoritative session path", async () => {
  const nextSelection = deferred();
  const detail = vi.fn();
  const logs = vi.fn();
  server.use(
    http.post(`${ENGINE}/v1/integration-get`, async ({ request }) => {
      const body = (await request.json()) as { integr_config_path: string };
      if (body.integr_config_path === SECOND) {
        await nextSelection.promise;
        return HttpResponse.json(integration(CANONICAL_SECOND, "mcp_second"));
      }
      return HttpResponse.json(integration(FIRST, "mcp_first"));
    }),
    http.post(`${ENGINE}/v1/mcp/server/detail`, async ({ request }) => {
      const { config_path } = (await request.json()) as { config_path: string };
      detail(config_path);
      return serverInfo(
        config_path,
        config_path === FIRST ? "First server" : "Second server",
      );
    }),
    http.post(`${ENGINE}/v1/integrations-mcp-logs`, async ({ request }) => {
      logs(await request.json());
      return HttpResponse.json({ logs: [] });
    }),
  );
  const store = setUpStore(preloadedState);
  publishServers(store, summary(FIRST), summary(CANONICAL_SECOND));
  const { rerender } = render(form(FIRST), { store });
  try {
    await screen.findByRole("button", { name: "Load server details" });
    expect(detail).not.toHaveBeenCalled();
    fireEvent.click(button("Load server details"));
    await screen.findByRole("heading", { name: "First server" });
    rerender(form(SECOND));
    expect(screen.queryByRole("heading", { name: "First server" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Reconnect" })).toBeNull();
    nextSelection.release();
    await screen.findByRole("button", { name: "Load server details" });
    expect(detail.mock.calls).toEqual([[FIRST]]);
    fireEvent.click(button("Load server details"));
    await screen.findByRole("heading", { name: "Second server" });
    expect(detail.mock.calls).toEqual([[FIRST], [CANONICAL_SECOND]]);
    expect(logs).not.toHaveBeenCalled();
    await openLogs();
    expect(logs.mock.calls).toEqual([[{ config_path: CANONICAL_SECOND }]]);
  } finally {
    nextSelection.release();
  }
});

const alias = "/settings/mcp_shared.yaml";

test.each([NEXT_ENGINE, ENGINE])(
  "late old-attachment editor response cannot authorize logs after switching to %s",
  async (nextOrigin) => {
    const firstRead = deferred();
    const secondRead = deferred();
    const paths = ["/old/mcp_old.yaml", "/new/mcp_new.yaml"];
    const lookup = vi.fn();
    const logs = vi.fn();
    server.use(
      http.post("*/v1/integration-get", async ({ request }) => {
        lookup(
          new URL(request.url).origin,
          await request.json(),
          request.headers.get("Authorization"),
        );
        const isFirst = lookup.mock.calls.length === 1;
        await (isFirst ? firstRead : secondRead).promise;
        return HttpResponse.json(
          integration(paths[isFirst ? 0 : 1], "mcp_fixture"),
        );
      }),
      http.post("*/v1/integrations-mcp-logs", async ({ request }) => {
        logs(
          new URL(request.url).origin,
          await request.json(),
          request.headers.get("Authorization"),
        );
        return HttpResponse.json({ logs: [] });
      }),
    );
    const store = setUpStore(preloadedState);
    publishServers(store, summary(paths[0]));
    const { unmount } = render(form(alias), { store });
    const expectNoControls = () => {
      for (const name of ["Logs", "Load logs", "Reconnect", "Apply"]) {
        expect(screen.queryByRole("button", { name })).toBeNull();
      }
      expect(logs).not.toHaveBeenCalled();
    };
    try {
      await waitFor(() => expect(lookup).toHaveBeenCalledTimes(1));
      if (nextOrigin === ENGINE) {
        unmount();
        store.dispatch(updateConfig({ lspUrl: NEXT_ENGINE }));
        store.dispatch(updateConfig({ lspUrl: ENGINE, apiKey: "next-key" }));
        publishServers(store, summary(paths[1]));
        render(form(alias), { store });
      } else {
        act(() => {
          store.dispatch(
            updateConfig({ lspUrl: nextOrigin, apiKey: "next-key" }),
          );
          publishServers(store, summary(paths[1]));
        });
      }
      await waitFor(() => expect(lookup).toHaveBeenCalledTimes(2));
      act(() => {
        firstRead.release();
      });
      expectNoControls();
      secondRead.release();
      await screen.findByRole("button", { name: "Logs" });
      await openLogs();
      expect(lookup.mock.calls).toEqual([
        [ENGINE, { integr_config_path: alias }, "Bearer test-key"],
        [nextOrigin, { integr_config_path: alias }, "Bearer next-key"],
      ]);
      expect(logs.mock.calls).toEqual([
        [nextOrigin, { config_path: paths[1] }, "Bearer next-key"],
      ]);
    } finally {
      firstRead.release();
      secondRead.release();
    }
  },
);

test("status drives summaries and progress with no reads; revision changes mark private snapshots stale", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  const requests = vi.fn();
  let statusRevision = 1;
  server.use(
    http.all(`${ENGINE}/v1/*`, async ({ request }) => {
      const path = new URL(request.url).pathname;
      requests(
        path,
        request.method,
        request.method === "POST" && (await request.json()),
        request.headers.get("Authorization"),
      );
      if (path === "/v1/mcp/server/detail")
        return serverInfo(FIRST, `Private server ${statusRevision}`);
      if (path === "/v1/integrations-mcp-logs")
        return HttpResponse.json({ logs: ["Private logs"] });
      return new HttpResponse(null, { status: 500 });
    }),
  );
  const { store } = render(
    <MCPServerView configPath={FIRST} integrName="mcp_first" />,
    { preloadedState },
  );
  try {
    publishServers(
      store,
      summary(FIRST, {
        active_progress: [
          { token: "task-1", progress: 2, total: 4, updated_at_ms: 10 },
        ],
      }),
    );
    expect(
      screen.getByLabelText("MCP connection status: connected"),
    ).toBeInTheDocument();
    expect(button("Tools (2)")).toBeInTheDocument();
    expect(screen.getByRole("progressbar")).toHaveAttribute(
      "aria-valuenow",
      "50",
    );
    expect(button("Logs")).toHaveAttribute("aria-expanded", "false");
    fireEvent.click(button("Logs"));
    expect(button("Load logs")).toBeEnabled();
    expect(requests).not.toHaveBeenCalled();
    fireEvent.click(button("Load server details"));
    await screen.findByRole("heading", { name: "Private server 1" });
    fireEvent.click(button("Load logs"));
    await screen.findByText("Private logs");
    statusRevision = 2;
    publishServers(
      store,
      summary(FIRST, {
        status: { status: "reconnecting", attempt: 2 },
        details_revision: 2,
        logs_revision: 2,
      }),
    );
    expect(
      screen.getByLabelText("MCP connection status: reconnecting"),
    ).toBeInTheDocument();
    expect(screen.getByText("Attempt 2")).toBeInTheDocument();
    expect(screen.getByText(/Server details changed/)).toBeInTheDocument();
    expect(
      screen.getByText(/New log entries may be available/),
    ).toBeInTheDocument();
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
      document.dispatchEvent(new Event("visibilitychange"));
      window.dispatchEvent(new Event("online"));
      await vi.advanceTimersByTimeAsync(6500);
    });
    expect(requests.mock.calls).toEqual([
      [
        "/v1/mcp/server/detail",
        "POST",
        { config_path: FIRST },
        "Bearer test-key",
      ],
      [
        "/v1/integrations-mcp-logs",
        "POST",
        { config_path: FIRST },
        "Bearer test-key",
      ],
    ]);
    fireEvent.click(button("Reload server details"));
    await screen.findByRole("heading", { name: "Private server 2" });
    expect(
      screen.queryByText(/Server details changed/),
    ).not.toBeInTheDocument();
    publishServers(store);
    expect(screen.queryByText("Private logs")).not.toBeInTheDocument();
    expect(screen.queryByText("Private server 2")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Logs" })).toBeNull();
    publishServers(store, summary(FIRST));
    expect(button("Logs")).toHaveAttribute("aria-expanded", "false");
    expect(button("Load server details")).toBeEnabled();
  } finally {
    vi.useRealTimers();
  }
});

test("OAuth uses the configured catalog resource without browser crypto and completion does not reconnect", async () => {
  const path = "/settings/mcp_🐸.yaml";
  const resourceId = createHash("sha256").update(path, "utf8").digest("hex");
  const requests = vi.fn();
  const open = vi.spyOn(window, "open").mockImplementation(() => null);
  vi.stubGlobal("crypto", undefined);
  server.use(
    http.post(`${ENGINE}/v1/mcp/oauth/start`, () => {
      requests("start");
      return HttpResponse.json({
        session_id: "test-session",
        authorize_url: "https://example.com/oauth",
      });
    }),
    http.all(`${ENGINE}/v1/*`, ({ request }) => {
      requests(new URL(request.url).pathname);
      return new HttpResponse(null, { status: 500 });
    }),
  );
  const { store } = render(
    <MCPServerView configPath={path} integrName="mcp_first" />,
    { preloadedState },
  );
  try {
    publishServers(
      store,
      summary(path, {
        auth_status: "needs_login",
        status: { status: "needs_auth" },
      }),
    );
    publish(store, "integrations.catalog", {
      integrations: [
        {
          integr_config_path: `${path}.wrong`,
          oauth_resource_id: "0".repeat(64),
        },
        { integr_config_path: path, oauth_resource_id: resourceId },
      ],
      project_configs: [],
      truncated: false,
    });
    const oauth = {
      auth_type: "oauth2_pkce",
      authenticated: false,
      expires_at: 0,
      needs_login: true,
      oauth_available: true,
    };
    publish(
      store,
      "mcp.oauth",
      { ...oauth, authenticated: true },
      "0".repeat(64),
    );
    publish(store, "mcp.oauth", oauth, resourceId);
    fireEvent.click(
      await screen.findByRole("button", { name: "Login with OAuth" }),
    );
    await screen.findByText("Waiting for authorization...");
    publish(
      store,
      "mcp.oauth",
      { ...oauth, authenticated: true, needs_login: false },
      resourceId,
    );
    expect(await screen.findByLabelText("Authenticated")).toBeInTheDocument();
    expect(screen.queryByText("Waiting for authorization...")).toBeNull();
    expect(requests.mock.calls).toEqual([["start"]]);
  } finally {
    open.mockRestore();
    vi.unstubAllGlobals();
  }
});
