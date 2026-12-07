import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { http, HttpResponse } from "msw";
import type { act as DomAct } from "react-dom/test-utils";
import { act as rtlAct, cleanup } from "@testing-library/react";
import type { AppStore } from "../app/store";
import { catalogEventBus } from "../__fixtures__/catalogEventBus";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import { providersApi } from "../services/refact";
import { render, screen, waitFor } from "../utils/test-utils";
import { server } from "../utils/mockServer";
import { ProviderOAuth } from "../features/Providers/ProviderForm/ProviderOAuth";

const openSpy = vi.spyOn(window, "open").mockImplementation(() => null);

const act = rtlAct as typeof DomAct;
const ATTEMPT_ID = "00000000-0000-4000-8000-000000000017";
const NEXT_ATTEMPT_ID = "00000000-0000-4000-8000-000000000018";
const stores: AppStore[] = [];

afterEach(async () => {
  cleanup();
  for (const store of stores.splice(0)) {
    await Promise.all(
      store.dispatch(providersApi.util.getRunningMutationsThunk()),
    );
    store.dispatch(stopEventBus());
  }
  vi.useRealTimers();
});

function startBus(store: AppStore) {
  stores.push(store);
  act(() => {
    store.dispatch(startEventBus());
  });
}

type OAuthBus = ReturnType<typeof catalogEventBus>;
function waitForAttempt(bus: OAuthBus, attempt = ATTEMPT_ID) {
  return waitFor(() =>
    expect(bus.controls.at(-1)?.replace).toContainEqual({
      topic: "provider.oauth-attempt",
      scope: {
        kind: "project",
        project_id: "project-fixture",
        resource_id: attempt,
      },
    }),
  );
}

async function pushPhase(bus: OAuthBus, phase: "completed" | "failed") {
  await act(async () => {
    await Promise.resolve();
    bus.update("provider.oauth-attempt", { phase });
  });
}

const PRELOADED_STATE = {
  config: {
    apiKey: "test",
    lspPort: 8001,
    themeProps: {},
    host: "web" as const,
    lspUrl: "http://127.0.0.1:8001",
  },
};

function renderProviderOAuth(
  providerName: string,
  lspUrl = PRELOADED_STATE.config.lspUrl,
) {
  return render(
    <ProviderOAuth
      providerName={providerName}
      oauthConnected={false}
      authStatus="No credentials found"
    />,
    { preloadedState: { config: { ...PRELOADED_STATE.config, lspUrl } } },
  );
}

function mockProviderOauthStart(providerName: string, body: object) {
  server.use(
    http.post(`*/v1/providers/${providerName}/oauth/start`, () =>
      HttpResponse.json(body),
    ),
  );
}

describe("ProviderOAuth", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    openSpy.mockImplementation(() => null);
  });

  afterEach(() => {
    openSpy.mockImplementation(() => null);
  });

  test("renders GitHub Copilot login label", () => {
    renderProviderOAuth("github_copilot");

    expect(screen.getByText("Login with GitHub Copilot")).toBeInTheDocument();
  });

  test("renders GitHub Copilot device flow fields after OAuth start", async () => {
    const bus = catalogEventBus();
    const exchange = vi.fn(() =>
      HttpResponse.json({ success: false, auth_status: "Waiting" }),
    );
    server.use(
      http.post("*/v1/providers/github_copilot/oauth/exchange", exchange),
      http.post("*/v1/providers/github_copilot/oauth/logout", () =>
        HttpResponse.json({ success: true }),
      ),
    );
    mockProviderOauthStart("github_copilot", {
      session_id: "github-session",
      attempt_id: ATTEMPT_ID,
      authorize_url: "https://github.com/login/device",
      user_code: "ABCD-EFGH",
      instructions: "Enter code: ABCD-EFGH",
      mode: "device",
    });

    const { user, store } = renderProviderOAuth("github_copilot");
    startBus(store);

    await user.click(screen.getByRole("button", { name: "Login" }));

    await waitFor(() => {
      expect(screen.getByText("ABCD-EFGH")).toBeInTheDocument();
    });
    expect(screen.getByText("Enter code: ABCD-EFGH")).toBeInTheDocument();
    expect(
      screen.getByText("https://github.com/login/device"),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Open verification page" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Cancel" })).toBeInTheDocument();
    expect(
      screen.getByText("Waiting for device authorization"),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Try again" }),
    ).not.toBeInTheDocument();
    await waitForAttempt(bus);
    await pushPhase(bus, "failed");
    expect(
      await screen.findByText("Device authorization ended"),
    ).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Try again" })).toBeEnabled();
    expect(exchange).not.toHaveBeenCalled();
    expect(bus.opens).toHaveLength(1);
  });

  test.each(["claude_code", "openai_codex", "xai_oauth", "google_antigravity"])(
    "completes the same %s attempt with the full callback URL",
    async (provider) => {
      const callback =
        "http://localhost:1455/callback?code=fixture&state=session";
      const exchange = vi.fn(async ({ request }: { request: Request }) => {
        expect(await request.json()).toEqual({
          session_id: "session",
          callback_url: callback,
        });
        return HttpResponse.json({ success: true, auth_status: "connected" });
      });
      server.use(
        http.post(`*/v1/providers/${provider}/oauth/exchange`, exchange),
      );
      mockProviderOauthStart(provider, {
        session_id: "session",
        authorize_url: "https://auth.example.com/authorize",
      });
      const { user } = renderProviderOAuth(provider);
      await user.click(screen.getByRole("button", { name: "Login" }));
      const recovery = await screen.findByText("Sign-in didn't finish?");
      expect(recovery.closest("details")).not.toHaveAttribute("open");
      expect(exchange).not.toHaveBeenCalled();
      await user.click(recovery);
      await user.click(screen.getByLabelText("OAuth callback URL"));
      await user.paste(callback);
      await user.click(
        screen.getByRole("button", { name: "Complete sign-in" }),
      );
      await waitFor(() => expect(exchange).toHaveBeenCalledTimes(1));
      expect(
        await screen.findByRole("button", { name: "Login" }),
      ).toBeEnabled();
    },
  );

  test.each(["openai_codex", "xai_oauth"])(
    "%s starts with browser sign-in and requests device sign-in only on demand",
    async (provider) => {
      const calls: unknown[] = [];
      server.use(
        http.post(
          `*/v1/providers/${provider}/oauth/start`,
          async ({ request }) => {
            const body = await request.json();
            calls.push(body);
            if (calls.length === 1) {
              return HttpResponse.json({
                session_id: "browser",
                authorize_url: "https://auth.example.com/authorize",
              });
            }
            return HttpResponse.json({
              session_id: "device",
              attempt_id: ATTEMPT_ID,
              mode: "device",
              user_code: "TEST-CODE",
              authorize_url: "https://auth.example.com/device",
            });
          },
        ),
      );
      const { user } = renderProviderOAuth(provider);
      await user.click(screen.getByRole("button", { name: "Login" }));
      await user.click(await screen.findByText("Sign-in didn't finish?"));
      expect(calls).toEqual([{ mode: "max" }]);
      await user.click(
        screen.getByRole("button", { name: "Use a device code" }),
      );
      expect(await screen.findByText("TEST-CODE")).toBeVisible();
      expect(calls).toEqual([
        { mode: "max" },
        { mode: "device", replace_callback: "browser" },
      ]);
    },
  );

  test("keeps browser recovery available when device sign-in fails to start", async () => {
    let starts = 0;
    server.use(
      http.post("*/v1/providers/openai_codex/oauth/start", () => {
        if (++starts > 1)
          return HttpResponse.json({ detail: "Unavailable" }, { status: 502 });
        return HttpResponse.json({
          session_id: "browser",
          authorize_url: "https://auth.example.com/authorize",
        });
      }),
    );
    const { user } = renderProviderOAuth("openai_codex");
    await user.click(screen.getByRole("button", { name: "Login" }));
    await user.click(await screen.findByText("Sign-in didn't finish?"));
    await user.click(screen.getByRole("button", { name: "Use a device code" }));
    expect(
      await screen.findByText(/Could not start device sign-in/),
    ).toBeVisible();
    expect(screen.getByLabelText("OAuth callback URL")).toBeEnabled();
  });

  test("does not offer to submit OAuth callback data to a LAN HTTP endpoint", async () => {
    mockProviderOauthStart("openai_codex", {
      session_id: "session",
      authorize_url: "https://auth.example.com/authorize",
    });
    const { user } = renderProviderOAuth(
      "openai_codex",
      "http://refact.local:8488",
    );
    await user.click(screen.getByRole("button", { name: "Login" }));
    await user.click(await screen.findByText("Sign-in didn't finish?"));
    expect(
      screen.getByText(/HTTPS or through a local SSH tunnel/),
    ).toBeVisible();
    expect(
      screen.queryByLabelText("OAuth callback URL"),
    ).not.toBeInTheDocument();
  });

  test("renders Claude Code auto-callback flow after OAuth start", async () => {
    mockProviderOauthStart("claude_code", {
      session_id: "claude-session",
      authorize_url: "https://claude.ai/oauth/authorize",
      mode: "callback",
    });

    const { user } = renderProviderOAuth("claude_code");

    await user.click(screen.getByRole("button", { name: "Login" }));

    await waitFor(() => {
      expect(
        screen.getByText("Waiting for authentication..."),
      ).toBeInTheDocument();
    });
    expect(screen.queryByText("Paste the authorization code")).toBeNull();
  });

  test("renders OpenAI Codex auto-callback flow after OAuth start", async () => {
    mockProviderOauthStart("openai_codex", {
      session_id: "codex-session",
      authorize_url: "https://auth.openai.com/oauth/authorize",
    });

    const { user } = renderProviderOAuth("openai_codex");

    await user.click(screen.getByRole("button", { name: "Login" }));

    await waitFor(() => {
      expect(
        screen.getByText("Waiting for authentication..."),
      ).toBeInTheDocument();
    });
    expect(screen.queryByText("Paste the authorization code")).toBeNull();
  });
});

type NativeHarnessProps = {
  providerName?: string;
  backend: string;
  readonly?: boolean;
};

function renderNative({
  providerName = "claude_code",
  backend,
  readonly,
}: NativeHarnessProps) {
  return render(
    <ProviderOAuth
      providerName={providerName}
      baseProvider="claude_code"
      oauthConnected={false}
      authStatus=""
      loginKind="native"
      backend={backend}
      readonly={readonly}
    />,
    { preloadedState: PRELOADED_STATE },
  );
}

type Recorded = {
  starts: { provider: string; body: unknown }[];
  exchanges: { provider: string; body: unknown }[];
  logouts: { provider: string; body: unknown }[];
};

function mockNativeFlow(
  exchangeResponses: object[],
  startBody: object = {
    session_id: "native-1",
    attempt_id: ATTEMPT_ID,
    authorize_url: "",
    mode: "native",
    instructions: "Finish signing in on the engine host.",
  },
): Recorded {
  const recorded: Recorded = { starts: [], exchanges: [], logouts: [] };
  server.use(
    http.post(
      "*/v1/providers/:name/oauth/start",
      async ({ request, params }) => {
        recorded.starts.push({
          provider: String(params.name),
          body: await request.json(),
        });
        return HttpResponse.json(
          recorded.starts.length === 1
            ? startBody
            : {
                ...startBody,
                session_id: "native-2",
                attempt_id: NEXT_ATTEMPT_ID,
              },
        );
      },
    ),
    http.post(
      "*/v1/providers/:name/oauth/exchange",
      async ({ request, params }) => {
        recorded.exchanges.push({
          provider: String(params.name),
          body: await request.json(),
        });
        const response = exchangeResponses.at(recorded.exchanges.length - 1);
        return response
          ? HttpResponse.json(response)
          : new HttpResponse(null, { status: 500 });
      },
    ),
    http.post(
      "*/v1/providers/:name/oauth/logout",
      async ({ request, params }) => {
        const text = await request.text();
        recorded.logouts.push({
          provider: String(params.name),
          body: text ? (JSON.parse(text) as unknown) : null,
        });
        return HttpResponse.json({ success: true });
      },
    ),
  );
  return recorded;
}

describe("ProviderOAuth Claude Code sign-in paths", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    openSpy.mockImplementation(() => null);
  });

  test.each([
    ["bedrock", "Login with AWS SSO"],
    ["vertex", "Login with Google Cloud"],
    ["foundry", "Login with Microsoft Azure"],
  ])("labels native %s login", (backend, label) => {
    renderNative({ backend });
    expect(screen.getByText(label)).toBeInTheDocument();
  });

  test("keeps the subscription label and sends max mode", async () => {
    const recorded = mockNativeFlow([], {
      session_id: "sub",
      authorize_url: "https://claude.ai/oauth/authorize",
      mode: "callback",
    });
    const { user } = render(
      <ProviderOAuth
        providerName="claude_code"
        oauthConnected={false}
        authStatus=""
        loginKind="subscription"
        backend="oauth"
      />,
      { preloadedState: PRELOADED_STATE },
    );
    expect(screen.getByText("Login with Anthropic")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Login" }));
    await screen.findByText("Waiting for authentication...");
    expect(recorded.starts[0].body).toEqual({ mode: "max" });
  });

  test("starts Anthropic Console login in console mode", async () => {
    const recorded = mockNativeFlow([], {
      session_id: "console",
      authorize_url: "https://console.anthropic.com/oauth/authorize",
      mode: "manual_code",
    });
    const { user } = render(
      <ProviderOAuth
        providerName="claude_code"
        oauthConnected={false}
        authStatus=""
        loginKind="console"
        backend="anthropic"
      />,
      { preloadedState: PRELOADED_STATE },
    );
    expect(
      screen.getByText("Login with Anthropic Console"),
    ).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Login" }));
    await screen.findByText("Paste the authorization code");
    expect(recorded.starts[0].body).toEqual({ mode: "console" });
    expect(openSpy).toHaveBeenCalledWith(
      "https://console.anthropic.com/oauth/authorize",
      "_blank",
      "noopener,noreferrer",
    );
  });

  test.each(["bedrock", "vertex", "foundry"])(
    "receives pushed native %s completion without opening an empty URL",
    async (backend) => {
      const bus = catalogEventBus();
      const recorded = mockNativeFlow([
        {
          success: false,
          status: "pending",
          auth_status: "Waiting for sign-in",
          output: "Open https://device.example/verify and enter WXYZ-1234",
        },
      ]);
      const { user, store } = renderNative({ backend });
      startBus(store);
      await user.click(screen.getByRole("button", { name: "Login" }));

      expect(
        await screen.findByText("Finish signing in on the engine host."),
      ).toBeInTheDocument();
      await waitForAttempt(bus);
      expect(openSpy).not.toHaveBeenCalled();
      expect(recorded.exchanges).toEqual([]);
      expect(screen.queryByText(/WXYZ-1234/)).not.toBeInTheDocument();
      await user.click(
        screen.getByRole("button", { name: "Load sign-in instructions" }),
      );
      expect(
        await screen.findByText(
          "Open https://device.example/verify and enter WXYZ-1234",
        ),
      ).toBeInTheDocument();
      expect(screen.getByRole("status")).toHaveTextContent(
        "Waiting for the sign-in command to finish",
      );
      await pushPhase(bus, "completed");
      expect(
        await screen.findByText(/sign-in finished on the engine host/),
      ).toBeInTheDocument();
      expect(screen.queryByText(/verified/i)).toBeNull();
      expect(screen.queryByText("Connected")).toBeNull();
      expect(recorded.starts).toEqual([
        { provider: "claude_code", body: { mode: "max" } },
      ]);
      expect(recorded.exchanges).toEqual([
        { provider: "claude_code", body: { session_id: "native-1", code: "" } },
      ]);
      expect(recorded.logouts).toHaveLength(0);
      expect(openSpy).not.toHaveBeenCalled();
      expect(bus.opens).toHaveLength(1);
    },
  );

  test("shows explicit terminal native failure output and allows retry", async () => {
    const bus = catalogEventBus();
    const recorded = mockNativeFlow([
      {
        success: false,
        status: "failed",
        auth_status: "aws sso login exited with an error",
        output: "Token has expired",
      },
    ]);
    const { user, store } = renderNative({ backend: "bedrock" });
    startBus(store);
    await user.click(screen.getByRole("button", { name: "Login" }));
    await waitForAttempt(bus);
    await pushPhase(bus, "failed");
    expect(
      await screen.findByRole("button", { name: "Try again" }),
    ).toBeEnabled();
    expect(screen.queryByText("Token has expired")).not.toBeInTheDocument();
    expect(recorded.exchanges).toEqual([]);
    await user.click(
      screen.getByRole("button", { name: "Load sign-in instructions" }),
    );
    expect(await screen.findByText("Token has expired")).toBeInTheDocument();
    expect(screen.getByRole("alert")).toHaveTextContent(
      "aws sso login exited with an error",
    );
    expect(recorded.exchanges).toHaveLength(1);
    expect(bus.opens).toHaveLength(1);
  });

  test("replaces a bare native failure status with actionable guidance", async () => {
    const bus = catalogEventBus();
    const recorded = mockNativeFlow([
      { success: false, status: "failed", auth_status: "error" },
    ]);
    const { user, store } = renderNative({ backend: "bedrock" });
    startBus(store);
    await user.click(screen.getByRole("button", { name: "Login" }));
    await waitForAttempt(bus);
    await pushPhase(bus, "failed");
    const alert = await screen.findByRole("alert");
    await user.click(
      screen.getByRole("button", { name: "Load sign-in instructions" }),
    );
    await waitFor(() => expect(recorded.exchanges).toHaveLength(1));
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Try again" })).toBeEnabled(),
    );
    expect(alert).toHaveTextContent(
      "AWS SSO sign-in failed on the engine host. Check the AWS profile and SSO configuration, then try again. SSO login is not required when using existing AWS credentials or a Bedrock API key.",
    );
    expect(
      screen.queryByText("error", { exact: true }),
    ).not.toBeInTheDocument();
    expect(bus.opens).toHaveLength(1);
  });

  test("surfaces a missing CLI error from start", async () => {
    server.use(
      http.post("*/v1/providers/claude_code/oauth/start", () =>
        HttpResponse.json(
          { detail: "gcloud CLI was not found on the engine host" },
          { status: 400 },
        ),
      ),
    );
    const { user } = renderNative({ backend: "vertex" });
    await user.click(screen.getByRole("button", { name: "Login" }));
    expect(
      await screen.findByText("gcloud CLI was not found on the engine host"),
    ).toBeInTheDocument();
    expect(openSpy).not.toHaveBeenCalled();
  });

  test("cancel unsubscribes and cancels only that session", async () => {
    const bus = catalogEventBus();
    const recorded = mockNativeFlow([]);
    const { user, store } = renderNative({
      providerName: "claude_code_work",
      backend: "foundry",
    });
    startBus(store);
    await user.click(screen.getByRole("button", { name: "Login" }));
    await screen.findByText("Finish signing in on the engine host.");
    await waitForAttempt(bus);
    await user.click(screen.getByRole("button", { name: "Cancel" }));

    await waitFor(() => {
      expect(recorded.logouts).toEqual([
        { provider: "claude_code_work", body: { session_id: "native-1" } },
      ]);
      expect(bus.controls.at(-1)?.replace).toEqual([]);
    });
    expect(screen.getByText("Login with Microsoft Azure")).toBeInTheDocument();
    expect(recorded.exchanges).toEqual([]);
    expect(bus.opens).toHaveLength(1);
  });

  test("changing backend or instance cancels the stale native session", async () => {
    const bus = catalogEventBus();
    const recorded = mockNativeFlow([]);
    const { user, rerender, store } = renderNative({
      providerName: "claude_a",
      backend: "bedrock",
    });
    startBus(store);
    await user.click(screen.getByRole("button", { name: "Login" }));
    await screen.findByText("Finish signing in on the engine host.");
    await waitForAttempt(bus);

    rerender(
      <ProviderOAuth
        providerName="claude_a"
        baseProvider="claude_code"
        oauthConnected={false}
        authStatus=""
        loginKind="native"
        backend="vertex"
      />,
    );
    expect(screen.getByText("Login with Google Cloud")).toBeInTheDocument();
    expect(
      screen.queryByText("Finish signing in on the engine host."),
    ).toBeNull();
    await waitFor(() => {
      expect(recorded.logouts).toEqual([
        { provider: "claude_a", body: { session_id: "native-1" } },
      ]);
      expect(bus.controls.at(-1)?.replace).toEqual([]);
    });

    await user.click(screen.getByRole("button", { name: "Login" }));
    await screen.findByText("Finish signing in on the engine host.");
    await waitForAttempt(bus, NEXT_ATTEMPT_ID);
    rerender(
      <ProviderOAuth
        providerName="claude_b"
        baseProvider="claude_code"
        oauthConnected={false}
        authStatus=""
        loginKind="native"
        backend="vertex"
      />,
    );
    await waitFor(() => {
      expect(recorded.logouts).toEqual([
        { provider: "claude_a", body: { session_id: "native-1" } },
        { provider: "claude_a", body: { session_id: "native-2" } },
      ]);
      expect(bus.controls.at(-1)?.replace).toEqual([]);
    });
    expect(recorded.exchanges).toEqual([]);
    expect(screen.getByText("Login with Google Cloud")).toBeInTheDocument();
    expect(bus.opens).toHaveLength(1);
  });

  test("readonly providers cannot start or disconnect", () => {
    renderNative({ backend: "bedrock", readonly: true });
    expect(screen.getByRole("button", { name: "Login" })).toBeDisabled();
  });

  test("readonly connected subscription cannot disconnect", () => {
    render(
      <ProviderOAuth
        providerName="claude_code"
        oauthConnected
        authStatus="Connected"
        loginKind="subscription"
        backend="oauth"
        readonly
      />,
      { preloadedState: PRELOADED_STATE },
    );
    expect(screen.getByRole("button", { name: "Disconnect" })).toBeDisabled();
  });

  test("rejects an unknown start mode", async () => {
    mockNativeFlow([], {
      session_id: "x",
      authorize_url: "",
      mode: "telepathy",
    });
    const { user } = renderNative({ backend: "bedrock" });
    await user.click(screen.getByRole("button", { name: "Login" }));
    expect(
      await screen.findByText(/Invalid response from/),
    ).toBeInTheDocument();
  });
});
