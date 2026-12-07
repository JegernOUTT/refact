import { act } from "react-dom/test-utils";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { render, screen, waitFor, fireEvent } from "../utils/test-utils";
import { http, HttpResponse } from "msw";
import { integrationsApi } from "../services/refact/integrations";
import { server } from "../utils/mockServer";
import type { AppStore } from "../app/store";
import { topicKeyId, type Topic } from "../services/refact/eventBus/protocol";
import {
  busProjectionReceived,
  eventBusSlice,
} from "../services/refact/eventBus/store";
import { MCPServerView } from "../components/IntegrationsView/MCPServerView";

const openSpy = vi.spyOn(window, "open").mockImplementation(() => null);

const CONFIG_PATH =
  "/home/user/.config/refact/integrations.d/mcp_http_myserver.yaml";

const PRELOADED_STATE = {
  config: {
    apiKey: "test",
    lspPort: 8001,
    themeProps: {},
    host: "vscode" as const,
  },
};

const OAUTH_ID = "b".repeat(64);

function publish(
  store: AppStore,
  topic: Topic,
  payload: unknown,
  resource_id?: string,
) {
  const scope = {
    kind: "project" as const,
    project_id: "mcp-oauth-fixture",
    ...(resource_id && { resource_id }),
  };
  act(() => {
    store.dispatch(
      eventBusSlice.actions.helloReceived({
        kind: "worker",
        project_id: scope.project_id,
        instance_id: "worker-fixture",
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

function publishOAuth(
  store: AppStore,
  overrides: object,
  resourceId = OAUTH_ID,
) {
  publish(
    store,
    "mcp.oauth",
    {
      auth_type: "none",
      authenticated: false,
      expires_at: 0,
      needs_login: false,
      oauth_available: false,
      ...overrides,
    },
    resourceId,
  );
}

function renderStatus(overrides: object) {
  const result = render(
    <MCPServerView configPath={CONFIG_PATH} integrName="http_test" />,
    { preloadedState: PRELOADED_STATE },
  );
  publish(result.store, "mcp.status", {
    servers: [
      {
        config_path: CONFIG_PATH,
        oauth_resource_id: OAUTH_ID,
        status: { status: "connecting" },
        auth_status: "not_applicable",
        tool_count: 0,
        resource_count: 0,
        prompt_count: 0,
        details_revision: 1,
        logs_revision: 1,
      },
    ],
  });
  publishOAuth(result.store, overrides);
  return result;
}

describe("MCPOAuth", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    openSpy.mockImplementation(() => null);
  });

  afterEach(() => {
    openSpy.mockImplementation(() => null);
  });

  test("renders nothing when auth_type is not oauth2_pkce", () => {
    renderStatus({ auth_type: "bearer", authenticated: false });

    expect(
      screen.queryByRole("button", { name: /Login with OAuth/i }),
    ).toBeNull();
    expect(screen.queryByText("Authenticated")).toBeNull();
    expect(screen.queryByText("Not authenticated")).toBeNull();
  });

  test("shows login prompt when auth_type is none but server needs login and oauth is available", async () => {
    renderStatus({
      auth_type: "none",
      authenticated: false,
      needs_login: true,
      oauth_available: true,
    });

    await waitFor(() => {
      expect(screen.getByText(/requires authentication/i)).toBeInTheDocument();
      expect(
        screen.getByRole("button", { name: /Login with OAuth/i }),
      ).toBeInTheDocument();
    });
  });

  test("OAuth discovery and completion use the published resource ID with no HTTP or automatic reconnect", async () => {
    vi.useFakeTimers();
    const requests = vi.fn();
    server.use(
      http.all("*/v1/*", ({ request }) => {
        requests(request.method, request.url);
        return new HttpResponse(null, { status: 500 });
      }),
    );
    try {
      const { store } = renderStatus({ auth_type: "none" });
      expect(
        screen.queryByRole("button", { name: /Login with OAuth/i }),
      ).toBeNull();
      publishOAuth(
        store,
        { needs_login: true, oauth_available: true },
        "a".repeat(64),
      );
      expect(
        screen.queryByRole("button", { name: /Login with OAuth/i }),
      ).toBeNull();
      publishOAuth(store, { needs_login: true, oauth_available: true });
      expect(
        screen.getByRole("button", { name: /Login with OAuth/i }),
      ).toBeInTheDocument();
      publishOAuth(store, {
        auth_type: "oauth2_pkce",
        authenticated: true,
        expires_at: Date.now() + 3600000,
      });
      expect(screen.getByText("Authenticated")).toBeInTheDocument();
      await act(async () => {
        window.dispatchEvent(new Event("focus"));
        await vi.advanceTimersByTimeAsync(7000);
      });
      expect(requests).not.toHaveBeenCalled();
      expect(openSpy).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  test("renders nothing when server needs login but oauth is not available", () => {
    renderStatus({
      auth_type: "none",
      authenticated: false,
      needs_login: true,
      oauth_available: false,
    });

    expect(
      screen.queryByRole("button", { name: /Login with OAuth/i }),
    ).toBeNull();
    expect(screen.queryByText(/requires authentication/i)).toBeNull();
    expect(screen.queryByText("Not authenticated")).toBeNull();
  });

  test("login click starts oauth flow when auth_type is none", async () => {
    server.use(
      http.post("*/v1/mcp/oauth/start", () => {
        return HttpResponse.json({
          session_id: "s1",
          authorize_url: "https://auth.example.com/authorize?state=x",
        });
      }),
    );

    const { user } = renderStatus({
      auth_type: "none",
      authenticated: false,
      needs_login: true,
      oauth_available: true,
    });

    await waitFor(() => {
      expect(
        screen.getByRole("button", { name: /Login with OAuth/i }),
      ).toBeInTheDocument();
    });

    await user.click(screen.getByRole("button", { name: /Login with OAuth/i }));

    await waitFor(() => {
      expect(
        screen.getByText("Waiting for authorization..."),
      ).toBeInTheDocument();
    });
  });

  test("shows not authenticated badge when auth_type is oauth2_pkce and not authenticated", async () => {
    renderStatus({ auth_type: "oauth2_pkce", authenticated: false });

    await waitFor(() => {
      expect(screen.getByText("Not authenticated")).toBeInTheDocument();
    });
  });

  test("shows waiting state after login click", async () => {
    server.use(
      http.post("*/v1/mcp/oauth/start", () => {
        return HttpResponse.json({
          session_id: "test-session-123",
          authorize_url:
            "https://auth.example.com/authorize?code_challenge=abc",
        });
      }),
    );

    const { user } = renderStatus({
      auth_type: "oauth2_pkce",
      authenticated: false,
    });

    await waitFor(() => {
      expect(
        screen.getByRole("button", { name: /Login with OAuth/i }),
      ).toBeInTheDocument();
    });

    await user.click(screen.getByRole("button", { name: /Login with OAuth/i }));

    await waitFor(() => {
      expect(
        screen.getByText("Waiting for authorization..."),
      ).toBeInTheDocument();
    });
  });

  test("shows authenticated state with logout button", async () => {
    renderStatus({
      auth_type: "oauth2_pkce",
      authenticated: true,
      expires_at: Date.now() + 3600000,
    });

    await waitFor(() => {
      expect(screen.getByText("Authenticated")).toBeInTheDocument();
      expect(
        screen.getByRole("button", { name: /Logout/i }),
      ).toBeInTheDocument();
    });
  });

  test("shows session expired badge when expires_at is in the past", async () => {
    renderStatus({
      auth_type: "oauth2_pkce",
      authenticated: false,
      expires_at: Date.now() - 10000,
    });

    await waitFor(() => {
      expect(screen.getByText("Session expired")).toBeInTheDocument();
      expect(
        screen.getByText(/Session expired, please re-login/i),
      ).toBeInTheDocument();
    });
  });

  test.each([
    ["test-auth-code", { code: "test-auth-code" }],
    [
      "http://127.0.0.1:8001/v1/mcp/oauth/callback?code=fixture&state=state&iss=https%3A%2F%2Fauth.example.com",
      {
        callback_url:
          "http://127.0.0.1:8001/v1/mcp/oauth/callback?code=fixture&state=state&iss=https%3A%2F%2Fauth.example.com",
      },
    ],
  ])(
    "submits MCP sign-in input without dropping callback fields: %s",
    async (input, body) => {
      const exchange = vi.fn(async ({ request }: { request: Request }) => {
        expect(await request.json()).toEqual({
          session_id: "test-session-456",
          ...body,
        });
        return HttpResponse.json({ success: true });
      });
      server.use(
        http.post("*/v1/mcp/oauth/start", () =>
          HttpResponse.json({
            session_id: "test-session-456",
            authorize_url: "https://auth.example.com/authorize",
          }),
        ),
        http.post("*/v1/mcp/oauth/exchange", exchange),
      );
      const { user } = renderStatus({
        auth_type: "oauth2_pkce",
        authenticated: false,
      });
      await user.click(
        await screen.findByRole("button", { name: /Login with OAuth/i }),
      );
      const recovery = await screen.findByText("Sign-in didn't finish?");
      expect(recovery.closest("details")).not.toHaveAttribute("open");
      expect(exchange).not.toHaveBeenCalled();
      await user.click(recovery);
      const inputField = screen.getByLabelText(
        "OAuth callback URL or authorization code",
      );
      fireEvent.change(inputField, { target: { value: input } });
      await user.click(
        screen.getByRole("button", { name: "Complete sign-in" }),
      );
      await waitFor(() => expect(exchange).toHaveBeenCalledTimes(1));
      expect(
        await screen.findByRole("button", { name: /Login with OAuth/i }),
      ).toBeEnabled();
    },
  );

  test("logout calls logout endpoint", async () => {
    let logoutCalled = false;

    server.use(
      http.post("*/v1/mcp/oauth/logout", () => {
        logoutCalled = true;
        return HttpResponse.json({ success: true });
      }),
    );

    const { user } = renderStatus({
      auth_type: "oauth2_pkce",
      authenticated: true,
    });

    await waitFor(() => {
      expect(
        screen.getByRole("button", { name: /Logout/i }),
      ).toBeInTheDocument();
    });

    await user.click(screen.getByRole("button", { name: /Logout/i }));

    await waitFor(() => {
      expect(logoutCalled).toBe(true);
    });
  });

  test("shows error message on failed login start", async () => {
    server.use(
      http.post("*/v1/mcp/oauth/start", () => {
        return HttpResponse.json(
          { detail: "Server unreachable" },
          { status: 500 },
        );
      }),
    );

    const { user } = renderStatus({
      auth_type: "oauth2_pkce",
      authenticated: false,
    });

    await waitFor(() => {
      expect(
        screen.getByRole("button", { name: /Login with OAuth/i }),
      ).toBeInTheDocument();
    });

    await user.click(screen.getByRole("button", { name: /Login with OAuth/i }));

    await waitFor(() => {
      expect(screen.getByText(/Failed to start OAuth/i)).toBeInTheDocument();
    });
  });

  test("cancel calls backend with session_id", async () => {
    let cancelledSessionId: string | null = null;

    server.use(
      http.post("*/v1/mcp/oauth/start", () => {
        return HttpResponse.json({
          session_id: "test-session-to-cancel",
          authorize_url: "https://auth.example.com/authorize",
        });
      }),
      http.post("*/v1/mcp/oauth/cancel", async ({ request }) => {
        const body = (await request.json()) as { session_id: string };
        cancelledSessionId = body.session_id;
        return HttpResponse.json({ cancelled: true });
      }),
    );

    const { user } = renderStatus({
      auth_type: "oauth2_pkce",
      authenticated: false,
    });

    await waitFor(() => {
      expect(
        screen.getByRole("button", { name: /Login with OAuth/i }),
      ).toBeInTheDocument();
    });

    await user.click(screen.getByRole("button", { name: /Login with OAuth/i }));

    await waitFor(() => {
      expect(
        screen.getByText("Waiting for authorization..."),
      ).toBeInTheDocument();
    });

    await user.click(screen.getByRole("button", { name: /Cancel/i }));

    await waitFor(() => {
      expect(cancelledSessionId).toBe("test-session-to-cancel");
    });

    await waitFor(() => {
      expect(screen.getByText("Not authenticated")).toBeInTheDocument();
    });
  });

  test("a late OAuth start from another selection cannot launch the browser", async () => {
    let release: () => void = () => undefined;
    const response = new Promise<void>((resolve) => {
      release = resolve;
    });
    const start = vi.fn();
    server.use(
      http.post("*/v1/mcp/oauth/start", async () => {
        start();
        await response;
        return HttpResponse.json({
          session_id: "obsolete-session",
          authorize_url: "https://example.com/obsolete",
        });
      }),
    );
    const { rerender, user, store } = renderStatus({
      auth_type: "oauth2_pkce",
    });
    try {
      await user.click(
        screen.getByRole("button", { name: "Login with OAuth" }),
      );
      await waitFor(() => expect(start).toHaveBeenCalledTimes(1));
      const pending = store.dispatch(
        integrationsApi.util.getRunningMutationsThunk(),
      );
      rerender(
        <MCPServerView configPath="/other/mcp.yaml" integrName="mcp_other" />,
      );
      await act(async () => {
        release();
        await Promise.all(pending);
      });
      expect(openSpy).not.toHaveBeenCalled();
    } finally {
      release();
    }
  });
});
